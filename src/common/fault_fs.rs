//! 可编程故障注入文件系统代理 (`FaultFs`), 用于确定性验证断电与介质损坏恢复.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use parking_lot::Mutex;

use bytes::Bytes;

use crate::common::error::{Error, Result};
use crate::common::fs::{
    FileLock, FileSystem, RandomAccessFile, ReadSpan, SequentialFile, WritableFile,
};

/// 可注入故障规则.
#[derive(Debug, Clone)]
pub enum FaultRule {
    /// 写入累计达到 `limit_bytes` 时返回 `Error::Io`; `partial_write=true` 时先写入剩余配额再报错.
    FailAfterBytes {
        path_prefix: PathBuf,
        limit_bytes: u64,
        partial_write: bool,
    },
    /// 调用 `sync_data` / `sync_all` / `sync_dir` 时返回 `Error::Io`.
    FailOnSync { path_prefix: PathBuf },
    /// 调用 `rename` 时返回 `Error::Io`.
    FailOnRename { path_prefix: PathBuf },
    /// 读取涵盖 `offset` 时按 `xor_mask` 翻转目标字节.
    InjectReadCorruption {
        path_prefix: PathBuf,
        offset: u64,
        xor_mask: u8,
    },
    /// 模拟断电时截断未执行过 `sync_data`/`sync_all` 的尾部写入.
    DropUnsyncedOnCrash { path_prefix: PathBuf },
}

#[derive(Default)]
struct FaultState {
    rules: Vec<FaultRule>,
    written_bytes: HashMap<PathBuf, u64>,
    synced_lengths: HashMap<PathBuf, u64>,
    total_write_bytes: u64,
    sync_count: u64,
}

/// 包装下层 `FileSystem` 的故障注入代理.
pub struct FaultFs {
    inner: Arc<dyn FileSystem>,
    state: Arc<Mutex<FaultState>>,
}

impl FaultFs {
    pub fn new(inner: Arc<dyn FileSystem>) -> Self {
        Self {
            inner,
            state: Arc::new(Mutex::new(FaultState::default())),
        }
    }

    pub fn set_rules(&self, rules: Vec<FaultRule>) {
        self.state.lock().rules = rules;
    }

    pub fn clear_rules(&self) {
        self.state.lock().rules.clear();
    }

    pub fn sync_count(&self) -> u64 {
        self.state.lock().sync_count
    }

    pub fn write_bytes(&self) -> u64 {
        self.state.lock().total_write_bytes
    }

    /// 模拟进程断电崩溃: 将受 `DropUnsyncedOnCrash` 保护的路径截断回上次持久化长度.
    pub fn simulate_crash(&self) -> Result<()> {
        let (prefixes, synced): (Vec<PathBuf>, HashMap<PathBuf, u64>) = {
            let guard = self.state.lock();
            let prefixes = guard
                .rules
                .iter()
                .filter_map(|r| match r {
                    FaultRule::DropUnsyncedOnCrash { path_prefix } => Some(path_prefix.clone()),
                    _ => None,
                })
                .collect();
            (prefixes, guard.synced_lengths.clone())
        };

        for (path, &sync_len) in &synced {
            if prefixes.iter().any(|p| path.starts_with(p)) && self.inner.exists(path) {
                let cur_len = self.inner.metadata_len(path)?;
                if cur_len > sync_len {
                    let mut wf = self.inner.open_append(path)?;
                    wf.truncate(sync_len)?;
                }
            }
        }
        Ok(())
    }

    fn matches_sync_fail(state: &FaultState, path: &Path) -> bool {
        state.rules.iter().any(|r| match r {
            FaultRule::FailOnSync { path_prefix } => path.starts_with(path_prefix),
            _ => false,
        })
    }

    fn matches_rename_fail(state: &FaultState, from: &Path, to: &Path) -> bool {
        state.rules.iter().any(|r| match r {
            FaultRule::FailOnRename { path_prefix } => {
                from.starts_with(path_prefix) || to.starts_with(path_prefix)
            }
            _ => false,
        })
    }
}

struct FaultRandomAccess {
    path: PathBuf,
    inner: Arc<dyn RandomAccessFile>,
    state: Arc<Mutex<FaultState>>,
}

impl RandomAccessFile for FaultRandomAccess {
    fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> Result<()> {
        self.inner.read_exact_at(offset, buf)?;
        apply_read_corruption(&self.state.lock(), &self.path, offset, buf);
        Ok(())
    }

    fn read_multi_at(&self, spans: &[ReadSpan]) -> Vec<Result<Bytes>> {
        let results = self.inner.read_multi_at(spans);
        let state = self.state.lock();
        results
            .into_iter()
            .enumerate()
            .map(|(idx, result)| {
                result.map(|bytes| {
                    let mut buf = bytes.to_vec();
                    apply_read_corruption(&state, &self.path, spans[idx].offset, &mut buf);
                    Bytes::from(buf)
                })
            })
            .collect()
    }

    fn len(&self) -> Result<u64> {
        self.inner.len()
    }
}

struct FaultSequential {
    path: PathBuf,
    offset: u64,
    inner: Box<dyn SequentialFile>,
    state: Arc<Mutex<FaultState>>,
}

impl SequentialFile for FaultSequential {
    fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
        let n = self.inner.read(buf)?;
        if n > 0 {
            apply_read_corruption(&self.state.lock(), &self.path, self.offset, &mut buf[..n]);
            self.offset += n as u64;
        }
        Ok(n)
    }
}

fn apply_read_corruption(state: &FaultState, path: &Path, start_offset: u64, buf: &mut [u8]) {
    let end_offset = start_offset + buf.len() as u64;
    for rule in &state.rules {
        if let FaultRule::InjectReadCorruption {
            path_prefix,
            offset,
            xor_mask,
        } = rule
            && path.starts_with(path_prefix)
            && *offset >= start_offset
            && *offset < end_offset
        {
            let idx = (*offset - start_offset) as usize;
            buf[idx] ^= *xor_mask;
        }
    }
}

struct FaultWritable {
    path: PathBuf,
    current_len: u64,
    inner: Box<dyn WritableFile>,
    state: Arc<Mutex<FaultState>>,
}

impl WritableFile for FaultWritable {
    fn write_all(&mut self, data: &[u8]) -> Result<()> {
        if let Some((rem, partial_write)) = self.find_fail_after_bytes(data.len() as u64) {
            if partial_write && rem > 0 {
                self.inner.write_all(&data[..rem])?;
                self.record_write(rem as u64);
            }
            return Err(Error::Io(std::io::Error::other("injected ENOSPC")));
        }

        self.inner.write_all(data)?;
        self.record_write(data.len() as u64);
        Ok(())
    }

    fn write_all_vectored(&mut self, bufs: &[std::io::IoSlice<'_>]) -> Result<()> {
        let total_len: u64 = bufs.iter().map(|b| b.len() as u64).sum();
        if let Some((rem, partial_write)) = self.find_fail_after_bytes(total_len) {
            if partial_write && rem > 0 {
                let mut left = rem;
                for slice in bufs {
                    if left == 0 {
                        break;
                    }
                    let take = slice.len().min(left);
                    self.inner.write_all(&slice[..take])?;
                    left -= take;
                }
                self.record_write(rem as u64);
            }
            return Err(Error::Io(std::io::Error::other("injected ENOSPC")));
        }

        self.inner.write_all_vectored(bufs)?;
        self.record_write(total_len);
        Ok(())
    }

    fn flush(&mut self) -> Result<()> {
        self.inner.flush()
    }

    fn sync_data(&mut self) -> Result<()> {
        if FaultFs::matches_sync_fail(&self.state.lock(), &self.path) {
            return Err(Error::Io(std::io::Error::other(
                "injected sync_data failure",
            )));
        }
        self.inner.sync_data()?;
        self.record_sync();
        Ok(())
    }

    fn sync_all(&mut self) -> Result<()> {
        if FaultFs::matches_sync_fail(&self.state.lock(), &self.path) {
            return Err(Error::Io(std::io::Error::other(
                "injected sync_all failure",
            )));
        }
        self.inner.sync_all()?;
        self.record_sync();
        Ok(())
    }

    fn truncate(&mut self, size: u64) -> Result<()> {
        self.inner.truncate(size)?;
        self.current_len = size;
        let mut guard = self.state.lock();
        if let Some(synced) = guard.synced_lengths.get_mut(&self.path) {
            *synced = (*synced).min(size);
        }
        Ok(())
    }

    fn allocate(&mut self, len: u64) -> Result<()> {
        self.inner.allocate(len)?;
        self.current_len = self.current_len.max(len);
        Ok(())
    }
}

impl FaultWritable {
    fn find_fail_after_bytes(&self, write_len: u64) -> Option<(usize, bool)> {
        let guard = self.state.lock();
        let used = guard.written_bytes.get(&self.path).copied().unwrap_or(0);
        guard.rules.iter().find_map(|r| match r {
            FaultRule::FailAfterBytes {
                path_prefix,
                limit_bytes,
                partial_write,
            } if self.path.starts_with(path_prefix) && used + write_len > *limit_bytes => {
                let rem = limit_bytes.saturating_sub(used) as usize;
                Some((rem, *partial_write))
            }
            _ => None,
        })
    }

    fn record_write(&mut self, len: u64) {
        self.current_len += len;
        let mut guard = self.state.lock();
        *guard.written_bytes.entry(self.path.clone()).or_insert(0) += len;
        guard.total_write_bytes += len;
    }

    fn record_sync(&mut self) {
        let mut guard = self.state.lock();
        guard.sync_count += 1;
        guard
            .synced_lengths
            .insert(self.path.clone(), self.current_len);
    }
}

impl FileSystem for FaultFs {
    fn open_random_access(&self, path: &Path) -> Result<Arc<dyn RandomAccessFile>> {
        let inner = self.inner.open_random_access(path)?;
        Ok(Arc::new(FaultRandomAccess {
            path: path.to_path_buf(),
            inner,
            state: Arc::clone(&self.state),
        }))
    }

    fn open_sequential(&self, path: &Path) -> Result<Box<dyn SequentialFile>> {
        let inner = self.inner.open_sequential(path)?;
        Ok(Box::new(FaultSequential {
            path: path.to_path_buf(),
            offset: 0,
            inner,
            state: Arc::clone(&self.state),
        }))
    }

    fn create_writable(&self, path: &Path) -> Result<Box<dyn WritableFile>> {
        let inner = self.inner.create_writable(path)?;
        let mut guard = self.state.lock();
        guard.written_bytes.insert(path.to_path_buf(), 0);
        guard.synced_lengths.insert(path.to_path_buf(), 0);
        Ok(Box::new(FaultWritable {
            path: path.to_path_buf(),
            current_len: 0,
            inner,
            state: Arc::clone(&self.state),
        }))
    }

    fn open_append(&self, path: &Path) -> Result<Box<dyn WritableFile>> {
        let existing_len = if self.inner.exists(path) {
            self.inner.metadata_len(path)?
        } else {
            0
        };
        let inner = self.inner.open_append(path)?;
        let mut guard = self.state.lock();
        guard
            .synced_lengths
            .entry(path.to_path_buf())
            .or_insert(existing_len);
        Ok(Box::new(FaultWritable {
            path: path.to_path_buf(),
            current_len: existing_len,
            inner,
            state: Arc::clone(&self.state),
        }))
    }

    fn rename(&self, from: &Path, to: &Path) -> Result<()> {
        if FaultFs::matches_rename_fail(&self.state.lock(), from, to) {
            return Err(Error::Io(std::io::Error::other("injected rename failure")));
        }
        self.inner.rename(from, to)
    }

    fn remove_file(&self, path: &Path) -> Result<()> {
        self.inner.remove_file(path)
    }

    fn remove_dir_all(&self, path: &Path) -> Result<()> {
        self.inner.remove_dir_all(path)
    }

    fn create_dir_all(&self, path: &Path) -> Result<()> {
        self.inner.create_dir_all(path)
    }

    fn exists(&self, path: &Path) -> bool {
        self.inner.exists(path)
    }

    fn metadata_len(&self, path: &Path) -> Result<u64> {
        self.inner.metadata_len(path)
    }

    fn read_dir(&self, path: &Path) -> Result<Vec<PathBuf>> {
        self.inner.read_dir(path)
    }

    fn hard_link(&self, src: &Path, dst: &Path) -> Result<()> {
        self.inner.hard_link(src, dst)
    }

    fn sync_dir(&self, path: &Path) -> Result<()> {
        if FaultFs::matches_sync_fail(&self.state.lock(), path) {
            return Err(Error::Io(std::io::Error::other(
                "injected sync_dir failure",
            )));
        }
        self.inner.sync_dir(path)
    }

    fn lock_exclusive(&self, path: &Path) -> Result<Box<dyn FileLock>> {
        self.inner.lock_exclusive(path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::fs::PosixFs;
    use crate::common::log_frame::{LogFrameReader, LogFrameWriter, ReadFrameOutcome};

    #[test]
    fn fault_fs_partial_write_enospc_and_torn_recovery() {
        let dir = tempfile::tempdir().unwrap();
        let fault = FaultFs::new(Arc::new(PosixFs::new()));
        let wal_path = dir.path().join("wal_1.log");

        let wf = fault.create_writable(&wal_path).unwrap();
        let mut writer = LogFrameWriter::new(wf);
        writer.add_record(b"valid-batch-1").unwrap();
        let valid_end = writer.total_bytes_written();

        fault.set_rules(vec![FaultRule::FailAfterBytes {
            path_prefix: wal_path.clone(),
            limit_bytes: valid_end + 10,
            partial_write: true,
        }]);
        assert!(matches!(
            writer.add_record(b"torn-batch-payload-exceeds"),
            Err(Error::Io(_))
        ));
        drop(writer);

        assert_eq!(fault.metadata_len(&wal_path).unwrap(), valid_end + 10);
        fault.clear_rules();

        let sf = fault.open_sequential(&wal_path).unwrap();
        let mut reader = LogFrameReader::new(sf);
        assert_eq!(
            reader.read_record().unwrap(),
            ReadFrameOutcome::Record(b"valid-batch-1".to_vec())
        );
        assert_eq!(
            reader.read_record().unwrap(),
            ReadFrameOutcome::TruncatedTail {
                valid_offset: valid_end
            }
        );
    }

    #[test]
    fn fault_fs_sync_corruption_and_crash_rollback() {
        let dir = tempfile::tempdir().unwrap();
        let fault = FaultFs::new(Arc::new(PosixFs::new()));
        let file_path = dir.path().join("test.dat");

        fault.set_rules(vec![
            FaultRule::DropUnsyncedOnCrash {
                path_prefix: dir.path().to_path_buf(),
            },
            FaultRule::InjectReadCorruption {
                path_prefix: file_path.clone(),
                offset: 5,
                xor_mask: 0xff,
            },
        ]);

        let mut wf = fault.create_writable(&file_path).unwrap();
        wf.write_all(&[0x11; 100]).unwrap();
        wf.sync_all().unwrap();
        assert_eq!(fault.sync_count(), 1);
        wf.write_all(&[0x22; 50]).unwrap();
        drop(wf);

        fault.simulate_crash().unwrap();
        assert_eq!(fault.metadata_len(&file_path).unwrap(), 100);

        let raf = fault.open_random_access(&file_path).unwrap();
        let mut read_buf = [0u8; 16];
        raf.read_exact_at(0, &mut read_buf).unwrap();
        assert_eq!(read_buf[5], 0x11 ^ 0xff);

        fault.set_rules(vec![FaultRule::FailOnSync {
            path_prefix: file_path.clone(),
        }]);
        let mut wf2 = fault.open_append(&file_path).unwrap();
        assert!(matches!(wf2.sync_all(), Err(Error::Io(_))));

        fault.set_rules(vec![FaultRule::InjectReadCorruption {
            path_prefix: file_path.clone(),
            offset: 21,
            xor_mask: 0x5a,
        }]);
        let spans = [
            ReadSpan::new(0, 8),
            ReadSpan::new(20, 4),
            ReadSpan::new(96, 16),
        ];
        let out = raf.read_multi_at(&spans);
        assert_eq!(out.len(), 3);
        assert_eq!(out[0].as_ref().expect("span0").as_ref(), &[0x11; 8]);
        assert_eq!(
            out[1].as_ref().expect("span1").as_ref(),
            &[0x11, 0x11 ^ 0x5a, 0x11, 0x11]
        );
        assert!(matches!(out[2], Err(Error::Io(_))));
    }

    #[test]
    fn fault_fs_write_all_vectored_enforces_atomic_and_partial_enospc() {
        let dir = tempfile::tempdir().unwrap();
        let fault = FaultFs::new(Arc::new(PosixFs::new()));
        let p_atomic = dir.path().join("atomic.dat");
        fault.set_rules(vec![FaultRule::FailAfterBytes {
            path_prefix: p_atomic.clone(),
            limit_bytes: 10,
            partial_write: false,
        }]);

        let mut wf = fault.create_writable(&p_atomic).unwrap();
        let err = wf
            .write_all_vectored(&[
                std::io::IoSlice::new(b"aaaaaa"),
                std::io::IoSlice::new(b"bbbbbb"),
                std::io::IoSlice::new(b"cccccc"),
            ])
            .unwrap_err();
        assert!(matches!(err, Error::Io(_)));
        drop(wf);
        assert_eq!(fault.metadata_len(&p_atomic).unwrap(), 0);

        let p_partial = dir.path().join("partial.dat");
        fault.set_rules(vec![FaultRule::FailAfterBytes {
            path_prefix: p_partial.clone(),
            limit_bytes: 10,
            partial_write: true,
        }]);
        let mut wf2 = fault.create_writable(&p_partial).unwrap();
        let err2 = wf2
            .write_all_vectored(&[
                std::io::IoSlice::new(b"aaaaaa"),
                std::io::IoSlice::new(b"bbbbbb"),
                std::io::IoSlice::new(b"cccccc"),
            ])
            .unwrap_err();
        assert!(matches!(err2, Error::Io(_)));
        drop(wf2);
        assert_eq!(fault.metadata_len(&p_partial).unwrap(), 10);
        assert_eq!(std::fs::read(&p_partial).unwrap(), b"aaaaaabbbb");

        fault.clear_rules();
        let p_ok = dir.path().join("ok.dat");
        let mut wf3 = fault.create_writable(&p_ok).unwrap();
        wf3.write_all_vectored(&[
            std::io::IoSlice::new(b"hello "),
            std::io::IoSlice::new(b"vectored"),
        ])
        .unwrap();
        drop(wf3);
        assert_eq!(std::fs::read(&p_ok).unwrap(), b"hello vectored");
    }
}

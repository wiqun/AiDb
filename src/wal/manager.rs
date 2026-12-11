//! `WALManager`: 顺序写入, 预分配, 优雅轮转与多 `ColumnFamily` 安全回收.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use crate::common::{
    FileSystem, LOG_HEADER_SIZE, LogFrameWriter, SequenceNumber, Statistics, WritableFile,
    error::{Error, Result},
};
use crate::wal::record::{BatchOpRef, encode_batch_header, encode_batch_iter, encode_batch_refs};

/// 生成 `wal_{file_number:06}.log` 路径.
pub fn wal_path(dir: &Path, file_number: u64) -> PathBuf {
    dir.join(format!("wal_{file_number:06}.log"))
}

/// 从文件名解析 `WAL` 编号.
pub fn parse_wal_filename(filename: &str) -> Option<u64> {
    let num_str = filename.strip_prefix("wal_")?.strip_suffix(".log")?;
    if num_str.is_empty() || !num_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    num_str.parse::<u64>().ok()
}

/// 扫描目录中全部合法 `WAL` 文件并按 `file_number` 严格升序排列.
pub fn scan_wal_files(fs: &dyn FileSystem, dir: &Path) -> Result<Vec<WalFileMeta>> {
    if !fs.exists(dir) {
        return Ok(Vec::new());
    }
    let mut files = Vec::new();
    for path in fs.read_dir(dir)? {
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let Some(file_number) = parse_wal_filename(name) else {
            continue;
        };
        let file_size = fs.metadata_len(&path)?;
        files.push(WalFileMeta {
            file_number,
            file_size,
            path,
        });
    }
    files.sort_by_key(|f| f.file_number);
    Ok(files)
}

/// `WALManager` 配置.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WalConfig {
    pub max_wal_size: u64,
    pub max_total_wal_size: u64,
    pub preallocate_size: u64,
    pub sync_on_write: bool,
}

impl Default for WalConfig {
    fn default() -> Self {
        Self {
            max_wal_size: 64 * 1024 * 1024,
            max_total_wal_size: 512 * 1024 * 1024,
            preallocate_size: 0,
            sync_on_write: false,
        }
    }
}

/// 已归档或扫描到的 `WAL` 文件元数据.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WalFileMeta {
    pub file_number: u64,
    pub file_size: u64,
    pub path: PathBuf,
}

/// 单次追加写入结果与上层触发信号.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AppendOutcome {
    pub file_number: u64,
    pub bytes_written: usize,
    pub needs_rotate: bool,
    pub total_wal_bytes: u64,
    pub exceeds_total_wal_limit: bool,
}

struct PendingSyncWal {
    file_number: u64,
    path: PathBuf,
}

#[derive(Debug, Default)]
struct WalLiveMetrics {
    total_bytes: AtomicU64,
    file_count: AtomicUsize,
}

/// 无锁只读 `WAL` 存活占用的轻量原子句柄 (供指标采集免锁读取).
#[derive(Debug, Clone)]
pub struct WalMetricsHandle(Arc<WalLiveMetrics>);

impl WalMetricsHandle {
    pub fn total_wal_bytes(&self) -> u64 {
        self.0.total_bytes.load(Ordering::Relaxed)
    }

    pub fn wal_file_count(&self) -> usize {
        self.0.file_count.load(Ordering::Relaxed)
    }
}

/// `WAL` 管理器 (不持有目录 `LOCK`, 不私自分配全局文件号).
pub struct WALManager {
    fs: Arc<dyn FileSystem>,
    dir: PathBuf,
    config: WalConfig,
    active_file_number: u64,
    writer: LogFrameWriter<Box<dyn WritableFile>>,
    archived: Vec<WalFileMeta>,
    archived_bytes: u64,
    unsynced_archived: VecDeque<PendingSyncWal>,
    dir_needs_sync: bool,
    encode_buf: Vec<u8>,
    stats: Option<Arc<Statistics>>,
    live_metrics: Arc<WalLiveMetrics>,
}

impl WALManager {
    /// 打开目录并创建编号为 `file_number` 的新活跃 `WAL` 文件.
    pub fn open(
        fs: Arc<dyn FileSystem>,
        dir: &Path,
        file_number: u64,
        config: WalConfig,
        stats: Option<Arc<Statistics>>,
    ) -> Result<Self> {
        fs.create_dir_all(dir)?;
        let existing = scan_wal_files(fs.as_ref(), dir)?;
        let archived: Vec<WalFileMeta> = existing
            .into_iter()
            .filter(|m| m.file_number != file_number)
            .collect();
        let archived_bytes: u64 = archived.iter().map(|m| m.file_size).sum();

        let path = wal_path(dir, file_number);
        let mut wf = fs.create_writable(&path)?;
        if config.preallocate_size > 0 {
            wf.allocate(config.preallocate_size)?;
        }

        let mgr = Self {
            fs,
            dir: dir.to_path_buf(),
            config,
            active_file_number: file_number,
            writer: LogFrameWriter::new(wf),
            archived,
            archived_bytes,
            unsynced_archived: VecDeque::new(),
            dir_needs_sync: true,
            encode_buf: Vec::with_capacity(64 * 1024),
            stats,
            live_metrics: Arc::new(WalLiveMetrics::default()),
        };
        mgr.sync_live_metrics();
        Ok(mgr)
    }

    /// 零拷贝写出预编码操作切片列表 (直接拼接 12B `BatchRecord` 头后经 `write_all_vectored` 提交).
    pub fn append_preencoded_slices(
        &mut self,
        first_seq: SequenceNumber,
        op_count: usize,
        body_slices: &[&[u8]],
        sync: bool,
    ) -> Result<AppendOutcome> {
        let hdr = encode_batch_header(first_seq, op_count)?;
        let bytes_written = if body_slices.len() < 16 {
            let mut stack_slices: [&[u8]; 16] = [&[]; 16];
            stack_slices[0] = &hdr;
            for (i, &s) in body_slices.iter().enumerate() {
                stack_slices[i + 1] = s;
            }
            self.writer
                .add_record_slices(&stack_slices[..1 + body_slices.len()])?
        } else {
            let mut all = Vec::with_capacity(1 + body_slices.len());
            all.push(&hdr[..]);
            all.extend_from_slice(body_slices);
            self.writer.add_record_slices(&all)?
        };
        self.finish_append(bytes_written, sync)
    }

    /// 将多条操作编码为单条 `BatchRecord` 写入 `WAL` (预留帧头原地写出).
    pub fn append_batch(
        &mut self,
        first_seq: SequenceNumber,
        ops: &[BatchOpRef<'_>],
        sync: bool,
    ) -> Result<AppendOutcome> {
        self.encode_buf.clear();
        self.encode_buf.resize(LOG_HEADER_SIZE, 0);
        encode_batch_refs(first_seq, ops, &mut self.encode_buf)?;
        let mut encoded = std::mem::take(&mut self.encode_buf);
        let res = self.append_encoded_in_place(&mut encoded, sync);
        self.encode_buf = encoded;
        res
    }

    /// 流式编码并写入 `WAL` (复用内部编码缓冲与预留帧头, 零二次拷贝).
    pub fn append_batch_iter<'a, I>(
        &mut self,
        first_seq: SequenceNumber,
        op_count: usize,
        ops: I,
        sync: bool,
    ) -> Result<AppendOutcome>
    where
        I: IntoIterator<Item = BatchOpRef<'a>>,
    {
        self.encode_buf.clear();
        self.encode_buf.resize(LOG_HEADER_SIZE, 0);
        encode_batch_iter(first_seq, op_count, ops, &mut self.encode_buf)?;
        let mut encoded = std::mem::take(&mut self.encode_buf);
        let res = self.append_encoded_in_place(&mut encoded, sync);
        self.encode_buf = encoded;
        res
    }

    fn append_encoded_in_place(
        &mut self,
        buf_with_header: &mut [u8],
        sync: bool,
    ) -> Result<AppendOutcome> {
        let bytes_written = self.writer.add_record_in_place(buf_with_header)?;
        self.finish_append(bytes_written, sync)
    }

    /// 将已编码 `BatchRecord` 载荷写入 `WAL`.
    pub fn append_encoded(&mut self, encoded_batch: &[u8], sync: bool) -> Result<AppendOutcome> {
        let bytes_written = self.writer.add_record(encoded_batch)?;
        self.finish_append(bytes_written, sync)
    }

    fn finish_append(&mut self, bytes_written: usize, sync: bool) -> Result<AppendOutcome> {
        self.writer.inner_mut().flush()?;
        if sync || self.config.sync_on_write {
            self.writer.inner_mut().sync_data()?;
        }
        if let Some(ref s) = self.stats {
            s.wal_written_bytes
                .fetch_add(bytes_written as u64, Ordering::Relaxed);
        }

        let active_bytes = self.writer.total_bytes_written();
        let total_wal_bytes = self.archived_bytes.saturating_add(active_bytes);
        self.sync_live_metrics();
        let needs_rotate = self.config.max_wal_size > 0 && active_bytes >= self.config.max_wal_size;
        let exceeds_total_wal_limit =
            self.config.max_total_wal_size > 0 && total_wal_bytes >= self.config.max_total_wal_size;

        Ok(AppendOutcome {
            file_number: self.active_file_number,
            bytes_written,
            needs_rotate,
            total_wal_bytes,
            exceeds_total_wal_limit,
        })
    }

    fn sync_unsynced_archived(&mut self) -> Result<()> {
        while let Some(pending) = self.unsynced_archived.front() {
            if self.fs.exists(&pending.path) {
                let mut wf = self.fs.open_append(&pending.path)?;
                wf.sync_data()?;
            }
            self.unsynced_archived.pop_front();
        }
        Ok(())
    }

    fn sync_dir_if_needed(&mut self) -> Result<()> {
        if self.dir_needs_sync {
            self.fs.sync_dir(&self.dir)?;
            self.dir_needs_sync = false;
        }
        Ok(())
    }

    /// 显式刷盘未同步归档 `WAL`, 当前活跃 `WAL` 及目录元数据.
    pub fn sync(&mut self) -> Result<()> {
        self.sync_unsynced_archived()?;
        self.writer.inner_mut().flush()?;
        self.writer.inner_mut().sync_data()?;
        self.sync_dir_if_needed()
    }

    /// 优雅轮转至 `new_file_number`: 截断并刷盘旧文件后切换新文件.
    pub fn rotate(&mut self, new_file_number: u64) -> Result<()> {
        self.rotate_with_sync(new_file_number, true)
    }

    /// 轮转至 `new_file_number`, 按 `sync_old` 决定是否对旧文件执行同步 `sync_all`.
    pub fn rotate_with_sync(&mut self, new_file_number: u64, sync_old: bool) -> Result<()> {
        if new_file_number <= self.active_file_number {
            return Err(Error::InvalidArgument(format!(
                "new WAL file_number {new_file_number} must be > active {}",
                self.active_file_number
            )));
        }

        let old_num = self.active_file_number;
        let old_written = self.writer.total_bytes_written();
        let old_path = wal_path(&self.dir, old_num);

        let new_path = wal_path(&self.dir, new_file_number);
        let mut new_wf = self.fs.create_writable(&new_path)?;
        if self.config.preallocate_size > 0 {
            new_wf.allocate(self.config.preallocate_size)?;
        }

        let new_writer = LogFrameWriter::new(new_wf);
        let mut old_writer = std::mem::replace(&mut self.writer, new_writer);
        if self.config.preallocate_size > 0 {
            old_writer.inner_mut().truncate(old_written)?;
        } else {
            old_writer.inner_mut().flush()?;
        }
        if sync_old || self.config.sync_on_write {
            old_writer.inner_mut().sync_all()?;
        } else {
            self.unsynced_archived.push_back(PendingSyncWal {
                file_number: old_num,
                path: old_path.clone(),
            });
        }
        self.dir_needs_sync = true;
        drop(old_writer);

        self.archived.push(WalFileMeta {
            file_number: old_num,
            file_size: old_written,
            path: old_path,
        });
        self.archived_bytes = self.archived_bytes.saturating_add(old_written);
        self.active_file_number = new_file_number;
        self.sync_live_metrics();
        Ok(())
    }

    /// 仅在内存中摘出编号严格小于 `min_log_number` 的已归档 `WAL` 元数据 (不做文件 I/O).
    pub fn take_obsolete(&mut self, min_log_number: u64) -> Vec<WalFileMeta> {
        self.unsynced_archived
            .retain(|pending| pending.file_number >= min_log_number);
        let mut obsolete = Vec::new();
        let mut retained = Vec::with_capacity(self.archived.len());

        for meta in self.archived.drain(..) {
            if meta.file_number < min_log_number {
                self.archived_bytes = self.archived_bytes.saturating_sub(meta.file_size);
                obsolete.push(meta);
            } else {
                retained.push(meta);
            }
        }
        self.archived = retained;
        self.sync_live_metrics();
        obsolete
    }

    /// 清理编号严格小于 `min_log_number` 的已归档 `WAL` 文件 (绝不删除当前活跃 `WAL`).
    pub fn purge_obsolete(&mut self, min_log_number: u64) -> Result<Vec<u64>> {
        let obsolete = self.take_obsolete(min_log_number);
        let mut removed = Vec::with_capacity(obsolete.len());
        for meta in obsolete {
            if self.fs.exists(&meta.path) {
                self.fs.remove_file(&meta.path)?;
            }
            removed.push(meta.file_number);
        }
        Ok(removed)
    }

    pub fn active_file_number(&self) -> u64 {
        self.active_file_number
    }

    pub fn active_wal_bytes(&self) -> u64 {
        self.writer.total_bytes_written()
    }

    pub fn oldest_wal_number(&self) -> u64 {
        self.archived
            .first()
            .map(|m| m.file_number)
            .unwrap_or(self.active_file_number)
    }

    pub fn total_wal_bytes(&self) -> u64 {
        self.archived_bytes
            .saturating_add(self.writer.total_bytes_written())
    }

    pub fn wal_file_count(&self) -> usize {
        self.archived.len() + 1
    }

    pub fn metrics_handle(&self) -> WalMetricsHandle {
        WalMetricsHandle(Arc::clone(&self.live_metrics))
    }

    fn sync_live_metrics(&self) {
        self.live_metrics
            .total_bytes
            .store(self.total_wal_bytes(), Ordering::Relaxed);
        self.live_metrics
            .file_count
            .store(self.wal_file_count(), Ordering::Relaxed);
    }

    pub fn archived_wals(&self) -> &[WalFileMeta] {
        &self.archived
    }

    /// 优雅关闭: 补刷未同步归档 `WAL`, 截断尾部预分配空洞, 刷盘并按需同步目录元数据.
    pub fn close(mut self) -> Result<()> {
        self.sync_unsynced_archived()?;
        let written = self.writer.total_bytes_written();
        self.writer.inner_mut().truncate(written)?;
        self.writer.inner_mut().sync_all()?;
        self.sync_dir_if_needed()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::PosixFs;

    #[test]
    fn wal_filename_parse_and_scan_sorted() {
        assert_eq!(parse_wal_filename("wal_000001.log"), Some(1));
        assert_eq!(parse_wal_filename("wal_123.log"), Some(123));
        assert_eq!(parse_wal_filename("wal_abc.log"), None);
        assert_eq!(parse_wal_filename("000001.sst"), None);

        let dir = tempfile::tempdir().unwrap();
        let fs = PosixFs::new();
        for name in ["wal_000010.log", "wal_000002.log", "000001.sst", "CURRENT"] {
            fs.create_writable(&dir.path().join(name)).unwrap();
        }
        let scanned = scan_wal_files(&fs, dir.path()).unwrap();
        let nums: Vec<u64> = scanned.iter().map(|m| m.file_number).collect();
        assert_eq!(nums, vec![2, 10]);
    }

    #[test]
    fn wal_manager_write_rotate_and_purge() {
        let dir = tempfile::tempdir().unwrap();
        let fs = Arc::new(PosixFs::new());
        let stats = Arc::new(Statistics::new());
        let cfg = WalConfig {
            max_wal_size: 40,
            max_total_wal_size: 100,
            preallocate_size: 64 * 1024,
            sync_on_write: false,
        };

        let mut mgr =
            WALManager::open(fs.clone(), dir.path(), 1, cfg, Some(stats.clone())).unwrap();
        let ops = [BatchOpRef::Put {
            cf_id: 0,
            key: b"k1",
            value: &[b'x'; 50],
        }];
        let out = mgr.append_batch(1, &ops, true).unwrap();
        assert!(out.needs_rotate);
        assert_eq!(mgr.oldest_wal_number(), 1);

        mgr.rotate(2).unwrap();
        assert_eq!(mgr.active_file_number(), 2);
        // 旧文件必须已被截断至实际写入字节, 无预分配零尾
        assert_eq!(
            fs.metadata_len(&wal_path(dir.path(), 1)).unwrap(),
            out.bytes_written as u64
        );

        let out2 = mgr.append_batch(2, &ops, false).unwrap();
        assert!(out2.exceeds_total_wal_limit);

        // min_log_number=10 应只删除归档文件 1, 绝不删除当前活跃文件 2
        let removed = mgr.purge_obsolete(10).unwrap();
        assert_eq!(removed, vec![1]);
        assert!(!fs.exists(&wal_path(dir.path(), 1)));
        assert!(fs.exists(&wal_path(dir.path(), 2)));
        assert!(stats.snapshot().wal_written_bytes > 0);
        mgr.close().unwrap();
    }

    #[test]
    fn wal_rotate_with_sync_false_skips_fsync() {
        let dir = tempfile::tempdir().unwrap();
        let posix = Arc::new(PosixFs::new());
        let fault = Arc::new(crate::common::FaultFs::new(posix));
        let mut mgr =
            WALManager::open(fault.clone(), dir.path(), 1, WalConfig::default(), None).unwrap();
        let ops = [BatchOpRef::Put {
            cf_id: 0,
            key: b"k",
            value: b"v",
        }];
        mgr.append_batch(1, &ops, false).unwrap();
        fault.set_rules(vec![crate::common::FaultRule::FailOnSync {
            path_prefix: dir.path().to_path_buf(),
        }]);
        mgr.rotate_with_sync(2, false).unwrap();
        assert_eq!(mgr.active_file_number(), 2);
        mgr.append_batch(2, &ops, false).unwrap();
        assert!(matches!(mgr.rotate(3), Err(Error::Io(_))));
    }

    #[test]
    fn wal_take_obsolete_detaches_without_io() {
        let dir = tempfile::tempdir().unwrap();
        let fs = Arc::new(PosixFs::new());
        let mut mgr =
            WALManager::open(fs.clone(), dir.path(), 1, WalConfig::default(), None).unwrap();
        let ops = [BatchOpRef::Put {
            cf_id: 0,
            key: b"k1",
            value: &[b'v'; 32],
        }];
        let out = mgr.append_batch(1, &ops, false).unwrap();
        mgr.rotate_with_sync(2, false).unwrap();
        let out2 = mgr.append_batch(2, &ops, false).unwrap();
        assert_eq!(mgr.archived_wals().len(), 1);

        let taken = mgr.take_obsolete(2);
        assert_eq!(taken.len(), 1);
        assert_eq!(taken[0].file_number, 1);
        assert!(mgr.archived_wals().is_empty());
        assert_eq!(mgr.total_wal_bytes(), out2.bytes_written as u64);
        assert!(fs.exists(&wal_path(dir.path(), 1)));
        assert!(fs.exists(&wal_path(dir.path(), 2)));
        assert_eq!(taken[0].file_size, out.bytes_written as u64);
    }

    #[cfg(test)]
    fn put_op(key: &[u8]) -> [BatchOpRef<'_>; 1] {
        [BatchOpRef::Put {
            cf_id: 0,
            key,
            value: b"v1",
        }]
    }

    #[test]
    fn wal_sync_flushes_unsynced_archived_and_skips_taken_obsolete() {
        let dir = tempfile::tempdir().unwrap();
        let fault = Arc::new(crate::common::FaultFs::new(Arc::new(PosixFs::new())));
        fault.set_rules(vec![crate::common::FaultRule::DropUnsyncedOnCrash {
            path_prefix: dir.path().to_path_buf(),
        }]);
        let mut mgr =
            WALManager::open(fault.clone(), dir.path(), 1, WalConfig::default(), None).unwrap();
        mgr.append_batch(1, &put_op(b"k1"), false).unwrap();
        mgr.rotate_with_sync(2, false).unwrap();
        mgr.append_batch(2, &put_op(b"k2"), false).unwrap();
        mgr.rotate_with_sync(3, false).unwrap();
        mgr.append_batch(3, &put_op(b"k3"), false).unwrap();

        let _ = mgr.take_obsolete(2);
        fault.set_rules(vec![
            crate::common::FaultRule::DropUnsyncedOnCrash {
                path_prefix: dir.path().to_path_buf(),
            },
            crate::common::FaultRule::FailOnSync {
                path_prefix: wal_path(dir.path(), 2),
            },
        ]);
        assert!(matches!(mgr.sync(), Err(Error::Io(_))));

        // 保留对已淘汰文件 1 的 FailOnSync, 确认 sync() 绝不触碰它
        fault.set_rules(vec![
            crate::common::FaultRule::DropUnsyncedOnCrash {
                path_prefix: dir.path().to_path_buf(),
            },
            crate::common::FaultRule::FailOnSync {
                path_prefix: wal_path(dir.path(), 1),
            },
        ]);
        mgr.sync().unwrap();
        drop(mgr);
        fault.simulate_crash().unwrap();
        fault.clear_rules();

        let mut iter = crate::wal::WalRecoveryIter::open(fault, dir.path(), 2, None).unwrap();
        assert_eq!(iter.next_batch().unwrap().unwrap().file_number, 2);
        assert_eq!(iter.next_batch().unwrap().unwrap().file_number, 3);
        assert!(iter.next_batch().unwrap().is_none());
    }

    #[test]
    fn wal_close_flushes_unsynced_archived_and_survives_crash() {
        let dir = tempfile::tempdir().unwrap();
        let fault = Arc::new(crate::common::FaultFs::new(Arc::new(PosixFs::new())));
        fault.set_rules(vec![crate::common::FaultRule::DropUnsyncedOnCrash {
            path_prefix: dir.path().to_path_buf(),
        }]);
        let mut mgr =
            WALManager::open(fault.clone(), dir.path(), 1, WalConfig::default(), None).unwrap();
        mgr.append_batch(1, &put_op(b"k1"), false).unwrap();
        mgr.rotate_with_sync(2, false).unwrap();
        mgr.append_batch(2, &put_op(b"k2"), false).unwrap();
        mgr.close().unwrap();

        fault.simulate_crash().unwrap();
        fault.clear_rules();

        let mut iter = crate::wal::WalRecoveryIter::open(fault, dir.path(), 1, None).unwrap();
        assert_eq!(iter.next_batch().unwrap().unwrap().file_number, 1);
        assert_eq!(iter.next_batch().unwrap().unwrap().file_number, 2);
        assert!(iter.next_batch().unwrap().is_none());
    }

    #[test]
    fn wal_metrics_handle_tracks_open_append_rotate_and_obsolete() {
        let dir = tempfile::tempdir().unwrap();
        let fs = Arc::new(PosixFs::new());
        let cfg = WalConfig {
            max_wal_size: 40,
            max_total_wal_size: 1024,
            preallocate_size: 0,
            sync_on_write: false,
        };

        // 先写入 1 个历史 WAL 并关闭, 验证 reopen 时即包含归档文件与当前活跃文件
        let mut mgr1 = WALManager::open(fs.clone(), dir.path(), 1, cfg, None).unwrap();
        let out1 = mgr1.append_batch(1, &put_op(b"k1"), true).unwrap();
        mgr1.close().unwrap();

        let mut mgr2 = WALManager::open(fs.clone(), dir.path(), 2, cfg, None).unwrap();
        let handle = mgr2.metrics_handle();
        assert_eq!(handle.total_wal_bytes(), out1.bytes_written as u64);
        assert_eq!(handle.wal_file_count(), 2);

        let out2 = mgr2.append_batch(2, &put_op(b"k2"), false).unwrap();
        let expected_after_app2 = (out1.bytes_written + out2.bytes_written) as u64;
        assert_eq!(handle.total_wal_bytes(), expected_after_app2);
        assert_eq!(handle.wal_file_count(), 2);

        mgr2.rotate_with_sync(3, false).unwrap();
        assert_eq!(handle.total_wal_bytes(), expected_after_app2);
        assert_eq!(handle.wal_file_count(), 3);

        let out3 = mgr2.append_batch(3, &put_op(b"k3"), false).unwrap();
        let expected_after_app3 = expected_after_app2 + out3.bytes_written as u64;
        assert_eq!(handle.total_wal_bytes(), expected_after_app3);
        assert_eq!(handle.wal_file_count(), 3);

        let taken = mgr2.take_obsolete(2);
        assert_eq!(taken.len(), 1);
        assert_eq!(
            handle.total_wal_bytes(),
            (out2.bytes_written + out3.bytes_written) as u64
        );
        assert_eq!(handle.wal_file_count(), 2);

        let removed = mgr2.purge_obsolete(3).unwrap();
        assert_eq!(removed, vec![2]);
        assert_eq!(handle.total_wal_bytes(), out3.bytes_written as u64);
        assert_eq!(handle.wal_file_count(), 1);

        let disk_files = scan_wal_files(fs.as_ref(), dir.path()).unwrap();
        let disk_bytes: u64 = disk_files
            .iter()
            .filter(|m| m.file_number >= 2)
            .map(|m| m.file_size)
            .sum();
        assert_eq!(handle.total_wal_bytes(), disk_bytes);
        mgr2.close().unwrap();
    }
}

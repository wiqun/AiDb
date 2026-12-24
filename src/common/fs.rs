//! 全同步文件系统 Trait 族与 `PosixFs` 生产实现.

use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{IoSlice, Read, Write};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use bytes::Bytes;

use crate::common::error::{Error, Result};

/// 单次批量读请求的偏移与长度描述.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ReadSpan {
    pub offset: u64,
    pub len: usize,
}

impl ReadSpan {
    pub const fn new(offset: u64, len: usize) -> Self {
        Self { offset, len }
    }
}

/// 跨文件批量读请求项 (显式绑定目标只读文件句柄).
pub struct FileReadRequest<'a> {
    pub file: &'a dyn RandomAccessFile,
    pub span: ReadSpan,
}

/// 支持无状态并发随机读的文件句柄.
pub trait RandomAccessFile: Send + Sync {
    fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> Result<()>;

    /// 批量读取多个不重叠或任意偏移区间, 逐项返回所有权缓冲并保留请求顺序.
    ///
    /// 默认实现按请求顺序逐项回退 `read_exact_at`; 外置适配器可覆盖以提交单次高队列深度 I/O.
    fn read_multi_at(&self, spans: &[ReadSpan]) -> Vec<Result<Bytes>> {
        struct PendingSpan {
            idx: usize,
            offset: u64,
            len: usize,
        }

        let mut out: Vec<Option<Result<Bytes>>> = (0..spans.len()).map(|_| None).collect();
        let mut pending = Vec::with_capacity(spans.len());
        for (idx, span) in spans.iter().enumerate() {
            if span.len == 0 {
                out[idx] = Some(Ok(Bytes::new()));
            } else {
                pending.push(PendingSpan {
                    idx,
                    offset: span.offset,
                    len: span.len,
                });
            }
        }
        pending.sort_unstable_by_key(|p| (p.offset, p.len));
        let mut pos = 0usize;
        while pos < pending.len() {
            let group_start = pos;
            let start = pending[pos].offset;
            let mut end = match start.checked_add(pending[pos].len as u64) {
                Some(v) => v,
                None => {
                    let p = &pending[pos];
                    let mut buf = vec![0u8; p.len];
                    out[p.idx] = Some(
                        self.read_exact_at(p.offset, &mut buf)
                            .map(|()| Bytes::from(buf)),
                    );
                    pos += 1;
                    continue;
                }
            };
            pos += 1;
            while pos < pending.len() {
                let next = &pending[pos];
                let Some(next_end) = next.offset.checked_add(next.len as u64) else {
                    break;
                };
                if next.offset > end {
                    break;
                }
                if next_end > end {
                    end = next_end;
                }
                pos += 1;
            }
            let group = &pending[group_start..pos];
            let total_len = match usize::try_from(end - start) {
                Ok(v) => v,
                Err(_) => {
                    for p in group {
                        let mut buf = vec![0u8; p.len];
                        out[p.idx] = Some(
                            self.read_exact_at(p.offset, &mut buf)
                                .map(|()| Bytes::from(buf)),
                        );
                    }
                    continue;
                }
            };
            let mut buf = vec![0u8; total_len];
            match self.read_exact_at(start, &mut buf) {
                Ok(()) => {
                    let bytes = Bytes::from(buf);
                    for p in group {
                        let rel = (p.offset - start) as usize;
                        out[p.idx] = Some(Ok(bytes.slice(rel..rel + p.len)));
                    }
                }
                Err(_) => {
                    for p in group {
                        let mut single = vec![0u8; p.len];
                        out[p.idx] = Some(
                            self.read_exact_at(p.offset, &mut single)
                                .map(|()| Bytes::from(single)),
                        );
                    }
                }
            }
        }
        out.into_iter()
            .map(|slot| {
                slot.unwrap_or_else(|| {
                    Err(Error::InvalidState("missing coalesced read result".into()))
                })
            })
            .collect()
    }

    fn len(&self) -> Result<u64>;
    fn is_empty(&self) -> Result<bool> {
        Ok(self.len()? == 0)
    }
}

/// 顺序只读文件句柄.
pub trait SequentialFile: Send {
    fn read(&mut self, buf: &mut [u8]) -> Result<usize>;
}

/// 顺序可写文件句柄.
pub trait WritableFile: Send {
    fn write_all(&mut self, data: &[u8]) -> Result<()>;
    fn write_all_vectored(&mut self, bufs: &[IoSlice<'_>]) -> Result<()> {
        for b in bufs {
            if !b.is_empty() {
                self.write_all(b)?;
            }
        }
        Ok(())
    }
    fn flush(&mut self) -> Result<()>;
    fn sync_data(&mut self) -> Result<()>;
    fn sync_all(&mut self) -> Result<()>;
    fn truncate(&mut self, size: u64) -> Result<()>;
    fn allocate(&mut self, len: u64) -> Result<()>;
}

/// 目录独占锁句柄 (`Drop` 时自动解锁并释放).
pub trait FileLock: Send + Sync {}

/// 全同步文件系统抽象.
pub trait FileSystem: Send + Sync {
    fn open_random_access(&self, path: &Path) -> Result<Arc<dyn RandomAccessFile>>;
    fn open_sequential(&self, path: &Path) -> Result<Box<dyn SequentialFile>>;
    fn create_writable(&self, path: &Path) -> Result<Box<dyn WritableFile>>;
    fn open_append(&self, path: &Path) -> Result<Box<dyn WritableFile>>;
    fn rename(&self, from: &Path, to: &Path) -> Result<()>;
    fn remove_file(&self, path: &Path) -> Result<()>;
    fn remove_dir_all(&self, path: &Path) -> Result<()>;
    fn create_dir_all(&self, path: &Path) -> Result<()>;
    fn exists(&self, path: &Path) -> bool;
    fn metadata_len(&self, path: &Path) -> Result<u64>;
    fn read_dir(&self, path: &Path) -> Result<Vec<PathBuf>>;
    fn hard_link(&self, src: &Path, dst: &Path) -> Result<()>;
    fn sync_dir(&self, path: &Path) -> Result<()>;
    fn lock_exclusive(&self, path: &Path) -> Result<Box<dyn FileLock>>;

    /// 跨文件批量读入口 (默认按底层文件句柄聚合后调用其 `read_multi_at`), 保持请求顺序返回逐项结果.
    fn read_multi_at(&self, requests: &[FileReadRequest<'_>]) -> Vec<Result<Bytes>> {
        if requests.is_empty() {
            return Vec::new();
        }
        if requests.len() == 1 {
            return requests[0]
                .file
                .read_multi_at(std::slice::from_ref(&requests[0].span));
        }
        let first_file = (requests[0].file as *const dyn RandomAccessFile).cast::<()>() as usize;
        let same_file = requests.iter().all(|req| {
            (req.file as *const dyn RandomAccessFile).cast::<()>() as usize == first_file
        });
        if same_file {
            let spans: Vec<ReadSpan> = requests.iter().map(|req| req.span).collect();
            return requests[0].file.read_multi_at(&spans);
        }
        let mut groups: std::collections::BTreeMap<usize, Vec<usize>> =
            std::collections::BTreeMap::new();
        for (idx, req) in requests.iter().enumerate() {
            let key = (req.file as *const dyn RandomAccessFile).cast::<()>() as usize;
            groups.entry(key).or_default().push(idx);
        }
        let mut out: Vec<Option<Result<Bytes>>> = (0..requests.len()).map(|_| None).collect();
        for indices in groups.into_values() {
            let file = requests[indices[0]].file;
            let spans: Vec<ReadSpan> = indices.iter().map(|&idx| requests[idx].span).collect();
            let results = file.read_multi_at(&spans);
            for (&idx, res) in indices.iter().zip(results) {
                out[idx] = Some(res);
            }
        }
        out.into_iter()
            .map(|slot| {
                slot.unwrap_or_else(|| Err(Error::InvalidState("missing batch read result".into())))
            })
            .collect()
    }
}

/// 默认零开销 POSIX 同步文件系统实现.
#[derive(Debug, Default, Clone, Copy)]
pub struct PosixFs;

impl PosixFs {
    pub fn new() -> Self {
        Self
    }
}

struct PosixRandomAccessFile {
    file: File,
}

impl PosixRandomAccessFile {
    fn read_span_owned(&self, span: ReadSpan) -> Result<Bytes> {
        if span.len == 0 {
            return Ok(Bytes::new());
        }
        let mut buf = vec![0u8; span.len];
        self.read_exact_at(span.offset, &mut buf)?;
        Ok(Bytes::from(buf))
    }
}

impl RandomAccessFile for PosixRandomAccessFile {
    fn read_exact_at(&self, mut offset: u64, mut buf: &mut [u8]) -> Result<()> {
        while !buf.is_empty() {
            let n = self.file.read_at(buf, offset)?;
            if n == 0 {
                return Err(Error::Io(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "unexpected EOF in read_exact_at",
                )));
            }
            buf = &mut buf[n..];
            offset += n as u64;
        }
        Ok(())
    }

    fn read_multi_at(&self, spans: &[ReadSpan]) -> Vec<Result<Bytes>> {
        if spans.is_empty() {
            return Vec::new();
        }
        if spans.len() == 1 {
            return vec![self.read_span_owned(spans[0])];
        }
        // 顺序迭代预读常见: 输入已按偏移递增且相邻/重叠, 合并为单次连续读并切片.
        let mut ordered = spans.iter().all(|s| s.len > 0);
        let mut start = 0u64;
        let mut end = 0u64;
        let mut prev_off = 0u64;
        if ordered {
            start = spans[0].offset;
            if let Some(first_end) = start.checked_add(spans[0].len as u64) {
                end = first_end;
                prev_off = start;
            } else {
                ordered = false;
            }
            if ordered {
                for span in &spans[1..] {
                    let Some(span_end) = span.offset.checked_add(span.len as u64) else {
                        ordered = false;
                        break;
                    };
                    if span.offset < prev_off || span.offset > end {
                        ordered = false;
                        break;
                    }
                    if span_end > end {
                        end = span_end;
                    }
                    prev_off = span.offset;
                }
            }
        }
        if ordered && let Ok(total_len) = usize::try_from(end - start) {
            let mut buf = vec![0u8; total_len];
            if self.read_exact_at(start, &mut buf).is_ok() {
                let bytes = Bytes::from(buf);
                return spans
                    .iter()
                    .map(|span| {
                        let rel = (span.offset - start) as usize;
                        Ok(bytes.slice(rel..rel + span.len))
                    })
                    .collect();
            }
            return spans
                .iter()
                .map(|&span| self.read_span_owned(span))
                .collect();
        }
        struct PendingSpan {
            idx: usize,
            offset: u64,
            len: usize,
        }

        let mut out: Vec<Option<Result<Bytes>>> = (0..spans.len()).map(|_| None).collect();
        let mut pending = Vec::with_capacity(spans.len());
        for (idx, span) in spans.iter().enumerate() {
            if span.len == 0 {
                out[idx] = Some(Ok(Bytes::new()));
            } else {
                pending.push(PendingSpan {
                    idx,
                    offset: span.offset,
                    len: span.len,
                });
            }
        }
        pending.sort_unstable_by_key(|p| (p.offset, p.len));
        let mut pos = 0usize;
        while pos < pending.len() {
            let group_start = pos;
            let start = pending[pos].offset;
            let mut end = match start.checked_add(pending[pos].len as u64) {
                Some(v) => v,
                None => {
                    let p = &pending[pos];
                    let mut buf = vec![0u8; p.len];
                    out[p.idx] = Some(
                        self.read_exact_at(p.offset, &mut buf)
                            .map(|()| Bytes::from(buf)),
                    );
                    pos += 1;
                    continue;
                }
            };
            pos += 1;
            while pos < pending.len() {
                let next = &pending[pos];
                let Some(next_end) = next.offset.checked_add(next.len as u64) else {
                    break;
                };
                if next.offset > end {
                    break;
                }
                if next_end > end {
                    end = next_end;
                }
                pos += 1;
            }
            let group = &pending[group_start..pos];
            let total_len = match usize::try_from(end - start) {
                Ok(v) => v,
                Err(_) => {
                    for p in group {
                        let mut buf = vec![0u8; p.len];
                        out[p.idx] = Some(
                            self.read_exact_at(p.offset, &mut buf)
                                .map(|()| Bytes::from(buf)),
                        );
                    }
                    continue;
                }
            };
            let mut buf = vec![0u8; total_len];
            match self.read_exact_at(start, &mut buf) {
                Ok(()) => {
                    let bytes = Bytes::from(buf);
                    for p in group {
                        let rel = (p.offset - start) as usize;
                        out[p.idx] = Some(Ok(bytes.slice(rel..rel + p.len)));
                    }
                }
                Err(_) => {
                    for p in group {
                        let mut single = vec![0u8; p.len];
                        out[p.idx] = Some(
                            self.read_exact_at(p.offset, &mut single)
                                .map(|()| Bytes::from(single)),
                        );
                    }
                }
            }
        }
        out.into_iter()
            .map(|slot| {
                slot.unwrap_or_else(|| {
                    Err(Error::InvalidState("missing coalesced read result".into()))
                })
            })
            .collect()
    }

    fn len(&self) -> Result<u64> {
        Ok(self.file.metadata()?.len())
    }
}

struct PosixSequentialFile {
    file: File,
}

impl SequentialFile for PosixSequentialFile {
    fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
        Ok(self.file.read(buf)?)
    }
}

struct PosixWritableFile {
    file: File,
}

impl WritableFile for PosixWritableFile {
    fn write_all(&mut self, data: &[u8]) -> Result<()> {
        Ok(self.file.write_all(data)?)
    }

    fn write_all_vectored(&mut self, bufs: &[IoSlice<'_>]) -> Result<()> {
        let mut idx = 0usize;
        while idx < bufs.len() && bufs[idx].is_empty() {
            idx += 1;
        }
        if idx >= bufs.len() {
            return Ok(());
        }
        let slice = &bufs[idx..];
        let total: usize = slice.iter().map(|b| b.len()).sum();
        if total == 0 {
            return Ok(());
        }
        let written = loop {
            match self.file.write_vectored(slice) {
                Ok(n) if n == total => return Ok(()),
                Ok(0) => {
                    return Err(Error::Io(std::io::Error::new(
                        std::io::ErrorKind::WriteZero,
                        "failed to write whole vectored buffer",
                    )));
                }
                Ok(n) => break n,
                Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => return Err(Error::Io(e)),
            }
        };
        let mut owned: Vec<IoSlice<'_>> = slice.to_vec();
        let mut cur: &mut [IoSlice<'_>] = &mut owned;
        IoSlice::advance_slices(&mut cur, written);
        while !cur.is_empty() {
            match self.file.write_vectored(cur) {
                Ok(0) => {
                    return Err(Error::Io(std::io::Error::new(
                        std::io::ErrorKind::WriteZero,
                        "failed to write whole vectored buffer",
                    )));
                }
                Ok(n) => IoSlice::advance_slices(&mut cur, n),
                Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => return Err(Error::Io(e)),
            }
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<()> {
        Ok(self.file.flush()?)
    }

    fn sync_data(&mut self) -> Result<()> {
        Ok(self.file.sync_data()?)
    }

    fn sync_all(&mut self) -> Result<()> {
        Ok(self.file.sync_all()?)
    }

    fn truncate(&mut self, size: u64) -> Result<()> {
        self.file.flush()?;
        Ok(self.file.set_len(size)?)
    }

    fn allocate(&mut self, len: u64) -> Result<()> {
        let cur = self.file.metadata()?.len();
        if len <= cur {
            return Ok(());
        }
        self.file.set_len(len)?;
        // 真实写入零填充以把 ext4 稀疏洞转为已分配/已写 extent, 后续顺序覆盖写不再触发
        // extent 分配与元数据日志转换; 使用 pwrite 保持文件游标不变, 且全仓无需 unsafe.
        const ZERO_CHUNK: usize = 1024 * 1024;
        let zeros = vec![0u8; ZERO_CHUNK];
        let mut off = cur;
        while off < len {
            let take = usize::try_from((len - off).min(ZERO_CHUNK as u64)).unwrap_or(ZERO_CHUNK);
            self.file.write_all_at(&zeros[..take], off)?;
            off = off.saturating_add(take as u64);
        }
        self.file.sync_all()?;
        Ok(())
    }
}

struct PosixFileLock {
    _file: File,
}

impl FileLock for PosixFileLock {}

impl FileSystem for PosixFs {
    fn open_random_access(&self, path: &Path) -> Result<Arc<dyn RandomAccessFile>> {
        let file = File::open(path)?;
        Ok(Arc::new(PosixRandomAccessFile { file }))
    }

    fn open_sequential(&self, path: &Path) -> Result<Box<dyn SequentialFile>> {
        let file = File::open(path)?;
        Ok(Box::new(PosixSequentialFile { file }))
    }

    fn create_writable(&self, path: &Path) -> Result<Box<dyn WritableFile>> {
        let file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(path)?;
        Ok(Box::new(PosixWritableFile { file }))
    }

    fn open_append(&self, path: &Path) -> Result<Box<dyn WritableFile>> {
        let file = OpenOptions::new().create(true).append(true).open(path)?;
        Ok(Box::new(PosixWritableFile { file }))
    }

    fn rename(&self, from: &Path, to: &Path) -> Result<()> {
        Ok(fs::rename(from, to)?)
    }

    fn remove_file(&self, path: &Path) -> Result<()> {
        Ok(fs::remove_file(path)?)
    }

    fn remove_dir_all(&self, path: &Path) -> Result<()> {
        Ok(fs::remove_dir_all(path)?)
    }

    fn create_dir_all(&self, path: &Path) -> Result<()> {
        Ok(fs::create_dir_all(path)?)
    }

    fn exists(&self, path: &Path) -> bool {
        path.exists()
    }

    fn metadata_len(&self, path: &Path) -> Result<u64> {
        Ok(fs::metadata(path)?.len())
    }

    fn read_dir(&self, path: &Path) -> Result<Vec<PathBuf>> {
        let mut entries = Vec::new();
        for entry in fs::read_dir(path)? {
            entries.push(entry?.path());
        }
        Ok(entries)
    }

    fn hard_link(&self, src: &Path, dst: &Path) -> Result<()> {
        Ok(fs::hard_link(src, dst)?)
    }

    fn sync_dir(&self, path: &Path) -> Result<()> {
        let dir = File::open(path)?;
        dir.sync_all()?;
        Ok(())
    }

    fn lock_exclusive(&self, path: &Path) -> Result<Box<dyn FileLock>> {
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(path)?;
        match file.try_lock() {
            Ok(()) => Ok(Box::new(PosixFileLock { _file: file })),
            Err(TryLockError::WouldBlock) => Err(Error::Busy(format!(
                "lock already held: {}",
                path.display()
            ))),
            Err(TryLockError::Error(e)) => Err(Error::Io(e)),
        }
    }
}

#[cfg(test)]
#[path = "fs_tests.rs"]
mod tests;

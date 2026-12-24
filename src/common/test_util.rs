//! 白盒测试辅助: 可观测 `read_multi_at` 调用次数与跨块批量大小的文件系统包装.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use bytes::Bytes;
use parking_lot::Mutex;

use crate::common::{
    Error, FileLock, FileReadRequest, FileSystem, RandomAccessFile, ReadSpan, Result,
    SequentialFile, WritableFile,
};

#[derive(Default)]
pub(crate) struct RecordingState {
    pub fs_batch_calls: AtomicU64,
    pub fs_batch_requests: AtomicU64,
    pub fs_batch_max_spans: AtomicU64,
    pub fs_batch_fail_span: Mutex<Option<usize>>,
    pub ra_batch_calls: AtomicU64,
    pub ra_batch_requests: AtomicU64,
    pub ra_batch_max_spans: AtomicU64,
}

impl RecordingState {
    pub(crate) fn reset(&self) {
        self.fs_batch_calls.store(0, Ordering::Relaxed);
        self.fs_batch_requests.store(0, Ordering::Relaxed);
        self.fs_batch_max_spans.store(0, Ordering::Relaxed);
        *self.fs_batch_fail_span.lock() = None;
        self.ra_batch_calls.store(0, Ordering::Relaxed);
        self.ra_batch_requests.store(0, Ordering::Relaxed);
        self.ra_batch_max_spans.store(0, Ordering::Relaxed);
    }

    pub(crate) fn set_fs_batch_fail_span(&self, span: Option<usize>) {
        *self.fs_batch_fail_span.lock() = span;
    }
}

fn record_call(calls: &AtomicU64, requests: &AtomicU64, max_spans: &AtomicU64, spans: usize) {
    calls.fetch_add(1, Ordering::Relaxed);
    requests.fetch_add(spans as u64, Ordering::Relaxed);
    max_spans.fetch_max(spans as u64, Ordering::Relaxed);
}

pub(crate) struct RecordingFs {
    inner: Arc<dyn FileSystem>,
    state: Arc<RecordingState>,
}

impl RecordingFs {
    pub(crate) fn new(inner: Arc<dyn FileSystem>) -> Self {
        Self {
            inner,
            state: Arc::new(RecordingState::default()),
        }
    }

    pub(crate) fn state(&self) -> Arc<RecordingState> {
        Arc::clone(&self.state)
    }
}

struct RecordingRandomAccess {
    inner: Arc<dyn RandomAccessFile>,
    state: Arc<RecordingState>,
}

impl RandomAccessFile for RecordingRandomAccess {
    fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> Result<()> {
        self.inner.read_exact_at(offset, buf)
    }

    fn read_multi_at(&self, spans: &[ReadSpan]) -> Vec<Result<Bytes>> {
        record_call(
            &self.state.ra_batch_calls,
            &self.state.ra_batch_requests,
            &self.state.ra_batch_max_spans,
            spans.len(),
        );
        self.inner.read_multi_at(spans)
    }

    fn len(&self) -> Result<u64> {
        self.inner.len()
    }
}

impl FileSystem for RecordingFs {
    fn open_random_access(&self, path: &Path) -> Result<Arc<dyn RandomAccessFile>> {
        let inner = self.inner.open_random_access(path)?;
        Ok(Arc::new(RecordingRandomAccess {
            inner,
            state: Arc::clone(&self.state),
        }))
    }

    fn open_sequential(&self, path: &Path) -> Result<Box<dyn SequentialFile>> {
        self.inner.open_sequential(path)
    }

    fn create_writable(&self, path: &Path) -> Result<Box<dyn WritableFile>> {
        self.inner.create_writable(path)
    }

    fn open_append(&self, path: &Path) -> Result<Box<dyn WritableFile>> {
        self.inner.open_append(path)
    }

    fn rename(&self, from: &Path, to: &Path) -> Result<()> {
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
        self.inner.sync_dir(path)
    }

    fn lock_exclusive(&self, path: &Path) -> Result<Box<dyn FileLock>> {
        self.inner.lock_exclusive(path)
    }

    fn read_multi_at(&self, requests: &[FileReadRequest<'_>]) -> Vec<Result<Bytes>> {
        record_call(
            &self.state.fs_batch_calls,
            &self.state.fs_batch_requests,
            &self.state.fs_batch_max_spans,
            requests.len(),
        );
        let mut results = self.inner.read_multi_at(requests);
        if let Some(fail_idx) = *self.state.fs_batch_fail_span.lock()
            && let Some(slot) = results.get_mut(fail_idx)
        {
            *slot = Err(Error::Io(std::io::Error::other(
                "injected batch span failure",
            )));
        }
        results
    }
}

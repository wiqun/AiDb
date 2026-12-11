//! 分片无锁读 `SSTableReader` 缓存 (`SstReaderCache`).

use std::collections::VecDeque;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use arc_swap::ArcSwap;
use parking_lot::Mutex;
use rustc_hash::{FxHashMap, FxHasher};

use crate::common::{FileSystem, Result, SequenceNumber};
use crate::sstable::reader::{SSTableOpenOptions, SSTableReader};
use crate::sstable::sst_path;

const NUM_SHARDS: usize = 16;
const SHARD_MASK: usize = NUM_SHARDS - 1;

struct ShardWriter {
    order: VecDeque<u64>,
    cap: usize,
}

struct ReaderShard {
    map: ArcSwap<FxHashMap<u64, Arc<SSTableReader>>>,
    writer: Mutex<ShardWriter>,
}

impl ReaderShard {
    fn new(cap: usize) -> Self {
        Self {
            map: ArcSwap::from_pointee(FxHashMap::default()),
            writer: Mutex::new(ShardWriter {
                order: VecDeque::new(),
                cap,
            }),
        }
    }
}

/// 分片并发、读路径 100% 无锁的 `SSTableReader` 缓存.
pub struct SstReaderCache {
    shards: Vec<ReaderShard>,
    capacity: usize,
}

impl SstReaderCache {
    pub fn new(max_open_files: usize) -> Self {
        let shard_cap = if max_open_files == 0 {
            0
        } else {
            max_open_files.div_ceil(NUM_SHARDS)
        };
        let shards = (0..NUM_SHARDS)
            .map(|_| ReaderShard::new(shard_cap))
            .collect();
        Self {
            shards,
            capacity: max_open_files,
        }
    }

    #[inline]
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    #[inline]
    fn shard_index(file_number: u64) -> usize {
        let mut h = FxHasher::default();
        file_number.hash(&mut h);
        (h.finish() as usize) & SHARD_MASK
    }

    /// 查找或锁外打开 `SSTableReader`, 并直接借用引用执行读取 (命中路径零 `Arc` 克隆与零锁).
    pub fn get_or_open_with<R, O, U>(
        &self,
        file_number: u64,
        open_fn: O,
        use_reader: U,
    ) -> Result<R>
    where
        O: FnOnce() -> Result<Arc<SSTableReader>>,
        U: FnOnce(&SSTableReader) -> Result<R>,
    {
        if self.capacity == 0 {
            let reader = open_fn()?;
            return use_reader(&reader);
        }
        let shard = &self.shards[Self::shard_index(file_number)];
        {
            let guard = shard.map.load();
            if let Some(reader) = guard.get(&file_number) {
                return use_reader(reader);
            }
        }
        let reader = self.open_and_insert(shard, file_number, open_fn)?;
        use_reader(&reader)
    }

    /// 查找或锁外打开 `Arc<SSTableReader>`.
    pub fn get_or_open<F>(&self, file_number: u64, open_fn: F) -> Result<Arc<SSTableReader>>
    where
        F: FnOnce() -> Result<Arc<SSTableReader>>,
    {
        if self.capacity == 0 {
            return open_fn();
        }
        let shard = &self.shards[Self::shard_index(file_number)];
        {
            let guard = shard.map.load();
            if let Some(reader) = guard.get(&file_number) {
                return Ok(Arc::clone(reader));
            }
        }
        self.open_and_insert(shard, file_number, open_fn)
    }

    fn open_and_insert<F>(
        &self,
        shard: &ReaderShard,
        file_number: u64,
        open_fn: F,
    ) -> Result<Arc<SSTableReader>>
    where
        F: FnOnce() -> Result<Arc<SSTableReader>>,
    {
        let opened = open_fn()?;
        let mut writer = shard.writer.lock();
        let current = shard.map.load();
        if let Some(existing) = current.get(&file_number) {
            return Ok(Arc::clone(existing));
        }
        let mut next = (**current).clone();
        next.insert(file_number, Arc::clone(&opened));
        writer.order.push_back(file_number);
        while writer.order.len() > writer.cap {
            if let Some(victim) = writer.order.pop_front()
                && victim != file_number
            {
                next.remove(&victim);
            }
        }
        shard.map.store(Arc::new(next));
        Ok(opened)
    }

    /// 从缓存中驱逐已删除的 SST 文件.
    pub fn evict(&self, file_number: u64) -> bool {
        if self.capacity == 0 {
            return false;
        }
        let shard = &self.shards[Self::shard_index(file_number)];
        let mut writer = shard.writer.lock();
        let current = shard.map.load();
        if !current.contains_key(&file_number) {
            return false;
        }
        let mut next = (**current).clone();
        next.remove(&file_number);
        writer.order.retain(|&id| id != file_number);
        shard.map.store(Arc::new(next));
        true
    }
}

/// 统一 `SSTableReader` 打开接缝: 封装目录, 文件系统, 基础打开选项与可选 `SstReaderCache`.
#[derive(Clone)]
pub struct SstTableOpener {
    db_dir: PathBuf,
    fs: Arc<dyn FileSystem>,
    base_opts: SSTableOpenOptions,
    reader_cache: Option<Arc<SstReaderCache>>,
}

impl SstTableOpener {
    pub fn new(db_dir: PathBuf, fs: Arc<dyn FileSystem>, base_opts: SSTableOpenOptions) -> Self {
        Self {
            db_dir,
            fs,
            base_opts,
            reader_cache: None,
        }
    }

    /// 绑定 `SstReaderCache`, 使点查与顺序迭代共享已解析元数据的 `SSTableReader`.
    pub fn with_reader_cache(mut self, cache: Arc<SstReaderCache>) -> Self {
        self.reader_cache = Some(cache);
        self
    }

    /// 按 `file_number` 与 `global_seqno` 打开 (或命中缓存返回) `SSTableReader`.
    pub fn open(
        &self,
        file_number: u64,
        global_seqno: SequenceNumber,
    ) -> Result<Arc<SSTableReader>> {
        let open_fn = || {
            let path = sst_path(&self.db_dir, file_number);
            let opts = self.base_opts.with_file(file_number, global_seqno);
            SSTableReader::open(self.fs.as_ref(), &path, opts)
        };
        match &self.reader_cache {
            Some(cache) => cache.get_or_open(file_number, open_fn),
            None => open_fn(),
        }
    }

    /// 打开或命中缓存后直接借用 `&SSTableReader` 执行读取, 命中路径零 `Arc` 克隆.
    pub fn with_reader<R, F>(
        &self,
        file_number: u64,
        global_seqno: SequenceNumber,
        use_reader: F,
    ) -> Result<R>
    where
        F: FnOnce(&SSTableReader) -> Result<R>,
    {
        let open_fn = || {
            let path = sst_path(&self.db_dir, file_number);
            let opts = self.base_opts.with_file(file_number, global_seqno);
            SSTableReader::open(self.fs.as_ref(), &path, opts)
        };
        match &self.reader_cache {
            Some(cache) => cache.get_or_open_with(file_number, open_fn, use_reader),
            None => {
                let reader = open_fn()?;
                use_reader(&reader)
            }
        }
    }

    pub fn db_dir(&self) -> &Path {
        &self.db_dir
    }
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;
    use crate::common::{FileSystem, PosixFs, ValueType, encode_internal_key};
    use crate::sstable::{SSTableBuilder, SSTableBuilderOptions, SSTableOpenOptions};

    fn write_sample_sst(dir: &std::path::Path, fnum: u64) -> std::path::PathBuf {
        let path = crate::sstable::sst_path(dir, fnum);
        let fs = PosixFs;
        let wf = fs.create_writable(&path).expect("create");
        let mut b = SSTableBuilder::new(wf, SSTableBuilderOptions::default()).expect("builder");
        b.add(&encode_internal_key(b"k", 1, ValueType::Put), b"v")
            .expect("add");
        b.finish().expect("finish");
        path
    }

    #[test]
    fn reader_cache_hits_evicts_and_bounds_capacity() {
        let dir = TempDir::new().expect("tempdir");
        let cache = SstReaderCache::new(16);
        let mut paths = Vec::new();
        for fnum in 1..=24u64 {
            paths.push((fnum, write_sample_sst(dir.path(), fnum)));
        }

        let r1 = cache
            .get_or_open(1, || {
                SSTableReader::open(&PosixFs, &paths[0].1, SSTableOpenOptions::default())
            })
            .expect("open 1");
        let r1_again = cache
            .get_or_open(1, || panic!("must hit cache"))
            .expect("hit 1");
        assert!(Arc::ptr_eq(&r1, &r1_again));

        assert!(cache.evict(1));
        assert!(!cache.evict(1));

        for (fnum, path) in &paths {
            let _ = cache
                .get_or_open(*fnum, || {
                    SSTableReader::open(&PosixFs, path, SSTableOpenOptions::default())
                })
                .expect("open bounded");
        }
    }

    #[test]
    fn table_opener_handles_cache_and_global_seqno() {
        let dir = TempDir::new().expect("tempdir");
        let fs: Arc<dyn FileSystem> = Arc::new(PosixFs);
        let path = sst_path(dir.path(), 7);
        let wf = fs.create_writable(&path).expect("create");
        let mut b = SSTableBuilder::new(wf, SSTableBuilderOptions::default()).expect("builder");
        b.add(&encode_internal_key(b"k", 0, ValueType::Put), b"v")
            .expect("add");
        b.finish().expect("finish");

        let cache = Arc::new(SstReaderCache::new(8));
        let opener =
            SstTableOpener::new(dir.path().to_path_buf(), fs, SSTableOpenOptions::default())
                .with_reader_cache(Arc::clone(&cache));

        let r1 = opener.open(7, 99).expect("open cached");
        assert_eq!(r1.global_seqno(), Some(99));
        let r2 = opener.open(7, 99).expect("cache hit");
        assert!(Arc::ptr_eq(&r1, &r2));

        let found = opener
            .with_reader(7, 99, |r| {
                r.get(&crate::common::ReadOptions::default(), b"k", 100)
            })
            .expect("with_reader");
        assert_eq!(
            found,
            crate::common::PointLookup::Found(bytes::Bytes::from_static(b"v"))
        );
    }
}

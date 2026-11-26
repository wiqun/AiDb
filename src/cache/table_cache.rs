//! 锁外打开, 分片有界 LRU 的文件句柄缓存 (`TableCache`).

use std::hash::{Hash, Hasher};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use parking_lot::Mutex;
use rustc_hash::FxHasher;

use crate::cache::block_cache::CacheStats;
use crate::cache::lru_arena::{LruArena, LruList};
use crate::common::{FileSystem, RandomAccessFile, Result};

const NUM_SHARDS: usize = 16;
const SHARD_MASK: usize = NUM_SHARDS - 1;
const LIST_MAIN: usize = 0;

/// `TableCache` 查找键.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TableCacheKey {
    pub namespace_id: u64,
    pub file_number: u64,
}

struct TableShard {
    arena: LruArena<TableCacheKey, Arc<dyn RandomAccessFile>>,
    lists: [LruList; 1],
    cap: usize,
}

impl TableShard {
    fn new(cap: usize) -> Self {
        Self {
            arena: LruArena::new(),
            lists: [LruList::default(); 1],
            cap,
        }
    }
}

/// 分片并发文件句柄缓存, 严格遵守「不在分片锁内执行磁盘打开」原则.
pub struct TableCache {
    shards: Vec<Mutex<TableShard>>,
    capacity: usize,
    next_namespace_id: AtomicU64,
    lookups: AtomicU64,
    hits: AtomicU64,
    misses: AtomicU64,
    insertions: AtomicU64,
    evictions: AtomicU64,
}

impl TableCache {
    pub fn new(max_open_files: usize) -> Self {
        let shard_cap = if max_open_files == 0 {
            0
        } else {
            max_open_files.div_ceil(NUM_SHARDS)
        };
        let shards = (0..NUM_SHARDS)
            .map(|_| Mutex::new(TableShard::new(shard_cap)))
            .collect();
        Self {
            shards,
            capacity: max_open_files,
            next_namespace_id: AtomicU64::new(1),
            lookups: AtomicU64::new(0),
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
            insertions: AtomicU64::new(0),
            evictions: AtomicU64::new(0),
        }
    }

    pub fn new_namespace_id(&self) -> u64 {
        self.next_namespace_id.fetch_add(1, Ordering::Relaxed)
    }

    /// 查找或锁外打开随机读文件句柄.
    pub fn get_or_open(
        &self,
        key: TableCacheKey,
        fs: &dyn FileSystem,
        path: &Path,
    ) -> Result<Arc<dyn RandomAccessFile>> {
        self.lookups.fetch_add(1, Ordering::Relaxed);
        if self.capacity == 0 {
            self.misses.fetch_add(1, Ordering::Relaxed);
            return fs.open_random_access(path);
        }

        let shard = &self.shards[Self::shard_index(&key)];
        {
            let mut guard = shard.lock();
            let inner = &mut *guard;
            if let Some(idx) = inner.arena.get_index(&key)
                && let Some(file) = inner.arena.get(idx).cloned()
            {
                inner.arena.move_to_front(&mut inner.lists, idx, LIST_MAIN);
                self.hits.fetch_add(1, Ordering::Relaxed);
                return Ok(file);
            }
        }

        self.misses.fetch_add(1, Ordering::Relaxed);
        let opened = fs.open_random_access(path)?;
        self.insert_opened(shard, key, opened)
    }

    fn insert_opened(
        &self,
        shard: &Mutex<TableShard>,
        key: TableCacheKey,
        opened: Arc<dyn RandomAccessFile>,
    ) -> Result<Arc<dyn RandomAccessFile>> {
        let mut guard = shard.lock();
        let inner = &mut *guard;
        if let Some(idx) = inner.arena.get_index(&key)
            && let Some(existing) = inner.arena.get(idx).cloned()
        {
            inner.arena.move_to_front(&mut inner.lists, idx, LIST_MAIN);
            return Ok(existing);
        }

        inner
            .arena
            .insert_front(&mut inner.lists, LIST_MAIN, key, Arc::clone(&opened));
        self.insertions.fetch_add(1, Ordering::Relaxed);

        let mut evicted = 0u64;
        while inner.arena.len() > inner.cap {
            let Some(tail) = inner.lists[LIST_MAIN].tail else {
                break;
            };
            inner.arena.remove(&mut inner.lists, tail);
            evicted += 1;
        }
        if evicted > 0 {
            self.evictions.fetch_add(evicted, Ordering::Relaxed);
        }
        Ok(opened)
    }

    pub fn evict(&self, key: &TableCacheKey) -> bool {
        let shard = &self.shards[Self::shard_index(key)];
        let mut guard = shard.lock();
        let inner = &mut *guard;
        let Some(idx) = inner.arena.get_index(key) else {
            return false;
        };
        inner.arena.remove(&mut inner.lists, idx).is_some()
    }

    pub fn len(&self) -> usize {
        self.shards.iter().map(|s| s.lock().arena.len()).sum()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn capacity(&self) -> usize {
        self.capacity
    }

    pub fn stats(&self) -> CacheStats {
        CacheStats {
            lookups: self.lookups.load(Ordering::Relaxed),
            hits: self.hits.load(Ordering::Relaxed),
            misses: self.misses.load(Ordering::Relaxed),
            insertions: self.insertions.load(Ordering::Relaxed),
            evictions: self.evictions.load(Ordering::Relaxed),
        }
    }

    #[inline]
    fn shard_index(key: &TableCacheKey) -> usize {
        let mut h = FxHasher::default();
        key.hash(&mut h);
        (h.finish() as usize) & SHARD_MASK
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::{Error, PosixFs};
    use std::thread;

    #[test]
    fn table_cache_hit_evict_and_namespace_isolation() {
        let dir = tempfile::tempdir().unwrap();
        let fs = PosixFs::new();
        let tc = TableCache::new(16); // 每片 cap=1
        let ns1 = tc.new_namespace_id();
        let ns2 = tc.new_namespace_id();

        let mut paths = Vec::new();
        for i in 0..40u64 {
            let p = dir.path().join(format!("{i:06}.sst"));
            let mut wf = fs.create_writable(&p).unwrap();
            wf.write_all(&[i as u8; 16]).unwrap();
            paths.push(p);
        }

        let k1 = TableCacheKey {
            namespace_id: ns1,
            file_number: 0,
        };
        let k2 = TableCacheKey {
            namespace_id: ns2,
            file_number: 0,
        };
        let f1 = tc.get_or_open(k1, &fs, &paths[0]).unwrap();
        let f1_again = tc.get_or_open(k1, &fs, &paths[0]).unwrap();
        assert!(Arc::ptr_eq(&f1, &f1_again));

        let _ = tc.get_or_open(k2, &fs, &paths[1]).unwrap();
        assert!(tc.evict(&k1));
        assert!(tc.get_or_open(k2, &fs, &paths[1]).is_ok());

        for (i, p) in paths.iter().enumerate().skip(2) {
            let _ = tc
                .get_or_open(
                    TableCacheKey {
                        namespace_id: ns1,
                        file_number: i as u64,
                    },
                    &fs,
                    p,
                )
                .unwrap();
        }
        assert!(tc.stats().evictions > 0);
    }

    #[test]
    fn table_cache_error_passthrough_and_zero_capacity() {
        let dir = tempfile::tempdir().unwrap();
        let fs = PosixFs::new();
        let missing = dir.path().join("missing.sst");

        let tc = TableCache::new(32);
        let k = TableCacheKey {
            namespace_id: 1,
            file_number: 99,
        };
        assert!(matches!(
            tc.get_or_open(k, &fs, &missing),
            Err(Error::Io(_))
        ));
        assert!(tc.is_empty());

        let zero = TableCache::new(0);
        let real = dir.path().join("real.sst");
        fs.create_writable(&real).unwrap().write_all(b"ok").unwrap();
        assert_eq!(zero.get_or_open(k, &fs, &real).unwrap().len().unwrap(), 2);
        assert!(zero.is_empty());
    }

    #[test]
    fn table_cache_concurrent_open() {
        let dir = tempfile::tempdir().unwrap();
        let fs = Arc::new(PosixFs::new());
        let tc = Arc::new(TableCache::new(32));

        let mut paths = Vec::new();
        for i in 0..8u64 {
            let p = dir.path().join(format!("{i:06}.sst"));
            fs.create_writable(&p)
                .unwrap()
                .write_all(&[0u8; 32])
                .unwrap();
            paths.push(p);
        }

        let handles: Vec<_> = (0..8)
            .map(|_| {
                let tc = Arc::clone(&tc);
                let fs = Arc::clone(&fs);
                let paths = paths.clone();
                thread::spawn(move || {
                    for (i, p) in paths.iter().enumerate() {
                        let k = TableCacheKey {
                            namespace_id: 1,
                            file_number: i as u64,
                        };
                        let f = tc.get_or_open(k, fs.as_ref(), p).unwrap();
                        assert_eq!(f.len().unwrap(), 32);
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        assert!(tc.len() <= tc.capacity());
    }
}

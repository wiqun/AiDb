//! 分片并发, 分级防扫描污染的 `BlockCache` (High-Pri + Midpoint Cold/Hot Data 三段 LRU).

use std::any::Any;
use std::hash::{Hash, Hasher};
use std::ops::Deref;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use bytes::Bytes;
use parking_lot::Mutex;
use rustc_hash::FxHasher;

use crate::cache::lru_arena::{LruArena, LruList};
use crate::common::{Error, Result, Statistics};

const LIST_HIGH: usize = 0;
const LIST_HOT: usize = 1;
const LIST_COLD: usize = 2;

/// `BlockCache` 查找键.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CacheKey {
    pub namespace_id: u64,
    pub file_number: u64,
    pub block_offset: u64,
}

/// 缓存块优先级.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockPriority {
    /// Index / Filter / RangeDel 等高频结构化元块.
    High,
    /// 普通 Data Block.
    Data,
}

/// `BlockCache` 配置.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BlockCacheConfig {
    pub capacity: usize,
    pub num_shards: usize,
    pub high_pri_pool_ratio: f64,
    pub hot_data_ratio: f64,
}

impl Default for BlockCacheConfig {
    fn default() -> Self {
        Self {
            capacity: 64 * 1024 * 1024,
            num_shards: 64,
            high_pri_pool_ratio: 0.25,
            hot_data_ratio: 0.50,
        }
    }
}

impl BlockCacheConfig {
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            capacity,
            ..Self::default()
        }
    }

    pub fn validate(&self) -> Result<()> {
        if self.num_shards == 0 || !self.num_shards.is_power_of_two() {
            return Err(Error::InvalidArgument(
                "num_shards must be a non-zero power of two".into(),
            ));
        }
        let hp = self.high_pri_pool_ratio;
        if hp.is_nan() || !(0.0..1.0).contains(&hp) {
            return Err(Error::InvalidArgument(
                "high_pri_pool_ratio must be in [0.0, 1.0)".into(),
            ));
        }
        let hot = self.hot_data_ratio;
        if hot.is_nan() || !(0.0..=1.0).contains(&hot) {
            return Err(Error::InvalidArgument(
                "hot_data_ratio must be in [0.0, 1.0]".into(),
            ));
        }
        Ok(())
    }
}

/// 缓存统计快照.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CacheStats {
    pub lookups: u64,
    pub hits: u64,
    pub misses: u64,
    pub insertions: u64,
    pub evictions: u64,
}

impl CacheStats {
    pub fn hit_rate(&self) -> f64 {
        if self.lookups == 0 {
            0.0
        } else {
            self.hits as f64 / self.lookups as f64
        }
    }
}

struct CacheEntry {
    value: Bytes,
    parsed: Option<Arc<dyn Any + Send + Sync>>,
    size: usize,
    pin_count: usize,
}

#[repr(align(64))]
struct AlignedShard(Mutex<ShardInner>);

struct ShardInner {
    arena: LruArena<CacheKey, CacheEntry>,
    lists: [LruList; 3],
    shard_cap: usize,
    high_pri_budget: usize,
    hot_budget: usize,
    total_bytes: usize,
    high_pri_bytes: usize,
    hot_bytes: usize,
}

impl ShardInner {
    fn new(shard_cap: usize, high_pri_ratio: f64, hot_data_ratio: f64) -> Self {
        let high_pri_budget = ((shard_cap as f64) * high_pri_ratio).round() as usize;
        let data_budget = shard_cap.saturating_sub(high_pri_budget);
        let hot_budget = ((data_budget as f64) * hot_data_ratio).round() as usize;
        Self {
            arena: LruArena::new(),
            lists: [LruList::default(); 3],
            shard_cap,
            high_pri_budget,
            hot_budget,
            total_bytes: 0,
            high_pri_bytes: 0,
            hot_bytes: 0,
        }
    }

    fn get(&mut self, key: &CacheKey, pin: bool) -> Option<Bytes> {
        let idx = self.arena.get_index(key)?;
        let list_id = self.arena.list_id_of(idx)?;
        let val = {
            let entry = self.arena.get_mut(idx)?;
            if pin {
                entry.pin_count += 1;
            }
            entry.value.clone()
        };

        match list_id {
            LIST_HIGH => self.arena.move_to_front(&mut self.lists, idx, LIST_HIGH),
            LIST_HOT => self.arena.move_to_front(&mut self.lists, idx, LIST_HOT),
            _ => self.promote_cold_to_hot(idx),
        }
        Some(val)
    }

    fn get_parsed_entry(
        &mut self,
        key: &CacheKey,
    ) -> Option<(Bytes, Option<Arc<dyn Any + Send + Sync>>)> {
        let idx = self.arena.get_index(key)?;
        let list_id = self.arena.list_id_of(idx)?;
        let res = {
            let entry = self.arena.get(idx)?;
            (entry.value.clone(), entry.parsed.clone())
        };
        match list_id {
            LIST_HIGH => self.arena.move_to_front(&mut self.lists, idx, LIST_HIGH),
            LIST_HOT => self.arena.move_to_front(&mut self.lists, idx, LIST_HOT),
            _ => self.promote_cold_to_hot(idx),
        }
        Some(res)
    }

    fn promote_cold_to_hot(&mut self, idx: usize) {
        let size = self.arena.get(idx).map(|e| e.size).unwrap_or(0);
        self.arena.move_to_front(&mut self.lists, idx, LIST_HOT);
        self.hot_bytes += size;
        while self.hot_bytes > self.hot_budget {
            let Some(tail_idx) = self.lists[LIST_HOT].tail else {
                break;
            };
            let tail_size = self.arena.get(tail_idx).map(|e| e.size).unwrap_or(0);
            self.arena
                .move_to_front(&mut self.lists, tail_idx, LIST_COLD);
            self.hot_bytes = self.hot_bytes.saturating_sub(tail_size);
        }
    }

    fn insert(
        &mut self,
        key: CacheKey,
        value: Bytes,
        parsed: Option<Arc<dyn Any + Send + Sync>>,
        priority: BlockPriority,
        pin: bool,
        max_allowed: usize,
    ) -> u64 {
        let size = value.len();
        if self.shard_cap == 0 || size > max_allowed {
            return 0;
        }
        if let Some(idx) = self.arena.get_index(&key) {
            self.update_existing(idx, value, parsed, size, priority, pin);
        } else {
            let list_id = match priority {
                BlockPriority::High => {
                    self.high_pri_bytes += size;
                    LIST_HIGH
                }
                BlockPriority::Data => LIST_COLD,
            };
            self.total_bytes += size;
            self.arena.insert_front(
                &mut self.lists,
                list_id,
                key,
                CacheEntry {
                    value,
                    parsed,
                    size,
                    pin_count: usize::from(pin),
                },
            );
        }
        self.evict_to_budget(Some(&key))
    }

    fn update_existing(
        &mut self,
        idx: usize,
        value: Bytes,
        parsed: Option<Arc<dyn Any + Send + Sync>>,
        new_size: usize,
        priority: BlockPriority,
        pin: bool,
    ) {
        let Some(old_list) = self.arena.list_id_of(idx) else {
            return;
        };
        let old_size = self.arena.get(idx).map(|e| e.size).unwrap_or(0);
        self.total_bytes = self.total_bytes.saturating_sub(old_size) + new_size;
        if old_list == LIST_HIGH {
            self.high_pri_bytes = self.high_pri_bytes.saturating_sub(old_size);
        } else if old_list == LIST_HOT {
            self.hot_bytes = self.hot_bytes.saturating_sub(old_size);
        }

        if let Some(entry) = self.arena.get_mut(idx) {
            entry.value = value;
            entry.parsed = parsed;
            entry.size = new_size;
            if pin {
                entry.pin_count += 1;
            }
        }

        let target_list = match priority {
            BlockPriority::High => {
                self.high_pri_bytes += new_size;
                LIST_HIGH
            }
            BlockPriority::Data if old_list == LIST_HOT => {
                self.hot_bytes += new_size;
                LIST_HOT
            }
            BlockPriority::Data => LIST_COLD,
        };
        self.arena.move_to_front(&mut self.lists, idx, target_list);
    }

    fn unpin(&mut self, key: &CacheKey) -> u64 {
        if let Some(idx) = self.arena.get_index(key)
            && let Some(entry) = self.arena.get_mut(idx)
        {
            entry.pin_count = entry.pin_count.saturating_sub(1);
        }
        self.evict_to_budget(None)
    }

    fn erase(&mut self, key: &CacheKey) -> bool {
        let Some(idx) = self.arena.get_index(key) else {
            return false;
        };
        let Some(list_id) = self.arena.list_id_of(idx) else {
            return false;
        };
        if let Some((_, entry)) = self.arena.remove(&mut self.lists, idx) {
            self.total_bytes = self.total_bytes.saturating_sub(entry.size);
            if list_id == LIST_HIGH {
                self.high_pri_bytes = self.high_pri_bytes.saturating_sub(entry.size);
            } else if list_id == LIST_HOT {
                self.hot_bytes = self.hot_bytes.saturating_sub(entry.size);
            }
            return true;
        }
        false
    }

    fn evict_to_budget(&mut self, exclude: Option<&CacheKey>) -> u64 {
        let mut evicted = 0u64;
        while self.total_bytes > self.shard_cap {
            let victim = self
                .find_evictable_tail(LIST_COLD, exclude)
                .or_else(|| self.find_evictable_tail(LIST_HOT, exclude))
                .or_else(|| self.find_evictable_tail(LIST_HIGH, exclude));
            let Some((list_id, idx)) = victim else {
                break;
            };
            if let Some((_, entry)) = self.arena.remove(&mut self.lists, idx) {
                self.total_bytes = self.total_bytes.saturating_sub(entry.size);
                if list_id == LIST_HIGH {
                    self.high_pri_bytes = self.high_pri_bytes.saturating_sub(entry.size);
                } else if list_id == LIST_HOT {
                    self.hot_bytes = self.hot_bytes.saturating_sub(entry.size);
                }
                evicted += 1;
            }
        }
        let _ = self.high_pri_budget;
        evicted
    }

    fn find_evictable_tail(
        &self,
        list_id: usize,
        exclude: Option<&CacheKey>,
    ) -> Option<(usize, usize)> {
        let mut cur = self.lists[list_id].tail;
        while let Some(idx) = cur {
            if let Some(entry) = self.arena.get(idx)
                && entry.pin_count == 0
                && !exclude.is_some_and(|ex| self.arena.get_index(ex) == Some(idx))
            {
                return Some((list_id, idx));
            }
            cur = self.arena.prev_of(idx);
        }
        None
    }
}

/// 持有期间防止块被驱逐的 RAII 守卫 (`'static` 生命周期).
pub struct PinGuard {
    cache: Arc<BlockCache>,
    key: CacheKey,
    value: Bytes,
    in_cache: bool,
}

impl PinGuard {
    pub fn as_bytes(&self) -> &Bytes {
        &self.value
    }
}

impl Deref for PinGuard {
    type Target = [u8];

    fn deref(&self) -> &Self::Target {
        self.value.as_ref()
    }
}

impl Drop for PinGuard {
    fn drop(&mut self) {
        if self.in_cache {
            self.cache.unpin(&self.key);
        }
    }
}

/// 分片并发, 防扫描污染块缓存.
pub struct BlockCache {
    shards: Vec<AlignedShard>,
    shard_mask: usize,
    capacity: usize,
    max_high_pri_block: usize,
    next_namespace_id: AtomicU64,
    lookups: AtomicU64,
    hits: AtomicU64,
    misses: AtomicU64,
    insertions: AtomicU64,
    evictions: AtomicU64,
    stats: Option<Arc<Statistics>>,
}

impl BlockCache {
    pub fn new(config: BlockCacheConfig, stats: Option<Arc<Statistics>>) -> Result<Arc<Self>> {
        config.validate()?;
        Ok(Self::from_valid_config(config, stats))
    }

    pub fn with_capacity(capacity: usize, stats: Option<Arc<Statistics>>) -> Arc<Self> {
        Self::from_valid_config(BlockCacheConfig::with_capacity(capacity), stats)
    }

    fn from_valid_config(config: BlockCacheConfig, stats: Option<Arc<Statistics>>) -> Arc<Self> {
        let shard_cap = if config.capacity == 0 {
            0
        } else {
            config.capacity.div_ceil(config.num_shards)
        };
        let max_high_pri_block = (((config.capacity as f64) * config.high_pri_pool_ratio).round()
            as usize)
            .max(shard_cap);
        let shards = (0..config.num_shards)
            .map(|_| {
                AlignedShard(Mutex::new(ShardInner::new(
                    shard_cap,
                    config.high_pri_pool_ratio,
                    config.hot_data_ratio,
                )))
            })
            .collect();

        Arc::new(Self {
            shards,
            shard_mask: config.num_shards - 1,
            capacity: config.capacity,
            max_high_pri_block,
            next_namespace_id: AtomicU64::new(1),
            lookups: AtomicU64::new(0),
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
            insertions: AtomicU64::new(0),
            evictions: AtomicU64::new(0),
            stats,
        })
    }

    pub fn new_namespace_id(&self) -> u64 {
        self.next_namespace_id.fetch_add(1, Ordering::Relaxed)
    }

    pub fn get(&self, key: &CacheKey, priority: BlockPriority) -> Option<Bytes> {
        self.get_internal(key, priority, false)
    }

    /// 查找并复用已解析的 `Arc<T>` 视图 (若仅缓存了原始字节则返回 `Err(Bytes)` 以免重读磁盘).
    pub fn get_parsed<T: Send + Sync + 'static>(
        &self,
        key: &CacheKey,
        priority: BlockPriority,
    ) -> std::result::Result<Arc<T>, Option<Bytes>> {
        self.lookups.fetch_add(1, Ordering::Relaxed);
        if self.capacity == 0 {
            self.record_miss(priority);
            return Err(None);
        }
        let hit = self.shards[self.shard_index(key)]
            .0
            .lock()
            .get_parsed_entry(key);
        let Some((raw, parsed_opt)) = hit else {
            self.record_miss(priority);
            return Err(None);
        };
        self.record_hit(priority);
        if let Some(any_arc) = parsed_opt
            && let Ok(typed) = any_arc.downcast::<T>()
        {
            return Ok(typed);
        }
        Err(Some(raw))
    }

    /// 缓存原始字节及其已解析的 `Arc<T>` 视图.
    pub fn insert_parsed<T: Send + Sync + 'static>(
        &self,
        key: CacheKey,
        value: Bytes,
        parsed: Arc<T>,
        priority: BlockPriority,
    ) {
        self.insert_with_parsed(key, value, Some(parsed), priority);
    }

    pub fn get_pinned(
        self: &Arc<Self>,
        key: &CacheKey,
        priority: BlockPriority,
    ) -> Option<PinGuard> {
        self.get_internal(key, priority, true)
            .map(|value| PinGuard {
                cache: Arc::clone(self),
                key: *key,
                value,
                in_cache: true,
            })
    }

    pub fn insert(&self, key: CacheKey, value: Bytes, priority: BlockPriority) {
        self.insert_with_parsed(key, value, None, priority);
    }

    fn insert_with_parsed(
        &self,
        key: CacheKey,
        value: Bytes,
        parsed: Option<Arc<dyn Any + Send + Sync>>,
        priority: BlockPriority,
    ) {
        if self.capacity == 0 {
            return;
        }
        let shard = &self.shards[self.shard_index(&key)];
        let evicted = {
            let mut guard = shard.0.lock();
            let max_allowed = if priority == BlockPriority::High {
                self.max_high_pri_block
            } else {
                guard.shard_cap
            };
            if value.len() > max_allowed {
                return;
            }
            guard.insert(key, value, parsed, priority, false, max_allowed)
        };
        self.insertions.fetch_add(1, Ordering::Relaxed);
        self.record_evictions(evicted);
    }

    pub fn insert_pinned(
        self: &Arc<Self>,
        key: CacheKey,
        value: Bytes,
        priority: BlockPriority,
    ) -> PinGuard {
        if self.capacity == 0 {
            return PinGuard {
                cache: Arc::clone(self),
                key,
                value,
                in_cache: false,
            };
        }
        let shard = &self.shards[self.shard_index(&key)];
        let (in_cache, evicted) = {
            let mut guard = shard.0.lock();
            let max_allowed = if priority == BlockPriority::High {
                self.max_high_pri_block
            } else {
                guard.shard_cap
            };
            if value.len() > max_allowed {
                (false, 0)
            } else {
                let ev = guard.insert(key, value.clone(), None, priority, true, max_allowed);
                (true, ev)
            }
        };
        if in_cache {
            self.insertions.fetch_add(1, Ordering::Relaxed);
            self.record_evictions(evicted);
        }
        PinGuard {
            cache: Arc::clone(self),
            key,
            value,
            in_cache,
        }
    }

    pub fn erase(&self, key: &CacheKey) -> bool {
        let shard = &self.shards[self.shard_index(key)];
        let mut guard = shard.0.lock();
        guard.erase(key)
    }

    pub fn capacity(&self) -> usize {
        self.capacity
    }

    pub fn usage_bytes(&self) -> usize {
        self.shards.iter().map(|s| s.0.lock().total_bytes).sum()
    }

    pub fn high_pri_usage_bytes(&self) -> usize {
        self.shards.iter().map(|s| s.0.lock().high_pri_bytes).sum()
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

    fn get_internal(&self, key: &CacheKey, priority: BlockPriority, pin: bool) -> Option<Bytes> {
        self.lookups.fetch_add(1, Ordering::Relaxed);
        if self.capacity == 0 {
            self.record_miss(priority);
            return None;
        }
        let res = self.shards[self.shard_index(key)].0.lock().get(key, pin);
        if res.is_some() {
            self.record_hit(priority);
        } else {
            self.record_miss(priority);
        }
        res
    }

    fn unpin(&self, key: &CacheKey) {
        let evicted = self.shards[self.shard_index(key)].0.lock().unpin(key);
        self.record_evictions(evicted);
    }

    #[inline]
    fn shard_index(&self, key: &CacheKey) -> usize {
        let mut h = FxHasher::default();
        key.hash(&mut h);
        (h.finish() as usize) & self.shard_mask
    }

    fn record_hit(&self, priority: BlockPriority) {
        self.hits.fetch_add(1, Ordering::Relaxed);
        if let Some(ref s) = self.stats {
            match priority {
                BlockPriority::High => &s.block_cache_high_pri_hits,
                BlockPriority::Data => &s.block_cache_data_hits,
            }
            .fetch_add(1, Ordering::Relaxed);
        }
    }

    fn record_miss(&self, priority: BlockPriority) {
        self.misses.fetch_add(1, Ordering::Relaxed);
        if let Some(ref s) = self.stats {
            match priority {
                BlockPriority::High => &s.block_cache_high_pri_misses,
                BlockPriority::Data => &s.block_cache_data_misses,
            }
            .fetch_add(1, Ordering::Relaxed);
        }
    }

    fn record_evictions(&self, evicted: u64) {
        if evicted > 0 {
            self.evictions.fetch_add(evicted, Ordering::Relaxed);
            if let Some(ref s) = self.stats {
                s.block_cache_evictions
                    .fetch_add(evicted, Ordering::Relaxed);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    fn key(ns: u64, file: u64, off: u64) -> CacheKey {
        CacheKey {
            namespace_id: ns,
            file_number: file,
            block_offset: off,
        }
    }

    #[test]
    fn config_validation_and_zero_capacity() {
        let bad = BlockCacheConfig {
            num_shards: 3,
            ..Default::default()
        };
        assert!(matches!(
            BlockCache::new(bad, None),
            Err(Error::InvalidArgument(_))
        ));

        let bad_hp = BlockCacheConfig {
            high_pri_pool_ratio: 1.0,
            ..Default::default()
        };
        assert!(matches!(
            BlockCache::new(bad_hp, None),
            Err(Error::InvalidArgument(_))
        ));

        let zero = BlockCache::with_capacity(0, None);
        let k = key(1, 1, 0);
        zero.insert(k, Bytes::from_static(b"abc"), BlockPriority::Data);
        assert!(zero.get(&k, BlockPriority::Data).is_none());
        let guard = zero.insert_pinned(k, Bytes::from_static(b"xyz"), BlockPriority::High);
        assert_eq!(&*guard, b"xyz");
        assert_eq!(zero.usage_bytes(), 0);
    }

    #[test]
    fn namespace_isolation_overwrite_and_oversized_block() {
        let cfg = BlockCacheConfig {
            capacity: 256,
            num_shards: 1,
            high_pri_pool_ratio: 0.25,
            hot_data_ratio: 0.5,
        };
        let cache = BlockCache::new(cfg, None).unwrap();
        let ns1 = cache.new_namespace_id();
        let ns2 = cache.new_namespace_id();
        assert_ne!(ns1, ns2);

        cache.insert(
            key(ns1, 1, 0),
            Bytes::from(vec![1u8; 64]),
            BlockPriority::Data,
        );
        cache.insert(
            key(ns2, 1, 0),
            Bytes::from(vec![2u8; 64]),
            BlockPriority::Data,
        );
        assert_eq!(
            cache.get(&key(ns1, 1, 0), BlockPriority::Data).unwrap()[0],
            1
        );
        assert_eq!(
            cache.get(&key(ns2, 1, 0), BlockPriority::Data).unwrap()[0],
            2
        );

        // 覆盖更新
        cache.insert(
            key(ns1, 1, 0),
            Bytes::from(vec![9u8; 32]),
            BlockPriority::Data,
        );
        assert_eq!(cache.usage_bytes(), 96);

        // 插入超过 shard_cap 的超大块应跳过且不破坏现有缓存
        cache.insert(
            key(ns1, 2, 0),
            Bytes::from(vec![3u8; 512]),
            BlockPriority::Data,
        );
        assert_eq!(
            cache.get(&key(ns1, 1, 0), BlockPriority::Data).unwrap()[0],
            9
        );
        assert!(cache.erase(&key(ns1, 1, 0)));
        assert_eq!(cache.usage_bytes(), 64);
    }

    #[test]
    fn scan_resistance_protects_high_pri_and_hot_data() {
        let cfg = BlockCacheConfig {
            capacity: 1024,
            num_shards: 1,
            high_pri_pool_ratio: 0.25,
            hot_data_ratio: 0.5,
        };
        let stats = Arc::new(Statistics::new());
        let cache = BlockCache::new(cfg, Some(Arc::clone(&stats))).unwrap();

        let hp_key = key(1, 1, 0);
        let hot_key = key(1, 2, 0);
        cache.insert(hp_key, Bytes::from(vec![7u8; 128]), BlockPriority::High);
        cache.insert(hot_key, Bytes::from(vec![8u8; 128]), BlockPriority::Data);
        // 二次命中将 hot_key 从 cold_data 晋升至 hot_data
        assert!(cache.get(&hot_key, BlockPriority::Data).is_some());

        // 连续注入 10x 容量的一次性范围扫描块
        for i in 0..80u64 {
            cache.insert(
                key(1, 100, i * 128),
                Bytes::from(vec![1u8; 128]),
                BlockPriority::Data,
            );
        }

        assert!(cache.get(&hp_key, BlockPriority::High).is_some());
        assert!(cache.get(&hot_key, BlockPriority::Data).is_some());
        let snap = stats.snapshot();
        assert!(snap.block_cache_high_pri_hits >= 1);
        assert!(snap.block_cache_data_hits >= 2);
        assert!(snap.block_cache_evictions > 0);

        let sharded = BlockCache::new(
            BlockCacheConfig {
                capacity: 1024,
                num_shards: 4,
                high_pri_pool_ratio: 0.5,
                hot_data_ratio: 0.5,
            },
            None,
        )
        .unwrap();
        let _pg = sharded.insert_pinned(
            key(1, 9, 0),
            Bytes::from(vec![3u8; 320]),
            BlockPriority::High,
        );
        assert!(sharded.get(&key(1, 9, 0), BlockPriority::High).is_some());
        sharded.insert(
            key(1, 9, 1),
            Bytes::from(vec![4u8; 320]),
            BlockPriority::Data,
        );
        assert!(sharded.get(&key(1, 9, 1), BlockPriority::Data).is_none());
    }

    #[test]
    fn pin_guard_prevents_eviction_and_evicts_on_drop() {
        let cfg = BlockCacheConfig {
            capacity: 256,
            num_shards: 1,
            high_pri_pool_ratio: 0.25,
            hot_data_ratio: 0.5,
        };
        let cache = BlockCache::new(cfg, None).unwrap();
        let pinned_key = key(1, 1, 0);
        let guard =
            cache.insert_pinned(pinned_key, Bytes::from(vec![5u8; 200]), BlockPriority::High);

        // 再插入 200B, 因 pinned_key 被钉住暂时允许超额保留
        cache.insert(
            key(1, 2, 0),
            Bytes::from(vec![6u8; 200]),
            BlockPriority::Data,
        );
        assert!(cache.get(&pinned_key, BlockPriority::High).is_some());

        drop(guard);
        assert!(cache.usage_bytes() <= 256);
    }

    #[test]
    fn concurrent_mixed_access_respects_capacity() {
        let cfg = BlockCacheConfig {
            capacity: 16 * 1024,
            num_shards: 16,
            high_pri_pool_ratio: 0.25,
            hot_data_ratio: 0.5,
        };
        let cache = BlockCache::new(cfg, None).unwrap();
        let handles: Vec<_> = (0..8u64)
            .map(|t| {
                let c = Arc::clone(&cache);
                thread::spawn(move || {
                    for i in 0..200u64 {
                        let k = key(1, t, (i % 50) * 64);
                        if i % 4 == 0 {
                            let g = c.insert_pinned(
                                k,
                                Bytes::from(vec![1u8; 128]),
                                BlockPriority::High,
                            );
                            assert_eq!(g.len(), 128);
                        } else {
                            c.insert(k, Bytes::from(vec![2u8; 128]), BlockPriority::Data);
                            let _ = c.get(&k, BlockPriority::Data);
                        }
                    }
                })
            })
            .collect();

        for h in handles {
            h.join().unwrap();
        }
        assert!(cache.usage_bytes() <= cache.capacity());
    }
}

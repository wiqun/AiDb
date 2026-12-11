//! 分片并发, 分级防扫描污染的 `BlockCache` (High-Pri + Midpoint Cold/Hot Data 三段 LRU).

use std::any::Any;
use std::hash::{Hash, Hasher};
use std::ops::Deref;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use bytes::Bytes;
use parking_lot::RwLock;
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
    accessed: AtomicBool,
}

#[repr(align(64))]
struct AlignedShard {
    inner: RwLock<ShardInner>,
    lookups: AtomicU64,
    hits: AtomicU64,
    misses: AtomicU64,
    insertions: AtomicU64,
    evictions: AtomicU64,
}

impl AlignedShard {
    fn new(shard_cap: usize, high_pri_ratio: f64, hot_data_ratio: f64) -> Self {
        Self {
            inner: RwLock::new(ShardInner::new(shard_cap, high_pri_ratio, hot_data_ratio)),
            lookups: AtomicU64::new(0),
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
            insertions: AtomicU64::new(0),
            evictions: AtomicU64::new(0),
        }
    }
}

enum ReadProbe {
    HitParsed(Arc<dyn Any + Send + Sync>),
    HitRaw(Bytes),
    NeedPromote,
    Miss,
}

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

    fn peek_parsed_readonly(&self, key: &CacheKey) -> ReadProbe {
        let Some(idx) = self.arena.get_index(key) else {
            return ReadProbe::Miss;
        };
        let Some(list_id) = self.arena.list_id_of(idx) else {
            return ReadProbe::Miss;
        };
        if list_id == LIST_COLD {
            return ReadProbe::NeedPromote;
        }
        let Some(entry) = self.arena.get(idx) else {
            return ReadProbe::Miss;
        };
        if !entry.accessed.load(Ordering::Relaxed) {
            entry.accessed.store(true, Ordering::Relaxed);
        }
        if let Some(ref parsed) = entry.parsed {
            ReadProbe::HitParsed(Arc::clone(parsed))
        } else {
            ReadProbe::HitRaw(entry.value.clone())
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
            entry.accessed.store(true, Ordering::Relaxed);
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
            entry.accessed.store(true, Ordering::Relaxed);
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
            let Some(tail_idx) = self.pick_hot_demote_victim() else {
                break;
            };
            let tail_size = self.arena.get(tail_idx).map(|e| e.size).unwrap_or(0);
            self.arena
                .move_to_front(&mut self.lists, tail_idx, LIST_COLD);
            self.hot_bytes = self.hot_bytes.saturating_sub(tail_size);
        }
    }

    fn pick_hot_demote_victim(&mut self) -> Option<usize> {
        let mut steps = 0usize;
        let max_steps = self.lists[LIST_HOT].len.min(16);
        while steps < max_steps {
            let tail_idx = self.lists[LIST_HOT].tail?;
            let second_chance = self
                .arena
                .get(tail_idx)
                .is_some_and(|e| e.accessed.swap(false, Ordering::Relaxed));
            if second_chance {
                self.arena
                    .move_to_front(&mut self.lists, tail_idx, LIST_HOT);
                steps += 1;
            } else {
                return Some(tail_idx);
            }
        }
        self.lists[LIST_HOT].tail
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
                    accessed: AtomicBool::new(false),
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
        &mut self,
        list_id: usize,
        exclude: Option<&CacheKey>,
    ) -> Option<(usize, usize)> {
        let mut cur = self.lists[list_id].tail;
        let mut chances = 0usize;
        let max_chances = self.lists[list_id].len.min(16);
        let mut fallback = None;
        while let Some(idx) = cur {
            let prev = self.arena.prev_of(idx);
            let can_evict = self.arena.get(idx).is_some_and(|e| {
                e.pin_count == 0 && !exclude.is_some_and(|ex| self.arena.get_index(ex) == Some(idx))
            });
            if can_evict {
                let is_hot = self
                    .arena
                    .get(idx)
                    .is_some_and(|e| e.accessed.swap(false, Ordering::Relaxed));
                if is_hot && chances < max_chances {
                    fallback.get_or_insert((list_id, idx));
                    self.arena.move_to_front(&mut self.lists, idx, list_id);
                    chances += 1;
                } else {
                    return Some((list_id, idx));
                }
            }
            cur = prev;
        }
        fallback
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
                AlignedShard::new(shard_cap, config.high_pri_pool_ratio, config.hot_data_ratio)
            })
            .collect();

        Arc::new(Self {
            shards,
            shard_mask: config.num_shards - 1,
            capacity: config.capacity,
            max_high_pri_block,
            next_namespace_id: AtomicU64::new(1),
            stats,
        })
    }

    pub fn new_namespace_id(&self) -> u64 {
        self.next_namespace_id.fetch_add(1, Ordering::Relaxed)
    }

    pub fn get(&self, key: &CacheKey, priority: BlockPriority) -> Option<Bytes> {
        self.get_internal(key, priority, false)
    }

    /// 查找并复用已解析的 `Arc<T>` 视图 (`LIST_HOT`/`LIST_HIGH` 命中走 `RwLock::read` 并发快路径).
    pub fn get_parsed<T: Send + Sync + 'static>(
        &self,
        key: &CacheKey,
        priority: BlockPriority,
    ) -> std::result::Result<Arc<T>, Option<Bytes>> {
        let shard = &self.shards[self.shard_index(key)];
        shard.lookups.fetch_add(1, Ordering::Relaxed);
        if self.capacity == 0 {
            self.record_miss(shard, priority);
            return Err(None);
        }
        let probe = shard.inner.read().peek_parsed_readonly(key);
        match probe {
            ReadProbe::HitParsed(any_arc) => {
                self.record_hit(shard, priority);
                if let Ok(typed) = any_arc.downcast::<T>() {
                    return Ok(typed);
                }
                let raw = shard.inner.write().get_parsed_entry(key).map(|(r, _)| r);
                return Err(raw);
            }
            ReadProbe::HitRaw(raw) => {
                self.record_hit(shard, priority);
                return Err(Some(raw));
            }
            ReadProbe::Miss => {
                self.record_miss(shard, priority);
                return Err(None);
            }
            ReadProbe::NeedPromote => {}
        }

        let hit = shard.inner.write().get_parsed_entry(key);
        let Some((raw, parsed_opt)) = hit else {
            self.record_miss(shard, priority);
            return Err(None);
        };
        self.record_hit(shard, priority);
        if let Some(any_arc) = parsed_opt
            && let Ok(typed) = any_arc.downcast::<T>()
        {
            return Ok(typed);
        }
        Err(Some(raw))
    }

    /// 只读借用已解析视图执行闭包 (热段读锁内零 `Arc::clone`, 冷段升级写锁晋升).
    pub fn with_parsed<T: Any + Send + Sync + 'static, R>(
        &self,
        key: &CacheKey,
        priority: BlockPriority,
        f: impl FnOnce(&T) -> R,
    ) -> std::result::Result<R, Option<Bytes>> {
        if self.capacity == 0 {
            return Err(None);
        }
        let shard = &self.shards[self.shard_index(key)];
        {
            let guard = shard.inner.read();
            let Some(idx) = guard.arena.get_index(key) else {
                self.record_miss(shard, priority);
                return Err(None);
            };
            if guard.arena.list_id_of(idx) != Some(LIST_COLD)
                && let Some(entry) = guard.arena.get(idx)
            {
                if !entry.accessed.load(Ordering::Relaxed) {
                    entry.accessed.store(true, Ordering::Relaxed);
                }
                self.record_hit(shard, priority);
                if let Some(p) = entry.parsed.as_ref().and_then(|v| v.downcast_ref::<T>()) {
                    return Ok(f(p));
                }
                return Err(Some(entry.value.clone()));
            }
        }
        self.get_parsed::<T>(key, priority).map(|arc| f(&arc))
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
            let mut guard = shard.inner.write();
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
        shard.insertions.fetch_add(1, Ordering::Relaxed);
        self.record_evictions(shard, evicted);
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
            let mut guard = shard.inner.write();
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
            shard.insertions.fetch_add(1, Ordering::Relaxed);
            self.record_evictions(shard, evicted);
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
        let mut guard = shard.inner.write();
        guard.erase(key)
    }

    pub fn capacity(&self) -> usize {
        self.capacity
    }

    pub fn usage_bytes(&self) -> usize {
        self.shards.iter().map(|s| s.inner.read().total_bytes).sum()
    }

    pub fn high_pri_usage_bytes(&self) -> usize {
        self.shards
            .iter()
            .map(|s| s.inner.read().high_pri_bytes)
            .sum()
    }

    pub fn stats(&self) -> CacheStats {
        let mut out = CacheStats::default();
        for s in &self.shards {
            out.lookups += s.lookups.load(Ordering::Relaxed);
            out.hits += s.hits.load(Ordering::Relaxed);
            out.misses += s.misses.load(Ordering::Relaxed);
            out.insertions += s.insertions.load(Ordering::Relaxed);
            out.evictions += s.evictions.load(Ordering::Relaxed);
        }
        out
    }

    fn get_internal(&self, key: &CacheKey, priority: BlockPriority, pin: bool) -> Option<Bytes> {
        let shard = &self.shards[self.shard_index(key)];
        shard.lookups.fetch_add(1, Ordering::Relaxed);
        if self.capacity == 0 {
            self.record_miss(shard, priority);
            return None;
        }
        if !pin && let ReadProbe::HitRaw(val) = shard.inner.read().peek_parsed_readonly(key) {
            self.record_hit(shard, priority);
            return Some(val);
        }
        let res = shard.inner.write().get(key, pin);
        if res.is_some() {
            self.record_hit(shard, priority);
        } else {
            self.record_miss(shard, priority);
        }
        res
    }

    fn unpin(&self, key: &CacheKey) {
        let shard = &self.shards[self.shard_index(key)];
        let evicted = shard.inner.write().unpin(key);
        self.record_evictions(shard, evicted);
    }

    #[inline]
    fn shard_index(&self, key: &CacheKey) -> usize {
        let mut h = FxHasher::default();
        key.hash(&mut h);
        (h.finish() as usize) & self.shard_mask
    }

    fn record_hit(&self, shard: &AlignedShard, priority: BlockPriority) {
        shard.hits.fetch_add(1, Ordering::Relaxed);
        if let Some(ref s) = self.stats {
            match priority {
                BlockPriority::High => &s.block_cache_high_pri_hits,
                BlockPriority::Data => &s.block_cache_data_hits,
            }
            .fetch_add(1, Ordering::Relaxed);
        }
    }

    fn record_miss(&self, shard: &AlignedShard, priority: BlockPriority) {
        shard.misses.fetch_add(1, Ordering::Relaxed);
        if let Some(ref s) = self.stats {
            match priority {
                BlockPriority::High => &s.block_cache_high_pri_misses,
                BlockPriority::Data => &s.block_cache_data_misses,
            }
            .fetch_add(1, Ordering::Relaxed);
        }
    }

    fn record_evictions(&self, shard: &AlignedShard, evicted: u64) {
        if evicted > 0 {
            shard.evictions.fetch_add(evicted, Ordering::Relaxed);
            if let Some(ref s) = self.stats {
                s.block_cache_evictions
                    .fetch_add(evicted, Ordering::Relaxed);
            }
        }
    }
}

#[cfg(test)]
#[path = "block_cache_tests.rs"]
mod tests;

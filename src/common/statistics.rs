//! 实例级无锁原子统计 (`Statistics`) 与微秒级直方图 (`AtomicHistogram`).

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

const COUNTER_SHARDS: usize = 16;
const COUNTER_MASK: usize = COUNTER_SHARDS - 1;
static NEXT_THREAD_SLOT: AtomicUsize = AtomicUsize::new(0);

thread_local! {
    static THREAD_COUNTER_SLOT: usize =
        NEXT_THREAD_SLOT.fetch_add(1, Ordering::Relaxed) & COUNTER_MASK;
}

#[repr(align(64))]
#[derive(Debug, Default)]
struct PaddedU64(AtomicU64);

/// 16 分片缓存行对齐无锁计数器, 消除多核热路径 `fetch_add` False Sharing.
#[derive(Debug, Default)]
pub struct ShardedCounter {
    shards: [PaddedU64; COUNTER_SHARDS],
}

impl ShardedCounter {
    #[inline]
    pub fn fetch_add(&self, val: u64, order: Ordering) -> u64 {
        let slot = THREAD_COUNTER_SLOT.with(|&s| s);
        self.shards[slot].0.fetch_add(val, order)
    }

    #[inline]
    pub fn load(&self, order: Ordering) -> u64 {
        self.shards.iter().map(|s| s.0.load(order)).sum()
    }
}

/// 数据库操作类型索引.
#[repr(usize)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DbOp {
    Get = 0,
    MultiGet = 1,
    KeyExists = 2,
    Put = 3,
    Delete = 4,
    DeleteRange = 5,
    Merge = 6,
    WriteBatch = 7,
    Snapshot = 8,
    Iter = 9,
}

pub const NUM_DB_OPS: usize = 10;

/// 写停顿背压维度索引.
#[repr(usize)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteStallKind {
    MemTable = 0,
    L0Files = 1,
    PendingCompactionBytes = 2,
    WriteBufferManager = 3,
}

pub const NUM_WRITE_STALL_KINDS: usize = 4;

/// 固定指数边界微秒直方图桶上界 (共 16 桶, 覆盖 1us..overflow).
pub const HISTOGRAM_BOUNDS_US: [u64; 15] = [
    1,
    4,
    16,
    64,
    256,
    1_000,
    4_000,
    16_000,
    64_000,
    250_000,
    1_000_000,
    4_000_000,
    16_000_000,
    64_000_000,
    256_000_000,
];
pub const NUM_HISTOGRAM_BUCKETS: usize = 16;

/// 直方图只读快照.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HistogramSnapshot {
    pub buckets: [u64; NUM_HISTOGRAM_BUCKETS],
    pub count: u64,
    pub sum_us: u64,
    pub max_us: u64,
}

impl HistogramSnapshot {
    /// 估算 `[0.0, 100.0]` 分位延迟 (微秒).
    pub fn percentile(&self, p: f64) -> u64 {
        if self.count == 0 {
            return 0;
        }
        let clamped = p.clamp(0.0, 100.0);
        let target = ((self.count as f64) * (clamped / 100.0)).ceil().max(1.0) as u64;
        let mut acc = 0u64;
        for (idx, &cnt) in self.buckets.iter().enumerate() {
            acc += cnt;
            if acc >= target {
                return HISTOGRAM_BOUNDS_US
                    .get(idx)
                    .copied()
                    .unwrap_or(self.max_us)
                    .min(self.max_us);
            }
        }
        self.max_us
    }
}

/// 无锁并发微秒级直方图.
#[derive(Debug, Default)]
pub struct AtomicHistogram {
    buckets: [AtomicU64; NUM_HISTOGRAM_BUCKETS],
    count: AtomicU64,
    sum_us: AtomicU64,
    max_us: AtomicU64,
}

impl AtomicHistogram {
    pub fn record(&self, value_us: u64) {
        let bucket = HISTOGRAM_BOUNDS_US.partition_point(|&b| value_us > b);
        self.buckets[bucket].fetch_add(1, Ordering::Relaxed);
        self.count.fetch_add(1, Ordering::Relaxed);
        self.sum_us.fetch_add(value_us, Ordering::Relaxed);
        self.max_us.fetch_max(value_us, Ordering::Relaxed);
    }

    pub fn count(&self) -> u64 {
        self.count.load(Ordering::Relaxed)
    }

    pub fn sum(&self) -> u64 {
        self.sum_us.load(Ordering::Relaxed)
    }

    pub fn max(&self) -> u64 {
        self.max_us.load(Ordering::Relaxed)
    }

    pub fn percentile(&self, p: f64) -> u64 {
        self.snapshot().percentile(p)
    }

    pub fn snapshot(&self) -> HistogramSnapshot {
        let mut buckets = [0u64; NUM_HISTOGRAM_BUCKETS];
        for (dst, src) in buckets.iter_mut().zip(self.buckets.iter()) {
            *dst = src.load(Ordering::Relaxed);
        }
        HistogramSnapshot {
            buckets,
            count: self.count(),
            sum_us: self.sum(),
            max_us: self.max(),
        }
    }
}

/// 引擎只读统计快照.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StatsSnapshot {
    pub op_counts: [u64; NUM_DB_OPS],
    pub op_durations: [HistogramSnapshot; NUM_DB_OPS],
    pub block_cache_high_pri_hits: u64,
    pub block_cache_high_pri_misses: u64,
    pub block_cache_data_hits: u64,
    pub block_cache_data_misses: u64,
    pub block_cache_evictions: u64,
    pub bloom_useful: u64,
    pub bloom_false_positive: u64,
    pub logical_write_bytes: u64,
    pub wal_written_bytes: u64,
    pub flush_written_bytes: u64,
    pub compaction_read_bytes: u64,
    pub compaction_written_bytes: u64,
    pub tombstone_compactions: u64,
    pub periodic_compactions: u64,
    pub trivial_moves: u64,
    pub write_stall_counts: [u64; NUM_WRITE_STALL_KINDS],
    pub write_stall_durations: [HistogramSnapshot; NUM_WRITE_STALL_KINDS],
    pub write_stall_delayed_bytes: u64,
    pub write_stall_no_slowdown_rejects: u64,
    pub recovery_wal_replay_duration_us: u64,
    pub recovery_wal_replayed_bytes: u64,
    pub recovery_manifest_duration_us: u64,
    pub flush_count: u64,
    pub compaction_count: u64,
}

/// 实例级无锁原子指标集合 (零外部依赖).
#[derive(Debug, Default)]
pub struct Statistics {
    pub op_counts: [ShardedCounter; NUM_DB_OPS],
    pub op_durations: [AtomicHistogram; NUM_DB_OPS],
    pub block_cache_high_pri_hits: ShardedCounter,
    pub block_cache_high_pri_misses: ShardedCounter,
    pub block_cache_data_hits: ShardedCounter,
    pub block_cache_data_misses: ShardedCounter,
    pub block_cache_evictions: ShardedCounter,
    pub bloom_useful: ShardedCounter,
    pub bloom_false_positive: ShardedCounter,
    pub logical_write_bytes: AtomicU64,
    pub wal_written_bytes: AtomicU64,
    pub flush_written_bytes: AtomicU64,
    pub compaction_read_bytes: AtomicU64,
    pub compaction_written_bytes: AtomicU64,
    pub tombstone_compactions: AtomicU64,
    pub periodic_compactions: AtomicU64,
    pub trivial_moves: AtomicU64,
    pub write_stall_counts: [AtomicU64; NUM_WRITE_STALL_KINDS],
    pub write_stall_durations: [AtomicHistogram; NUM_WRITE_STALL_KINDS],
    pub write_stall_delayed_bytes: AtomicU64,
    pub write_stall_no_slowdown_rejects: AtomicU64,
    pub recovery_wal_replay_duration_us: AtomicU64,
    pub recovery_wal_replayed_bytes: AtomicU64,
    pub recovery_manifest_duration_us: AtomicU64,
    pub flush_count: AtomicU64,
    pub compaction_count: AtomicU64,
}

impl Statistics {
    pub fn new() -> Self {
        Self::default()
    }

    /// 递增 `DbOp` 计数并按 1/64 概率返回采样起始时间戳.
    #[inline]
    pub fn begin_op_sample(&self, op: DbOp) -> Option<std::time::Instant> {
        let count = self.op_counts[op as usize].fetch_add(1, Ordering::Relaxed);
        ((count & 63) == 0).then(std::time::Instant::now)
    }

    /// 记录采样命中的 `DbOp` 微秒耗时到直方图.
    #[inline]
    pub fn finish_op_sample(&self, op: DbOp, start: Option<std::time::Instant>) {
        if let Some(t0) = start {
            self.op_durations[op as usize].record(t0.elapsed().as_micros() as u64);
        }
    }

    /// 原子读取当前全部计数器与直方图生成只读快照.
    pub fn snapshot(&self) -> StatsSnapshot {
        StatsSnapshot {
            op_counts: std::array::from_fn(|i| self.op_counts[i].load(Ordering::Relaxed)),
            op_durations: std::array::from_fn(|i| self.op_durations[i].snapshot()),
            block_cache_high_pri_hits: self.block_cache_high_pri_hits.load(Ordering::Relaxed),
            block_cache_high_pri_misses: self.block_cache_high_pri_misses.load(Ordering::Relaxed),
            block_cache_data_hits: self.block_cache_data_hits.load(Ordering::Relaxed),
            block_cache_data_misses: self.block_cache_data_misses.load(Ordering::Relaxed),
            block_cache_evictions: self.block_cache_evictions.load(Ordering::Relaxed),
            bloom_useful: self.bloom_useful.load(Ordering::Relaxed),
            bloom_false_positive: self.bloom_false_positive.load(Ordering::Relaxed),
            logical_write_bytes: self.logical_write_bytes.load(Ordering::Relaxed),
            wal_written_bytes: self.wal_written_bytes.load(Ordering::Relaxed),
            flush_written_bytes: self.flush_written_bytes.load(Ordering::Relaxed),
            compaction_read_bytes: self.compaction_read_bytes.load(Ordering::Relaxed),
            compaction_written_bytes: self.compaction_written_bytes.load(Ordering::Relaxed),
            tombstone_compactions: self.tombstone_compactions.load(Ordering::Relaxed),
            periodic_compactions: self.periodic_compactions.load(Ordering::Relaxed),
            trivial_moves: self.trivial_moves.load(Ordering::Relaxed),
            write_stall_counts: std::array::from_fn(|i| {
                self.write_stall_counts[i].load(Ordering::Relaxed)
            }),
            write_stall_durations: std::array::from_fn(|i| {
                self.write_stall_durations[i].snapshot()
            }),
            write_stall_delayed_bytes: self.write_stall_delayed_bytes.load(Ordering::Relaxed),
            write_stall_no_slowdown_rejects: self
                .write_stall_no_slowdown_rejects
                .load(Ordering::Relaxed),
            recovery_wal_replay_duration_us: self
                .recovery_wal_replay_duration_us
                .load(Ordering::Relaxed),
            recovery_wal_replayed_bytes: self.recovery_wal_replayed_bytes.load(Ordering::Relaxed),
            recovery_manifest_duration_us: self
                .recovery_manifest_duration_us
                .load(Ordering::Relaxed),
            flush_count: self.flush_count.load(Ordering::Relaxed),
            compaction_count: self.compaction_count.load(Ordering::Relaxed),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::thread;

    #[test]
    fn histogram_concurrent_recording_and_percentiles() {
        let hist = Arc::new(AtomicHistogram::default());
        let handles: Vec<_> = (0..8)
            .map(|_| {
                let h = Arc::clone(&hist);
                thread::spawn(move || {
                    for v in [0u64, 10, 50, 200, 1000, 500_000_000] {
                        h.record(v);
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }

        assert_eq!(hist.count(), 48);
        assert_eq!(hist.max(), 500_000_000);
        assert!(hist.percentile(50.0) >= 64);
        assert_eq!(hist.percentile(99.0), 500_000_000);

        let small = AtomicHistogram::default();
        small.record(26);
        let s = small.snapshot();
        assert!(s.percentile(50.0) <= 26);
        assert!(s.percentile(99.0) <= 26);
    }

    #[test]
    fn statistics_instances_are_isolated() {
        let s1 = Statistics::new();
        let s2 = Statistics::new();
        s1.op_counts[DbOp::Get as usize].fetch_add(5, Ordering::Relaxed);
        s1.write_stall_counts[WriteStallKind::L0Files as usize].fetch_add(2, Ordering::Relaxed);

        let snap1 = s1.snapshot();
        let snap2 = s2.snapshot();
        assert_eq!(snap1.op_counts[DbOp::Get as usize], 5);
        assert_eq!(
            snap1.write_stall_counts[WriteStallKind::L0Files as usize],
            2
        );
        assert_eq!(snap2.op_counts[DbOp::Get as usize], 0);
        assert_eq!(
            snap2.write_stall_counts[WriteStallKind::L0Files as usize],
            0
        );
    }

    #[test]
    fn sharded_statistics_concurrent_counts_exact() {
        let stats = Arc::new(Statistics::new());
        let handles: Vec<_> = (0..8)
            .map(|_| {
                let s = Arc::clone(&stats);
                thread::spawn(move || {
                    for _ in 0..1000 {
                        let _ = s.begin_op_sample(DbOp::Get);
                        s.block_cache_data_hits.fetch_add(1, Ordering::Relaxed);
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        let snap = stats.snapshot();
        assert_eq!(snap.op_counts[DbOp::Get as usize], 8000);
        assert_eq!(snap.block_cache_data_hits, 8000);
    }
}

//! 延迟直方图, 半可压缩载荷, 写/空间放大与 JSON/文本输出.

use std::path::Path;
use std::time::Duration;

use aidb::{DB, Statistics, StatsSnapshot};
use hdrhistogram::Histogram;
use rand::{Rng, SeedableRng};
use rand_chacha::ChaCha8Rng;
use serde::Serialize;

pub struct LatencyRecorder {
    hist: Histogram<u64>,
    sum_ns: u128,
}

impl LatencyRecorder {
    pub fn new() -> Self {
        let hist = Histogram::<u64>::new_with_bounds(1, 60_000_000_000, 3)
            .unwrap_or_else(|_| Histogram::<u64>::new(3).unwrap_or_else(|_| unreachable!()));
        Self { hist, sum_ns: 0 }
    }

    pub fn record_ns(&mut self, ns: u64) {
        let clamped = ns.clamp(1, 60_000_000_000);
        let _ = self.hist.record(clamped);
        self.sum_ns += u128::from(ns);
    }

    pub fn merge(&mut self, other: &Self) {
        let _ = self.hist.add(&other.hist);
        self.sum_ns += other.sum_ns;
    }

    pub fn count(&self) -> u64 {
        self.hist.len()
    }

    pub fn avg_us(&self) -> f64 {
        let c = self.count();
        if c == 0 {
            0.0
        } else {
            (self.sum_ns as f64 / c as f64) / 1000.0
        }
    }

    pub fn pct_us(&self, q: f64) -> f64 {
        if self.count() == 0 {
            0.0
        } else {
            self.hist.value_at_quantile(q) as f64 / 1000.0
        }
    }
}

pub fn format_key(idx: u64, key_size: usize) -> Vec<u8> {
    let mut buf = vec![b'0'; key_size.max(16)];
    let s = format!("k_{idx:014}");
    let len = s.len().min(buf.len());
    buf[..len].copy_from_slice(&s.as_bytes()[..len]);
    buf
}

pub struct ValuePool {
    data: Vec<u8>,
    value_size: usize,
}

impl ValuePool {
    pub fn new(seed: u64, value_size: usize, compression_ratio: f64) -> Self {
        if value_size == 0 {
            return Self {
                data: Vec::new(),
                value_size: 0,
            };
        }
        let pool_size = (1024 * 1024).max(value_size * 4);
        let ratio = compression_ratio.clamp(0.0, 1.0);
        let mut rng = ChaCha8Rng::seed_from_u64(seed);
        let mut data = Vec::with_capacity(pool_size + 100);
        while data.len() < pool_size {
            let mut piece = [b'A'; 100];
            if ratio > 0.0 {
                let raw = ((100.0 * ratio).round() as usize).clamp(1, 100);
                for b in &mut piece[..raw] {
                    *b = rng.random();
                }
                for idx in raw..100 {
                    piece[idx] = piece[idx % raw];
                }
            }
            data.extend_from_slice(&piece);
        }
        Self { data, value_size }
    }

    pub fn initial_cursor(&self, tid: usize) -> usize {
        if self.data.len() <= self.value_size {
            0
        } else {
            tid.wrapping_mul(131_071) % (self.data.len() - self.value_size)
        }
    }

    pub fn slice(&self, cursor: &mut usize) -> &[u8] {
        if self.value_size == 0 {
            return &[];
        }
        if *cursor + self.value_size > self.data.len() {
            *cursor = 0;
        }
        let out = &self.data[*cursor..*cursor + self.value_size];
        *cursor += self.value_size;
        out
    }
}

pub fn dir_size_bytes(dir: &Path) -> u64 {
    let mut total = 0u64;
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            total = total.saturating_add(dir_size_bytes(&path));
        } else if let Ok(meta) = entry.metadata() {
            total = total.saturating_add(meta.len());
        }
    }
    total
}

#[derive(Debug, Clone, Serialize)]
pub struct WorkloadSummary {
    pub name: String,
    pub ops: u64,
    pub elapsed_secs: f64,
    pub micros_per_op: f64,
    pub ops_per_sec: f64,
    pub mb_per_sec: f64,
    pub avg_us: f64,
    pub p50_us: f64,
    pub p75_us: f64,
    pub p95_us: f64,
    pub p99_us: f64,
    pub p999_us: f64,
    pub max_us: f64,
    pub write_amplification: Option<f64>,
    pub space_amplification: Option<f64>,
    pub cache_hit_rate: Option<f64>,
    pub note: String,
}

#[derive(Debug, Serialize)]
pub struct DbBenchReport {
    pub engine: String,
    pub alignment_notes: Vec<String>,
    pub workloads: Vec<WorkloadSummary>,
    pub stats_snapshot: StatsSummary,
}

#[derive(Debug, Serialize)]
pub struct StatsSummary {
    pub wal_written_bytes: u64,
    pub flush_written_bytes: u64,
    pub compaction_written_bytes: u64,
    pub block_cache_hits: u64,
    pub block_cache_misses: u64,
    pub flush_count: u64,
    pub compaction_count: u64,
    pub disk_bytes: u64,
}

impl StatsSummary {
    pub fn from_db(db: &DB, stats: &Statistics, dir: &Path) -> Self {
        let s = stats.snapshot();
        let sm = db.storage_metrics();
        let hits = s.block_cache_high_pri_hits + s.block_cache_data_hits;
        let misses = s.block_cache_high_pri_misses + s.block_cache_data_misses;
        Self {
            wal_written_bytes: s.wal_written_bytes,
            flush_written_bytes: s.flush_written_bytes,
            compaction_written_bytes: s.compaction_written_bytes,
            block_cache_hits: hits,
            block_cache_misses: misses,
            flush_count: sm.flush_count,
            compaction_count: sm.compaction_count,
            disk_bytes: dir_size_bytes(dir),
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub fn build_summary(
    name: &str,
    ops: u64,
    elapsed: Duration,
    logical_rw_bytes: u64,
    logical_write_bytes: u64,
    logical_dataset_bytes: u64,
    disk_bytes: u64,
    rec: &LatencyRecorder,
    before: &StatsSnapshot,
    after: &StatsSnapshot,
    note: String,
) -> WorkloadSummary {
    let secs = elapsed.as_secs_f64().max(1e-9);
    let ops_per_sec = ops as f64 / secs;
    let micros_per_op = (secs * 1_000_000.0) / ops.max(1) as f64;
    let mb_per_sec = (logical_rw_bytes as f64 / (1024.0 * 1024.0)) / secs;

    let total_written = after
        .wal_written_bytes
        .saturating_sub(before.wal_written_bytes)
        + after
            .flush_written_bytes
            .saturating_sub(before.flush_written_bytes)
        + after
            .compaction_written_bytes
            .saturating_sub(before.compaction_written_bytes);
    let wa = (logical_write_bytes > 0).then(|| total_written as f64 / logical_write_bytes as f64);
    let sa = (logical_dataset_bytes > 0 && disk_bytes > 0)
        .then(|| disk_bytes as f64 / logical_dataset_bytes as f64);

    let hits = (after.block_cache_high_pri_hits + after.block_cache_data_hits)
        .saturating_sub(before.block_cache_high_pri_hits + before.block_cache_data_hits);
    let misses = (after.block_cache_high_pri_misses + after.block_cache_data_misses)
        .saturating_sub(before.block_cache_high_pri_misses + before.block_cache_data_misses);
    let cache_hit_rate = (hits + misses > 0).then(|| hits as f64 / (hits + misses) as f64);

    WorkloadSummary {
        name: name.to_string(),
        ops,
        elapsed_secs: secs,
        micros_per_op,
        ops_per_sec,
        mb_per_sec,
        avg_us: rec.avg_us(),
        p50_us: rec.pct_us(0.50),
        p75_us: rec.pct_us(0.75),
        p95_us: rec.pct_us(0.95),
        p99_us: rec.pct_us(0.99),
        p999_us: rec.pct_us(0.999),
        max_us: rec.pct_us(1.0),
        write_amplification: wa,
        space_amplification: sa,
        cache_hit_rate,
        note,
    }
}

pub fn print_rocksdb_line(s: &WorkloadSummary, show_hist: bool) {
    println!(
        "{:<18} : {:8.3} micros/op {:9.0} ops/sec; {:6.1} MB/s{}",
        s.name,
        s.micros_per_op,
        s.ops_per_sec,
        s.mb_per_sec,
        if s.note.is_empty() {
            String::new()
        } else {
            format!(" ({})", s.note)
        }
    );
    if show_hist {
        println!(
            "Percentiles: P50: {:.2} P75: {:.2} P99: {:.2} P99.9: {:.2} P100: {:.2}",
            s.p50_us, s.p75_us, s.p99_us, s.p999_us, s.max_us
        );
    }
}

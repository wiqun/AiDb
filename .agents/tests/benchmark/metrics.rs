//! 基准指标采集 (`hdrhistogram` 尾延迟, 吞吐与 `BlockCache` 命中率差值).

use std::time::Duration;

use aidb_blackbox_tests::contract::EngineStatsSnapshot;
use hdrhistogram::Histogram;

/// 单次基准测量结果.
#[derive(Debug, Clone)]
pub struct BenchResult {
    pub scenario: String,
    pub engine: String,
    pub ops: u64,
    pub elapsed: Duration,
    pub total_bytes: u64,
    pub p50_us: f64,
    pub p99_us: f64,
    pub p999_us: f64,
    pub max_us: f64,
    pub cache_hit_rate: Option<f64>,
    pub data_hit_rate: Option<f64>,
    pub compaction_written_bytes: u64,
    pub extra_note: String,
}

impl BenchResult {
    pub fn qps(&self) -> f64 {
        let secs = self.elapsed.as_secs_f64();
        if secs <= 0.0 {
            0.0
        } else {
            self.ops as f64 / secs
        }
    }

    pub fn mb_per_sec(&self) -> f64 {
        let secs = self.elapsed.as_secs_f64();
        if secs <= 0.0 {
            0.0
        } else {
            (self.total_bytes as f64) / (1024.0 * 1024.0) / secs
        }
    }

    pub fn print_row(&self) {
        let hit = self
            .cache_hit_rate
            .map(|r| format!("{:.1}%", r * 100.0))
            .unwrap_or_else(|| "—".to_string());
        let data_hit = self
            .data_hit_rate
            .map(|r| format!("{:.1}%", r * 100.0))
            .unwrap_or_else(|| "—".to_string());
        let cmp_mb = self.compaction_written_bytes as f64 / (1024.0 * 1024.0);
        println!(
            "| {} | {} | {:.0} | {:.2} | {:.1} | {:.1} | {:.1} | {:.1} | {} | {} | cmp={:.1}MB {} |",
            self.scenario,
            self.engine,
            self.qps(),
            self.mb_per_sec(),
            self.p50_us,
            self.p99_us,
            self.p999_us,
            self.max_us,
            hit,
            data_hit,
            cmp_mb,
            self.extra_note
        );
    }
}

/// 纳秒级延迟直方图包装器 (1 ns .. 60 s, 3 位有效数字).
pub struct LatencyRecorder {
    hist: Histogram<u64>,
}

impl Default for LatencyRecorder {
    fn default() -> Self {
        Self::new()
    }
}

impl LatencyRecorder {
    pub fn new() -> Self {
        let hist = Histogram::<u64>::new_with_bounds(1, 60_000_000_000, 3)
            .expect("valid histogram bounds");
        Self { hist }
    }

    pub fn record_ns(&mut self, ns: u64) {
        let clamped = ns.clamp(1, 60_000_000_000);
        let _ = self.hist.record(clamped);
    }

    pub fn merge(&mut self, other: &Self) {
        let _ = self.hist.add(&other.hist);
    }

    pub fn quantiles_us(&self) -> (f64, f64, f64, f64) {
        if self.hist.is_empty() {
            return (0.0, 0.0, 0.0, 0.0);
        }
        (
            self.hist.value_at_quantile(0.50) as f64 / 1000.0,
            self.hist.value_at_quantile(0.99) as f64 / 1000.0,
            self.hist.value_at_quantile(0.999) as f64 / 1000.0,
            self.hist.max() as f64 / 1000.0,
        )
    }
}

#[allow(clippy::too_many_arguments)]
pub fn summarize_result(
    scenario: impl Into<String>,
    engine: impl Into<String>,
    ops: u64,
    elapsed: Duration,
    total_bytes: u64,
    rec: &LatencyRecorder,
    before: &EngineStatsSnapshot,
    after: &EngineStatsSnapshot,
    extra_note: impl Into<String>,
) -> BenchResult {
    let (p50_us, p99_us, p999_us, max_us) = rec.quantiles_us();
    let total_lookups = after
        .block_cache_hits
        .saturating_sub(before.block_cache_hits)
        + after
            .block_cache_misses
            .saturating_sub(before.block_cache_misses);
    let cache_hit_rate = (total_lookups > 0).then(|| after.total_hit_rate(before));
    let data_hit_rate = after.data_hit_rate(before);
    BenchResult {
        scenario: scenario.into(),
        engine: engine.into(),
        ops,
        elapsed,
        total_bytes,
        p50_us,
        p99_us,
        p999_us,
        max_us,
        cache_hit_rate,
        data_hit_rate,
        compaction_written_bytes: after
            .compaction_written_bytes
            .saturating_sub(before.compaction_written_bytes),
        extra_note: extra_note.into(),
    }
}

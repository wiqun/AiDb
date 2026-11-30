//! 基准指标采集 (`hdrhistogram` 尾延迟, 吞吐, `BlockCache` 命中率, `WA` / `SA` 与 Safe Rust 资源采集).

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use aidb_blackbox_tests::contract::EngineStatsSnapshot;
use hdrhistogram::Histogram;
use rand::{RngCore, SeedableRng};
use rand_chacha::ChaCha8Rng;

/// 栈上零堆分配构造 24B 固定格式键 (`bk_{i:021}`).
pub fn format_key(mut i: u64) -> [u8; 24] {
    let mut buf = [b'0'; 24];
    buf[0] = b'b';
    buf[1] = b'k';
    buf[2] = b'_';
    for pos in (3..24).rev() {
        buf[pos] = b'0' + (i % 10) as u8;
        i /= 10;
    }
    buf
}

/// 栈上零堆分配构造 9B 前台热点键 (`fg_{i:06}`).
pub fn format_fg_key(mut i: u64) -> [u8; 9] {
    let mut buf = [b'0'; 9];
    buf[0] = b'f';
    buf[1] = b'g';
    buf[2] = b'_';
    for pos in (3..9).rev() {
        buf[pos] = b'0' + (i % 10) as u8;
        i /= 10;
    }
    buf
}

/// 生成真实半可压缩载荷 (每 64B 块前 32B 为伪随机字节, 后 32B 为固定重复模板, LZ4 ~1.8x~2.5x).
pub fn make_compressible_value(seed: u64, len: usize) -> Vec<u8> {
    let mut rng = ChaCha8Rng::seed_from_u64(seed);
    let mut out = vec![0u8; len];
    let mut off = 0;
    while off < len {
        let rand_end = (off + 32).min(len);
        rng.fill_bytes(&mut out[off..rand_end]);
        let pat_start = rand_end;
        let pat_end = (off + 64).min(len);
        for (idx, b) in out[pat_start..pat_end].iter_mut().enumerate() {
            *b = b'A' + ((idx % 4) as u8);
        }
        off += 64;
    }
    out
}

/// 无前缀 `snake_case` 场景过滤匹配 (支持精确 ID 与组前缀).
pub fn matches_scenario(filter: Option<&str>, id: &str) -> bool {
    let Some(raw) = filter else {
        return true;
    };
    let pat = raw.trim().to_ascii_lowercase().replace('-', "_");
    if pat.is_empty() {
        return true;
    }
    id == pat || id.starts_with(&format!("{pat}_"))
}

/// 递归统计目录物理占用总字节数 (用于计算 `SpaceAmplification`).
pub fn dir_size_bytes(dir: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut total = 0u64;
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

/// 进程级 CPU 资源快照 (严守 `#![forbid(unsafe_code)]`).
#[derive(Debug, Clone, Copy, Default)]
pub struct ResourceSnapshot {
    pub cpu_secs: Option<f64>,
}

/// 采集当前进程累计 CPU 秒数 (Linux `/proc/self/stat`).
pub fn sample_resources() -> ResourceSnapshot {
    #[cfg(target_os = "linux")]
    {
        ResourceSnapshot {
            cpu_secs: read_linux_cpu_secs(),
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        ResourceSnapshot::default()
    }
}

#[cfg(target_os = "linux")]
fn read_linux_cpu_secs() -> Option<f64> {
    let stat = std::fs::read_to_string("/proc/self/stat").ok()?;
    let rparen = stat.rfind(')')?;
    let fields: Vec<&str> = stat[rparen + 1..].split_whitespace().collect();
    let utime: u64 = fields.get(11)?.parse().ok()?;
    let stime: u64 = fields.get(12)?.parse().ok()?;
    Some((utime + stime) as f64 / 100.0)
}

/// 单次基准测量结果.
#[derive(Debug, Clone)]
pub struct BenchResult {
    pub cli_id: String,
    pub display_name: String,
    pub compression_tag: String,
    pub show_comp_note: bool,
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
    pub write_amp: Option<f64>,
    pub space_amp: Option<f64>,
    pub cpu_us_per_op: Option<f64>,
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

    pub fn mb_per_sec(&self) -> Option<f64> {
        let secs = self.elapsed.as_secs_f64();
        if secs <= 0.0 || self.total_bytes == 0 {
            None
        } else {
            Some((self.total_bytes as f64) / (1024.0 * 1024.0) / secs)
        }
    }

    pub fn print_row(&self) {
        let fmt_pct = |v: Option<f64>| {
            v.map(|r| format!("{:.1}%", r * 100.0))
                .unwrap_or_else(|| "—".to_string())
        };
        let fmt_amp = |v: Option<f64>| {
            v.map(|r| format!("{r:.2}x"))
                .unwrap_or_else(|| "—".to_string())
        };
        let mb_s = self
            .mb_per_sec()
            .map(|m| format!("{m:.2}"))
            .unwrap_or_else(|| "—".to_string());
        let mut notes = vec![format!("`{}`", self.cli_id)];
        if self.show_comp_note || self.compression_tag != "lz4" {
            notes.push(format!("comp={}", self.compression_tag));
        }
        if !self.extra_note.is_empty() {
            notes.push(self.extra_note.clone());
        }
        if let Some(cpu) = self.cpu_us_per_op {
            notes.push(format!("cpu={cpu:.1}us/op"));
        }
        println!(
            "| {} | `{}` | {:.0} | {} | {:.1} | {:.1} | {:.1} | {:.1} | {} | {} | {} | {} | {} |",
            self.display_name,
            self.engine,
            self.qps(),
            mb_s,
            self.p50_us,
            self.p99_us,
            self.p999_us,
            self.max_us,
            fmt_pct(self.cache_hit_rate),
            fmt_pct(self.data_hit_rate),
            fmt_amp(self.write_amp),
            fmt_amp(self.space_amp),
            notes.join(", ")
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

/// 附加放大与资源观测上下文.
pub struct BenchExtra {
    pub cli_id: &'static str,
    pub display_name: &'static str,
    pub compression_tag: &'static str,
    pub show_comp_note: bool,
    pub logical_write_bytes: u64,
    pub logical_dataset_bytes: u64,
    pub disk_bytes: u64,
    pub res_before: ResourceSnapshot,
    pub res_after: ResourceSnapshot,
    pub extra_note: String,
}

#[allow(clippy::too_many_arguments)]
pub fn summarize_result(
    engine: impl Into<String>,
    ops: u64,
    elapsed: Duration,
    total_bytes: u64,
    rec: &LatencyRecorder,
    before: &EngineStatsSnapshot,
    after: &EngineStatsSnapshot,
    extra: BenchExtra,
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
    let write_amp = (extra.logical_write_bytes > 0)
        .then(|| after.total_written_bytes(before) as f64 / extra.logical_write_bytes as f64);
    let space_amp = (extra.logical_dataset_bytes > 0 && extra.disk_bytes > 0)
        .then(|| extra.disk_bytes as f64 / extra.logical_dataset_bytes as f64);
    let cpu_us_per_op = match (extra.res_before.cpu_secs, extra.res_after.cpu_secs) {
        (Some(b), Some(a)) if ops > 0 && a >= b => Some((a - b) * 1_000_000.0 / ops as f64),
        _ => None,
    };
    BenchResult {
        cli_id: extra.cli_id.to_string(),
        display_name: extra.display_name.to_string(),
        compression_tag: extra.compression_tag.to_string(),
        show_comp_note: extra.show_comp_note,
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
        write_amp,
        space_amp,
        cpu_us_per_op,
        extra_note: extra.extra_note,
    }
}

/// 从多轮结果中按同 `(cli_id, compression_tag, engine)` 挑选 `QPS` 中位数轮次, 消除单轮调度抖动.
pub fn select_median_round(rounds: &[Vec<BenchResult>]) -> Vec<BenchResult> {
    if rounds.is_empty() {
        return Vec::new();
    }
    if rounds.len() == 1 {
        return rounds[0].clone();
    }
    let mut order: Vec<(String, String, String)> = Vec::new();
    let mut buckets: BTreeMap<(String, String, String), Vec<BenchResult>> = BTreeMap::new();
    for round in rounds {
        for r in round {
            let key = (
                r.cli_id.clone(),
                r.compression_tag.clone(),
                r.engine.clone(),
            );
            if !buckets.contains_key(&key) {
                order.push(key.clone());
            }
            buckets.entry(key).or_default().push(r.clone());
        }
    }
    let mut out = Vec::with_capacity(order.len());
    for key in order {
        if let Some(mut list) = buckets.remove(&key) {
            list.sort_by(|a, b| a.qps().total_cmp(&b.qps()));
            out.push(list[list.len() / 2].clone());
        }
    }
    out
}

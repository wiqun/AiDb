//! CLI 参数解析与 RocksDB 对齐配置映射 (`DbOptions`, `ColumnFamilyOptions`).

use std::path::PathBuf;
use std::sync::Arc;

use aidb::{
    BlockCache, BlockCacheConfig, ColumnFamilyDescriptor, ColumnFamilyOptions, CompressionType, DB,
    DBSharedResources, DbOptions, Statistics,
};

#[derive(Clone, Debug)]
pub struct BenchConfig {
    pub benchmarks: Vec<String>,
    pub db_path: PathBuf,
    pub use_existing_db: bool,
    pub num: u64,
    pub reads: Option<u64>,
    pub duration_secs: u64,
    pub threads: usize,
    pub batch_size: usize,
    pub key_size: usize,
    pub value_size: usize,
    pub compression: CompressionType,
    pub compression_ratio: f64,
    pub cache_size: usize,
    pub write_buffer_size: usize,
    pub max_write_buffer_number: usize,
    pub block_size: usize,
    pub bloom_bits: i32,
    pub level0_compaction_trigger: usize,
    pub target_file_size_base: u64,
    pub level_compaction_dynamic_level_bytes: bool,
    pub max_background_flushes: usize,
    pub max_background_compactions: usize,
    pub sync: bool,
    pub disable_wal: bool,
    pub histogram: bool,
    pub statistics: bool,
    pub seed: u64,
    pub readwritepercent: u32,
    pub seek_nexts: usize,
    pub report_json: Option<PathBuf>,
}

impl Default for BenchConfig {
    fn default() -> Self {
        Self {
            benchmarks: vec!["fillseq".to_string(), "readrandom".to_string()],
            db_path: PathBuf::from("/tmp/aidb_db_bench"),
            use_existing_db: false,
            num: 100_000,
            reads: None,
            duration_secs: 0,
            threads: 1,
            batch_size: 1,
            key_size: 16,
            value_size: 100,
            compression: CompressionType::Lz4,
            compression_ratio: 0.5,
            cache_size: 16 * 1024 * 1024,
            write_buffer_size: 64 * 1024 * 1024,
            max_write_buffer_number: 4,
            block_size: 4 * 1024,
            bloom_bits: 10,
            level0_compaction_trigger: 4,
            target_file_size_base: 64 * 1024 * 1024,
            level_compaction_dynamic_level_bytes: true,
            max_background_flushes: 2,
            max_background_compactions: 4,
            sync: false,
            disable_wal: false,
            histogram: false,
            statistics: false,
            seed: 0xA1DB_2026,
            readwritepercent: 80,
            seek_nexts: 20,
            report_json: None,
        }
    }
}

pub fn bloom_bits_to_fp_rate(bits: i32) -> f64 {
    if bits <= 0 {
        return 0.0;
    }
    // 近似换算: p ≈ 2^(-ln(2) * bits) ≈ 2^(-0.693147 * bits)
    2.0_f64
        .powf(-std::f64::consts::LN_2 * f64::from(bits))
        .clamp(1e-6, 0.5)
}

fn parse_compression(val: &str) -> Result<CompressionType, String> {
    match val.to_ascii_lowercase().as_str() {
        "none" | "false" => Ok(CompressionType::None),
        "lz4" => Ok(CompressionType::Lz4),
        "snappy" => Ok(CompressionType::Snappy),
        "zstd" => Ok(CompressionType::Zstd),
        other => Err(format!("不支持的 compression_type: {other}")),
    }
}

fn parse_bool(val: &str) -> Result<bool, String> {
    match val.to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" => Ok(true),
        "false" | "0" | "no" => Ok(false),
        other => Err(format!("无效布尔值: {other}")),
    }
}

fn apply_kv_flag(cfg: &mut BenchConfig, key: &str, val: &str) -> Result<(), String> {
    match key {
        "benchmarks" => {
            cfg.benchmarks = val
                .split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect();
        }
        "db" => cfg.db_path = PathBuf::from(val),
        "use_existing_db" => cfg.use_existing_db = parse_bool(val)?,
        "num" => cfg.num = val.parse().map_err(|e| format!("num: {e}"))?,
        "reads" => cfg.reads = Some(val.parse().map_err(|e| format!("reads: {e}"))?),
        "duration" => cfg.duration_secs = val.parse().map_err(|e| format!("duration: {e}"))?,
        "threads" => {
            cfg.threads = val
                .parse::<usize>()
                .map_err(|e| format!("threads: {e}"))?
                .max(1)
        }
        "batch_size" => {
            cfg.batch_size = val
                .parse::<usize>()
                .map_err(|e| format!("batch_size: {e}"))?
                .max(1)
        }
        "key_size" => {
            cfg.key_size = val
                .parse::<usize>()
                .map_err(|e| format!("key_size: {e}"))?
                .max(8)
        }
        "value_size" => cfg.value_size = val.parse().map_err(|e| format!("value_size: {e}"))?,
        "compression_type" => cfg.compression = parse_compression(val)?,
        "compression_ratio" => {
            cfg.compression_ratio = val
                .parse::<f64>()
                .map_err(|e| format!("compression_ratio: {e}"))?
                .clamp(0.0, 1.0)
        }
        "cache_size" => cfg.cache_size = val.parse().map_err(|e| format!("cache_size: {e}"))?,
        "write_buffer_size" => {
            cfg.write_buffer_size = val.parse().map_err(|e| format!("write_buffer_size: {e}"))?
        }
        "max_write_buffer_number" => {
            cfg.max_write_buffer_number = val
                .parse()
                .map_err(|e| format!("max_write_buffer_number: {e}"))?
        }
        "block_size" => cfg.block_size = val.parse().map_err(|e| format!("block_size: {e}"))?,
        "bloom_bits" => cfg.bloom_bits = val.parse().map_err(|e| format!("bloom_bits: {e}"))?,
        "level0_file_num_compaction_trigger" => {
            cfg.level0_compaction_trigger = val.parse().map_err(|e| format!("l0_trigger: {e}"))?
        }
        "target_file_size_base" => {
            cfg.target_file_size_base = val
                .parse()
                .map_err(|e| format!("target_file_size_base: {e}"))?
        }
        "level_compaction_dynamic_level_bytes" => {
            cfg.level_compaction_dynamic_level_bytes = parse_bool(val)?
        }
        "max_background_flushes" => {
            cfg.max_background_flushes = val
                .parse::<usize>()
                .map_err(|e| format!("max_bg_flushes: {e}"))?
                .max(1)
        }
        "max_background_compactions" => {
            cfg.max_background_compactions = val
                .parse::<usize>()
                .map_err(|e| format!("max_bg_comp: {e}"))?
                .max(1)
        }
        "max_background_jobs" => {
            let jobs: usize = val
                .parse::<usize>()
                .map_err(|e| format!("max_bg_jobs: {e}"))?
                .max(2);
            cfg.max_background_flushes = if jobs >= 4 {
                (jobs / 3).max(2).min(jobs - 1)
            } else {
                1
            };
            cfg.max_background_compactions = (jobs - cfg.max_background_flushes).max(1);
        }
        "sync" => cfg.sync = parse_bool(val)?,
        "disable_wal" => cfg.disable_wal = parse_bool(val)?,
        "histogram" => cfg.histogram = parse_bool(val)?,
        "statistics" => cfg.statistics = parse_bool(val)?,
        "seed" => cfg.seed = val.parse().map_err(|e| format!("seed: {e}"))?,
        "readwritepercent" => {
            cfg.readwritepercent = val
                .parse::<u32>()
                .map_err(|e| format!("readwritepercent: {e}"))?
                .min(100)
        }
        "seek_nexts" => {
            cfg.seek_nexts = val
                .parse::<usize>()
                .map_err(|e| format!("seek_nexts: {e}"))?
                .max(1)
        }
        "report_json" => cfg.report_json = Some(PathBuf::from(val)),
        other => return Err(format!("未知参数: --{other}")),
    }
    Ok(())
}

pub fn parse_args<I: IntoIterator<Item = String>>(args: I) -> Result<BenchConfig, String> {
    let mut cfg = BenchConfig::default();
    let mut iter = args.into_iter().skip(1);
    while let Some(arg) = iter.next() {
        let Some(body) = arg.strip_prefix("--") else {
            return Err(format!("参数必须以 -- 开头: {arg}"));
        };
        if let Some((k, v)) = body.split_once('=') {
            apply_kv_flag(&mut cfg, k, v)?;
        } else if matches!(
            body,
            "use_existing_db"
                | "sync"
                | "disable_wal"
                | "histogram"
                | "statistics"
                | "level_compaction_dynamic_level_bytes"
        ) {
            apply_kv_flag(&mut cfg, body, "true")?;
        } else {
            let val = iter.next().ok_or_else(|| format!("参数 --{body} 缺少值"))?;
            apply_kv_flag(&mut cfg, body, &val)?;
        }
    }
    Ok(cfg)
}

pub fn open_bench_db(cfg: &BenchConfig) -> Result<(DB, Arc<Statistics>), String> {
    let stats = Arc::new(Statistics::new());
    let db_opts = DbOptions {
        create_if_missing: true,
        error_if_exists: false,
        use_wal: !cfg.disable_wal,
        max_background_flushes: cfg.max_background_flushes,
        max_background_compactions: cfg.max_background_compactions,
        statistics: Some(Arc::clone(&stats)),
        ..DbOptions::default()
    };
    let cf_opts = ColumnFamilyOptions {
        write_buffer_size: cfg.write_buffer_size,
        max_write_buffer_number: cfg.max_write_buffer_number,
        block_size: cfg.block_size,
        compression: cfg.compression,
        bloom_false_positive_rate: bloom_bits_to_fp_rate(cfg.bloom_bits),
        level0_compaction_trigger: cfg.level0_compaction_trigger,
        target_file_size_base: cfg.target_file_size_base,
        level_compaction_dynamic_level_bytes: cfg.level_compaction_dynamic_level_bytes,
        ..ColumnFamilyOptions::default()
    };
    let bc = if cfg.cache_size > 0 {
        Some(
            BlockCache::new(
                BlockCacheConfig {
                    capacity: cfg.cache_size,
                    ..BlockCacheConfig::default()
                },
                Some(Arc::clone(&stats)),
            )
            .map_err(|e| format!("BlockCache 初始化失败: {e}"))?,
        )
    } else {
        None
    };
    let res = DBSharedResources {
        block_cache: bc,
        table_cache: None,
        write_buffer_manager: None,
    };
    let desc = ColumnFamilyDescriptor::new("default", cf_opts);
    let db = DB::open_cf_with_resources(&cfg.db_path, db_opts, vec![desc], res)
        .map_err(|e| format!("打开 DB 失败: {e}"))?;
    Ok((db, stats))
}

pub fn alignment_notes(cfg: &BenchConfig) -> Vec<String> {
    let fp = bloom_bits_to_fp_rate(cfg.bloom_bits);
    let mut notes = vec![
        format!(
            "bloom_bits={} -> bloom_false_positive_rate={fp:.5}",
            cfg.bloom_bits
        ),
        "buffered I/O only (PosixFs forbid unsafe O_DIRECT)".to_string(),
        format!(
            "background_threads: flushes={}, compactions={}",
            cfg.max_background_flushes, cfg.max_background_compactions
        ),
        format!(
            "dynamic_level_bytes={}",
            cfg.level_compaction_dynamic_level_bytes
        ),
        "block_cache=sharded_3list_lru".to_string(),
    ];
    if cfg!(target_os = "macos") && cfg.sync {
        notes.push("macOS sync=true uses F_FULLFSYNC via std::fs::File::sync_data".to_string());
    }
    notes
}

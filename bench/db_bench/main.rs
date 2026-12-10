#![forbid(unsafe_code)]
//! `AiDb` 对标 RocksDB 官方 `db_bench` 的原生执行器 (`--benchmarks=...`).

mod metrics;
mod options;
mod workloads_biz;
mod workloads_std;

use std::sync::Arc;

use metrics::{DbBenchReport, StatsSummary, WorkloadSummary, print_rocksdb_line};
use options::{alignment_notes, open_bench_db, parse_args};

fn run_single_benchmark(
    name: &str,
    db: &Arc<aidb::DB>,
    stats: &aidb::Statistics,
    cfg: &options::BenchConfig,
) -> Result<Option<WorkloadSummary>, String> {
    let summary = match name {
        "fillseq" => Some(workloads_std::run_write_workload(
            db,
            stats,
            cfg,
            "fillseq",
            false,
            cfg.batch_size,
        )),
        "fillrandom" => Some(workloads_std::run_write_workload(
            db,
            stats,
            cfg,
            "fillrandom",
            true,
            cfg.batch_size,
        )),
        "fillbatch" => Some(workloads_std::run_write_workload(
            db,
            stats,
            cfg,
            "fillbatch",
            false,
            1000,
        )),
        "overwrite" => Some(workloads_std::run_write_workload(
            db,
            stats,
            cfg,
            "overwrite",
            true,
            1,
        )),
        "readrandom" => Some(workloads_std::run_read_workload(
            db,
            stats,
            cfg,
            "readrandom",
            false,
        )),
        "readmissing" => Some(workloads_std::run_read_workload(
            db,
            stats,
            cfg,
            "readmissing",
            true,
        )),
        "seekrandom" => Some(workloads_std::run_seek_random(db, stats, cfg)),
        "readwhilewriting" => Some(workloads_std::run_read_while_writing(db, stats, cfg)),
        "readrandomwriterandom" => Some(workloads_std::run_readrandom_writerandom(db, stats, cfg)),
        "readtocache" => Some(workloads_std::run_read_to_cache(db, stats, cfg)),
        "scanhotget" => Some(workloads_biz::run_scan_hotget(db, stats, cfg)),
        "tombstonescan" => Some(workloads_biz::run_tombstone_scan(db, stats, cfg)),
        "hotmerge" => Some(workloads_biz::run_hot_merge(cfg)?),
        "bulkingest" => Some(workloads_biz::run_bulk_ingest(db, stats, cfg)?),
        "flush" => {
            db.flush().map_err(|e| format!("flush 失败: {e}"))?;
            None
        }
        "compact" => {
            db.compact_range(None, None)
                .map_err(|e| format!("compact 失败: {e}"))?;
            None
        }
        "stats" => {
            let snap = StatsSummary::from_db(db, stats, &cfg.db_path);
            println!(
                "STATISTICS: wal={}B flush={}B compact={}B cache_hits={} cache_misses={} disk={}B",
                snap.wal_written_bytes,
                snap.flush_written_bytes,
                snap.compaction_written_bytes,
                snap.block_cache_hits,
                snap.block_cache_misses,
                snap.disk_bytes
            );
            None
        }
        other => return Err(format!("不支持的 benchmark 名称: {other}")),
    };
    Ok(summary)
}

fn execute() -> Result<(), String> {
    let cfg = parse_args(std::env::args())?;
    if !cfg.use_existing_db && cfg.db_path.exists() {
        std::fs::remove_dir_all(&cfg.db_path).map_err(|e| format!("清理旧 db 失败: {e}"))?;
    }
    std::fs::create_dir_all(&cfg.db_path).map_err(|e| format!("创建 db 目录失败: {e}"))?;

    let (db_raw, stats) = open_bench_db(&cfg)?;
    let db = Arc::new(db_raw);
    let notes = alignment_notes(&cfg);
    println!(
        "AiDb db_bench: db={} num={} threads={}",
        cfg.db_path.display(),
        cfg.num,
        cfg.threads
    );
    for note in &notes {
        println!("Alignment: {note}");
    }

    let mut results = Vec::new();
    for name in &cfg.benchmarks {
        if let Some(item) = run_single_benchmark(name, &db, &stats, &cfg)? {
            print_rocksdb_line(&item, cfg.histogram);
            results.push(item);
        }
    }

    let stats_summary = StatsSummary::from_db(&db, &stats, &cfg.db_path);
    if cfg.statistics {
        println!(
            "STATISTICS: wal={}B flush={}B compact={}B cache_hits={} cache_misses={} flushes={} compactions={} disk={}B",
            stats_summary.wal_written_bytes,
            stats_summary.flush_written_bytes,
            stats_summary.compaction_written_bytes,
            stats_summary.block_cache_hits,
            stats_summary.block_cache_misses,
            stats_summary.flush_count,
            stats_summary.compaction_count,
            stats_summary.disk_bytes,
        );
    }

    if let Some(json_path) = &cfg.report_json {
        if let Some(parent) = json_path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("创建 json 父目录失败: {e}"))?;
        }
        let report = DbBenchReport {
            engine: "aidb".to_string(),
            alignment_notes: notes,
            workloads: results,
            stats_snapshot: stats_summary,
        };
        let payload = serde_json::to_string_pretty(&report)
            .map_err(|e| format!("序列化 report_json 失败: {e}"))?;
        std::fs::write(json_path, payload).map_err(|e| format!("写入 report_json 失败: {e}"))?;
    }
    Ok(())
}

fn main() {
    if let Err(err) = execute() {
        eprintln!("db_bench error: {err}");
        std::process::exit(1);
    }
}

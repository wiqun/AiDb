//! RocksDB 对齐通用基准 (`fillseq`, `fillrandom`, `fillbatch`, `overwrite`, `readrandom`, `readmissing`, `seekrandom`, `readwhilewriting`, `readrandomwriterandom`).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use aidb::{DB, ReadOptions, Statistics, WriteBatch, WriteOptions};
use rand::{Rng, SeedableRng};
use rand_chacha::ChaCha8Rng;

use crate::metrics::{
    LatencyRecorder, ValuePool, WorkloadSummary, build_summary, dir_size_bytes, format_key,
};
use crate::options::BenchConfig;

fn run_timed_or_counted<F>(
    ops_limit: u64,
    duration_secs: u64,
    tid: usize,
    mut step: F,
) -> (LatencyRecorder, u64)
where
    F: FnMut(u64) -> u64,
{
    let mut rec = LatencyRecorder::new();
    let deadline = (duration_secs > 0).then(|| Instant::now() + Duration::from_secs(duration_secs));
    let mut done = 0u64;
    let mut seq = tid as u64;
    loop {
        if let Some(dl) = deadline {
            if Instant::now() >= dl {
                break;
            }
        } else if done >= ops_limit {
            break;
        }
        let t0 = Instant::now();
        let count = step(seq);
        rec.record_ns(t0.elapsed().as_nanos() as u64);
        done += count;
        seq += 1;
    }
    (rec, done)
}

fn spawn_workers<F>(threads: usize, f: F) -> (LatencyRecorder, u64, Duration)
where
    F: Fn(usize) -> (LatencyRecorder, u64) + Send + Sync + 'static,
{
    let f = Arc::new(f);
    let start = Instant::now();
    let handles: Vec<_> = (0..threads)
        .map(|tid| {
            let fc = Arc::clone(&f);
            std::thread::spawn(move || fc(tid))
        })
        .collect();
    let mut total_rec = LatencyRecorder::new();
    let mut total_ops = 0u64;
    for h in handles {
        if let Ok((r, ops)) = h.join() {
            total_rec.merge(&r);
            total_ops += ops;
        }
    }
    (total_rec, total_ops, start.elapsed())
}

pub fn run_write_workload(
    db: &Arc<DB>,
    stats: &Statistics,
    cfg: &BenchConfig,
    name: &str,
    random_keys: bool,
    batch_size: usize,
) -> WorkloadSummary {
    let wo = WriteOptions {
        sync: cfg.sync,
        disable_wal: cfg.disable_wal,
        ..Default::default()
    };
    let pool = Arc::new(ValuePool::new(
        cfg.seed ^ 0x5752,
        cfg.value_size,
        cfg.compression_ratio,
    ));
    let per_thread = cfg.num.max(1);
    let errors = Arc::new(AtomicU64::new(0));
    let (db_c, cfg_c, err_c, pool_c) = (
        Arc::clone(db),
        cfg.clone(),
        Arc::clone(&errors),
        Arc::clone(&pool),
    );
    let before = stats.snapshot();

    let (rec, ops, elapsed) = spawn_workers(cfg.threads, move |tid| {
        let mut rng = ChaCha8Rng::seed_from_u64(cfg_c.seed ^ ((tid as u64 + 1) * 0x9E37));
        let mut cursor = 0u64;
        let mut val_cursor = pool_c.initial_cursor(tid);
        run_timed_or_counted(per_thread, cfg_c.duration_secs, tid, |_| {
            if batch_size == 1 {
                let idx = if random_keys {
                    rng.random_range(0..cfg_c.num.max(1))
                } else {
                    let cur = cursor;
                    cursor = cursor.wrapping_add(1);
                    cur
                };
                if db_c
                    .put(
                        &wo,
                        &format_key(idx, cfg_c.key_size),
                        pool_c.slice(&mut val_cursor),
                    )
                    .is_err()
                {
                    err_c.fetch_add(1, Ordering::Relaxed);
                }
                return 1;
            }
            let mut wb = WriteBatch::with_capacity(batch_size);
            for _ in 0..batch_size {
                let idx = if random_keys {
                    rng.random_range(0..cfg_c.num.max(1))
                } else {
                    let cur = cursor;
                    cursor = cursor.wrapping_add(1);
                    cur
                };
                wb.put(
                    &format_key(idx, cfg_c.key_size),
                    pool_c.slice(&mut val_cursor),
                );
            }
            if db_c.write(&wo, wb).is_err() {
                err_c.fetch_add(1, Ordering::Relaxed);
            }
            batch_size as u64
        })
    });

    let after = stats.snapshot();
    let kv_bytes = ops * (cfg.key_size + cfg.value_size) as u64;
    let errs = errors.load(Ordering::Relaxed);
    let mut note = format!(
        "threads={} batch={batch_size} sync={}",
        cfg.threads, cfg.sync
    );
    if errs > 0 {
        note.push_str(&format!(" errors={errs}"));
    }
    build_summary(
        name,
        ops,
        elapsed,
        kv_bytes,
        kv_bytes,
        cfg.num * (cfg.key_size + cfg.value_size) as u64,
        dir_size_bytes(&cfg.db_path),
        &rec,
        &before,
        &after,
        note,
    )
}

pub fn run_read_workload(
    db: &Arc<DB>,
    stats: &Statistics,
    cfg: &BenchConfig,
    name: &str,
    missing: bool,
) -> WorkloadSummary {
    let ro = ReadOptions::default();
    let per_thread = cfg.reads.unwrap_or(cfg.num).max(1);
    let errors = Arc::new(AtomicU64::new(0));
    let (db_c, cfg_c, err_c) = (Arc::clone(db), cfg.clone(), Arc::clone(&errors));
    let base = if missing {
        cfg.num.saturating_add(1_000_000)
    } else {
        0
    };
    let before = stats.snapshot();

    let (rec, ops, elapsed) = spawn_workers(cfg.threads, move |tid| {
        let mut rng = ChaCha8Rng::seed_from_u64(cfg_c.seed ^ 0x5244 ^ ((tid as u64 + 1) * 0x9E37));
        run_timed_or_counted(per_thread, cfg_c.duration_secs, tid, |_| {
            let idx = base + rng.random_range(0..cfg_c.num.max(1));
            if db_c.get(&ro, &format_key(idx, cfg_c.key_size)).is_err() {
                err_c.fetch_add(1, Ordering::Relaxed);
            }
            1
        })
    });

    let after = stats.snapshot();
    let rw_bytes = if missing {
        ops * cfg.key_size as u64
    } else {
        ops * (cfg.key_size + cfg.value_size) as u64
    };
    let errs = errors.load(Ordering::Relaxed);
    let mut note = format!("threads={}", cfg.threads);
    if errs > 0 {
        note.push_str(&format!(" errors={errs}"));
    }
    build_summary(
        name,
        ops,
        elapsed,
        rw_bytes,
        0,
        cfg.num * (cfg.key_size + cfg.value_size) as u64,
        dir_size_bytes(&cfg.db_path),
        &rec,
        &before,
        &after,
        note,
    )
}

pub fn run_seek_random(db: &Arc<DB>, stats: &Statistics, cfg: &BenchConfig) -> WorkloadSummary {
    let ro = ReadOptions::default();
    let per_thread = cfg.reads.unwrap_or(cfg.num).max(1);
    let (db_c, cfg_c) = (Arc::clone(db), cfg.clone());
    let before = stats.snapshot();

    let (rec, ops, elapsed) = spawn_workers(cfg.threads, move |tid| {
        let mut rng = ChaCha8Rng::seed_from_u64(cfg_c.seed ^ 0x534B ^ ((tid as u64 + 1) * 0x9E37));
        run_timed_or_counted(per_thread, cfg_c.duration_secs, tid, |_| {
            let idx = rng.random_range(0..cfg_c.num.max(1));
            if let Ok(mut it) = db_c.iter(ro.clone()) {
                it.seek(&format_key(idx, cfg_c.key_size));
                for _ in 0..cfg_c.seek_nexts {
                    if !it.valid() {
                        break;
                    }
                    it.next();
                }
            }
            1
        })
    });

    let after = stats.snapshot();
    let rw_bytes = ops * (cfg.seek_nexts as u64) * (cfg.key_size + cfg.value_size) as u64;
    build_summary(
        "seekrandom",
        ops,
        elapsed,
        rw_bytes,
        0,
        cfg.num * (cfg.key_size + cfg.value_size) as u64,
        dir_size_bytes(&cfg.db_path),
        &rec,
        &before,
        &after,
        format!("threads={} nexts={}", cfg.threads, cfg.seek_nexts),
    )
}

pub fn run_read_while_writing(
    db: &Arc<DB>,
    stats: &Statistics,
    cfg: &BenchConfig,
) -> WorkloadSummary {
    let stop = Arc::new(AtomicBool::new(false));
    let bg_writes = Arc::new(AtomicU64::new(0));
    let (db_w, stop_w, bg_c, cfg_w) = (
        Arc::clone(db),
        Arc::clone(&stop),
        Arc::clone(&bg_writes),
        cfg.clone(),
    );
    let writer = std::thread::spawn(move || {
        let wo = WriteOptions {
            sync: cfg_w.sync,
            disable_wal: cfg_w.disable_wal,
            ..Default::default()
        };
        let pool = ValuePool::new(cfg_w.seed ^ 0xAA, cfg_w.value_size, cfg_w.compression_ratio);
        let mut val_cursor = pool.initial_cursor(0);
        let mut rng = ChaCha8Rng::seed_from_u64(cfg_w.seed ^ 0x7777);
        while !stop_w.load(Ordering::Relaxed) {
            let idx = rng.random_range(0..cfg_w.num.max(1));
            let _ = db_w.put(
                &wo,
                &format_key(idx, cfg_w.key_size),
                pool.slice(&mut val_cursor),
            );
            bg_c.fetch_add(1, Ordering::Relaxed);
        }
    });

    let dur = cfg.duration_secs.max(1);
    let mut read_cfg = cfg.clone();
    read_cfg.duration_secs = dur;
    let mut res = run_read_workload(db, stats, &read_cfg, "readwhilewriting", false);
    stop.store(true, Ordering::Relaxed);
    let _ = writer.join();
    res.note = format!(
        "threads={} bg_writes={}",
        cfg.threads,
        bg_writes.load(Ordering::Relaxed)
    );
    res
}

pub fn run_readrandom_writerandom(
    db: &Arc<DB>,
    stats: &Statistics,
    cfg: &BenchConfig,
) -> WorkloadSummary {
    let wo = WriteOptions {
        sync: cfg.sync,
        disable_wal: cfg.disable_wal,
        ..Default::default()
    };
    let ro = ReadOptions::default();
    let pool = Arc::new(ValuePool::new(
        cfg.seed ^ 0xBB,
        cfg.value_size,
        cfg.compression_ratio,
    ));
    let per_thread = cfg.reads.unwrap_or(cfg.num).max(1);
    let write_cnt = Arc::new(AtomicU64::new(0));
    let (db_c, cfg_c, wc, pool_c) = (
        Arc::clone(db),
        cfg.clone(),
        Arc::clone(&write_cnt),
        Arc::clone(&pool),
    );
    let before = stats.snapshot();

    let (rec, ops, elapsed) = spawn_workers(cfg.threads, move |tid| {
        let mut rng = ChaCha8Rng::seed_from_u64(cfg_c.seed ^ 0x4D58 ^ ((tid as u64 + 1) * 0x9E37));
        let mut val_cursor = pool_c.initial_cursor(tid);
        run_timed_or_counted(per_thread, cfg_c.duration_secs, tid, |_| {
            let idx = rng.random_range(0..cfg_c.num.max(1));
            let k = format_key(idx, cfg_c.key_size);
            if rng.random_range(0..100) < cfg_c.readwritepercent {
                let _ = db_c.get(&ro, &k);
            } else {
                let _ = db_c.put(&wo, &k, pool_c.slice(&mut val_cursor));
                wc.fetch_add(1, Ordering::Relaxed);
            }
            1
        })
    });

    let after = stats.snapshot();
    let kv = (cfg.key_size + cfg.value_size) as u64;
    let w_ops = write_cnt.load(Ordering::Relaxed);
    build_summary(
        "readrandomwriterandom",
        ops,
        elapsed,
        ops * kv,
        w_ops * kv,
        cfg.num * kv,
        dir_size_bytes(&cfg.db_path),
        &rec,
        &before,
        &after,
        format!("threads={} read_pct={}%", cfg.threads, cfg.readwritepercent),
    )
}

pub fn run_read_to_cache(db: &Arc<DB>, stats: &Statistics, cfg: &BenchConfig) -> WorkloadSummary {
    let ro = ReadOptions {
        fill_cache: true,
        ..Default::default()
    };
    let limit = cfg.num.max(1);
    let before = stats.snapshot();
    let mut rec = LatencyRecorder::new();
    let start = Instant::now();
    let mut ops = 0u64;
    if let Ok(mut it) = db.iter(ro) {
        it.seek_to_first();
        while ops < limit && it.valid() {
            let t0 = Instant::now();
            it.next();
            rec.record_ns(t0.elapsed().as_nanos() as u64);
            ops += 1;
        }
    }
    let elapsed = start.elapsed();
    let after = stats.snapshot();
    let kv = (cfg.key_size + cfg.value_size) as u64;
    build_summary(
        "readtocache",
        ops,
        elapsed,
        ops * kv,
        0,
        cfg.num * kv,
        dir_size_bytes(&cfg.db_path),
        &rec,
        &before,
        &after,
        "threads=1 warmup".to_string(),
    )
}

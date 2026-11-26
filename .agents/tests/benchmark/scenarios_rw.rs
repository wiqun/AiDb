//! 基准场景 1~3: 写入/Group Commit, 热冷缺失点查, 混合大块扫描+热点点查.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use aidb_blackbox_tests::contract::{
    ContractReadOptions, ContractWriteBatch, ContractWriteOptions, EngineConfig, KvEngine,
    KvIterator,
};
use rand::{Rng, SeedableRng};
use rand_chacha::ChaCha8Rng;
use tempfile::TempDir;

use crate::metrics::{BenchResult, LatencyRecorder, summarize_result};

pub fn bench_cfg() -> EngineConfig {
    EngineConfig::for_benchmark()
}

fn make_key(i: u64) -> Vec<u8> {
    format!("bk_{i:021}").into_bytes()
}

fn run_single_writer<E: KvEngine>(
    name: &str,
    ops: u64,
    random_keys: bool,
    sync: bool,
) -> BenchResult {
    let dir = TempDir::new().expect("tempdir");
    let db = E::open(dir.path(), &bench_cfg()).expect("open");
    let wo = ContractWriteOptions {
        sync,
        ..Default::default()
    };
    let val = vec![0x42u8; 256];
    let mut rng = ChaCha8Rng::seed_from_u64(0x1111);

    // 预热
    for i in 0..500u64 {
        db.put(&wo, &make_key(i), &val).expect("warmup");
    }

    let before = db.stats_snapshot();
    let mut rec = LatencyRecorder::new();
    let start = Instant::now();
    for i in 0..ops {
        let idx = if random_keys {
            rng.random_range(0..ops)
        } else {
            i
        };
        let k = make_key(idx);
        let t0 = Instant::now();
        db.put(&wo, &k, &val).expect("put");
        rec.record_ns(t0.elapsed().as_nanos() as u64);
    }
    let elapsed = start.elapsed();
    let after = db.stats_snapshot();
    summarize_result(
        name,
        E::ENGINE_NAME,
        ops,
        elapsed,
        ops * (24 + 256),
        &rec,
        &before,
        &after,
        format!("sync={sync}"),
    )
}

fn run_group_commit_batch<E: KvEngine>(
    name: &str,
    threads: usize,
    batches_per_thread: u64,
    ops_per_batch: usize,
    sync: bool,
) -> BenchResult {
    let dir = TempDir::new().expect("tempdir");
    let db = Arc::new(E::open(dir.path(), &bench_cfg()).expect("open"));
    let val = vec![0x55u8; 256];
    let wo = ContractWriteOptions {
        sync,
        ..Default::default()
    };

    for i in 0..200u64 {
        db.put(&wo, &make_key(i), &val).expect("warmup");
    }

    let before = db.stats_snapshot();
    let start = Instant::now();
    let mut handles = Vec::with_capacity(threads);
    for tid in 0..threads {
        let db_c = Arc::clone(&db);
        let v = val.clone();
        handles.push(std::thread::spawn(move || {
            let mut rec = LatencyRecorder::new();
            let mut rng = ChaCha8Rng::seed_from_u64(0x2000 + tid as u64);
            for _ in 0..batches_per_thread {
                let mut wb = ContractWriteBatch::with_capacity(ops_per_batch);
                for _ in 0..ops_per_batch {
                    let k = make_key(rng.random_range(0..100_000));
                    wb.put(&k, &v);
                }
                let t0 = Instant::now();
                db_c.write(&wo, wb).expect("batch write");
                rec.record_ns(t0.elapsed().as_nanos() as u64);
            }
            rec
        }));
    }

    let mut total_rec = LatencyRecorder::new();
    for h in handles {
        total_rec.merge(&h.join().expect("join"));
    }
    let elapsed = start.elapsed();
    let after = db.stats_snapshot();
    let total_batches = threads as u64 * batches_per_thread;
    let total_ops = total_batches * ops_per_batch as u64;
    summarize_result(
        name,
        E::ENGINE_NAME,
        total_batches,
        elapsed,
        total_ops * (24 + 256),
        &total_rec,
        &before,
        &after,
        format!("{threads}t x {ops_per_batch}ops sync={sync}"),
    )
}

pub fn run_scenario_1<E: KvEngine>(quick: bool) -> Vec<BenchResult> {
    let seq_ops = if quick { 8_000 } else { 40_000 };
    let gc_batches = if quick { 400 } else { 2_000 };
    let sync_batches = if quick { 60 } else { 250 };
    vec![
        run_single_writer::<E>("S1-seq-put", seq_ops, false, false),
        run_single_writer::<E>("S1-rand-put", seq_ops, true, false),
        run_group_commit_batch::<E>("S1-gc-batch-nosync", 8, gc_batches, 8, false),
        run_group_commit_batch::<E>("S1-gc-batch-sync", 8, sync_batches, 8, true),
    ]
}

fn preload_kv<E: KvEngine>(db: &E, count: u64, val_len: usize) {
    let wo = ContractWriteOptions::default();
    let val = vec![0x7Au8; val_len];
    let mut wb = ContractWriteBatch::with_capacity(256);
    for i in 0..count {
        wb.put(&make_key(i), &val);
        if wb.len() >= 256 {
            db.write(&wo, std::mem::take(&mut wb)).expect("preload");
        }
    }
    if !wb.is_empty() {
        db.write(&wo, wb).expect("preload tail");
    }
    db.flush().expect("flush");
    db.compact_range(None, None).expect("compact");
}

fn run_point_read_mode<E: KvEngine>(
    db: &Arc<E>,
    name: &str,
    total_keys: u64,
    hot_keys: u64,
    miss: bool,
    queries_per_thread: u64,
) -> BenchResult {
    let threads = 4usize;
    let ro = ContractReadOptions::default();

    // 预热热点块
    for i in 0..hot_keys.min(500) {
        let _ = db.get(&ro, &make_key(i)).expect("warmup get");
    }

    let before = db.stats_snapshot();
    let start = Instant::now();
    let mut handles = Vec::with_capacity(threads);
    for tid in 0..threads {
        let db_c = Arc::clone(db);
        let ro_c = ro.clone();
        handles.push(std::thread::spawn(move || {
            let mut rec = LatencyRecorder::new();
            let mut rng = ChaCha8Rng::seed_from_u64(0x3000 + tid as u64);
            for _ in 0..queries_per_thread {
                let idx = if miss {
                    total_keys + rng.random_range(1..=total_keys)
                } else if hot_keys > 0 {
                    rng.random_range(0..hot_keys)
                } else {
                    rng.random_range(0..total_keys)
                };
                let k = make_key(idx);
                let t0 = Instant::now();
                let _ = db_c.get(&ro_c, &k).expect("get");
                rec.record_ns(t0.elapsed().as_nanos() as u64);
            }
            rec
        }));
    }

    let mut total_rec = LatencyRecorder::new();
    for h in handles {
        total_rec.merge(&h.join().expect("join"));
    }
    let elapsed = start.elapsed();
    let after = db.stats_snapshot();
    let ops = threads as u64 * queries_per_thread;
    summarize_result(
        name,
        E::ENGINE_NAME,
        ops,
        elapsed,
        ops * 512,
        &total_rec,
        &before,
        &after,
        format!("{threads}t"),
    )
}

pub fn run_scenario_2<E: KvEngine>(quick: bool) -> Vec<BenchResult> {
    let total_keys = if quick { 16_000 } else { 80_000 };
    let queries = if quick { 6_000 } else { 30_000 };
    let dir = TempDir::new().expect("tempdir");
    let db = Arc::new(E::open(dir.path(), &bench_cfg()).expect("open"));
    preload_kv(&*db, total_keys, 512);

    vec![
        run_point_read_mode(
            &db,
            "S2-hot-get-1pct",
            total_keys,
            total_keys / 100,
            false,
            queries,
        ),
        run_point_read_mode(&db, "S2-cold-get", total_keys, 0, false, queries),
        run_point_read_mode(&db, "S2-miss-bloom", total_keys, 0, true, queries),
    ]
}

pub fn run_scenario_3<E: KvEngine>(quick: bool) -> Vec<BenchResult> {
    let total_keys = if quick { 800 } else { 4_000 };
    let hot_keys = (total_keys / 20).max(16);
    let queries_per_thread = if quick { 3_000 } else { 15_000 };

    let dir = TempDir::new().expect("tempdir");
    let db = Arc::new(E::open(dir.path(), &bench_cfg()).expect("open"));
    preload_kv(&*db, total_keys, 16 * 1024);

    let ro = ContractReadOptions::default();
    for i in 0..hot_keys {
        let _ = db.get(&ro, &make_key(i)).expect("warmup hot");
    }

    let stop = Arc::new(AtomicBool::new(false));
    let db_scan = Arc::clone(&db);
    let stop_scan = Arc::clone(&stop);
    let scanner = std::thread::spawn(move || {
        let scan_ro = ContractReadOptions {
            fill_cache: true,
            ..Default::default()
        };
        let mut scans = 0u64;
        while !stop_scan.load(Ordering::Relaxed) {
            let mut it = db_scan.iter(&scan_ro).expect("scan iter");
            it.seek_to_first();
            while it.valid() && !stop_scan.load(Ordering::Relaxed) {
                it.next();
            }
            scans += 1;
        }
        scans
    });

    // 给予扫描线程少量预热时间开始制造缓存压力
    std::thread::sleep(Duration::from_millis(50));
    let before = db.stats_snapshot();
    let start = Instant::now();
    let threads = 4usize;
    let mut handles = Vec::with_capacity(threads);
    for tid in 0..threads {
        let db_c = Arc::clone(&db);
        let ro_c = ro.clone();
        handles.push(std::thread::spawn(move || {
            let mut rec = LatencyRecorder::new();
            let mut rng = ChaCha8Rng::seed_from_u64(0x4000 + tid as u64);
            for _ in 0..queries_per_thread {
                let idx = rng.random_range(0..hot_keys);
                let t0 = Instant::now();
                let _ = db_c.get(&ro_c, &make_key(idx)).expect("hot get");
                rec.record_ns(t0.elapsed().as_nanos() as u64);
            }
            rec
        }));
    }

    let mut total_rec = LatencyRecorder::new();
    for h in handles {
        total_rec.merge(&h.join().expect("join"));
    }
    let elapsed = start.elapsed();
    let after = db.stats_snapshot();
    stop.store(true, Ordering::Relaxed);
    let scans = scanner.join().expect("scanner join");
    let ops = threads as u64 * queries_per_thread;

    vec![summarize_result(
        "S3-mixed-scan-hotget",
        E::ENGINE_NAME,
        ops,
        elapsed,
        ops * 16 * 1024,
        &total_rec,
        &before,
        &after,
        format!("bg_scans={scans}"),
    )]
}

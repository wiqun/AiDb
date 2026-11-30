//! 通用标准基准 (`generic`): 涵盖基础读写/批写, 边写边读, 稳态覆写与 YCSB-A/E 标准负载.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use aidb_blackbox_tests::contract::{
    ContractCompression, ContractReadOptions, ContractWriteBatch, ContractWriteOptions,
    EngineConfig, KvEngine, KvIterator,
};
use rand::{Rng, SeedableRng};
use rand_chacha::ChaCha8Rng;
use tempfile::TempDir;

use crate::metrics::{
    BenchExtra, BenchResult, LatencyRecorder, dir_size_bytes, format_key, make_compressible_value,
    matches_scenario, sample_resources, summarize_result,
};
use crate::{BenchProfile, BenchRunCfg};

pub fn bench_cfg(compression: ContractCompression) -> EngineConfig {
    let mut cfg = EngineConfig::for_benchmark();
    cfg.compression = compression;
    cfg
}

fn timed_secs(profile: BenchProfile) -> u64 {
    match profile {
        BenchProfile::Quick => 2,
        BenchProfile::Dev => 5,
        BenchProfile::Full => 15,
    }
}

/// 纯 Safe Rust Zipfian 热点分布采样器 (Gray et al. 1994).
struct ZipfSampler {
    n: u64,
    theta: f64,
    alpha: f64,
    zetan: f64,
    eta: f64,
}

impl ZipfSampler {
    fn new(n: u64, theta: f64) -> Self {
        let n = n.max(2);
        let (zetan, zeta2) = (Self::zeta(n, theta), Self::zeta(2, theta));
        let alpha = 1.0 / (1.0 - theta);
        let eta = (1.0 - (2.0 / n as f64).powf(1.0 - theta)) / (1.0 - zeta2 / zetan);
        Self {
            n,
            theta,
            alpha,
            zetan,
            eta,
        }
    }

    fn zeta(n: u64, theta: f64) -> f64 {
        let samples = n.min(2000);
        let step = (n as f64 / samples as f64).max(1.0);
        let mut sum = 0.0;
        for i in 1..=samples {
            let k = ((i as f64 - 0.5) * step).max(1.0);
            sum += (1.0 / k).powf(theta);
        }
        sum * step
    }

    fn next(&self, rng: &mut ChaCha8Rng) -> u64 {
        let u: f64 = rng.random();
        let uz = u * self.zetan;
        if uz < 1.0 {
            return 0;
        }
        if uz < 1.0 + 0.5_f64.powf(self.theta) {
            return 1;
        }
        let idx = (self.n as f64 * (self.eta * u - self.eta + 1.0).powf(self.alpha)) as u64;
        idx.min(self.n - 1)
    }
}

pub fn preload_dataset<E: KvEngine>(db: &E, count: u64, val_len: usize, compact: bool) {
    let wo = ContractWriteOptions::default();
    let val = make_compressible_value(0x5052_454C, val_len);
    let mut wb = ContractWriteBatch::with_capacity(256);
    for i in 0..count {
        wb.put(&format_key(i), &val);
        if wb.len() >= 256 {
            db.write(&wo, std::mem::take(&mut wb)).expect("preload");
        }
    }
    if !wb.is_empty() {
        db.write(&wo, wb).expect("preload tail");
    }
    db.flush().expect("flush");
    if compact {
        db.compact_range(None, None).expect("compact");
    }
}

fn run_single_writer<E: KvEngine>(
    run_cfg: &BenchRunCfg,
    cli_id: &'static str,
    display_name: &'static str,
    ops: u64,
    rand_k: bool,
    sync: bool,
) -> BenchResult {
    let dir = TempDir::new().expect("tempdir");
    let db = E::open(dir.path(), &bench_cfg(run_cfg.compression)).expect("open");
    let wo = ContractWriteOptions {
        sync,
        ..Default::default()
    };
    let val = make_compressible_value(0x5752_4954, 256);
    let mut rng = ChaCha8Rng::seed_from_u64(0x1111);
    for i in 0..500u64 {
        db.put(&wo, &format_key(i), &val).expect("warmup");
    }
    let (res_before, before) = (sample_resources(), db.stats_snapshot());
    let (mut rec, start) = (LatencyRecorder::new(), Instant::now());
    for i in 0..ops {
        let k = format_key(if rand_k { rng.random_range(0..ops) } else { i });
        let t0 = Instant::now();
        db.put(&wo, &k, &val).expect("put");
        rec.record_ns(t0.elapsed().as_nanos() as u64);
    }
    let elapsed = start.elapsed();
    let (after, res_after) = (db.stats_snapshot(), sample_resources());
    let bytes = ops * 280;
    let extra = BenchExtra {
        cli_id,
        display_name,
        compression_tag: run_cfg.comp_tag,
        show_comp_note: run_cfg.show_comp_note,
        logical_write_bytes: bytes,
        logical_dataset_bytes: bytes,
        disk_bytes: dir_size_bytes(dir.path()),
        res_before,
        res_after,
        extra_note: format!("sync={sync}"),
    };
    summarize_result(
        E::ENGINE_NAME,
        ops,
        elapsed,
        bytes,
        &rec,
        &before,
        &after,
        extra,
    )
}

fn batch_writer_worker<E: KvEngine>(
    db: Arc<E>,
    tid: usize,
    batches: u64,
    ops_per_batch: usize,
    sync: bool,
) -> LatencyRecorder {
    let wo = ContractWriteOptions {
        sync,
        ..Default::default()
    };
    let val = make_compressible_value(0x4743_0000 + tid as u64, 256);
    let mut rec = LatencyRecorder::new();
    let mut rng = ChaCha8Rng::seed_from_u64(0x2000 + tid as u64);
    for _ in 0..batches {
        let mut wb = ContractWriteBatch::with_capacity(ops_per_batch);
        for _ in 0..ops_per_batch {
            wb.put(&format_key(rng.random_range(0..100_000)), &val);
        }
        let t0 = Instant::now();
        db.write(&wo, wb).expect("batch write");
        rec.record_ns(t0.elapsed().as_nanos() as u64);
    }
    rec
}

fn run_group_commit_batch<E: KvEngine>(
    run_cfg: &BenchRunCfg,
    cli_id: &'static str,
    display_name: &'static str,
    batches: u64,
    sync: bool,
) -> BenchResult {
    let (threads, ops_per_batch) = (8usize, 8usize);
    let dir = TempDir::new().expect("tempdir");
    let db = Arc::new(E::open(dir.path(), &bench_cfg(run_cfg.compression)).expect("open"));
    let wo = ContractWriteOptions {
        sync,
        ..Default::default()
    };
    let warm_val = make_compressible_value(0x5741_524D, 256);
    for i in 0..200u64 {
        db.put(&wo, &format_key(i), &warm_val).expect("warmup");
    }
    let (res_before, before, start) = (sample_resources(), db.stats_snapshot(), Instant::now());
    let handles: Vec<_> = (0..threads)
        .map(|tid| {
            let db_c = Arc::clone(&db);
            std::thread::spawn(move || batch_writer_worker(db_c, tid, batches, ops_per_batch, sync))
        })
        .collect();
    let mut total_rec = LatencyRecorder::new();
    for h in handles {
        total_rec.merge(&h.join().expect("join"));
    }
    let elapsed = start.elapsed();
    let (after, res_after) = (db.stats_snapshot(), sample_resources());
    let total_batches = threads as u64 * batches;
    let total_bytes = total_batches * ops_per_batch as u64 * 280;
    let extra = BenchExtra {
        cli_id,
        display_name,
        compression_tag: run_cfg.comp_tag,
        show_comp_note: run_cfg.show_comp_note,
        logical_write_bytes: total_bytes,
        logical_dataset_bytes: total_bytes,
        disk_bytes: dir_size_bytes(dir.path()),
        res_before,
        res_after,
        extra_note: format!("{threads}t x {ops_per_batch}ops sync={sync}"),
    };
    summarize_result(
        E::ENGINE_NAME,
        total_batches,
        elapsed,
        total_bytes,
        &total_rec,
        &before,
        &after,
        extra,
    )
}

/// `write`: 顺序写, 随机写与 8 线程组提交写入基准.
pub fn run_write_bench<E: KvEngine>(
    run_cfg: &BenchRunCfg,
    scenario: Option<&str>,
) -> Vec<BenchResult> {
    let quick = run_cfg.profile == BenchProfile::Quick;
    let (seq_ops, gc_batches, sync_batches) = if quick {
        (8_000, 400, 60)
    } else {
        (40_000, 2_000, 250)
    };
    let mut out = Vec::new();
    if matches_scenario(scenario, "write_seq") {
        out.push(run_single_writer::<E>(
            run_cfg,
            "write_seq",
            "[PG] 单线程顺序写",
            seq_ops,
            false,
            false,
        ));
    }
    if matches_scenario(scenario, "write_rand") {
        out.push(run_single_writer::<E>(
            run_cfg,
            "write_rand",
            "[PG] 单线程随机写",
            seq_ops,
            true,
            false,
        ));
    }
    if matches_scenario(scenario, "write_batch_nosync") {
        out.push(run_group_commit_batch::<E>(
            run_cfg,
            "write_batch_nosync",
            "[PG] 并发组提交写 (异步)",
            gc_batches,
            false,
        ));
    }
    if matches_scenario(scenario, "write_batch_sync") {
        out.push(run_group_commit_batch::<E>(
            run_cfg,
            "write_batch_sync",
            "[PG] 并发组提交写 (强同步)",
            sync_batches,
            true,
        ));
    }
    out
}

fn point_read_worker<E: KvEngine>(
    db: Arc<E>,
    tid: usize,
    total_keys: u64,
    hot_keys: u64,
    miss: bool,
    queries: u64,
) -> LatencyRecorder {
    let ro = ContractReadOptions::default();
    let mut rec = LatencyRecorder::new();
    let mut rng = ChaCha8Rng::seed_from_u64(0x3000 + tid as u64);
    for _ in 0..queries {
        let idx = if miss {
            total_keys + rng.random_range(1..=total_keys)
        } else if hot_keys > 0 {
            rng.random_range(0..hot_keys)
        } else {
            rng.random_range(0..total_keys)
        };
        let k = format_key(idx);
        let t0 = Instant::now();
        let _ = db.get(&ro, &k).expect("get");
        rec.record_ns(t0.elapsed().as_nanos() as u64);
    }
    rec
}

fn run_point_read_mode<E: KvEngine>(
    db: &Arc<E>,
    run_cfg: &BenchRunCfg,
    meta: (&'static str, &'static str),
    total_keys: u64,
    hot_keys: u64,
    miss: bool,
    queries_per_t: u64,
) -> BenchResult {
    let (cli_id, display_name) = meta;
    let ro = ContractReadOptions::default();
    for i in 0..hot_keys.min(500) {
        let _ = db.get(&ro, &format_key(i)).expect("warmup get");
    }
    let (res_before, before, start) = (sample_resources(), db.stats_snapshot(), Instant::now());
    let handles: Vec<_> = (0..4)
        .map(|tid| {
            let db_c = Arc::clone(db);
            std::thread::spawn(move || {
                point_read_worker(db_c, tid, total_keys, hot_keys, miss, queries_per_t)
            })
        })
        .collect();
    let mut total_rec = LatencyRecorder::new();
    for h in handles {
        total_rec.merge(&h.join().expect("join"));
    }
    let elapsed = start.elapsed();
    let (after, res_after) = (db.stats_snapshot(), sample_resources());
    let ops = 4 * queries_per_t;
    let total_bytes = if miss { 0 } else { ops * 512 };
    let extra = BenchExtra {
        cli_id,
        display_name,
        compression_tag: run_cfg.comp_tag,
        show_comp_note: run_cfg.show_comp_note,
        logical_write_bytes: 0,
        logical_dataset_bytes: 0,
        disk_bytes: 0,
        res_before,
        res_after,
        extra_note: "4t".to_string(),
    };
    summarize_result(
        E::ENGINE_NAME,
        ops,
        elapsed,
        total_bytes,
        &total_rec,
        &before,
        &after,
        extra,
    )
}

/// `read`: 1% 热点点查, 全库冷键点查与 100% 缺失键 Bloom 过滤基准.
pub fn run_read_bench<E: KvEngine>(
    run_cfg: &BenchRunCfg,
    scenario: Option<&str>,
) -> Vec<BenchResult> {
    let cases = [
        ("read_hot_1pct", "[PG] 1% 热点并发点查", true, false),
        ("read_cold", "[PG] 全库冷键随机点查", false, false),
        ("read_miss_bloom", "[PG] 缺失键 Bloom 过滤点查", false, true),
    ];
    if !cases
        .iter()
        .any(|(id, _, _, _)| matches_scenario(scenario, id))
    {
        return Vec::new();
    }
    let quick = run_cfg.profile == BenchProfile::Quick;
    let (total_keys, queries) = if quick {
        (16_000, 6_000)
    } else {
        (80_000, 30_000)
    };
    let dir = TempDir::new().expect("tempdir");
    let db = Arc::new(E::open(dir.path(), &bench_cfg(run_cfg.compression)).expect("open"));
    preload_dataset(&*db, total_keys, 512, true);
    cases
        .into_iter()
        .filter(|(id, _, _, _)| matches_scenario(scenario, id))
        .map(|(id, disp, is_hot, is_miss)| {
            let hot = if is_hot { total_keys / 100 } else { 0 };
            run_point_read_mode(&db, run_cfg, (id, disp), total_keys, hot, is_miss, queries)
        })
        .collect()
}

fn zipf_read_worker<E: KvEngine>(
    db: Arc<E>,
    stop: Arc<AtomicBool>,
    ops_cnt: Arc<AtomicU64>,
    tid: usize,
    total_keys: u64,
    dur: Duration,
) -> LatencyRecorder {
    let ro = ContractReadOptions::default();
    let zipf = ZipfSampler::new(total_keys, 0.99);
    let mut rng = ChaCha8Rng::seed_from_u64(0xA200 + tid as u64);
    let mut rec = LatencyRecorder::new();
    let (start, mut n) = (Instant::now(), 0u64);
    while !stop.load(Ordering::Relaxed) && start.elapsed() < dur {
        let k = format_key(zipf.next(&mut rng));
        let t0 = Instant::now();
        let _ = db.get(&ro, &k).expect("get");
        rec.record_ns(t0.elapsed().as_nanos() as u64);
        n += 1;
    }
    ops_cnt.fetch_add(n, Ordering::Relaxed);
    rec
}

fn spawn_bg_writer<E: KvEngine>(
    db: Arc<E>,
    stop: Arc<AtomicBool>,
    w_cnt: Arc<AtomicU64>,
    total_keys: u64,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let (wo, val) = (
            ContractWriteOptions::default(),
            make_compressible_value(0x5257_5700, 512),
        );
        let mut rng = ChaCha8Rng::seed_from_u64(0xA100);
        while !stop.load(Ordering::Relaxed) {
            db.put(&wo, &format_key(rng.random_range(0..total_keys)), &val)
                .expect("bg put");
            w_cnt.fetch_add(1, Ordering::Relaxed);
        }
    })
}

/// `read_while_writing`: 1 持续随机写线程 + 4 Zipfian 读线程同步采样.
pub fn run_read_while_writing<E: KvEngine>(
    run_cfg: &BenchRunCfg,
    _s: Option<&str>,
) -> Vec<BenchResult> {
    let total_keys = if run_cfg.profile == BenchProfile::Quick {
        16_000u64
    } else {
        100_000u64
    };
    let dur = Duration::from_secs(timed_secs(run_cfg.profile));
    let dir = TempDir::new().expect("tempdir");
    let db = Arc::new(E::open(dir.path(), &bench_cfg(run_cfg.compression)).expect("open"));
    preload_dataset(&*db, total_keys, 512, true);
    let (stop, bg_writes) = (
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicU64::new(0)),
    );
    let writer = spawn_bg_writer(
        Arc::clone(&db),
        Arc::clone(&stop),
        Arc::clone(&bg_writes),
        total_keys,
    );
    std::thread::sleep(Duration::from_millis(50));
    let (res_before, before, w_before) = (
        sample_resources(),
        db.stats_snapshot(),
        bg_writes.load(Ordering::Relaxed),
    );
    let (total_ops, start) = (Arc::new(AtomicU64::new(0)), Instant::now());
    let handles: Vec<_> = (0..4)
        .map(|tid| {
            let (db_c, stop_c, ops_c) =
                (Arc::clone(&db), Arc::clone(&stop), Arc::clone(&total_ops));
            std::thread::spawn(move || zipf_read_worker(db_c, stop_c, ops_c, tid, total_keys, dur))
        })
        .collect();
    let mut total_rec = LatencyRecorder::new();
    for h in handles {
        total_rec.merge(&h.join().expect("join"));
    }
    let elapsed = start.elapsed();
    stop.store(true, Ordering::Relaxed);
    writer.join().expect("writer join");
    let (after, res_after) = (db.stats_snapshot(), sample_resources());
    let (ops, w_total) = (
        total_ops.load(Ordering::Relaxed),
        bg_writes.load(Ordering::Relaxed).saturating_sub(w_before),
    );
    let extra = BenchExtra {
        cli_id: "read_while_writing",
        display_name: "[PG] 边写边读 Zipfian 并发",
        compression_tag: run_cfg.comp_tag,
        show_comp_note: run_cfg.show_comp_note,
        logical_write_bytes: w_total * 536,
        logical_dataset_bytes: total_keys * 536,
        disk_bytes: dir_size_bytes(dir.path()),
        res_before,
        res_after,
        extra_note: format!(
            "4t-read + 1t-write({:.0}/s)",
            w_total as f64 / elapsed.as_secs_f64().max(1e-6)
        ),
    };
    vec![summarize_result(
        E::ENGINE_NAME,
        ops,
        elapsed,
        ops * 536,
        &total_rec,
        &before,
        &after,
        extra,
    )]
}

/// `overwrite_steady`: 固定键空间 4x 总量随机覆写, 测量多层压实稳态 WA/SA.
pub fn run_overwrite_steady<E: KvEngine>(
    run_cfg: &BenchRunCfg,
    _s: Option<&str>,
) -> Vec<BenchResult> {
    let quick = run_cfg.profile == BenchProfile::Quick;
    let (key_space, ops_per_t) = if quick {
        (12_000u64, 8_000u64)
    } else {
        (64_000u64, 64_000u64)
    };
    let dir = TempDir::new().expect("tempdir");
    let db = Arc::new(E::open(dir.path(), &bench_cfg(run_cfg.compression)).expect("open"));
    preload_dataset(&*db, key_space, 1024, false);
    let (res_before, before, start) = (sample_resources(), db.stats_snapshot(), Instant::now());
    let handles: Vec<_> = (0..4)
        .map(|tid| {
            let db_c = Arc::clone(&db);
            std::thread::spawn(move || {
                let (wo, val) = (
                    ContractWriteOptions::default(),
                    make_compressible_value(0x4F56_0000 + tid as u64, 1024),
                );
                let mut rng = ChaCha8Rng::seed_from_u64(0xB100 + tid as u64);
                let mut rec = LatencyRecorder::new();
                for _ in 0..ops_per_t {
                    let k = format_key(rng.random_range(0..key_space));
                    let t0 = Instant::now();
                    db_c.put(&wo, &k, &val).expect("overwrite");
                    rec.record_ns(t0.elapsed().as_nanos() as u64);
                }
                rec
            })
        })
        .collect();
    let mut total_rec = LatencyRecorder::new();
    for h in handles {
        total_rec.merge(&h.join().expect("join"));
    }
    let elapsed = start.elapsed();
    let (after, res_after) = (db.stats_snapshot(), sample_resources());
    let total_ops = 4 * ops_per_t;
    let extra = BenchExtra {
        cli_id: "overwrite_steady",
        display_name: "[PG] 4x 稳态随机覆写压实",
        compression_tag: run_cfg.comp_tag,
        show_comp_note: run_cfg.show_comp_note,
        logical_write_bytes: total_ops * 1048,
        logical_dataset_bytes: key_space * 1048,
        disk_bytes: dir_size_bytes(dir.path()),
        res_before,
        res_after,
        extra_note: "4t x 4x-overwrite".to_string(),
    };
    vec![summarize_result(
        E::ENGINE_NAME,
        total_ops,
        elapsed,
        total_ops * 1048,
        &total_rec,
        &before,
        &after,
        extra,
    )]
}

fn ycsb_a_worker<E: KvEngine>(
    db: Arc<E>,
    ops_cnt: Arc<AtomicU64>,
    w_cnt: Arc<AtomicU64>,
    tid: usize,
    total_keys: u64,
    dur: Duration,
) -> LatencyRecorder {
    let (ro, wo) = (
        ContractReadOptions::default(),
        ContractWriteOptions::default(),
    );
    let val = make_compressible_value(0x5941_0000 + tid as u64, 512);
    let zipf = ZipfSampler::new(total_keys, 0.99);
    let mut rng = ChaCha8Rng::seed_from_u64(0xC100 + tid as u64);
    let (mut rec, start, mut n, mut w) = (LatencyRecorder::new(), Instant::now(), 0u64, 0u64);
    while start.elapsed() < dur {
        let k = format_key(zipf.next(&mut rng));
        let t0 = Instant::now();
        if rng.random_bool(0.5) {
            db.put(&wo, &k, &val).expect("put");
            w += 1;
        } else {
            let _ = db.get(&ro, &k).expect("get");
        }
        rec.record_ns(t0.elapsed().as_nanos() as u64);
        n += 1;
    }
    ops_cnt.fetch_add(n, Ordering::Relaxed);
    w_cnt.fetch_add(w, Ordering::Relaxed);
    rec
}

/// `ycsb_a_mixed`: YCSB Workload A (Zipfian 50% 读 / 50% 更新).
pub fn run_ycsb_a_mixed<E: KvEngine>(run_cfg: &BenchRunCfg, _s: Option<&str>) -> Vec<BenchResult> {
    let total_keys = if run_cfg.profile == BenchProfile::Quick {
        16_000u64
    } else {
        100_000u64
    };
    let dur = Duration::from_secs(timed_secs(run_cfg.profile));
    let dir = TempDir::new().expect("tempdir");
    let db = Arc::new(E::open(dir.path(), &bench_cfg(run_cfg.compression)).expect("open"));
    preload_dataset(&*db, total_keys, 512, true);
    let (res_before, before) = (sample_resources(), db.stats_snapshot());
    let (total_ops, total_writes, start) = (
        Arc::new(AtomicU64::new(0)),
        Arc::new(AtomicU64::new(0)),
        Instant::now(),
    );
    let handles: Vec<_> = (0..4)
        .map(|tid| {
            let (db_c, ops_c, w_c) = (
                Arc::clone(&db),
                Arc::clone(&total_ops),
                Arc::clone(&total_writes),
            );
            std::thread::spawn(move || ycsb_a_worker(db_c, ops_c, w_c, tid, total_keys, dur))
        })
        .collect();
    let mut total_rec = LatencyRecorder::new();
    for h in handles {
        total_rec.merge(&h.join().expect("join"));
    }
    let elapsed = start.elapsed();
    let (after, res_after) = (db.stats_snapshot(), sample_resources());
    let (ops, w) = (
        total_ops.load(Ordering::Relaxed),
        total_writes.load(Ordering::Relaxed),
    );
    let extra = BenchExtra {
        cli_id: "ycsb_a_mixed",
        display_name: "[PG] YCSB-A 读写均衡混合",
        compression_tag: run_cfg.comp_tag,
        show_comp_note: run_cfg.show_comp_note,
        logical_write_bytes: w * 536,
        logical_dataset_bytes: total_keys * 536,
        disk_bytes: dir_size_bytes(dir.path()),
        res_before,
        res_after,
        extra_note: "4t zipf-0.99 50R/50W".to_string(),
    };
    vec![summarize_result(
        E::ENGINE_NAME,
        ops,
        elapsed,
        ops * 536,
        &total_rec,
        &before,
        &after,
        extra,
    )]
}

fn ycsb_e_worker<E: KvEngine>(
    db: Arc<E>,
    ops_cnt: Arc<AtomicU64>,
    w_cnt: Arc<AtomicU64>,
    ins_cnt: Arc<AtomicU64>,
    tid: usize,
    total_keys: u64,
    dur: Duration,
) -> LatencyRecorder {
    let (ro, wo) = (
        ContractReadOptions::default(),
        ContractWriteOptions::default(),
    );
    let val = make_compressible_value(0x5945_0000 + tid as u64, 512);
    let zipf = ZipfSampler::new(total_keys, 0.99);
    let mut rng = ChaCha8Rng::seed_from_u64(0xD100 + tid as u64);
    let (mut rec, start, mut n, mut w) = (LatencyRecorder::new(), Instant::now(), 0u64, 0u64);
    while start.elapsed() < dur {
        if rng.random_bool(0.05) {
            let k = format_key(ins_cnt.fetch_add(1, Ordering::Relaxed));
            let t0 = Instant::now();
            db.put(&wo, &k, &val).expect("insert");
            rec.record_ns(t0.elapsed().as_nanos() as u64);
            w += 1;
        } else {
            let (k, len) = (
                format_key(zipf.next(&mut rng)),
                rng.random_range(10..=50usize),
            );
            let t0 = Instant::now();
            let mut it = db.iter(&ro).expect("iter");
            it.seek(&k);
            let mut cnt = 0usize;
            while it.valid() && cnt < len {
                it.next();
                cnt += 1;
            }
            it.status().expect("status");
            rec.record_ns(t0.elapsed().as_nanos() as u64);
        }
        n += 1;
    }
    ops_cnt.fetch_add(n, Ordering::Relaxed);
    w_cnt.fetch_add(w, Ordering::Relaxed);
    rec
}

/// `ycsb_e_seekrandom`: RocksDB `seekrandom` + YCSB Workload E (95% 短范围扫描 10~50 条 / 5% 插入).
pub fn run_ycsb_e_seekrandom<E: KvEngine>(
    run_cfg: &BenchRunCfg,
    _s: Option<&str>,
) -> Vec<BenchResult> {
    let total_keys = if run_cfg.profile == BenchProfile::Quick {
        16_000u64
    } else {
        100_000u64
    };
    let dur = Duration::from_secs(timed_secs(run_cfg.profile));
    let dir = TempDir::new().expect("tempdir");
    let db = Arc::new(E::open(dir.path(), &bench_cfg(run_cfg.compression)).expect("open"));
    preload_dataset(&*db, total_keys, 512, true);
    let (res_before, before) = (sample_resources(), db.stats_snapshot());
    let (total_ops, total_writes, next_ins) = (
        Arc::new(AtomicU64::new(0)),
        Arc::new(AtomicU64::new(0)),
        Arc::new(AtomicU64::new(total_keys)),
    );
    let start = Instant::now();
    let handles: Vec<_> = (0..4)
        .map(|tid| {
            let (db_c, ops_c, w_c, ins_c) = (
                Arc::clone(&db),
                Arc::clone(&total_ops),
                Arc::clone(&total_writes),
                Arc::clone(&next_ins),
            );
            std::thread::spawn(move || ycsb_e_worker(db_c, ops_c, w_c, ins_c, tid, total_keys, dur))
        })
        .collect();
    let mut total_rec = LatencyRecorder::new();
    for h in handles {
        total_rec.merge(&h.join().expect("join"));
    }
    let elapsed = start.elapsed();
    let (after, res_after) = (db.stats_snapshot(), sample_resources());
    let (ops, w) = (
        total_ops.load(Ordering::Relaxed),
        total_writes.load(Ordering::Relaxed),
    );
    let extra = BenchExtra {
        cli_id: "ycsb_e_seekrandom",
        display_name: "[PG] YCSB-E 短范围扫描",
        compression_tag: run_cfg.comp_tag,
        show_comp_note: run_cfg.show_comp_note,
        logical_write_bytes: w * 536,
        logical_dataset_bytes: next_ins.load(Ordering::Relaxed) * 536,
        disk_bytes: dir_size_bytes(dir.path()),
        res_before,
        res_after,
        extra_note: "4t 95%seek(10..50)/5%ins".to_string(),
    };
    vec![summarize_result(
        E::ENGINE_NAME,
        ops,
        elapsed,
        ops * 536,
        &total_rec,
        &before,
        &after,
        extra,
    )]
}

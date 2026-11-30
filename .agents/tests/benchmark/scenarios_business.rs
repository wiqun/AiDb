//! 业务专项基准 (`business`): 混扫热点点查, 高墓碑密度扫描, 热点合并计数与外部 SST 导入.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use aidb_blackbox_tests::contract::{
    CfSpec, ContractIngestOptions, ContractReadOptions, ContractWriteBatch, ContractWriteOptions,
    ExternalSstWriter, I64AddMerge, KvEngine, KvIterator,
};
use rand::{Rng, SeedableRng};
use rand_chacha::ChaCha8Rng;
use tempfile::TempDir;

use crate::metrics::{
    BenchExtra, BenchResult, LatencyRecorder, dir_size_bytes, format_fg_key, format_key,
    make_compressible_value, matches_scenario, sample_resources, summarize_result,
};
use crate::scenarios_generic::{bench_cfg, preload_dataset};
use crate::{BenchProfile, BenchRunCfg};

fn spawn_bg_scanner<E: KvEngine>(
    db: Arc<E>,
    stop: Arc<AtomicBool>,
) -> std::thread::JoinHandle<u64> {
    std::thread::spawn(move || {
        let scan_ro = ContractReadOptions {
            fill_cache: true,
            ..Default::default()
        };
        let mut scans = 0u64;
        while !stop.load(Ordering::Relaxed) {
            let mut it = db.iter(&scan_ro).expect("scan iter");
            it.seek_to_first();
            while it.valid() && !stop.load(Ordering::Relaxed) {
                it.next();
            }
            scans += 1;
        }
        scans
    })
}

fn hotget_worker<E: KvEngine>(
    db: Arc<E>,
    tid: usize,
    hot_keys: u64,
    queries: u64,
) -> LatencyRecorder {
    let ro = ContractReadOptions::default();
    let mut rec = LatencyRecorder::new();
    let mut rng = ChaCha8Rng::seed_from_u64(0x4000 + tid as u64);
    for _ in 0..queries {
        let k = format_key(rng.random_range(0..hot_keys));
        let t0 = Instant::now();
        let _ = db.get(&ro, &k).expect("hot get");
        rec.record_ns(t0.elapsed().as_nanos() as u64);
    }
    rec
}

/// `scan_hotget`: 后台 16 KiB 全库扫混压 + 4 线程 5% 热点点查 (验证抗扫描污染).
pub fn run_scan_hotget<E: KvEngine>(run_cfg: &BenchRunCfg, _s: Option<&str>) -> Vec<BenchResult> {
    let quick = run_cfg.profile == BenchProfile::Quick;
    let (total_keys, queries_per_t) = if quick { (800, 3_000) } else { (4_000, 15_000) };
    let hot_keys = (total_keys / 20).max(16);
    let dir = TempDir::new().expect("tempdir");
    let db = Arc::new(E::open(dir.path(), &bench_cfg(run_cfg.compression)).expect("open"));
    preload_dataset(&*db, total_keys, 16 * 1024, true);
    let ro = ContractReadOptions::default();
    for i in 0..hot_keys {
        let _ = db.get(&ro, &format_key(i)).expect("warmup hot");
    }
    let stop = Arc::new(AtomicBool::new(false));
    let scanner = spawn_bg_scanner(Arc::clone(&db), Arc::clone(&stop));
    std::thread::sleep(Duration::from_millis(50));
    let (res_before, before, start) = (sample_resources(), db.stats_snapshot(), Instant::now());
    let handles: Vec<_> = (0..4)
        .map(|tid| {
            let db_c = Arc::clone(&db);
            std::thread::spawn(move || hotget_worker(db_c, tid, hot_keys, queries_per_t))
        })
        .collect();
    let mut total_rec = LatencyRecorder::new();
    for h in handles {
        total_rec.merge(&h.join().expect("join"));
    }
    let elapsed = start.elapsed();
    let (after, res_after) = (db.stats_snapshot(), sample_resources());
    stop.store(true, Ordering::Relaxed);
    let scans = scanner.join().expect("scanner join");
    let ops = 4 * queries_per_t;
    let extra = BenchExtra {
        cli_id: "scan_hotget",
        display_name: "[PB] 混扫抗污染热点点查",
        compression_tag: run_cfg.comp_tag,
        show_comp_note: run_cfg.show_comp_note,
        logical_write_bytes: 0,
        logical_dataset_bytes: total_keys * 16 * 1024,
        disk_bytes: dir_size_bytes(dir.path()),
        res_before,
        res_after,
        extra_note: format!("bg_scans={scans}"),
    };
    vec![summarize_result(
        E::ENGINE_NAME,
        ops,
        elapsed,
        ops * 16 * 1024,
        &total_rec,
        &before,
        &after,
        extra,
    )]
}

fn measure_full_scan<E: KvEngine>(
    db: &E,
    dir: &Path,
    run_cfg: &BenchRunCfg,
    meta: (&'static str, &'static str),
    live_bytes: u64,
    iters: u64,
    note: &str,
) -> (BenchResult, Duration) {
    let (cli_id, display_name) = meta;
    let ro = ContractReadOptions::default();
    let (res_before, before) = (sample_resources(), db.stats_snapshot());
    let (mut rec, mut scanned, start) = (LatencyRecorder::new(), 0u64, Instant::now());
    for _ in 0..iters {
        let t0 = Instant::now();
        let mut it = db.iter(&ro).expect("scan");
        it.seek_to_first();
        while it.valid() {
            scanned += 1;
            it.next();
        }
        it.status().expect("status");
        rec.record_ns(t0.elapsed().as_nanos() as u64);
    }
    let elapsed = start.elapsed();
    let (after, res_after) = (db.stats_snapshot(), sample_resources());
    let extra = BenchExtra {
        cli_id,
        display_name,
        compression_tag: run_cfg.comp_tag,
        show_comp_note: run_cfg.show_comp_note,
        logical_write_bytes: 0,
        logical_dataset_bytes: live_bytes,
        disk_bytes: dir_size_bytes(dir),
        res_before,
        res_after,
        extra_note: note.to_string(),
    };
    (
        summarize_result(
            E::ENGINE_NAME,
            iters,
            elapsed,
            scanned * 280,
            &rec,
            &before,
            &after,
            extra,
        ),
        elapsed,
    )
}

fn prepare_tombstone_dataset<E: KvEngine>(db: &E, total: u64) {
    let (wo, val) = (
        ContractWriteOptions::default(),
        make_compressible_value(0x544F_4D42, 256),
    );
    let mut wb = ContractWriteBatch::with_capacity(256);
    for i in 0..total {
        wb.put(&format_key(i), &val);
        if wb.len() >= 256 {
            db.write(&wo, std::mem::take(&mut wb)).expect("write");
        }
    }
    if !wb.is_empty() {
        db.write(&wo, wb).expect("tail");
    }
    db.flush().expect("flush1");
    let del_cut = (total * 8) / 10;
    db.delete_range(&wo, &format_key(0), &format_key(del_cut / 2))
        .expect("del_range");
    let mut del_wb = ContractWriteBatch::with_capacity(256);
    for i in (del_cut / 2)..del_cut {
        del_wb.delete(&format_key(i));
        if del_wb.len() >= 256 {
            db.write(&wo, std::mem::take(&mut del_wb)).expect("del");
        }
    }
    if !del_wb.is_empty() {
        db.write(&wo, del_wb).expect("del tail");
    }
    db.flush().expect("flush2");
}

/// `tombstone_*`: 80% 墓碑密度下自然稳态与显式压实后的双阶段扫描对比.
pub fn run_tombstone_scan<E: KvEngine>(
    run_cfg: &BenchRunCfg,
    scenario: Option<&str>,
) -> Vec<BenchResult> {
    let (want_nat, want_cmp) = (
        matches_scenario(scenario, "tombstone_natural"),
        matches_scenario(scenario, "tombstone_compacted"),
    );
    if !want_nat && !want_cmp {
        return Vec::new();
    }
    let (total, iters) = if run_cfg.profile == BenchProfile::Quick {
        (12_000u64, 3u64)
    } else {
        (60_000u64, 15u64)
    };
    let dir = TempDir::new().expect("tempdir");
    let mut cfg = bench_cfg(run_cfg.compression);
    cfg.write_buffer_size = 2 * 1024 * 1024;
    let db = E::open(dir.path(), &cfg).expect("open");
    prepare_tombstone_dataset(&db, total);
    std::thread::sleep(Duration::from_millis(300));
    let live_bytes = (total - (total * 8) / 10) * 280;
    let (res_nat, nat_dur) = measure_full_scan(
        &db,
        dir.path(),
        run_cfg,
        ("tombstone_natural", "[PB] 高墓碑自然稳态全扫"),
        live_bytes,
        iters,
        "pre-compact",
    );
    let mut out = Vec::new();
    if want_nat {
        out.push(res_nat);
    }
    if want_cmp {
        db.compact_range(None, None).expect("compact");
        let (mut res_cmp, cmp_dur) = measure_full_scan(
            &db,
            dir.path(),
            run_cfg,
            ("tombstone_compacted", "[PB] 高墓碑压实后纯扫描"),
            live_bytes,
            iters,
            "post-compact",
        );
        let speedup = nat_dur.as_secs_f64() / cmp_dur.as_secs_f64().max(1e-9);
        res_cmp.extra_note = format!("speedup={speedup:.2}x");
        out.push(res_cmp);
    }
    out
}

fn counter_worker<E: KvEngine>(
    db: Arc<E>,
    locks: Arc<Vec<Mutex<()>>>,
    tid: usize,
    ops: u64,
    num_keys: usize,
    use_merge: bool,
) -> LatencyRecorder {
    let (wo, ro, one) = (
        ContractWriteOptions::default(),
        ContractReadOptions::default(),
        1i64.to_le_bytes(),
    );
    let mut rec = LatencyRecorder::new();
    let mut rng = ChaCha8Rng::seed_from_u64(0x5000 + tid as u64);
    for _ in 0..ops {
        let idx = rng.random_range(0..num_keys);
        let k = format_key(idx as u64);
        let t0 = Instant::now();
        if use_merge {
            db.merge(&wo, &k, &one).expect("merge");
        } else {
            let _g = locks[idx].lock().expect("lock");
            let cur = db
                .get(&ro, &k)
                .expect("get")
                .and_then(|v| v.as_slice().try_into().ok().map(i64::from_le_bytes))
                .unwrap_or(0);
            db.put(&wo, &k, &(cur + 1).to_le_bytes()).expect("put");
        }
        rec.record_ns(t0.elapsed().as_nanos() as u64);
    }
    rec
}

fn run_counter_bench<E: KvEngine>(run_cfg: &BenchRunCfg, use_merge: bool) -> BenchResult {
    let (threads, ops_per_t, num_keys) = (
        8usize,
        if run_cfg.profile == BenchProfile::Quick {
            1_500u64
        } else {
            8_000u64
        },
        64usize,
    );
    let dir = TempDir::new().expect("tempdir");
    let cfg = bench_cfg(run_cfg.compression);
    let mut spec = CfSpec::new("default", cfg.clone());
    if use_merge {
        spec.merge_operator = Some(Arc::new(I64AddMerge));
    }
    let db = Arc::new(E::open_cf(dir.path(), &cfg, vec![spec], None).expect("open"));
    let wo = ContractWriteOptions::default();
    for i in 0..num_keys {
        db.put(&wo, &format_key(i as u64), &0i64.to_le_bytes())
            .expect("init");
    }
    let locks: Arc<Vec<Mutex<()>>> = Arc::new((0..num_keys).map(|_| Mutex::new(())).collect());
    let (res_before, before, start) = (sample_resources(), db.stats_snapshot(), Instant::now());
    let handles: Vec<_> = (0..threads)
        .map(|tid| {
            let (db_c, locks_c) = (Arc::clone(&db), Arc::clone(&locks));
            std::thread::spawn(move || {
                counter_worker(db_c, locks_c, tid, ops_per_t, num_keys, use_merge)
            })
        })
        .collect();
    let mut total_rec = LatencyRecorder::new();
    for h in handles {
        total_rec.merge(&h.join().expect("join"));
    }
    let elapsed = start.elapsed();
    let (after, res_after) = (db.stats_snapshot(), sample_resources());
    let ops = threads as u64 * ops_per_t;
    let (cli_id, display_name) = if use_merge {
        ("hot_counter_merge", "[PB] 热点计数器 Merge 累加")
    } else {
        ("hot_counter_rmw", "[PB] 热点计数器互斥 RMW 对照")
    };
    let extra = BenchExtra {
        cli_id,
        display_name,
        compression_tag: run_cfg.comp_tag,
        show_comp_note: run_cfg.show_comp_note,
        logical_write_bytes: ops * 32,
        logical_dataset_bytes: 0,
        disk_bytes: dir_size_bytes(dir.path()),
        res_before,
        res_after,
        extra_note: format!("{threads}t x {num_keys}keys"),
    };
    summarize_result(
        E::ENGINE_NAME,
        ops,
        elapsed,
        ops * 32,
        &total_rec,
        &before,
        &after,
        extra,
    )
}

/// `hot_counter_*`: 8 线程 64 热点计数器对比 (`MergeOperator` vs 互斥 `RMW`).
pub fn run_hot_counter_merge<E: KvEngine>(
    run_cfg: &BenchRunCfg,
    scenario: Option<&str>,
) -> Vec<BenchResult> {
    let mut out = Vec::new();
    if matches_scenario(scenario, "hot_counter_merge") {
        out.push(run_counter_bench::<E>(run_cfg, true));
    }
    if matches_scenario(scenario, "hot_counter_rmw") {
        out.push(run_counter_bench::<E>(run_cfg, false));
    }
    out
}

fn bulk_ingest_or_write<E: KvEngine>(
    db: &E,
    dir: &Path,
    cfg: &crate::BenchRunCfg,
    count: u64,
    val: &[u8],
    use_ingest: bool,
) {
    if use_ingest {
        let sst_path = dir.join("bulk.sst");
        let mut writer =
            E::create_sst_writer(&sst_path, &bench_cfg(cfg.compression)).expect("sst writer");
        for i in 0..count {
            writer.put(&format_key(i), val).expect("sst put");
        }
        writer.finish().expect("sst finish");
        db.ingest_external_file_cf("default", &[sst_path], &ContractIngestOptions::default())
            .expect("ingest");
        return;
    }
    let wo = ContractWriteOptions::default();
    let mut wb = ContractWriteBatch::with_capacity(256);
    for i in 0..count {
        wb.put(&format_key(i), val);
        if wb.len() >= 256 {
            db.write(&wo, std::mem::take(&mut wb)).expect("wb");
        }
    }
    if !wb.is_empty() {
        db.write(&wo, wb).expect("wb tail");
    }
    db.flush().expect("flush");
}

fn run_bulk_load_mode<E: KvEngine>(
    run_cfg: &BenchRunCfg,
    use_ingest: bool,
    count: u64,
) -> BenchResult {
    let dir = TempDir::new().expect("tempdir");
    let db_dir = dir.path().join("db");
    let db = Arc::new(E::open(&db_dir, &bench_cfg(run_cfg.compression)).expect("open"));
    let (wo, ro, val) = (
        ContractWriteOptions::default(),
        ContractReadOptions::default(),
        make_compressible_value(0x4255_4C4B, 1024),
    );
    for i in 0..500u64 {
        db.put(&wo, &format_fg_key(i), &val).expect("fg put");
    }
    db.flush().expect("fg flush");
    let stop = Arc::new(AtomicBool::new(false));
    let (db_fg, stop_fg) = (Arc::clone(&db), Arc::clone(&stop));
    let fg_handle = std::thread::spawn(move || {
        let (mut rec, mut rng) = (LatencyRecorder::new(), ChaCha8Rng::seed_from_u64(0x6000));
        while !stop_fg.load(Ordering::Relaxed) {
            let k = format_fg_key(rng.random_range(0..500u64));
            let t0 = Instant::now();
            let _ = db_fg.get(&ro, &k).expect("fg get");
            rec.record_ns(t0.elapsed().as_nanos() as u64);
        }
        rec
    });
    let (res_before, before, start) = (sample_resources(), db.stats_snapshot(), Instant::now());
    bulk_ingest_or_write(&*db, dir.path(), run_cfg, count, &val, use_ingest);
    let elapsed = start.elapsed();
    let (after, res_after) = (db.stats_snapshot(), sample_resources());
    stop.store(true, Ordering::Relaxed);
    let fg_rec = fg_handle.join().expect("fg join");
    let (cli_id, display_name) = if use_ingest {
        ("bulk_ingest_sst", "[PB] 离线外部 SST 零重写导入")
    } else {
        ("bulk_writebatch", "[PB] 在线 WriteBatch 批量导入对照")
    };
    let extra = BenchExtra {
        cli_id,
        display_name,
        compression_tag: run_cfg.comp_tag,
        show_comp_note: run_cfg.show_comp_note,
        logical_write_bytes: if use_ingest { 0 } else { count * 1048 },
        logical_dataset_bytes: count * 1048,
        disk_bytes: dir_size_bytes(&db_dir),
        res_before,
        res_after,
        extra_note: format!("dur={:.2}s, fg_read_lat", elapsed.as_secs_f64()),
    };
    summarize_result(
        E::ENGINE_NAME,
        count,
        elapsed,
        count * 1048,
        &fg_rec,
        &before,
        &after,
        extra,
    )
}

/// `bulk_*`: 离线 SST 导入 (`ingest_external_file`) vs 在线 `WriteBatch` 吞吐及前台读抖动对比.
pub fn run_bulk_ingest<E: KvEngine>(
    run_cfg: &BenchRunCfg,
    scenario: Option<&str>,
) -> Vec<BenchResult> {
    let count = if run_cfg.profile == BenchProfile::Quick {
        16_000
    } else {
        80_000
    };
    let mut out = Vec::new();
    if matches_scenario(scenario, "bulk_ingest_sst") {
        out.push(run_bulk_load_mode::<E>(run_cfg, true, count));
    }
    if matches_scenario(scenario, "bulk_writebatch") {
        out.push(run_bulk_load_mode::<E>(run_cfg, false, count));
    }
    out
}

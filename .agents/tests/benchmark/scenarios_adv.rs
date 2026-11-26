//! 基准场景 4~6: 高墓碑密度扫描, MergeOperator vs RMW, SstFileWriter 导入.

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

use crate::metrics::{BenchResult, LatencyRecorder, summarize_result};
use crate::scenarios_rw::bench_cfg;

fn make_key(i: u64) -> Vec<u8> {
    format!("bk_{i:021}").into_bytes()
}

fn measure_full_scan<E: KvEngine>(db: &E, label: &str, note: &str) -> (BenchResult, Duration) {
    let ro = ContractReadOptions::default();
    let before = db.stats_snapshot();
    let mut rec = LatencyRecorder::new();
    let mut scanned = 0u64;
    let start = Instant::now();
    for _ in 0..3 {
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
    let after = db.stats_snapshot();
    let res = summarize_result(
        label,
        E::ENGINE_NAME,
        3,
        elapsed,
        scanned * 256,
        &rec,
        &before,
        &after,
        note,
    );
    (res, elapsed)
}

pub fn run_scenario_4<E: KvEngine>(quick: bool) -> Vec<BenchResult> {
    let total = if quick { 12_000u64 } else { 60_000u64 };
    let dir = TempDir::new().expect("tempdir");
    let mut cfg = bench_cfg();
    cfg.write_buffer_size = 2 * 1024 * 1024;
    let db = E::open(dir.path(), &cfg).expect("open");
    let wo = ContractWriteOptions::default();
    let val = vec![0x33u8; 256];

    let mut wb = ContractWriteBatch::with_capacity(256);
    for i in 0..total {
        wb.put(&make_key(i), &val);
        if wb.len() >= 256 {
            db.write(&wo, std::mem::take(&mut wb)).expect("write");
        }
    }
    if !wb.is_empty() {
        db.write(&wo, wb).expect("tail");
    }
    db.flush().expect("flush1");

    // 通过 delete + delete_range 删除 80% 键制造高墓碑密度
    let del_cut = (total * 8) / 10;
    db.delete_range(&wo, &make_key(0), &make_key(del_cut / 2))
        .expect("del_range");
    let mut del_wb = ContractWriteBatch::with_capacity(256);
    for i in (del_cut / 2)..del_cut {
        del_wb.delete(&make_key(i));
        if del_wb.len() >= 256 {
            db.write(&wo, std::mem::take(&mut del_wb)).expect("del");
        }
    }
    if !del_wb.is_empty() {
        db.write(&wo, del_wb).expect("del tail");
    }
    db.flush().expect("flush2");

    std::thread::sleep(Duration::from_millis(300));
    let (res_nat, nat_dur) = measure_full_scan(&db, "S4a-tomb-natural", "pre-compact");
    db.compact_range(None, None).expect("compact");
    let (mut res_cmp, cmp_dur) = measure_full_scan(&db, "S4b-tomb-compacted", "post-compact");
    let speedup = nat_dur.as_secs_f64() / cmp_dur.as_secs_f64().max(1e-9);
    res_cmp.extra_note = format!("speedup={speedup:.2}x");
    vec![res_nat, res_cmp]
}

fn run_counter_bench<E: KvEngine>(use_merge: bool, quick: bool) -> BenchResult {
    let threads = 8usize;
    let ops_per_thread = if quick { 1_500u64 } else { 8_000u64 };
    let num_hot_keys = 64usize;
    let dir = TempDir::new().expect("tempdir");
    let cfg = bench_cfg();
    let mut spec = CfSpec::new("default", cfg.clone());
    if use_merge {
        spec.merge_operator = Some(Arc::new(I64AddMerge));
    }
    let db = Arc::new(E::open_cf(dir.path(), &cfg, vec![spec], None).expect("open"));
    let wo = ContractWriteOptions::default();
    let ro = ContractReadOptions::default();
    for i in 0..num_hot_keys {
        db.put(&wo, &make_key(i as u64), &0i64.to_le_bytes())
            .expect("init");
    }

    let locks: Arc<Vec<Mutex<()>>> = Arc::new((0..num_hot_keys).map(|_| Mutex::new(())).collect());
    let before = db.stats_snapshot();
    let start = Instant::now();
    let mut handles = Vec::with_capacity(threads);

    for tid in 0..threads {
        let db_c = Arc::clone(&db);
        let locks_c = Arc::clone(&locks);
        let ro_c = ro.clone();
        handles.push(std::thread::spawn(move || {
            let mut rec = LatencyRecorder::new();
            let mut rng = ChaCha8Rng::seed_from_u64(0x5000 + tid as u64);
            let one = 1i64.to_le_bytes();
            for _ in 0..ops_per_thread {
                let idx = rng.random_range(0..num_hot_keys);
                let k = make_key(idx as u64);
                let t0 = Instant::now();
                if use_merge {
                    db_c.merge(&wo, &k, &one).expect("merge");
                } else {
                    let _g = locks_c[idx].lock().expect("lock");
                    let cur = db_c
                        .get(&ro_c, &k)
                        .expect("get")
                        .and_then(|v| v.as_slice().try_into().ok().map(i64::from_le_bytes))
                        .unwrap_or(0);
                    db_c.put(&wo, &k, &(cur + 1).to_le_bytes()).expect("put");
                }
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
    let ops = threads as u64 * ops_per_thread;
    let label = if use_merge {
        "S5-hot-merge"
    } else {
        "S5-hot-rmw-mutex"
    };
    summarize_result(
        label,
        E::ENGINE_NAME,
        ops,
        elapsed,
        ops * 32,
        &total_rec,
        &before,
        &after,
        format!("{threads}t x {num_hot_keys}keys"),
    )
}

pub fn run_scenario_5<E: KvEngine>(quick: bool) -> Vec<BenchResult> {
    vec![
        run_counter_bench::<E>(true, quick),
        run_counter_bench::<E>(false, quick),
    ]
}

fn run_bulk_load_mode<E: KvEngine>(use_ingest: bool, count: u64) -> BenchResult {
    let dir = TempDir::new().expect("tempdir");
    let db_dir = dir.path().join("db");
    let cfg = bench_cfg();
    let db = Arc::new(E::open(&db_dir, &cfg).expect("open"));
    let wo = ContractWriteOptions::default();
    let ro = ContractReadOptions::default();

    // 预灌少许热点读数据以测量导入对前台读 P99 的影响
    let val = vec![0x99u8; 1024];
    for i in 0..500u64 {
        db.put(&wo, format!("fg_{i:06}").as_bytes(), &val)
            .expect("fg put");
    }
    db.flush().expect("fg flush");

    let stop = Arc::new(AtomicBool::new(false));
    let db_fg = Arc::clone(&db);
    let stop_fg = Arc::clone(&stop);
    let fg_handle = std::thread::spawn(move || {
        let mut rec = LatencyRecorder::new();
        let mut rng = ChaCha8Rng::seed_from_u64(0x6000);
        while !stop_fg.load(Ordering::Relaxed) {
            let idx = rng.random_range(0..500u64);
            let k = format!("fg_{idx:06}");
            let t0 = Instant::now();
            let _ = db_fg.get(&ro, k.as_bytes()).expect("fg get");
            rec.record_ns(t0.elapsed().as_nanos() as u64);
        }
        rec
    });

    let before = db.stats_snapshot();
    let start = Instant::now();
    if use_ingest {
        let sst_path = dir.path().join("bulk.sst");
        let mut writer = E::create_sst_writer(&sst_path, &cfg).expect("sst writer");
        for i in 0..count {
            writer.put(&make_key(i), &val).expect("sst put");
        }
        writer.finish().expect("sst finish");
        db.ingest_external_file_cf("default", &[sst_path], &ContractIngestOptions::default())
            .expect("ingest");
    } else {
        let mut wb = ContractWriteBatch::with_capacity(256);
        for i in 0..count {
            wb.put(&make_key(i), &val);
            if wb.len() >= 256 {
                db.write(&wo, std::mem::take(&mut wb)).expect("wb");
            }
        }
        if !wb.is_empty() {
            db.write(&wo, wb).expect("wb tail");
        }
        db.flush().expect("flush");
    }
    let elapsed = start.elapsed();
    let after = db.stats_snapshot();
    stop.store(true, Ordering::Relaxed);
    let fg_rec = fg_handle.join().expect("fg join");
    let (_, fg_p99, fg_p999, _) = fg_rec.quantiles_us();

    let label = if use_ingest {
        "S6-ingest-sst"
    } else {
        "S6-writebatch"
    };
    let mut res = summarize_result(
        label,
        E::ENGINE_NAME,
        count,
        elapsed,
        count * (24 + 1024),
        &fg_rec,
        &before,
        &after,
        format!("fg_p99={fg_p99:.1}us fg_p999={fg_p999:.1}us"),
    );
    res.extra_note = format!("dur={:.2}s {}", elapsed.as_secs_f64(), res.extra_note);
    res
}

pub fn run_scenario_6<E: KvEngine>(quick: bool) -> Vec<BenchResult> {
    let count = if quick { 16_000 } else { 80_000 };
    vec![
        run_bulk_load_mode::<E>(true, count),
        run_bulk_load_mode::<E>(false, count),
    ]
}

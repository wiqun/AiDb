//! `AiDb` 业务专项基准 (`scanhotget`, `tombstonescan`, `hotmerge`, `bulkingest`).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use aidb::{
    ColumnFamilyDescriptor, ColumnFamilyOptions, DB, DBSharedResources, DbOptions, Error,
    IngestExternalFileOptions, MergeOperator, MergeOutput, PosixFs, ReadOptions,
    SSTableBuilderOptions, SstFileWriter, Statistics, WriteOptions,
};
use rand::{Rng, SeedableRng};
use rand_chacha::ChaCha8Rng;

use crate::metrics::{
    LatencyRecorder, ValuePool, WorkloadSummary, build_summary, dir_size_bytes, format_key,
};
use crate::options::BenchConfig;

struct I64AddMerge;
impl MergeOperator for I64AddMerge {
    fn name(&self) -> &str {
        "i64_add"
    }

    fn full_merge(
        &self,
        _key: &[u8],
        existing: Option<&[u8]>,
        operands: &[&[u8]],
    ) -> aidb::Result<MergeOutput> {
        let mut acc = existing
            .and_then(|v| v.try_into().ok().map(i64::from_le_bytes))
            .unwrap_or(0);
        for op in operands {
            let delta = i64::from_le_bytes(
                (*op)
                    .try_into()
                    .map_err(|_| Error::Corruption("bad i64".into()))?,
            );
            acc = acc.wrapping_add(delta);
        }
        Ok(MergeOutput::Put(acc.to_le_bytes().to_vec()))
    }
}

pub fn run_scan_hotget(db: &Arc<DB>, stats: &Statistics, cfg: &BenchConfig) -> WorkloadSummary {
    let hot_keys = (cfg.num / 20).max(16);
    let stop = Arc::new(AtomicBool::new(false));
    let scans = Arc::new(AtomicU64::new(0));
    let (db_s, stop_s, scans_s) = (Arc::clone(db), Arc::clone(&stop), Arc::clone(&scans));
    let scanner = std::thread::spawn(move || {
        let ro = ReadOptions {
            fill_cache: true,
            ..Default::default()
        };
        while !stop_s.load(Ordering::Relaxed) {
            if let Ok(mut it) = db_s.iter(ro.clone()) {
                it.seek_to_first();
                while it.valid() && !stop_s.load(Ordering::Relaxed) {
                    it.next();
                }
            }
            scans_s.fetch_add(1, Ordering::Relaxed);
        }
    });

    std::thread::sleep(Duration::from_millis(30));
    let per_thread = (cfg.reads.unwrap_or(cfg.num) / cfg.threads as u64).max(1);
    let before = stats.snapshot();
    let start = Instant::now();
    let handles: Vec<_> = (0..cfg.threads)
        .map(|tid| {
            let (db_c, ks, seed) = (Arc::clone(db), cfg.key_size, cfg.seed);
            std::thread::spawn(move || {
                let ro = ReadOptions::default();
                let mut rng = ChaCha8Rng::seed_from_u64(seed ^ 0x4000 ^ tid as u64);
                let mut rec = LatencyRecorder::new();
                for _ in 0..per_thread {
                    let k = format_key(rng.random_range(0..hot_keys), ks);
                    let t0 = Instant::now();
                    let _ = db_c.get(&ro, &k);
                    rec.record_ns(t0.elapsed().as_nanos() as u64);
                }
                rec
            })
        })
        .collect();
    let mut total_rec = LatencyRecorder::new();
    for h in handles {
        if let Ok(r) = h.join() {
            total_rec.merge(&r);
        }
    }
    let elapsed = start.elapsed();
    let after = stats.snapshot();
    stop.store(true, Ordering::Relaxed);
    let _ = scanner.join();

    let ops = per_thread * cfg.threads as u64;
    let kv = (cfg.key_size + cfg.value_size) as u64;
    build_summary(
        "scanhotget",
        ops,
        elapsed,
        ops * kv,
        0,
        cfg.num * kv,
        dir_size_bytes(&cfg.db_path),
        &total_rec,
        &before,
        &after,
        format!("bg_scans={}", scans.load(Ordering::Relaxed)),
    )
}

pub fn run_tombstone_scan(db: &Arc<DB>, stats: &Statistics, cfg: &BenchConfig) -> WorkloadSummary {
    let wo = WriteOptions::default();
    let ro = ReadOptions::default();
    let del_end = (cfg.num * 4 / 5).max(1);
    for i in (0..del_end).step_by(100) {
        let end = (i + 80).min(del_end);
        let _ = db.delete_range(
            &wo,
            &format_key(i, cfg.key_size),
            &format_key(end, cfg.key_size),
        );
        for j in end..(i + 100).min(del_end) {
            let _ = db.delete(&wo, &format_key(j, cfg.key_size));
        }
    }
    let _ = db.flush();

    let before = stats.snapshot();
    let mut rec = LatencyRecorder::new();
    let start = Instant::now();
    let rounds = 10u64;
    for _ in 0..rounds {
        let t0 = Instant::now();
        if let Ok(mut it) = db.iter(ro.clone()) {
            it.seek_to_first();
            while it.valid() {
                it.next();
            }
        }
        rec.record_ns(t0.elapsed().as_nanos() as u64);
    }
    let elapsed = start.elapsed();
    let after = stats.snapshot();
    let live_bytes = (cfg.num - del_end) * (cfg.key_size + cfg.value_size) as u64;
    build_summary(
        "tombstonescan",
        rounds,
        elapsed,
        rounds * live_bytes,
        0,
        live_bytes.max(1),
        dir_size_bytes(&cfg.db_path),
        &rec,
        &before,
        &after,
        format!("deleted_pct=80 rounds={rounds}"),
    )
}

pub fn run_hot_merge(cfg: &BenchConfig) -> Result<WorkloadSummary, String> {
    let merge_dir = cfg.db_path.join("hotmerge_sub");
    let stats = Arc::new(Statistics::new());
    let db_opts = DbOptions {
        create_if_missing: true,
        use_wal: !cfg.disable_wal,
        statistics: Some(Arc::clone(&stats)),
        ..DbOptions::default()
    };
    let cf_opts = ColumnFamilyOptions {
        compression: cfg.compression,
        merge_operator: Some(Arc::new(I64AddMerge)),
        ..ColumnFamilyOptions::default()
    };
    let db = Arc::new(
        DB::open_cf_with_resources(
            &merge_dir,
            db_opts,
            vec![ColumnFamilyDescriptor::new("default", cf_opts)],
            DBSharedResources::default(),
        )
        .map_err(|e| format!("hotmerge open: {e}"))?,
    );
    let per_thread = (cfg.num / cfg.threads as u64).max(1);
    let delta = 1i64.to_le_bytes();
    let before = stats.snapshot();
    let start = Instant::now();
    let handles: Vec<_> = (0..cfg.threads)
        .map(|tid| {
            let (db_c, ks, seed) = (Arc::clone(&db), cfg.key_size, cfg.seed);
            std::thread::spawn(move || {
                let mut rng = ChaCha8Rng::seed_from_u64(seed ^ 0x6D72 ^ tid as u64);
                let mut rec = LatencyRecorder::new();
                let wo = WriteOptions::default();
                for _ in 0..per_thread {
                    let k = format_key(rng.random_range(0..64), ks);
                    let t0 = Instant::now();
                    let _ = db_c.merge(&wo, &k, &delta);
                    rec.record_ns(t0.elapsed().as_nanos() as u64);
                }
                rec
            })
        })
        .collect();
    let mut rec = LatencyRecorder::new();
    for h in handles {
        if let Ok(r) = h.join() {
            rec.merge(&r);
        }
    }
    let elapsed = start.elapsed();
    let after = stats.snapshot();
    let ops = per_thread * cfg.threads as u64;
    let bytes = ops * (cfg.key_size + 8) as u64;
    Ok(build_summary(
        "hotmerge",
        ops,
        elapsed,
        bytes,
        bytes,
        0,
        dir_size_bytes(&merge_dir),
        &rec,
        &before,
        &after,
        format!("hot_keys=64 threads={}", cfg.threads),
    ))
}

pub fn run_bulk_ingest(
    db: &Arc<DB>,
    stats: &Statistics,
    cfg: &BenchConfig,
) -> Result<WorkloadSummary, String> {
    let sst_path = cfg.db_path.join("bulk_ingest_tmp.sst");
    let pool = ValuePool::new(cfg.seed ^ 0x424B, cfg.value_size, cfg.compression_ratio);
    let mut val_cursor = pool.initial_cursor(0);
    let cf_for_ingest = ColumnFamilyOptions {
        block_size: cfg.block_size,
        compression: cfg.compression,
        bloom_false_positive_rate: if cfg.bloom_bits > 0 {
            let ln2 = std::f64::consts::LN_2;
            (-(cfg.bloom_bits as f64) * ln2 * ln2).exp()
        } else {
            0.0
        },
        ..ColumnFamilyOptions::default()
    };
    let opts = SSTableBuilderOptions::from_cf_options(0, 0, &cf_for_ingest, 0);
    let before = stats.snapshot();
    let start = Instant::now();
    let mut rec = LatencyRecorder::new();
    let t0 = Instant::now();
    let mut w = SstFileWriter::open(&PosixFs, &sst_path, opts)
        .map_err(|e| format!("bulkingest open sst writer: {e}"))?;
    for i in 0..cfg.num {
        w.put(&format_key(i, cfg.key_size), pool.slice(&mut val_cursor))
            .map_err(|e| format!("bulkingest put: {e}"))?;
    }
    w.finish().map_err(|e| format!("bulkingest finish: {e}"))?;
    let def_h = db.default_cf_handle();
    db.ingest_external_file(&def_h, &[sst_path], IngestExternalFileOptions::default())
        .map_err(|e| format!("bulkingest ingest: {e}"))?;
    rec.record_ns(t0.elapsed().as_nanos() as u64);
    let elapsed = start.elapsed();
    let after = stats.snapshot();
    let kv = cfg.num * (cfg.key_size + cfg.value_size) as u64;
    Ok(build_summary(
        "bulkingest",
        cfg.num,
        elapsed,
        kv,
        kv,
        kv,
        dir_size_bytes(&cfg.db_path),
        &rec,
        &before,
        &after,
        "external SST ingest".to_string(),
    ))
}

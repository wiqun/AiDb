//! `MergeOperator`, `CompactionFilter`, `Checkpoint`, 外部 SST 导入, 写停顿与共享资源隔离.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use aidb_blackbox_tests::contract::{
    CfSpec, ContractCompactionFilter, ContractCompression, ContractError, ContractFilterDecision,
    ContractIngestOptions, ContractReadOptions, ContractWriteOptions, DelimitedAppendMerge,
    EngineConfig, ExternalSstWriter, I64AddMerge, KvEngine, KvSnapshot, SharedResourceConfig,
};
use tempfile::TempDir;

struct PrefixDropFilter;
impl ContractCompactionFilter for PrefixDropFilter {
    fn name(&self) -> &str {
        "drop_tmp"
    }

    fn filter(&self, _level: usize, key: &[u8], _value: &[u8]) -> ContractFilterDecision {
        if key.starts_with(b"tmp_") {
            ContractFilterDecision::Remove
        } else {
            ContractFilterDecision::Keep
        }
    }
}

fn verify_delimited_append_merge<E: KvEngine>(cfg: &EngineConfig) {
    let dir2 = TempDir::new().expect("tempdir2");
    let (wo, ro) = (
        ContractWriteOptions::default(),
        ContractReadOptions::default(),
    );
    let mut spec2 = CfSpec::new("default", cfg.clone());
    spec2.merge_operator = Some(Arc::new(DelimitedAppendMerge(b',')));
    let db2 = E::open_cf(dir2.path(), cfg, vec![spec2], None).expect("open2");
    db2.put(&wo, b"log", b"a").expect("put");
    db2.flush().expect("f1");
    db2.merge(&wo, b"log", b"b").expect("m1");
    db2.merge(&wo, b"log", b"c").expect("m2");
    db2.compact_range(None, None).expect("compact2");
    assert_eq!(db2.get(&ro, b"log").expect("get"), Some(b"a,b,c".to_vec()));
}

/// `MergeOperator` 跨 MemTable/SST 与 Snapshot 边界折叠.
pub fn merge_across_levels_and_snapshots<E: KvEngine>() {
    let dir = TempDir::new().expect("tempdir");
    let cfg = EngineConfig::for_testing();
    let (wo, ro) = (
        ContractWriteOptions::default(),
        ContractReadOptions::default(),
    );
    let mut spec = CfSpec::new("default", cfg.clone());
    spec.merge_operator = Some(Arc::new(I64AddMerge));
    {
        let db = E::open_cf(dir.path(), &cfg, vec![spec], None).expect("open");
        db.put(&wo, b"cnt_a", &10i64.to_le_bytes()).expect("put a");
        db.merge(&wo, b"cnt_a", &5i64.to_le_bytes()).expect("m1");
        db.merge(&wo, b"cnt_no_base", &7i64.to_le_bytes())
            .expect("m no base");
        db.flush().expect("flush1");
        let snap = db.snapshot();
        db.merge(&wo, b"cnt_a", &20i64.to_le_bytes()).expect("m2");
        db.delete(&wo, b"cnt_del").expect("del");
        db.merge(&wo, b"cnt_del", &3i64.to_le_bytes())
            .expect("m after del");
        db.flush().expect("flush2");
        // 持有快照期间压实不得破坏快照旧值
        db.compact_range(None, None).expect("compact");
        assert_eq!(
            snap.get(&ro, b"cnt_a").expect("snap a").unwrap(),
            15i64.to_le_bytes()
        );
        drop(snap);
        assert_eq!(
            db.get(&ro, b"cnt_a").expect("cur a").unwrap(),
            35i64.to_le_bytes()
        );
        assert_eq!(
            db.get(&ro, b"cnt_no_base").expect("cur no base").unwrap(),
            7i64.to_le_bytes()
        );
        assert_eq!(
            db.get(&ro, b"cnt_del").expect("cur del").unwrap(),
            3i64.to_le_bytes()
        );
    }
    verify_delimited_append_merge::<E>(&cfg);
}

/// 基础 `CompactionFilter` 在压实期过滤指定键 (当次会话验证).
pub fn filter_basic_compaction<E: KvEngine>() {
    let dir = TempDir::new().expect("tempdir");
    let cfg = EngineConfig::for_testing();
    let wo = ContractWriteOptions::default();
    let ro = ContractReadOptions::default();

    let mut spec = CfSpec::new("default", cfg.clone());
    spec.compaction_filter = Some(Arc::new(PrefixDropFilter));

    let db = E::open_cf(dir.path(), &cfg, vec![spec], None).expect("open");
    db.put(&wo, b"tmp_1", b"drop_me").expect("put tmp1");
    db.put(&wo, b"tmp_2", b"drop_me_2").expect("put tmp2");
    db.put(&wo, b"keep_1", b"alive").expect("put keep1");
    db.flush().expect("flush");
    db.compact_range(None, None).expect("compact");

    assert_eq!(db.get(&ro, b"tmp_1").expect("tmp1"), None);
    assert_eq!(db.get(&ro, b"tmp_2").expect("tmp2"), None);
    assert_eq!(
        db.get(&ro, b"keep_1").expect("keep1"),
        Some(b"alive".to_vec())
    );
}

/// `[Regression]`: `CompactionFilter` 物理移除的键在重启后不得因 WAL 重放复活.
pub fn filter_persists_after_reopen<E: KvEngine>() {
    let dir = TempDir::new().expect("tempdir");
    let cfg = EngineConfig::for_testing();
    let wo = ContractWriteOptions::default();
    let ro = ContractReadOptions::default();

    let mut spec = CfSpec::new("default", cfg.clone());
    spec.compaction_filter = Some(Arc::new(PrefixDropFilter));

    {
        let db = E::open_cf(dir.path(), &cfg, vec![spec.clone()], None).expect("open");
        db.put(&wo, b"tmp_1", b"drop_me").expect("put tmp1");
        db.put(&wo, b"keep_1", b"alive").expect("put keep1");
        db.flush().expect("flush");
        db.compact_range(None, None).expect("compact");
        assert_eq!(db.get(&ro, b"tmp_1").expect("tmp1"), None);
    }

    let db = E::open_cf(dir.path(), &cfg, vec![spec], None).expect("reopen");
    assert_eq!(db.get(&ro, b"tmp_1").expect("reopen tmp1"), None);
    assert_eq!(
        db.get(&ro, b"keep_1").expect("reopen keep1"),
        Some(b"alive".to_vec())
    );
}

/// `Checkpoint` 目录级快照独立打开与隔离性.
pub fn checkpoint_isolation<E: KvEngine>() {
    let dir = TempDir::new().expect("tempdir");
    let db_dir = dir.path().join("db");
    let ckpt_dir = dir.path().join("ckpt");
    let cfg = EngineConfig::for_testing();
    let wo = ContractWriteOptions::default();
    let ro = ContractReadOptions::default();

    let db = E::open(&db_dir, &cfg).expect("open");
    db.put(&wo, b"sst_k", b"v1").expect("put sst");
    db.flush().expect("flush");
    db.put(&wo, b"wal_k", b"v1_wal").expect("put wal");

    db.create_checkpoint(&ckpt_dir).expect("create checkpoint");

    // 原库继续修改, 删除与压实
    db.put(&wo, b"sst_k", b"v2_mutated").expect("mut sst");
    db.delete(&wo, b"wal_k").expect("del wal");
    db.put(&wo, b"after_k", b"new").expect("after");
    db.compact_range(None, None).expect("compact");

    let ckpt = E::open(&ckpt_dir, &cfg).expect("open checkpoint");
    assert_eq!(
        ckpt.get(&ro, b"sst_k").expect("ckpt sst"),
        Some(b"v1".to_vec())
    );
    assert_eq!(
        ckpt.get(&ro, b"wal_k").expect("ckpt wal"),
        Some(b"v1_wal".to_vec())
    );
    assert_eq!(ckpt.get(&ro, b"after_k").expect("ckpt after"), None);
}

fn write_ext_sst<E: KvEngine>(
    path: &std::path::Path,
    cfg: &EngineConfig,
    entries: &[(&[u8], Option<&[u8]>)],
) {
    let mut w = E::create_sst_writer(path, cfg).expect("writer");
    for &(k, v) in entries {
        match v {
            Some(val) => w.put(k, val).expect("put"),
            None => w.delete(k).expect("del"),
        }
    }
    w.finish().expect("finish");
}

fn run_ingest_phase<E: KvEngine>(
    db_dir: &std::path::Path,
    sst1: &std::path::PathBuf,
    sst2: &std::path::PathBuf,
    cfg: &EngineConfig,
) {
    let (wo, ro) = (
        ContractWriteOptions::default(),
        ContractReadOptions::default(),
    );
    let db = E::open(db_dir, cfg).expect("open");
    db.put(&wo, b"k_old", b"from_memtable").expect("put old");
    db.put(&wo, b"k_del", b"to_be_deleted").expect("put del");
    write_ext_sst::<E>(
        sst1,
        cfg,
        &[
            (b"k_a", Some(b"ext_a")),
            (b"k_del", None),
            (b"k_old", Some(b"from_ingest")),
        ],
    );
    let no_flush = ContractIngestOptions {
        move_files: false,
        allow_global_seqno: true,
        allow_blocking_flush: false,
    };
    assert!(
        db.ingest_external_file_cf("default", std::slice::from_ref(sst1), &no_flush)
            .is_err()
    );
    db.ingest_external_file_cf(
        "default",
        std::slice::from_ref(sst1),
        &ContractIngestOptions::default(),
    )
    .expect("ingest1");
    assert_eq!(db.get(&ro, b"k_a").expect("k_a"), Some(b"ext_a".to_vec()));
    assert_eq!(db.get(&ro, b"k_del").expect("k_del"), None);
    assert_eq!(
        db.get(&ro, b"k_old").expect("k_old"),
        Some(b"from_ingest".to_vec())
    );
    db.put(&wo, b"k_old", b"after_ingest").expect("overwrite");
    write_ext_sst::<E>(sst2, cfg, &[(b"k_z", Some(b"ext_z"))]);
    let move_opts = ContractIngestOptions {
        move_files: true,
        ..Default::default()
    };
    db.ingest_external_file_cf("default", std::slice::from_ref(sst2), &move_opts)
        .expect("ingest2");
    assert!(!sst2.exists());
}

/// `SstFileWriter` + `ingest_external_file` 顺序语义与 MemTable 重叠处理.
pub fn ingest_external_sst_semantics<E: KvEngine>() {
    let dir = TempDir::new().expect("tempdir");
    let (db_dir, sst1, sst2) = (
        dir.path().join("db"),
        dir.path().join("ext1.sst"),
        dir.path().join("ext2.sst"),
    );
    let cfg = EngineConfig::for_testing();
    run_ingest_phase::<E>(&db_dir, &sst1, &sst2, &cfg);
    let ro = ContractReadOptions::default();
    let db = E::open(&db_dir, &cfg).expect("reopen");
    assert_eq!(
        db.get(&ro, b"k_old").expect("reopen old"),
        Some(b"after_ingest".to_vec())
    );
    assert_eq!(
        db.get(&ro, b"k_z").expect("reopen z"),
        Some(b"ext_z".to_vec())
    );
}

fn stall_worker<E: KvEngine>(db: Arc<E>, stop: Arc<AtomicBool>, tid: usize, val: Vec<u8>) -> bool {
    let wo = ContractWriteOptions {
        no_slowdown: true,
        ..Default::default()
    };
    for i in 0..300 {
        if stop.load(Ordering::Relaxed) {
            return false;
        }
        let k = format!("stall_{tid}_{i:04}");
        match db.put(&wo, k.as_bytes(), &val) {
            Ok(()) => {}
            Err(ContractError::Busy(_)) => {
                stop.store(true, Ordering::Relaxed);
                return true;
            }
            Err(e) => panic!("unexpected error under no_slowdown: {e}"),
        }
    }
    false
}

/// `WriteOptions::no_slowdown` 在背压下快速返回 `Busy` 不阻塞.
pub fn stall_no_slowdown_returns_busy<E: KvEngine>() {
    let dir = TempDir::new().expect("tempdir");
    let mut cfg = EngineConfig::for_testing();
    cfg.write_buffer_size = 64 * 1024;
    cfg.max_write_buffer_number = 2;
    cfg.level0_compaction_trigger = 1;
    cfg.level0_slowdown_writes_trigger = 1;
    cfg.level0_stop_writes_trigger = 2;
    cfg.max_background_flushes = 1;
    cfg.max_background_compactions = 1;
    let db = Arc::new(E::open(dir.path(), &cfg).expect("open"));
    let stop = Arc::new(AtomicBool::new(false));
    let payload = vec![b's'; 4096];
    let handles: Vec<_> = (0..4)
        .map(|tid| {
            let (db_c, stop_c, val) = (Arc::clone(&db), Arc::clone(&stop), payload.clone());
            std::thread::spawn(move || stall_worker(db_c, stop_c, tid, val))
        })
        .collect();
    assert!(handles.into_iter().any(|h| h.join().expect("join")));
}

fn verify_isolated_db_reads<E: KvEngine>(db1: &E, db2: &E) {
    let ro = ContractReadOptions::default();
    for _ in 0..3 {
        for i in 0..100 {
            let k = format!("same_key_{i:04}");
            assert_eq!(
                db1.get(&ro, k.as_bytes()).expect("g1").unwrap(),
                format!("db1_val_{i}").into_bytes()
            );
            assert_eq!(
                db2.get(&ro, k.as_bytes()).expect("g2").unwrap(),
                format!("db2_val_{i}").into_bytes()
            );
        }
    }
}

/// 多实例共享 `SharedResources` 时的缓存与键空间隔离.
pub fn shared_resources_isolation<E: KvEngine>() {
    let (dir1, dir2) = (TempDir::new().expect("dir1"), TempDir::new().expect("dir2"));
    let cfg = EngineConfig::for_testing();
    let res = E::new_shared_resources(&SharedResourceConfig {
        block_cache_capacity: 512 * 1024,
        high_pri_pool_ratio: 0.25,
        write_buffer_manager_bytes: Some(2 * 1024 * 1024),
        allow_stall: false,
    })
    .expect("shared resources");
    let db1 = E::open_cf(
        dir1.path(),
        &cfg,
        vec![CfSpec::new("default", cfg.clone())],
        Some(res.clone()),
    )
    .expect("db1");
    let db2 = E::open_cf(
        dir2.path(),
        &cfg,
        vec![CfSpec::new("default", cfg.clone())],
        Some(res),
    )
    .expect("db2");
    let wo = ContractWriteOptions::default();
    for i in 0..100 {
        let k = format!("same_key_{i:04}");
        db1.put(&wo, k.as_bytes(), format!("db1_val_{i}").as_bytes())
            .expect("put1");
        db2.put(&wo, k.as_bytes(), format!("db2_val_{i}").as_bytes())
            .expect("put2");
    }
    db1.flush().expect("flush1");
    db2.flush().expect("flush2");
    verify_isolated_db_reads(&db1, &db2);
    assert!(db1.stats_snapshot().block_cache_hits > 0 || db2.stats_snapshot().block_cache_hits > 0);
}

/// 多压缩算法 (`Lz4` / `Snappy`) 落盘与重开数据无损往返.
pub fn compression_roundtrip<E: KvEngine>() {
    for comp in [ContractCompression::Lz4, ContractCompression::Snappy] {
        let dir = TempDir::new().expect("tempdir comp");
        let mut cfg = EngineConfig::for_testing();
        cfg.compression = comp;
        let (wo, ro) = (
            ContractWriteOptions::default(),
            ContractReadOptions::default(),
        );
        let val = (0..1024).map(|i| (i % 13) as u8).collect::<Vec<u8>>();
        {
            let db = E::open(dir.path(), &cfg).expect("open");
            for i in 0..80 {
                db.put(&wo, format!("cmp_{i:03}").as_bytes(), &val)
                    .expect("put");
            }
            db.flush().expect("flush");
        }
        let db = E::open(dir.path(), &cfg).expect("reopen");
        assert_eq!(db.get(&ro, b"cmp_042").expect("get"), Some(val));
    }
}

dual_test!(merge_across_levels_and_snapshots);
dual_test!(filter_basic_compaction);
dual_test!(filter_persists_after_reopen);
dual_test!(checkpoint_isolation);
dual_test!(ingest_external_sst_semantics);
dual_test!(stall_no_slowdown_returns_busy);
dual_test!(shared_resources_isolation);
dual_test!(compression_roundtrip);

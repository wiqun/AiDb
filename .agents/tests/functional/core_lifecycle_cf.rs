//! 多列族生命周期, 跨 CF 原子写批, 目录锁与二进制安全.

use aidb_blackbox_tests::contract::{
    CfSpec, ContractError, ContractReadOptions, ContractWriteBatch, ContractWriteOptions,
    EngineConfig, KvEngine, KvSnapshot,
};
use tempfile::TempDir;

fn testing_cfg() -> EngineConfig {
    EngineConfig::for_testing()
}

fn populate_cf_batch<E: KvEngine>(db: &E, cf: &str, prefix: &str, count: usize, val_len: usize) {
    let wo = ContractWriteOptions::default();
    let mut batch = ContractWriteBatch::with_capacity(64);
    for i in 0..count {
        let key = format!("{prefix}_{i:05}");
        let mut val = vec![b'x'; val_len];
        let tag = format!("{cf}:{i:05}");
        let copy_len = tag.len().min(val.len());
        val[..copy_len].copy_from_slice(&tag.as_bytes()[..copy_len]);
        batch.put_cf(cf, key.as_bytes(), &val);
        if batch.len() >= 64 {
            db.write(&wo, std::mem::take(&mut batch))
                .expect("write batch");
        }
    }
    if !batch.is_empty() {
        db.write(&wo, batch).expect("write tail batch");
    }
}

fn verify_reopen_cf_isolation<E: KvEngine>(dir: &std::path::Path, cfg: &EngineConfig) {
    let listed = E::list_column_families(dir, cfg).expect("list cfs");
    assert_eq!(listed.len(), 3);
    assert!(listed.contains(&"default".to_string()));
    assert!(listed.contains(&"meta".to_string()));
    assert!(listed.contains(&"subkey".to_string()));

    // 漏传已有 CF 时重开应报错
    assert!(E::open(dir, cfg).is_err());

    let specs = vec![
        CfSpec::new("default", cfg.clone()),
        CfSpec::new("meta", cfg.clone()),
        CfSpec::new("subkey", cfg.clone()),
    ];
    let db = E::open_cf(dir, cfg, specs, None).expect("reopen cf");
    let ro = ContractReadOptions::default();
    assert_eq!(
        db.get_cf("meta", &ro, b"k_00599")
            .expect("reopen meta")
            .unwrap()[..10],
        *b"meta:00599"
    );
    assert_eq!(
        db.get_cf("subkey", &ro, b"k_00399")
            .expect("reopen subkey")
            .unwrap()[..12],
        *b"subkey:00399"
    );
}

/// 多 CF 创建/隔离/多轮 Flush+Compaction/删除与重开校验.
pub fn cf_isolation_and_drop<E: KvEngine>() {
    let dir = TempDir::new().expect("tempdir");
    let cfg = testing_cfg();
    let ro = ContractReadOptions::default();
    {
        let db = E::open(dir.path(), &cfg).expect("open default");
        for name in ["meta", "subkey", "raft"] {
            db.create_column_family(CfSpec::new(name, cfg.clone()))
                .expect("create cf");
        }
        // 写入足以触发多次 Flush 与 L0->L1 Compaction 的代表性数据量 (write_buffer_size = 64 KiB)
        populate_cf_batch(&db, "default", "k", 600, 256);
        populate_cf_batch(&db, "meta", "k", 600, 256);
        populate_cf_batch(&db, "subkey", "k", 400, 256);
        populate_cf_batch(&db, "raft", "k", 100, 128);
        db.flush_cf("meta").expect("flush meta");
        db.compact_range_cf("meta", None, None)
            .expect("compact meta");
        assert_eq!(
            db.get_cf("default", &ro, b"k_00010")
                .expect("get default")
                .unwrap()[..13],
            *b"default:00010"
        );
        assert_eq!(
            db.get_cf("meta", &ro, b"k_00010")
                .expect("get meta")
                .unwrap()[..10],
            *b"meta:00010"
        );
        assert!(db.drop_column_family("default").is_err());
        let snap_before_drop = db.snapshot();
        db.drop_column_family("raft").expect("drop raft");
        assert_eq!(
            snap_before_drop
                .get(&ro, b"k_00010")
                .expect("snap get")
                .unwrap()[..13],
            *b"default:00010"
        );
        assert!(db.get_cf("raft", &ro, b"k_00001").is_err());
        assert!(
            db.put_cf("raft", &ContractWriteOptions::default(), b"k_00001", b"v")
                .is_err()
        );
    }
    verify_reopen_cf_isolation::<E>(dir.path(), &cfg);
}

fn assert_atomic_batch_state<E: KvEngine>(db: &E, ro: &ContractReadOptions) {
    assert_eq!(db.get(ro, b"shared").expect("get"), Some(b"v2".to_vec()));
    assert_eq!(db.get(ro, b"gone").expect("gone"), None);
    assert_eq!(
        db.get_cf("meta", ro, b"m1").expect("m1"),
        Some(b"mv1".to_vec())
    );
    assert_eq!(db.get_cf("meta", ro, b"r1").expect("r1"), None);
    assert_eq!(db.get_cf("meta", ro, b"r2").expect("r2"), None);
}

/// 跨 CF 原子 `WriteBatch` (含同批覆盖与删除语义) 及重启一致性.
pub fn cf_cross_atomic_batch<E: KvEngine>() {
    let dir = TempDir::new().expect("tempdir");
    let cfg = testing_cfg();
    let wo = ContractWriteOptions {
        sync: true,
        ..Default::default()
    };
    let ro = ContractReadOptions::default();
    let specs = || {
        vec![
            CfSpec::new("default", cfg.clone()),
            CfSpec::new("meta", cfg.clone()),
        ]
    };
    {
        let db = E::open_cf(dir.path(), &cfg, specs(), None).expect("open");
        let mut batch = ContractWriteBatch::new();
        batch.put(b"shared", b"v1");
        batch.put(b"shared", b"v2");
        batch.put(b"gone", b"temp");
        batch.delete(b"gone");
        batch.put_cf("meta", b"m1", b"mv1");
        batch.put_cf("meta", b"r1", b"rv1");
        batch.put_cf("meta", b"r2", b"rv2");
        batch.delete_range_cf("meta", b"r1", b"r3");
        db.write(&wo, batch).expect("atomic write");
        assert_atomic_batch_state(&db, &ro);
    }
    let db = E::open_cf(dir.path(), &cfg, specs(), None).expect("reopen");
    assert_atomic_batch_state(&db, &ro);
}

fn verify_disable_wal_and_reopen<E: KvEngine>(cfg: &EngineConfig) {
    let dir = TempDir::new().expect("tempdir disable_wal");
    let no_wal = ContractWriteOptions {
        disable_wal: true,
        ..Default::default()
    };
    let ro = ContractReadOptions::default();
    {
        let db = E::open(dir.path(), cfg).expect("open");
        db.put(&no_wal, b"dw_key", b"dw_val")
            .expect("put disable_wal");
        db.flush().expect("flush after disable_wal");
    }
    let db = E::open(dir.path(), cfg).expect("reopen");
    assert_eq!(
        db.get(&ro, b"dw_key").expect("get dw"),
        Some(b"dw_val".to_vec())
    );
}

/// 目录独占锁, 打开标志语义, `disable_wal` 与二进制安全 (空值 / `\0` / `0xFF` / 大值).
pub fn open_lock_flags_and_binary_safety<E: KvEngine>() {
    let dir = TempDir::new().expect("tempdir");
    let mut no_create = testing_cfg();
    no_create.create_if_missing = false;
    assert!(matches!(
        E::open(dir.path(), &no_create),
        Err(ContractError::NotFound | ContractError::InvalidArgument(_) | ContractError::Io(_))
    ));
    let mut cfg = testing_cfg();
    cfg.write_buffer_size = 256 * 1024;
    let db = E::open(dir.path(), &cfg).expect("open first");
    assert!(matches!(
        E::open(dir.path(), &cfg),
        Err(ContractError::Locked(_) | ContractError::Busy(_) | ContractError::Io(_))
    ));
    let (wo, ro) = (
        ContractWriteOptions::default(),
        ContractReadOptions::default(),
    );
    let (bin_key, large_val) = (b"\x00\x01\xffkey\x00tail", vec![0xABu8; 64 * 1024]);
    db.put(&wo, b"empty_val", b"").expect("put empty");
    db.put(&wo, bin_key, b"\x00\xff\x01\x02").expect("put bin");
    db.put(&wo, b"large_val", &large_val).expect("put large");
    assert_eq!(db.get(&ro, b"empty_val").expect("get empty"), Some(vec![]));
    assert_eq!(
        db.get(&ro, bin_key).expect("get bin"),
        Some(b"\x00\xff\x01\x02".to_vec())
    );
    assert_eq!(
        db.get(&ro, b"large_val").expect("get large"),
        Some(large_val)
    );
    drop(db);
    let mut err_exists = testing_cfg();
    err_exists.error_if_exists = true;
    assert!(E::open(dir.path(), &err_exists).is_err());
    verify_disable_wal_and_reopen::<E>(&cfg);
}

fn seed_levels_for_point_reads<E: KvEngine>(db: &E, wo: &ContractWriteOptions) {
    for i in 0..200 {
        db.put(
            wo,
            format!("k_{i:04}").as_bytes(),
            format!("v1_{i}").as_bytes(),
        )
        .expect("put1");
    }
    db.flush().expect("flush1");
    db.compact_range(None, None).expect("compact1");
    for i in 100..250 {
        db.put(
            wo,
            format!("k_{i:04}").as_bytes(),
            format!("v2_{i}").as_bytes(),
        )
        .expect("put2");
    }
    db.flush().expect("flush2");
    db.delete(wo, b"k_0050").expect("del50");
    db.put(wo, b"k_0260", b"mem_val").expect("put260");
}

/// `get_pinned`, `multi_get` 与 `key_exists` 跨 MemTable/L0/L1+ 一致性.
pub fn read_point_ops_across_levels<E: KvEngine>() {
    let dir = TempDir::new().expect("tempdir");
    let db = E::open(dir.path(), &testing_cfg()).expect("open");
    let (wo, ro) = (
        ContractWriteOptions::default(),
        ContractReadOptions::default(),
    );
    seed_levels_for_point_reads(&db, &wo);
    assert_eq!(
        db.get_pinned(&ro, b"k_0260").expect("pinned").as_deref(),
        Some(b"mem_val".as_slice())
    );
    assert!(!db.key_exists(&ro, b"k_0050").expect("exists del"));
    assert!(!db.key_exists(&ro, b"k_9999").expect("exists miss"));
    assert!(db.key_exists(&ro, b"k_0010").expect("exists l1"));
    let mget = db
        .multi_get(
            &ro,
            &[b"k_0010", b"k_0050", b"k_0150", b"k_0260", b"k_9999"],
        )
        .expect("mget");
    assert_eq!(
        mget,
        vec![
            Some(b"v1_10".to_vec()),
            None,
            Some(b"v2_150".to_vec()),
            Some(b"mem_val".to_vec()),
            None,
        ]
    );
}

/// `[Regression]`: 写入撑满 `write_buffer_size` 触发后台 Flush 后立即 `drop(db)`,
/// 必须在超时内正常退出无死锁.
pub fn drop_during_bg_flush<E: KvEngine>() {
    let dir = TempDir::new().expect("tempdir");
    let db = E::open(dir.path(), &testing_cfg()).expect("open");
    let wo = ContractWriteOptions::default();
    let payload = vec![0xABu8; 64 * 1024];
    db.put(&wo, b"trigger_flush", &payload).expect("put");
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        drop(db);
        let _ = tx.send(());
    });
    rx.recv_timeout(std::time::Duration::from_secs(5))
        .expect("drop(db) timed out during background flush");
}

dual_test!(cf_isolation_and_drop);
dual_test!(cf_cross_atomic_batch);
dual_test!(open_lock_flags_and_binary_safety);
dual_test!(read_point_ops_across_levels);
dual_test!(drop_during_bg_flush);

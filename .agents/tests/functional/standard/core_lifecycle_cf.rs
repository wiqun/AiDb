//! `STD-CF-01..04`: 多列族生命周期, 跨 CF 原子写批, 目录锁与二进制安全.

use aidb_blackbox_tests::contract::{
    CfSpec, ContractError, ContractReadOptions, ContractWriteBatch, ContractWriteOptions,
    EngineConfig, KvEngine,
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

/// `STD-CF-01`: 多 CF 创建/隔离/多轮 Flush+Compaction/删除与重开校验.
pub fn std_cf_01_isolation_and_drop<E: KvEngine>() {
    let dir = TempDir::new().expect("tempdir");
    let cfg = testing_cfg();
    let ro = ContractReadOptions::default();

    {
        let db = E::open(dir.path(), &cfg).expect("open default");
        db.create_column_family(CfSpec::new("meta", cfg.clone()))
            .expect("create meta");
        db.create_column_family(CfSpec::new("subkey", cfg.clone()))
            .expect("create subkey");
        db.create_column_family(CfSpec::new("raft", cfg.clone()))
            .expect("create raft");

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
        db.drop_column_family("raft").expect("drop raft");
    }

    let listed = E::list_column_families(dir.path(), &cfg).expect("list cfs");
    assert_eq!(listed.len(), 3);
    assert!(listed.contains(&"default".to_string()));
    assert!(listed.contains(&"meta".to_string()));
    assert!(listed.contains(&"subkey".to_string()));

    // 漏传已有 CF 时重开应报错
    let missing_err = E::open(dir.path(), &cfg);
    assert!(missing_err.is_err());

    // 传齐存活 CF 重开并验证数据完整
    let specs = vec![
        CfSpec::new("default", cfg.clone()),
        CfSpec::new("meta", cfg.clone()),
        CfSpec::new("subkey", cfg.clone()),
    ];
    let db = E::open_cf(dir.path(), &cfg, specs, None).expect("reopen cf");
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

/// `STD-CF-02`: 跨 CF 原子 `WriteBatch` (含同批覆盖与删除语义) 及重启一致性.
pub fn std_cf_02_cross_cf_atomic_batch<E: KvEngine>() {
    let dir = TempDir::new().expect("tempdir");
    let cfg = testing_cfg();
    let wo = ContractWriteOptions {
        sync: true,
        ..Default::default()
    };
    let ro = ContractReadOptions::default();

    {
        let db = E::open_cf(
            dir.path(),
            &cfg,
            vec![
                CfSpec::new("default", cfg.clone()),
                CfSpec::new("meta", cfg.clone()),
            ],
            None,
        )
        .expect("open");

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

        assert_eq!(db.get(&ro, b"shared").expect("get"), Some(b"v2".to_vec()));
        assert_eq!(db.get(&ro, b"gone").expect("gone"), None);
        assert_eq!(
            db.get_cf("meta", &ro, b"m1").expect("m1"),
            Some(b"mv1".to_vec())
        );
        assert_eq!(db.get_cf("meta", &ro, b"r1").expect("r1"), None);
        assert_eq!(db.get_cf("meta", &ro, b"r2").expect("r2"), None);
    }

    let db = E::open_cf(
        dir.path(),
        &cfg,
        vec![
            CfSpec::new("default", cfg.clone()),
            CfSpec::new("meta", cfg.clone()),
        ],
        None,
    )
    .expect("reopen");
    assert_eq!(db.get(&ro, b"shared").expect("get"), Some(b"v2".to_vec()));
    assert_eq!(db.get(&ro, b"gone").expect("gone"), None);
    assert_eq!(
        db.get_cf("meta", &ro, b"m1").expect("m1"),
        Some(b"mv1".to_vec())
    );
    assert_eq!(db.get_cf("meta", &ro, b"r1").expect("r1"), None);
}

/// `STD-CF-03`: 目录独占锁, 打开标志语义与二进制安全 (空值 / `\0` / `0xFF` / 大值).
pub fn std_cf_03_lock_flags_and_binary_safety<E: KvEngine>() {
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

    // 同一目录并发打开必被目录独占锁拦截
    let second = E::open(dir.path(), &cfg);
    assert!(
        matches!(
            second,
            Err(ContractError::Locked(_) | ContractError::Busy(_) | ContractError::Io(_))
        ),
        "expected lock error on concurrent open"
    );

    let wo = ContractWriteOptions::default();
    let ro = ContractReadOptions::default();
    let bin_key = b"\x00\x01\xffkey\x00tail";
    let large_val = vec![0xABu8; 64 * 1024];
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
}

/// `STD-CF-04`: `get_pinned`, `multi_get` 与 `key_exists` 跨 MemTable/L0/L1+ 一致性.
pub fn std_cf_04_point_reads_across_levels<E: KvEngine>() {
    let dir = TempDir::new().expect("tempdir");
    let cfg = testing_cfg();
    let db = E::open(dir.path(), &cfg).expect("open");
    let wo = ContractWriteOptions::default();
    let ro = ContractReadOptions::default();

    for i in 0..200 {
        db.put(
            &wo,
            format!("k_{i:04}").as_bytes(),
            format!("v1_{i}").as_bytes(),
        )
        .expect("put1");
    }
    db.flush().expect("flush1");
    db.compact_range(None, None).expect("compact1");

    for i in 100..250 {
        db.put(
            &wo,
            format!("k_{i:04}").as_bytes(),
            format!("v2_{i}").as_bytes(),
        )
        .expect("put2");
    }
    db.flush().expect("flush2");

    db.delete(&wo, b"k_0050").expect("del50");
    db.put(&wo, b"k_0260", b"mem_val").expect("put260");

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

dual_test!(std_cf_01_isolation_and_drop);
dual_test!(std_cf_02_cross_cf_atomic_batch);
dual_test!(std_cf_03_lock_flags_and_binary_safety);
dual_test!(std_cf_04_point_reads_across_levels);

/// `[Regression]` BUG-01: 写入撑满 `write_buffer_size` 触发后台 Flush 后立即 `drop(db)`,
/// `Drop for DB` 持 `scheduler.lock()` 等线程退出而 `aidb-flush-0` 等 `scheduler.lock()` 导致 AB-BA 死锁.
#[test]
fn bug_01_drop_during_bg_flush_deadlock_aidb() {
    use aidb_blackbox_tests::adapter::AiDbAdapter;
    let dir = TempDir::new().expect("tempdir");
    let cfg = testing_cfg();
    let db = AiDbAdapter::open(dir.path(), &cfg).expect("open");
    let wo = ContractWriteOptions::default();
    let payload = vec![0xABu8; 64 * 1024];
    db.put(&wo, b"trigger_flush", &payload).expect("put");
    drop(db);
}

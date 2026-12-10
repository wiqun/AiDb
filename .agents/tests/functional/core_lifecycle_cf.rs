//! 多列族生命周期, 跨 CF 原子写批, 目录锁与二进制安全.

use aidb::{ColumnFamilyOptions, DB, Error, ReadOptions, WriteBatch, WriteOptions};
use tempfile::TempDir;

use super::helpers::{cf_handle, open_cfs, open_default, test_cf_opts, test_db_opts};

fn populate_cf_batch(db: &DB, cf: &str, prefix: &str, count: usize, val_len: usize) {
    let wo = WriteOptions::default();
    let handle = cf_handle(db, cf).expect("cf handle");
    let mut batch = WriteBatch::with_capacity(64);
    for i in 0..count {
        let key = format!("{prefix}_{i:05}");
        let mut val = vec![b'x'; val_len];
        let tag = format!("{cf}:{i:05}");
        let copy_len = tag.len().min(val.len());
        val[..copy_len].copy_from_slice(&tag.as_bytes()[..copy_len]);
        batch.put_cf(&handle, key.as_bytes(), &val);
        if batch.len() >= 64 {
            db.write(&wo, std::mem::take(&mut batch))
                .expect("write batch");
        }
    }
    if !batch.is_empty() {
        db.write(&wo, batch).expect("write tail batch");
    }
}

fn verify_reopen_cf_isolation(dir: &std::path::Path) {
    let listed = DB::list_column_families(dir, &test_db_opts()).expect("list cfs");
    assert_eq!(listed.len(), 3);
    assert!(listed.contains(&"default".to_string()));
    assert!(listed.contains(&"meta".to_string()));
    assert!(listed.contains(&"subkey".to_string()));

    assert!(open_default(dir, test_db_opts(), test_cf_opts()).is_err());

    let db = open_cfs(
        dir,
        test_db_opts(),
        vec![
            ("default", test_cf_opts()),
            ("meta", test_cf_opts()),
            ("subkey", test_cf_opts()),
        ],
        None,
    )
    .expect("reopen cf");
    let ro = ReadOptions::default();
    let meta = cf_handle(&db, "meta").expect("meta");
    let subkey = cf_handle(&db, "subkey").expect("subkey");
    assert_eq!(
        db.get_cf(&ro, &meta, b"k_00599")
            .expect("reopen meta")
            .unwrap()[..10],
        *b"meta:00599"
    );
    assert_eq!(
        db.get_cf(&ro, &subkey, b"k_00399")
            .expect("reopen subkey")
            .unwrap()[..12],
        *b"subkey:00399"
    );
}

#[test]
fn cf_isolation_and_drop() {
    let dir = TempDir::new().expect("tempdir");
    let ro = ReadOptions::default();
    {
        let db = open_default(dir.path(), test_db_opts(), test_cf_opts()).expect("open default");
        for name in ["meta", "subkey", "raft"] {
            db.create_column_family(name, test_cf_opts())
                .expect("create cf");
        }
        populate_cf_batch(&db, "default", "k", 600, 256);
        populate_cf_batch(&db, "meta", "k", 600, 256);
        populate_cf_batch(&db, "subkey", "k", 400, 256);
        populate_cf_batch(&db, "raft", "k", 100, 128);
        let meta = cf_handle(&db, "meta").expect("meta");
        db.flush_cf(&meta).expect("flush meta");
        db.compact_range_cf(&meta, None, None)
            .expect("compact meta");
        assert_eq!(
            db.get(&ro, b"k_00010").expect("get default").unwrap()[..13],
            *b"default:00010"
        );
        assert_eq!(
            db.get_cf(&ro, &meta, b"k_00010")
                .expect("get meta")
                .unwrap()[..10],
            *b"meta:00010"
        );
        let def_h = db.default_cf_handle();
        assert!(db.drop_column_family(&def_h).is_err());
        let snap_before_drop = db.snapshot();
        let raft = cf_handle(&db, "raft").expect("raft");
        db.drop_column_family(&raft).expect("drop raft");
        assert_eq!(
            snap_before_drop
                .get(&ro, b"k_00010")
                .expect("snap get")
                .unwrap()[..13],
            *b"default:00010"
        );
        assert!(db.get_cf(&ro, &raft, b"k_00001").is_err());
        assert!(
            db.put_cf(&WriteOptions::default(), &raft, b"k_00001", b"v")
                .is_err()
        );
    }
    verify_reopen_cf_isolation(dir.path());
}

fn assert_atomic_batch_state(db: &DB, ro: &ReadOptions) {
    let meta = cf_handle(db, "meta").expect("meta");
    assert_eq!(db.get(ro, b"shared").expect("get"), Some(b"v2".to_vec()));
    assert_eq!(db.get(ro, b"gone").expect("gone"), None);
    assert_eq!(
        db.get_cf(ro, &meta, b"m1").expect("m1"),
        Some(b"mv1".to_vec())
    );
    assert_eq!(db.get_cf(ro, &meta, b"r1").expect("r1"), None);
    assert_eq!(db.get_cf(ro, &meta, b"r2").expect("r2"), None);
}

#[test]
fn cf_cross_atomic_batch() {
    let dir = TempDir::new().expect("tempdir");
    let wo = WriteOptions {
        sync: true,
        ..Default::default()
    };
    let ro = ReadOptions::default();
    let specs = || vec![("default", test_cf_opts()), ("meta", test_cf_opts())];
    {
        let db = open_cfs(dir.path(), test_db_opts(), specs(), None).expect("open");
        let def = db.default_cf_handle();
        let meta = cf_handle(&db, "meta").expect("meta");
        let mut batch = WriteBatch::new();
        batch.put_cf(&def, b"shared", b"v1");
        batch.put_cf(&def, b"shared", b"v2");
        batch.put_cf(&def, b"gone", b"temp");
        batch.delete_cf(&def, b"gone");
        batch.put_cf(&meta, b"m1", b"mv1");
        batch.put_cf(&meta, b"r1", b"rv1");
        batch.put_cf(&meta, b"r2", b"rv2");
        batch.delete_range_cf(&meta, b"r1", b"r3");
        db.write(&wo, batch).expect("atomic write");
        assert_atomic_batch_state(&db, &ro);
    }
    let db = open_cfs(dir.path(), test_db_opts(), specs(), None).expect("reopen");
    assert_atomic_batch_state(&db, &ro);
}

fn verify_disable_wal_and_reopen(cf_opts: &ColumnFamilyOptions) {
    let dir = TempDir::new().expect("tempdir disable_wal");
    let no_wal = WriteOptions {
        disable_wal: true,
        ..Default::default()
    };
    let ro = ReadOptions::default();
    {
        let db = open_default(dir.path(), test_db_opts(), cf_opts.clone()).expect("open");
        db.put(&no_wal, b"dw_key", b"dw_val")
            .expect("put disable_wal");
        db.flush().expect("flush after disable_wal");
    }
    let db = open_default(dir.path(), test_db_opts(), cf_opts.clone()).expect("reopen");
    assert_eq!(
        db.get(&ro, b"dw_key").expect("get dw"),
        Some(b"dw_val".to_vec())
    );
}

#[test]
fn open_lock_flags_and_binary_safety() {
    let dir = TempDir::new().expect("tempdir");
    let mut no_create = test_db_opts();
    no_create.create_if_missing = false;
    assert!(matches!(
        open_default(dir.path(), no_create, test_cf_opts()),
        Err(Error::NotFound | Error::InvalidArgument(_) | Error::Io(_))
    ));
    let mut cf_opts = test_cf_opts();
    cf_opts.write_buffer_size = 256 * 1024;
    let db = open_default(dir.path(), test_db_opts(), cf_opts.clone()).expect("open first");
    assert!(matches!(
        open_default(dir.path(), test_db_opts(), cf_opts.clone()),
        Err(Error::Busy(_) | Error::Io(_))
    ));
    let (wo, ro) = (WriteOptions::default(), ReadOptions::default());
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
    let mut err_exists = test_db_opts();
    err_exists.error_if_exists = true;
    assert!(open_default(dir.path(), err_exists, cf_opts.clone()).is_err());
    verify_disable_wal_and_reopen(&cf_opts);
}

fn seed_levels_for_point_reads(db: &DB, wo: &WriteOptions) {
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

#[test]
fn read_point_ops_across_levels() {
    let dir = TempDir::new().expect("tempdir");
    let db = open_default(dir.path(), test_db_opts(), test_cf_opts()).expect("open");
    let (wo, ro) = (WriteOptions::default(), ReadOptions::default());
    seed_levels_for_point_reads(&db, &wo);
    assert_eq!(
        db.get_pinned(&ro, b"k_0260")
            .expect("pinned")
            .map(|p| p.to_vec()),
        Some(b"mem_val".to_vec())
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

#[test]
fn drop_during_bg_flush() {
    let dir = TempDir::new().expect("tempdir");
    let db = open_default(dir.path(), test_db_opts(), test_cf_opts()).expect("open");
    let wo = WriteOptions::default();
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

//! `MergeOperator`, `CompactionFilter`, `Checkpoint`, 外部 SST 导入, 写停顿与共享资源隔离.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use aidb::{
    CompressionType, Error, IngestExternalFileOptions, PosixFs, ReadOptions, SSTableBuilderOptions,
    SstFileWriter, WriteOptions,
};
use tempfile::TempDir;

use super::helpers::{
    DelimitedAppendMerge, I64AddMerge, PrefixDropFilter, open_cfs, open_default, shared_resources,
    test_cf_opts, test_db_opts,
};

fn verify_delimited_append_merge() {
    let dir2 = TempDir::new().expect("tempdir2");
    let (wo, ro) = (WriteOptions::default(), ReadOptions::default());
    let mut cf = test_cf_opts();
    cf.merge_operator = Some(Arc::new(DelimitedAppendMerge(b',')));
    let db2 = open_default(dir2.path(), test_db_opts(), cf).expect("open2");
    db2.put(&wo, b"log", b"a").expect("put");
    db2.flush().expect("f1");
    db2.merge(&wo, b"log", b"b").expect("m1");
    db2.merge(&wo, b"log", b"c").expect("m2");
    db2.compact_range(None, None).expect("compact2");
    assert_eq!(db2.get(&ro, b"log").expect("get"), Some(b"a,b,c".to_vec()));
}

#[test]
fn merge_across_levels_and_snapshots() {
    let dir = TempDir::new().expect("tempdir");
    let (wo, ro) = (WriteOptions::default(), ReadOptions::default());
    let mut cf = test_cf_opts();
    cf.merge_operator = Some(Arc::new(I64AddMerge));
    {
        let db = open_default(dir.path(), test_db_opts(), cf).expect("open");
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
    verify_delimited_append_merge();
}

#[test]
fn filter_basic_compaction() {
    let dir = TempDir::new().expect("tempdir");
    let (wo, ro) = (WriteOptions::default(), ReadOptions::default());
    let mut cf = test_cf_opts();
    cf.compaction_filter = Some(Arc::new(PrefixDropFilter));
    let db = open_default(dir.path(), test_db_opts(), cf).expect("open");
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

#[test]
fn filter_persists_after_reopen() {
    let dir = TempDir::new().expect("tempdir");
    let (wo, ro) = (WriteOptions::default(), ReadOptions::default());
    let mut cf = test_cf_opts();
    cf.compaction_filter = Some(Arc::new(PrefixDropFilter));
    {
        let db = open_default(dir.path(), test_db_opts(), cf.clone()).expect("open");
        db.put(&wo, b"tmp_1", b"drop_me").expect("put tmp1");
        db.put(&wo, b"keep_1", b"alive").expect("put keep1");
        db.flush().expect("flush");
        db.compact_range(None, None).expect("compact");
        assert_eq!(db.get(&ro, b"tmp_1").expect("tmp1"), None);
    }
    let db = open_default(dir.path(), test_db_opts(), cf).expect("reopen");
    assert_eq!(db.get(&ro, b"tmp_1").expect("reopen tmp1"), None);
    assert_eq!(
        db.get(&ro, b"keep_1").expect("reopen keep1"),
        Some(b"alive".to_vec())
    );
}

#[test]
fn checkpoint_isolation() {
    let dir = TempDir::new().expect("tempdir");
    let (db_dir, ckpt_dir) = (dir.path().join("db"), dir.path().join("ckpt"));
    let (wo, ro) = (WriteOptions::default(), ReadOptions::default());
    let db = open_default(&db_dir, test_db_opts(), test_cf_opts()).expect("open");
    db.put(&wo, b"sst_k", b"v1").expect("put sst");
    db.flush().expect("flush");
    db.put(&wo, b"wal_k", b"v1_wal").expect("put wal");
    aidb::Checkpoint::create(&db, &ckpt_dir).expect("create checkpoint");

    db.put(&wo, b"sst_k", b"v2_mutated").expect("mut sst");
    db.delete(&wo, b"wal_k").expect("del wal");
    db.put(&wo, b"after_k", b"new").expect("after");
    db.compact_range(None, None).expect("compact");

    let ckpt = open_default(&ckpt_dir, test_db_opts(), test_cf_opts()).expect("open checkpoint");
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

fn write_ext_sst(path: &std::path::Path, entries: &[(&[u8], Option<&[u8]>)]) {
    let opts = SSTableBuilderOptions {
        block_size: 512,
        compression: CompressionType::None,
        ..SSTableBuilderOptions::default()
    };
    let mut w = SstFileWriter::open(&PosixFs, path, opts).expect("writer");
    for &(k, v) in entries {
        match v {
            Some(val) => w.put(k, val).expect("put"),
            None => w.delete(k).expect("del"),
        }
    }
    w.finish().expect("finish");
}

fn run_ingest_phase(
    db_dir: &std::path::Path,
    sst1: &std::path::PathBuf,
    sst2: &std::path::PathBuf,
) {
    let (wo, ro) = (WriteOptions::default(), ReadOptions::default());
    let db = open_default(db_dir, test_db_opts(), test_cf_opts()).expect("open");
    db.put(&wo, b"k_old", b"from_memtable").expect("put old");
    db.put(&wo, b"k_del", b"to_be_deleted").expect("put del");
    write_ext_sst(
        sst1,
        &[
            (b"k_a", Some(b"ext_a")),
            (b"k_del", None),
            (b"k_old", Some(b"from_ingest")),
        ],
    );
    let no_flush = IngestExternalFileOptions {
        move_files: false,
        allow_global_seqno: true,
        allow_blocking_flush: false,
    };
    let def_h = db.default_cf_handle();
    assert!(
        db.ingest_external_file(&def_h, std::slice::from_ref(sst1), no_flush)
            .is_err()
    );
    db.ingest_external_file(
        &def_h,
        std::slice::from_ref(sst1),
        IngestExternalFileOptions::default(),
    )
    .expect("ingest1");
    assert_eq!(db.get(&ro, b"k_a").expect("k_a"), Some(b"ext_a".to_vec()));
    assert_eq!(db.get(&ro, b"k_del").expect("k_del"), None);
    assert_eq!(
        db.get(&ro, b"k_old").expect("k_old"),
        Some(b"from_ingest".to_vec())
    );
    db.put(&wo, b"k_old", b"after_ingest").expect("overwrite");
    write_ext_sst(sst2, &[(b"k_z", Some(b"ext_z"))]);
    let move_opts = IngestExternalFileOptions {
        move_files: true,
        ..Default::default()
    };
    db.ingest_external_file(&def_h, std::slice::from_ref(sst2), move_opts)
        .expect("ingest2");
    assert!(!sst2.exists());
}

#[test]
fn ingest_external_sst_semantics() {
    let dir = TempDir::new().expect("tempdir");
    let (db_dir, sst1, sst2) = (
        dir.path().join("db"),
        dir.path().join("ext1.sst"),
        dir.path().join("ext2.sst"),
    );
    run_ingest_phase(&db_dir, &sst1, &sst2);
    let ro = ReadOptions::default();
    let db = open_default(&db_dir, test_db_opts(), test_cf_opts()).expect("reopen");
    assert_eq!(
        db.get(&ro, b"k_old").expect("reopen old"),
        Some(b"after_ingest".to_vec())
    );
    assert_eq!(
        db.get(&ro, b"k_z").expect("reopen z"),
        Some(b"ext_z".to_vec())
    );
}

fn stall_worker(db: Arc<aidb::DB>, stop: Arc<AtomicBool>, tid: usize, val: Vec<u8>) -> bool {
    let wo = WriteOptions {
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
            Err(Error::Busy(_)) => {
                stop.store(true, Ordering::Relaxed);
                return true;
            }
            Err(e) => panic!("unexpected error under no_slowdown: {e}"),
        }
    }
    false
}

#[test]
fn stall_no_slowdown_returns_busy() {
    let dir = TempDir::new().expect("tempdir");
    let mut cf = test_cf_opts();
    cf.write_buffer_size = 64 * 1024;
    cf.max_write_buffer_number = 2;
    cf.level0_compaction_trigger = 1;
    cf.level0_slowdown_writes_trigger = 1;
    cf.level0_stop_writes_trigger = 2;
    let db = Arc::new(open_default(dir.path(), test_db_opts(), cf).expect("open"));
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

#[test]
fn shared_resources_isolation() {
    let (dir1, dir2) = (TempDir::new().expect("dir1"), TempDir::new().expect("dir2"));
    let res = shared_resources(512 * 1024, 2 * 1024 * 1024).expect("shared resources");
    let bc = res.block_cache.clone().expect("bc");
    let db1 = open_cfs(
        dir1.path(),
        test_db_opts(),
        vec![("default", test_cf_opts())],
        Some(res.clone()),
    )
    .expect("db1");
    let db2 = open_cfs(
        dir2.path(),
        test_db_opts(),
        vec![("default", test_cf_opts())],
        Some(res),
    )
    .expect("db2");
    let (wo, ro) = (WriteOptions::default(), ReadOptions::default());
    for i in 0..100 {
        let k = format!("same_key_{i:04}");
        db1.put(&wo, k.as_bytes(), format!("db1_val_{i}").as_bytes())
            .expect("put1");
        db2.put(&wo, k.as_bytes(), format!("db2_val_{i}").as_bytes())
            .expect("put2");
    }
    db1.flush().expect("flush1");
    db2.flush().expect("flush2");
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
    assert!(bc.stats().hits > 0);
}

#[test]
fn compression_roundtrip() {
    for comp in [CompressionType::Lz4, CompressionType::Snappy] {
        let dir = TempDir::new().expect("tempdir comp");
        let mut cf = test_cf_opts();
        cf.compression = comp;
        let (wo, ro) = (WriteOptions::default(), ReadOptions::default());
        let val = (0..1024).map(|i| (i % 13) as u8).collect::<Vec<u8>>();
        {
            let db = open_default(dir.path(), test_db_opts(), cf.clone()).expect("open");
            for i in 0..80 {
                db.put(&wo, format!("cmp_{i:03}").as_bytes(), &val)
                    .expect("put");
            }
            db.flush().expect("flush");
        }
        let db = open_default(dir.path(), test_db_opts(), cf).expect("reopen");
        assert_eq!(db.get(&ro, b"cmp_042").expect("get"), Some(val));
    }
}

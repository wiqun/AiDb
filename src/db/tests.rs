//! `DB` 顶层端到端白盒与故障注入测试矩阵.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;

use bytes::Bytes;
use parking_lot::Mutex;
use tempfile::TempDir;

use crate::cache::{BlockCache, BlockCacheConfig, TableCache, WriteBufferManager};
use crate::common::{
    ColumnFamilyOptions, CompactionFilter, CompactionPointReader, CompactionRemovalListener,
    DbOptions, Error, FaultFs, FaultRule, FilterDecision, MergeOperator, MergeOutput, PosixFs,
    ReadOptions, Result, WriteOptions,
};
use crate::db::{
    ColumnFamilyDescriptor, DB, DBSharedResources, IngestExternalFileOptions, WriteBatch,
};
use crate::sstable::{SSTableBuilderOptions, SstFileWriter};

#[test]
fn db_crud_get_pinned_multi_get_and_key_exists() {
    let dir = TempDir::new().expect("tempdir");
    let db = DB::open(dir.path(), DbOptions::for_testing()).expect("open");
    let wo = WriteOptions::default();
    let ro = ReadOptions::default();

    db.put(&wo, b"k1", b"v1").expect("put k1");
    db.put(&wo, b"k2", b"v2").expect("put k2");
    assert_eq!(db.get(&ro, b"k1").expect("get"), Some(b"v1".to_vec()));
    assert_eq!(
        db.get_pinned(&ro, b"k2").expect("pinned").as_deref(),
        Some(b"v2".as_slice())
    );
    assert!(db.key_exists(&ro, b"k1").expect("exists"));
    assert!(!db.key_exists(&ro, b"missing").expect("not exists"));

    db.delete(&wo, b"k1").expect("del");
    assert_eq!(db.get(&ro, b"k1").expect("get after del"), None);
    assert!(!db.key_exists(&ro, b"k1").expect("not exists"));

    let mg = db
        .multi_get(&ro, &[b"k1", b"k2", b"k3"])
        .expect("multi_get");
    assert_eq!(mg, vec![None, Some(b"v2".to_vec()), None]);
}

#[test]
fn db_cross_cf_atomic_write_batch_and_isolation() {
    let dir = TempDir::new().expect("tempdir");
    let cfs = vec![
        ColumnFamilyDescriptor::new("default", ColumnFamilyOptions::for_testing()),
        ColumnFamilyDescriptor::new("meta", ColumnFamilyOptions::for_testing()),
    ];
    let db = DB::open_cf(dir.path(), DbOptions::for_testing(), cfs).expect("open_cf");
    let default_cf = db.default_cf_handle();
    let meta_cf = db.cf_handle("meta").expect("meta cf");

    let mut batch = WriteBatch::new();
    batch.put_cf(&default_cf, b"shared_key", b"in_default");
    batch.put_cf(&meta_cf, b"shared_key", b"in_meta");
    db.write(&WriteOptions::default(), batch).expect("write");

    let ro = ReadOptions::default();
    assert_eq!(
        db.get_cf(&ro, &default_cf, b"shared_key").expect("def"),
        Some(b"in_default".to_vec())
    );
    assert_eq!(
        db.get_cf(&ro, &meta_cf, b"shared_key").expect("meta"),
        Some(b"in_meta".to_vec())
    );
}

#[test]
fn db_snapshot_isolation_and_bidirectional_iterator_bounds() {
    let dir = TempDir::new().expect("tempdir");
    let db = DB::open(dir.path(), DbOptions::for_testing()).expect("open");
    let wo = WriteOptions::default();

    db.put(&wo, b"a", b"1").expect("put a");
    db.put(&wo, b"b", b"2").expect("put b");
    db.put(&wo, b"c", b"3").expect("put c");
    db.put(&wo, b"d", b"4").expect("put d");

    let snap = db.snapshot();
    db.put(&wo, b"b", b"2_new").expect("overwrite b");
    db.delete(&wo, b"c").expect("delete c");
    db.put(&wo, b"e", b"5").expect("put e");

    let ro = ReadOptions::default();
    assert_eq!(snap.get(&ro, b"b").expect("snap b"), Some(b"2".to_vec()));
    assert_eq!(snap.get(&ro, b"c").expect("snap c"), Some(b"3".to_vec()));
    assert_eq!(snap.get(&ro, b"e").expect("snap e"), None);

    // 边界迭代器测试: [b, d)
    let bounded_ro = ReadOptions {
        iterate_lower_bound: Some(Bytes::from_static(b"b")),
        iterate_upper_bound: Some(Bytes::from_static(b"d")),
        ..ReadOptions::default()
    };
    let mut iter = snap.iter(bounded_ro).expect("snap iter");
    iter.seek_to_first();
    let mut fwd = Vec::new();
    while iter.valid() {
        fwd.push((iter.key().to_vec(), iter.value().to_vec()));
        iter.next();
    }
    iter.status().expect("ok");
    assert_eq!(
        fwd,
        vec![
            (b"b".to_vec(), b"2".to_vec()),
            (b"c".to_vec(), b"3".to_vec())
        ]
    );

    iter.seek_to_last();
    let mut bwd = Vec::new();
    while iter.valid() {
        bwd.push((iter.key().to_vec(), iter.value().to_vec()));
        iter.prev();
    }
    iter.status().expect("ok");
    fwd.reverse();
    assert_eq!(bwd, fwd);
}

#[test]
fn db_delete_range_memtable_sst_and_iterator() {
    let dir = TempDir::new().expect("tempdir");
    let db = DB::open(dir.path(), DbOptions::for_testing()).expect("open");
    let wo = WriteOptions::default();
    let ro = ReadOptions::default();

    for k in [b"a", b"b", b"c", b"d", b"e"] {
        db.put(&wo, k, k).expect("put");
    }
    db.delete_range(&wo, b"b", b"d").expect("dr mem");
    assert_eq!(db.get(&ro, b"b").expect("b"), None);
    assert_eq!(db.get(&ro, b"c").expect("c"), None);
    assert_eq!(db.get(&ro, b"d").expect("d"), Some(b"d".to_vec()));

    db.put(&wo, b"c", b"c_new").expect("put c_new");
    db.flush().expect("flush");
    assert_eq!(db.get(&ro, b"b").expect("b sst"), None);
    assert_eq!(db.get(&ro, b"c").expect("c sst"), Some(b"c_new".to_vec()));

    let mut it = db.iter(ro).expect("iter");
    it.seek_to_first();
    let mut keys = Vec::new();
    while it.valid() {
        keys.push(it.key().to_vec());
        it.next();
    }
    assert_eq!(
        keys,
        vec![b"a".to_vec(), b"c".to_vec(), b"d".to_vec(), b"e".to_vec()]
    );
}

struct SumMerge;
impl MergeOperator for SumMerge {
    fn name(&self) -> &str {
        "sum"
    }
    fn full_merge(&self, _k: &[u8], base: Option<&[u8]>, ops: &[&[u8]]) -> Result<MergeOutput> {
        let mut acc: i64 = base
            .and_then(|b| std::str::from_utf8(b).ok())
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        for op in ops {
            let v: i64 = std::str::from_utf8(op).unwrap_or("0").parse().unwrap_or(0);
            acc += v;
        }
        Ok(MergeOutput::Put(acc.to_string().into_bytes()))
    }
}

#[test]
fn db_merge_operator_across_memtable_sst_and_compaction() {
    let dir = TempDir::new().expect("tempdir");
    let mut cf_opts = ColumnFamilyOptions::for_testing();
    cf_opts.merge_operator = Some(Arc::new(SumMerge));
    let db = DB::open_cf(
        dir.path(),
        DbOptions::for_testing(),
        vec![ColumnFamilyDescriptor::new("default", cf_opts)],
    )
    .expect("open");
    let wo = WriteOptions::default();
    let ro = ReadOptions::default();

    db.put(&wo, b"cnt", b"10").expect("put");
    db.flush().expect("flush 1");
    db.merge(&wo, b"cnt", b"5").expect("merge 1");
    db.flush().expect("flush 2");
    db.merge(&wo, b"cnt", b"3").expect("merge 2");

    assert_eq!(db.get(&ro, b"cnt").expect("get"), Some(b"18".to_vec()));
    db.compact_range(None, None).expect("compact");
    assert_eq!(
        db.get(&ro, b"cnt").expect("get after compact"),
        Some(b"18".to_vec())
    );
}

struct ZeroDropFilter;
impl CompactionFilter for ZeroDropFilter {
    fn filter(&self, _level: usize, _user_key: &[u8], value: &[u8]) -> FilterDecision {
        if value == b"0" {
            FilterDecision::Remove
        } else {
            FilterDecision::Keep
        }
    }

    fn filter_with_reader(
        &self,
        level: usize,
        user_key: &[u8],
        value: &[u8],
        reader: &dyn CompactionPointReader,
    ) -> FilterDecision {
        let _ = reader.get(b"any_probe");
        self.filter(level, user_key, value)
    }
}

struct RecordingListener {
    removed: Mutex<Vec<Vec<u8>>>,
    db_holder: Mutex<Option<Arc<DB>>>,
}
impl CompactionRemovalListener for RecordingListener {
    fn on_latest_put_removed(&self, _cf_id: u32, user_key: &[u8]) {
        self.removed.lock().push(user_key.to_vec());
        if let Some(db) = self.db_holder.lock().as_ref() {
            // 验证 SuperVersion 已原子安装且重入 DB::get 不死锁
            let _ = db.get(&ReadOptions::default(), user_key);
        }
    }
}

#[test]
fn db_compaction_filter_with_reader_and_post_install_removal_listener() {
    let dir = TempDir::new().expect("tempdir");
    let listener = Arc::new(RecordingListener {
        removed: Mutex::new(Vec::new()),
        db_holder: Mutex::new(None),
    });
    let mut cf_opts = ColumnFamilyOptions::for_testing();
    cf_opts.compaction_filter = Some(Arc::new(ZeroDropFilter));
    cf_opts.compaction_removal_listener = Some(listener.clone());

    let db = Arc::new(
        DB::open_cf(
            dir.path(),
            DbOptions::for_testing(),
            vec![ColumnFamilyDescriptor::new("default", cf_opts)],
        )
        .expect("open"),
    );
    *listener.db_holder.lock() = Some(Arc::clone(&db));

    let wo = WriteOptions::default();
    db.put(&wo, b"keep", b"1").expect("put");
    db.put(&wo, b"drop_me", b"0").expect("put");
    db.compact_range(None, None).expect("compact");

    assert_eq!(listener.removed.lock().as_slice(), &[b"drop_me".to_vec()]);
    assert_eq!(
        db.get(&ReadOptions::default(), b"drop_me").expect("get"),
        None
    );
    *listener.db_holder.lock() = None;
}

#[test]
fn db_concurrent_group_commit_write_thread() {
    let dir = TempDir::new().expect("tempdir");
    let mut opts = DbOptions::for_testing();
    opts.group_commit_batch_us = 200;
    let db = Arc::new(DB::open(dir.path(), opts).expect("open"));

    let mut handles = Vec::new();
    for tid in 0..8usize {
        let db_c = Arc::clone(&db);
        handles.push(thread::spawn(move || {
            for j in 0..25usize {
                let k = format!("t{tid}-k{j:03}");
                db_c.put(&WriteOptions::default(), k.as_bytes(), b"val")
                    .expect("put");
            }
        }));
    }
    for h in handles {
        h.join().expect("join");
    }

    let ro = ReadOptions::default();
    for tid in 0..8usize {
        for j in 0..25usize {
            let k = format!("t{tid}-k{j:03}");
            assert_eq!(
                db.get(&ro, k.as_bytes()).expect("get"),
                Some(b"val".to_vec())
            );
        }
    }
}

#[test]
fn db_wal_crash_recovery_and_tail_truncation_with_fault_fs() {
    let dir = TempDir::new().expect("tempdir");
    let posix = Arc::new(PosixFs::new());
    let fault_fs = Arc::new(FaultFs::new(posix.clone()));
    fault_fs.set_rules(vec![FaultRule::DropUnsyncedOnCrash {
        path_prefix: dir.path().to_path_buf(),
    }]);

    let mut opts = DbOptions::for_testing();
    opts.fs = Some(fault_fs.clone());
    let db = DB::open(dir.path(), opts.clone()).expect("open");
    db.put(
        &WriteOptions {
            sync: true,
            ..WriteOptions::default()
        },
        b"synced",
        b"ok",
    )
    .expect("synced put");
    db.put(&WriteOptions::default(), b"unsynced", b"lost")
        .expect("unsynced put");
    drop(db.inner().dir_lock.lock().take());
    std::mem::forget(db); // 模拟未优雅关闭直接崩溃
    fault_fs.simulate_crash().expect("simulate crash");

    let mut reopen_opts = DbOptions::for_testing();
    reopen_opts.fs = Some(posix);
    let db2 = DB::open(dir.path(), reopen_opts).expect("reopen");
    assert_eq!(
        db2.get(&ReadOptions::default(), b"synced").expect("get"),
        Some(b"ok".to_vec())
    );
    assert_eq!(
        db2.get(&ReadOptions::default(), b"unsynced").expect("get"),
        None
    );
}

#[test]
fn db_background_error_switches_to_readonly_degraded_mode() {
    let dir = TempDir::new().expect("tempdir");
    let posix = Arc::new(PosixFs::new());
    let fault_fs = Arc::new(FaultFs::new(posix));

    let mut opts = DbOptions::for_testing();
    opts.fs = Some(fault_fs.clone());
    let db = DB::open(dir.path(), opts).expect("open");
    db.put(&WriteOptions::default(), b"k1", b"v1").expect("put");

    fault_fs.set_rules(vec![FaultRule::FailOnSync {
        path_prefix: dir.path().to_path_buf(),
    }]);
    let flush_res = db.flush();
    assert!(flush_res.is_err());

    // 显式触发背景态锁定时, 验证只读降级态阻止写入但仍可读
    db.inner().set_background_error(flush_res.unwrap_err());
    assert!(db.background_error().is_some());
    assert!(matches!(
        db.put(&WriteOptions::default(), b"k2", b"v2"),
        Err(Error::BackgroundError(_))
    ));
    assert_eq!(
        db.get(&ReadOptions::default(), b"k1")
            .expect("readonly get"),
        Some(b"v1".to_vec())
    );
}

#[test]
fn db_exclusive_dir_lock_blocks_second_open_even_without_wal() {
    let dir = TempDir::new().expect("tempdir");
    let mut opts = DbOptions::for_testing();
    opts.use_wal = false;
    let db1 = DB::open(dir.path(), opts.clone()).expect("open 1");
    assert!(DB::open(dir.path(), opts.clone()).is_err());
    drop(db1);
    let _db2 = DB::open(dir.path(), opts).expect("open 2 after drop");
}

#[test]
fn db_create_and_drop_column_family_and_reopen() {
    let dir = TempDir::new().expect("tempdir");
    let db = DB::open(dir.path(), DbOptions::for_testing()).expect("open");
    let cf_a = db
        .create_column_family("alpha", ColumnFamilyOptions::for_testing())
        .expect("create alpha");
    let cf_b = db
        .create_column_family("beta", ColumnFamilyOptions::for_testing())
        .expect("create beta");

    db.put_cf(&WriteOptions::default(), &cf_a, b"ka", b"va")
        .expect("put alpha");
    db.put_cf(&WriteOptions::default(), &cf_b, b"kb", b"vb")
        .expect("put beta");
    db.drop_column_family(&cf_b).expect("drop beta");
    assert!(matches!(
        db.put_cf(&WriteOptions::default(), &cf_b, b"kb2", b"vb2"),
        Err(Error::ColumnFamilyDropped(_))
    ));
    drop(db);

    let names = DB::list_column_families(dir.path(), &DbOptions::for_testing()).expect("list");
    assert_eq!(names, vec!["default".to_string(), "alpha".to_string()]);

    let db2 = DB::open_cf(
        dir.path(),
        DbOptions::for_testing(),
        vec![
            ColumnFamilyDescriptor::new("default", ColumnFamilyOptions::for_testing()),
            ColumnFamilyDescriptor::new("alpha", ColumnFamilyOptions::for_testing()),
        ],
    )
    .expect("reopen");
    let alpha2 = db2.cf_handle("alpha").expect("alpha2");
    assert_eq!(
        db2.get_cf(&ReadOptions::default(), &alpha2, b"ka")
            .expect("get"),
        Some(b"va".to_vec())
    );
}

#[test]
fn db_checkpoint_hardlink_independent_open() {
    let dir = TempDir::new().expect("tempdir");
    let ckpt_dir = dir.path().join("ckpt");
    let main_dir = dir.path().join("main");

    let db = DB::open(&main_dir, DbOptions::for_testing()).expect("open");
    let wo = WriteOptions::default();
    db.put(&wo, b"k1", b"v1").expect("put");
    db.flush().expect("flush");
    db.put(&wo, b"k2", b"v2_wal").expect("put wal");

    db.create_checkpoint(&ckpt_dir).expect("checkpoint");
    db.put(&wo, b"k1", b"mutated").expect("mutate main");
    db.put(&wo, b"k3", b"only_main").expect("put main");

    let ckpt_db = DB::open(&ckpt_dir, DbOptions::for_testing()).expect("open ckpt");
    let ro = ReadOptions::default();
    assert_eq!(ckpt_db.get(&ro, b"k1").expect("k1"), Some(b"v1".to_vec()));
    assert_eq!(
        ckpt_db.get(&ro, b"k2").expect("k2"),
        Some(b"v2_wal".to_vec())
    );
    assert_eq!(ckpt_db.get(&ro, b"k3").expect("k3"), None);
}

#[test]
fn db_ingest_external_file_zero_rewrite_with_global_seqno() {
    let dir = TempDir::new().expect("tempdir");
    let db_dir = dir.path().join("db");
    let ext_path = dir.path().join("ext.sst");

    let db = DB::open(&db_dir, DbOptions::for_testing()).expect("open");
    let wo = WriteOptions::default();
    db.put(&wo, b"k1", b"old_val").expect("put");

    let fs = PosixFs::new();
    let mut writer =
        SstFileWriter::open(&fs, &ext_path, SSTableBuilderOptions::default()).expect("open sst");
    writer.put(b"k1", b"ingested_val").expect("put k1");
    writer.put(b"k2", b"ingested_k2").expect("put k2");
    writer.finish().expect("finish sst");

    let cf = db.default_cf_handle();
    db.ingest_external_file(&cf, &[ext_path], IngestExternalFileOptions::default())
        .expect("ingest");

    let ro = ReadOptions::default();
    assert_eq!(
        db.get(&ro, b"k1").expect("k1"),
        Some(b"ingested_val".to_vec())
    );
    assert_eq!(
        db.get(&ro, b"k2").expect("k2"),
        Some(b"ingested_k2".to_vec())
    );
}

#[test]
fn db_multi_instance_shared_resources_and_isolation() {
    let dir = TempDir::new().expect("tempdir");
    let resources = DBSharedResources {
        block_cache: Some(
            BlockCache::new(BlockCacheConfig::with_capacity(1024 * 1024), None).expect("bc"),
        ),
        table_cache: Some(Arc::new(TableCache::new(32))),
        write_buffer_manager: Some(Arc::new(WriteBufferManager::new(4 * 1024 * 1024, false))),
    };

    let db1 = DB::open_cf_with_resources(
        dir.path().join("db1"),
        DbOptions::for_testing(),
        vec![ColumnFamilyDescriptor::new(
            "default",
            ColumnFamilyOptions::for_testing(),
        )],
        resources.clone(),
    )
    .expect("db1");
    let db2 = DB::open_cf_with_resources(
        dir.path().join("db2"),
        DbOptions::for_testing(),
        vec![ColumnFamilyDescriptor::new(
            "default",
            ColumnFamilyOptions::for_testing(),
        )],
        resources,
    )
    .expect("db2");

    db1.put(&WriteOptions::default(), b"same_key", b"from_db1")
        .expect("put1");
    db2.put(&WriteOptions::default(), b"same_key", b"from_db2")
        .expect("put2");
    db1.flush().expect("flush1");
    db2.flush().expect("flush2");

    let ro = ReadOptions::default();
    assert_eq!(
        db1.get(&ro, b"same_key").expect("g1"),
        Some(b"from_db1".to_vec())
    );
    assert_eq!(
        db2.get(&ro, b"same_key").expect("g2"),
        Some(b"from_db2".to_vec())
    );
    let _ = (AtomicBool::new(false), Ordering::Relaxed);
}

/// `[Regression]`: 后台 Flush 进行中并发关闭 `DB` 必须正常退出无死锁.
#[test]
fn drop_during_background_flush_no_deadlock() {
    let (tx, rx) = std::sync::mpsc::channel();
    thread::spawn(move || {
        for round in 0..5 {
            let dir = TempDir::new().expect("tempdir");
            let mut cf_opts = ColumnFamilyOptions::for_testing();
            cf_opts.write_buffer_size = 64 * 1024;
            let db = DB::open_cf(
                dir.path(),
                DbOptions::for_testing(),
                vec![ColumnFamilyDescriptor::new("default", cf_opts)],
            )
            .expect("open");
            let payload = vec![0xABu8; 80 * 1024];
            let k = format!("trigger_{round}");
            db.put(&WriteOptions::default(), k.as_bytes(), &payload)
                .expect("put");
            drop(db);
        }
        let _ = tx.send(());
    });
    rx.recv_timeout(std::time::Duration::from_secs(5))
        .expect("drop during background flush must not deadlock");
}

/// `[Regression]`: `CompactionFilter` 物理移除的键在重开 WAL 重放后绝不复活.
#[test]
fn compaction_filter_persists_after_reopen_single_and_multi_cf() {
    // 1. 单 CF: flush + compact_range 过滤后重开不复活
    let dir1 = TempDir::new().expect("dir1");
    let mut cf_filter = ColumnFamilyOptions::for_testing();
    cf_filter.compaction_filter = Some(Arc::new(ZeroDropFilter));
    {
        let db = DB::open_cf(
            dir1.path(),
            DbOptions::for_testing(),
            vec![ColumnFamilyDescriptor::new("default", cf_filter.clone())],
        )
        .expect("open1");
        let wo = WriteOptions::default();
        db.put(&wo, b"keep_1", b"1").expect("put keep");
        db.put(&wo, b"drop_1", b"0").expect("put drop");
        db.flush().expect("flush");
        db.compact_range(None, None).expect("compact");
    }
    {
        let db = DB::open_cf(
            dir1.path(),
            DbOptions::for_testing(),
            vec![ColumnFamilyDescriptor::new("default", cf_filter.clone())],
        )
        .expect("reopen1");
        let ro = ReadOptions::default();
        assert_eq!(db.get(&ro, b"drop_1").expect("get drop"), None);
        assert_eq!(
            db.get(&ro, b"keep_1").expect("get keep"),
            Some(b"1".to_vec())
        );
    }

    // 2. 多 CF: aux 未刷盘钉住旧 WAL, default 过滤后重开 aux 不丢且 default 不复活
    let dir2 = TempDir::new().expect("dir2");
    let cfs2 = vec![
        ColumnFamilyDescriptor::new("default", cf_filter.clone()),
        ColumnFamilyDescriptor::new("aux", ColumnFamilyOptions::for_testing()),
    ];
    {
        let db = DB::open_cf(dir2.path(), DbOptions::for_testing(), cfs2).expect("open2");
        let def_cf = db.default_cf_handle();
        let aux_cf = db.cf_handle("aux").expect("aux");
        let wo = WriteOptions::default();
        db.put_cf(&wo, &def_cf, b"keep_m", b"1").expect("put def");
        db.put_cf(&wo, &def_cf, b"drop_m", b"0")
            .expect("put def drop");
        db.put_cf(&wo, &aux_cf, b"aux_k", b"aux_v")
            .expect("put aux");
        db.flush_cf(&def_cf).expect("flush def");
        db.compact_range_cf(&def_cf, None, None)
            .expect("compact def");
    }
    {
        let cfs_reopen = vec![
            ColumnFamilyDescriptor::new("default", cf_filter),
            ColumnFamilyDescriptor::new("aux", ColumnFamilyOptions::for_testing()),
        ];
        let db = DB::open_cf(dir2.path(), DbOptions::for_testing(), cfs_reopen).expect("reopen2");
        let def_cf = db.default_cf_handle();
        let aux_cf = db.cf_handle("aux").expect("aux");
        let ro = ReadOptions::default();
        assert_eq!(db.get_cf(&ro, &def_cf, b"drop_m").expect("def drop"), None);
        assert_eq!(
            db.get_cf(&ro, &def_cf, b"keep_m").expect("def keep"),
            Some(b"1".to_vec())
        );
        assert_eq!(
            db.get_cf(&ro, &aux_cf, b"aux_k").expect("aux"),
            Some(b"aux_v".to_vec())
        );
    }
}

/// `[Regression]`: 并发 Flush 与 Compaction 期间版本号与键序保持一致.
#[test]
fn concurrent_flush_and_compact_preserves_order() {
    let dir = TempDir::new().expect("tempdir");
    let mut db_opts = DbOptions::for_testing();
    db_opts.max_background_flushes = 2;
    db_opts.max_background_compactions = 2;
    let mut cf_opts = ColumnFamilyOptions::for_testing();
    cf_opts.write_buffer_size = 64 * 1024;
    cf_opts.level0_compaction_trigger = 2;

    let db = Arc::new(
        DB::open_cf(
            dir.path(),
            db_opts.clone(),
            vec![ColumnFamilyDescriptor::new("default", cf_opts.clone())],
        )
        .expect("open"),
    );

    let mut handles = Vec::new();
    for tid in 0..4usize {
        let db_c = Arc::clone(&db);
        handles.push(thread::spawn(move || {
            let mut model = std::collections::BTreeMap::<Vec<u8>, Vec<u8>>::new();
            let wo = WriteOptions::default();
            for step in 0..120usize {
                let k_idx = (step * 7 + tid) % 24;
                let key = format!("t{tid}_k{k_idx:02}").into_bytes();
                match step % 5 {
                    0..=2 => {
                        let val = format!("v_{tid}_{step}_pad_{:0512}", step).into_bytes();
                        db_c.put(&wo, &key, &val).expect("put");
                        model.insert(key, val);
                    }
                    3 => {
                        db_c.delete(&wo, &key).expect("del");
                        model.remove(&key);
                    }
                    _ => {
                        let start = format!("t{tid}_k{:02}", k_idx.min(18)).into_bytes();
                        let end = format!("t{tid}_k{:02}", k_idx.min(18) + 4).into_bytes();
                        db_c.delete_range(&wo, &start, &end).expect("dr");
                        model.retain(|k, _| {
                            k.as_slice() < start.as_slice() || k.as_slice() >= end.as_slice()
                        });
                    }
                }
                if step % 23 == 0 {
                    db_c.flush().expect("flush");
                }
                if step % 41 == 0 {
                    db_c.compact_range(None, None).expect("compact");
                }
            }
            model
        }));
    }

    let mut expected = std::collections::BTreeMap::new();
    for h in handles {
        expected.extend(h.join().expect("join"));
    }

    let verify = |target: &DB| {
        let ro = ReadOptions::default();
        let mut it = target.iter(ro.clone()).expect("iter");
        it.seek_to_first();
        let mut actual = std::collections::BTreeMap::new();
        while it.valid() {
            actual.insert(it.key().to_vec(), it.value().to_vec());
            it.next();
        }
        it.status().expect("status");
        assert_eq!(actual, expected);
    };

    verify(&db);
    drop(db);
    let reopened = DB::open_cf(
        dir.path(),
        db_opts,
        vec![ColumnFamilyDescriptor::new("default", cf_opts)],
    )
    .expect("reopen");
    verify(&reopened);
}

/// `[Regression]`: 崩溃重启后新分配 WAL 文件号推进至旧崩溃 WAL 之后.
#[test]
fn open_db_advances_wal_number_past_crash_wal() {
    let dir = TempDir::new().expect("tempdir");
    let wo_sync = WriteOptions {
        sync: true,
        ..WriteOptions::default()
    };

    {
        let db1 = DB::open(dir.path(), DbOptions::for_testing()).expect("open 1");
        db1.put(&wo_sync, b"k1", b"v1").expect("put k1");
        drop(db1.inner().dir_lock.lock().take());
        std::mem::forget(db1);
    }
    {
        let db2 = DB::open(dir.path(), DbOptions::for_testing()).expect("open 2");
        db2.put(&wo_sync, b"k2", b"v2").expect("put k2");
        drop(db2.inner().dir_lock.lock().take());
        std::mem::forget(db2);
    }

    let db3 = DB::open(dir.path(), DbOptions::for_testing()).expect("open 3");
    let ro = ReadOptions::default();
    assert_eq!(db3.get(&ro, b"k1").expect("k1"), Some(b"v1".to_vec()));
    assert_eq!(db3.get(&ro, b"k2").expect("k2"), Some(b"v2".to_vec()));
}

#[test]
fn db_storage_metrics_reports_levels_memtables_snapshots_and_bg_counts() {
    let dir = TempDir::new().expect("tempdir");
    let db = DB::open_cf(
        dir.path(),
        DbOptions::for_testing(),
        vec![
            ColumnFamilyDescriptor::new("default", ColumnFamilyOptions::for_testing()),
            ColumnFamilyDescriptor::new("extra", ColumnFamilyOptions::for_testing()),
        ],
    )
    .expect("open multi-cf");

    let extra_cf = db.cf_handle("extra").expect("extra cf");
    let wo = WriteOptions::default();
    for i in 0..20u32 {
        db.put(&wo, format!("k_{i:02}").as_bytes(), b"val")
            .expect("put default");
        db.put_cf(&wo, &extra_cf, format!("e_{i:02}").as_bytes(), b"extra")
            .expect("put extra");
    }

    let m1 = db.storage_metrics();
    assert!(m1.latest_sequence >= 40);
    assert_eq!(m1.num_snapshots, 0);
    assert!(!m1.has_background_error);
    assert_eq!(m1.column_families.len(), 2);
    let def_m1 = m1
        .column_families
        .iter()
        .find(|c| c.name == "default")
        .expect("default cf metrics");
    assert!(def_m1.active_memtable_bytes > 0);
    assert!(def_m1.estimate_num_keys >= 20);

    let snap = db.snapshot();
    assert_eq!(db.storage_metrics().num_snapshots, 1);
    drop(snap);
    assert_eq!(db.storage_metrics().num_snapshots, 0);

    db.flush().expect("flush default");
    let m2 = db.storage_metrics();
    assert!(m2.flush_count >= 1);
    assert!(m2.total_sst_bytes > 0);
    let def_m2 = m2
        .column_families
        .iter()
        .find(|c| c.name == "default")
        .expect("default cf after flush");
    assert!(!def_m2.levels.is_empty());
    assert!(def_m2.levels[0].file_count >= 1);

    for i in 20..40u32 {
        db.put(&wo, format!("k_{i:02}").as_bytes(), b"val2")
            .expect("put default batch 2");
    }
    db.flush().expect("flush default 2");
    db.compact_range(None, None).expect("compact default");

    let m3 = db.storage_metrics();
    assert!(m3.compaction_count >= 1);
    let mut wb = WriteBatch::new();
    wb.put(b"wb_k1", b"wb_v1");
    db.write(&wo, wb).expect("write batch");
    let snap_stats = db.statistics().snapshot();
    assert!(snap_stats.op_counts[crate::common::DbOp::WriteBatch as usize] >= 1);
    assert_eq!(snap_stats.flush_count, m3.flush_count);
    assert_eq!(snap_stats.compaction_count, m3.compaction_count);
}

#[test]
fn db_storage_metrics_wal_bytes_grows_reclaims_and_zero_when_disabled() {
    let dir = TempDir::new().expect("tempdir");
    let mut opts = DbOptions::for_testing();
    opts.max_wal_size = 512;
    let db = DB::open(dir.path(), opts).expect("open db");
    let wo = WriteOptions::default();

    for i in 0..24u32 {
        db.put(&wo, format!("wk_{i:02}").as_bytes(), &[b'v'; 128])
            .expect("put");
    }

    let m1 = db.storage_metrics();
    let wal_files1 =
        crate::wal::scan_wal_files(&crate::common::PosixFs::new(), dir.path()).expect("scan wal");
    let disk_bytes1: u64 = wal_files1.iter().map(|f| f.file_size).sum();
    assert!(m1.wal_file_count >= 2);
    assert_eq!(m1.wal_file_count, wal_files1.len());
    assert_eq!(m1.total_wal_bytes, disk_bytes1);
    assert!(m1.total_wal_bytes > 512);

    db.flush().expect("flush");
    let m2 = db.storage_metrics();
    let wal_files2 = crate::wal::scan_wal_files(&crate::common::PosixFs::new(), dir.path())
        .expect("scan wal after flush");
    let disk_bytes2: u64 = wal_files2.iter().map(|f| f.file_size).sum();
    assert_eq!(m2.wal_file_count, 1);
    assert_eq!(wal_files2.len(), 1);
    assert_eq!(m2.total_wal_bytes, disk_bytes2);

    let dir_no_wal = TempDir::new().expect("tempdir no wal");
    let mut no_wal_opts = DbOptions::for_testing();
    no_wal_opts.use_wal = false;
    let db_no_wal = DB::open(dir_no_wal.path(), no_wal_opts).expect("open no wal");
    db_no_wal.put(&wo, b"k", b"v").expect("put no wal");
    let m_no_wal = db_no_wal.storage_metrics();
    assert_eq!(m_no_wal.total_wal_bytes, 0);
    assert_eq!(m_no_wal.wal_file_count, 0);
}

use std::sync::Arc;

use parking_lot::Mutex;
use tempfile::TempDir;

use crate::common::{
    ColumnFamilyOptions, CompactionFilter, CompactionPointReader, CompactionRemovalListener,
    CompressionType, DbOp, DbOptions, Error, FaultFs, FaultRule, FilterDecision, PosixFs,
    ReadOptions, WriteOptions,
};
use crate::db::db_impl::DB;
use crate::db::options::ColumnFamilyDescriptor;
use crate::manifest::DEFAULT_CF_NAME;
use crate::sstable::sst_path;

pub(super) fn test_db_opts() -> DbOptions {
    let mut opts = DbOptions::for_testing();
    opts.max_background_flushes = 1;
    opts.max_background_compactions = 1;
    opts
}

pub(super) fn test_cf_opts() -> ColumnFamilyOptions {
    let mut cf = ColumnFamilyOptions::for_testing();
    cf.write_buffer_size = 64 * 1024;
    cf.level0_compaction_trigger = 1;
    cf.level_compaction_dynamic_level_bytes = false;
    cf
}

fn open_test_db_with_opts(path: &std::path::Path, opts: DbOptions) -> DB {
    DB::open_cf(
        path,
        opts,
        vec![ColumnFamilyDescriptor::new(DEFAULT_CF_NAME, test_cf_opts())],
    )
    .expect("open")
}

pub(super) fn open_test_db(path: &std::path::Path) -> DB {
    open_test_db_with_opts(path, test_db_opts())
}

fn all_sst_files(ver: &crate::manifest::Version) -> Vec<u64> {
    let mut out = Vec::new();
    for lvl in 0..ver.max_levels() {
        for f in ver.level(lvl) {
            out.push(f.file_number);
        }
    }
    out
}

/// `[Regression]`: 迭代器持有期间阻止过时 SST 物理删除直至 Drop.
#[test]
fn iterator_pins_obsolete_sst_until_drop() {
    let dir = TempDir::new().expect("tempdir");
    let db = open_test_db(dir.path());
    let wo = WriteOptions::default();

    for i in 0..40u32 {
        let k = format!("k_{i:04}");
        let v = vec![b'v'; 256];
        db.put(&wo, k.as_bytes(), &v).expect("put");
    }
    db.compact_range(None, None).expect("compact to bottom");

    let old_sst_files = all_sst_files(
        &db.inner()
            .cf_registry
            .default_cf()
            .load_super_version()
            .version,
    );
    assert!(!old_sst_files.is_empty());

    // 打开迭代器并定位首键 (仅打开未消耗完毕), 使其持有的旧 SuperVersion 钉住旧 SST
    let mut iter = db.iter(ReadOptions::default()).expect("iter");
    iter.seek_to_first();
    assert!(iter.valid());

    for i in 0..40u32 {
        let k = format!("k_{i:04}");
        db.put(&wo, k.as_bytes(), b"new_val").expect("overwrite");
    }
    db.compact_range(None, None).expect("compact replacing SST");

    for fnum in &old_sst_files {
        assert!(
            sst_path(dir.path(), *fnum).exists(),
            "old SST {fnum} must stay alive while DBIterator holds old SuperVersion"
        );
    }

    let mut count = 0usize;
    while iter.valid() {
        assert_eq!(iter.value().len(), 256);
        count += 1;
        iter.next();
    }
    iter.status().expect("forward iter status");
    assert_eq!(count, 40);

    iter.seek_to_last();
    let mut rev_count = 0usize;
    while iter.valid() {
        assert_eq!(iter.value().len(), 256);
        rev_count += 1;
        iter.prev();
    }
    iter.status().expect("reverse iter status");
    assert_eq!(rev_count, 40);

    drop(iter);
    for fnum in &old_sst_files {
        assert!(
            !sst_path(dir.path(), *fnum).exists(),
            "old SST {fnum} must be removed once DBIterator drops"
        );
    }
}

/// `[Regression]`: FileDeletionGuard 与删列族期间保护在途读视图引用的过时 SST.
#[test]
fn guard_and_drop_cf_pin_obsolete_sst() {
    let dir = TempDir::new().expect("tempdir");
    let db = open_test_db(dir.path());
    let wo = WriteOptions::default();

    for i in 0..30u32 {
        db.put(&wo, format!("g_{i:04}").as_bytes(), &[b'a'; 256])
            .expect("put");
    }
    db.compact_range(None, None).expect("compact default");
    let pinned_default_ssts = all_sst_files(
        &db.inner()
            .cf_registry
            .default_cf()
            .load_super_version()
            .version,
    );
    assert!(!pinned_default_ssts.is_empty());

    // 1. arc_swap::Guard 存活期间不得清理旧 SST
    let guard = db.inner().cf_registry.default_cf().super_version.load();
    for i in 0..30u32 {
        db.delete(&wo, format!("g_{i:04}").as_bytes())
            .expect("delete");
    }
    db.compact_range(None, None).expect("compact deletes");
    for fnum in &pinned_default_ssts {
        assert!(sst_path(dir.path(), *fnum).exists());
    }
    drop(guard);
    db.inner().try_gc();
    for fnum in &pinned_default_ssts {
        assert!(!sst_path(dir.path(), *fnum).exists());
    }

    // 2. drop_column_family 存在在途 DBIterator 时延迟删 SST, 释放后立即清理
    let cf = db
        .create_column_family("temp_cf", test_cf_opts())
        .expect("create cf");
    for i in 0..20u32 {
        db.put_cf(&wo, &cf, format!("c_{i:04}").as_bytes(), &[b'c'; 256])
            .expect("put cf");
    }
    db.flush_cf(&cf).expect("flush cf");
    let cf_files: Vec<u64> = db
        .inner()
        .cf_registry
        .get_raw(cf.id())
        .expect("cf data")
        .load_super_version()
        .version
        .level(0)
        .iter()
        .map(|f| f.file_number)
        .collect();
    assert!(!cf_files.is_empty());

    let mut cf_iter = db.iter_cf(&cf, ReadOptions::default()).expect("cf iter");
    cf_iter.seek_to_first();
    db.drop_column_family(&cf).expect("drop cf");

    for fnum in &cf_files {
        assert!(sst_path(dir.path(), *fnum).exists());
    }
    let mut seen = 0usize;
    while cf_iter.valid() {
        seen += 1;
        cf_iter.next();
    }
    cf_iter.status().expect("cf iter ok");
    assert_eq!(seen, 20);

    drop(cf_iter);
    for fnum in &cf_files {
        assert!(!sst_path(dir.path(), *fnum).exists());
    }
    let _ = Arc::strong_count(db.inner().cf_registry.default_cf());
}

#[test]
fn compaction_removal_listener_preserves_long_keys_ge_8_bytes() {
    struct DropZeroFilter;
    impl CompactionFilter for DropZeroFilter {
        fn filter(&self, _level: usize, _user_key: &[u8], value: &[u8]) -> FilterDecision {
            if value == b"0" {
                FilterDecision::Remove
            } else {
                FilterDecision::Keep
            }
        }
    }

    struct CaptureListener(Mutex<Vec<Vec<u8>>>);
    impl CompactionRemovalListener for CaptureListener {
        fn on_latest_put_removed(&self, _cf_id: u32, user_key: &[u8]) {
            self.0.lock().push(user_key.to_vec());
        }
    }

    let dir = TempDir::new().expect("tempdir");
    let listener = Arc::new(CaptureListener(Mutex::new(Vec::new())));
    let mut cf_opts = test_cf_opts();
    cf_opts.compaction_filter = Some(Arc::new(DropZeroFilter));
    cf_opts.compaction_removal_listener = Some(listener.clone());

    let db = DB::open_cf(
        dir.path(),
        test_db_opts(),
        vec![ColumnFamilyDescriptor::new(DEFAULT_CF_NAME, cf_opts)],
    )
    .expect("open");
    let wo = WriteOptions::default();
    db.put(&wo, b"drop_7b", b"0").expect("put 7b");
    db.put(&wo, b"exact_8b", b"0").expect("put 8b");
    db.put(&wo, b"long_user_key_17b", b"0").expect("put 17b");
    db.put(&wo, b"keep_long_user_key", b"1").expect("put keep");
    db.compact_range(None, None).expect("compact");

    let removed = listener.0.lock().clone();
    assert_eq!(
        removed,
        vec![
            b"drop_7b".to_vec(),
            b"exact_8b".to_vec(),
            b"long_user_key_17b".to_vec(),
        ]
    );
}

struct SubkeyCrossCfFilter {
    meta_cf_id: u32,
    dropped_cf_id: u32,
    dropped_err_seen: Mutex<bool>,
}

impl CompactionFilter for SubkeyCrossCfFilter {
    fn filter(&self, _level: usize, _user_key: &[u8], _value: &[u8]) -> FilterDecision {
        FilterDecision::Keep
    }

    fn filter_with_reader(
        &self,
        _level: usize,
        user_key: &[u8],
        _value: &[u8],
        reader: &dyn CompactionPointReader,
    ) -> FilterDecision {
        if matches!(
            reader.get_cf(self.dropped_cf_id, b"probe"),
            Err(Error::ColumnFamilyDropped(_))
        ) {
            *self.dropped_err_seen.lock() = true;
        }
        let parent_key = &user_key[..user_key.len().min(4)];
        match reader.get_cf(self.meta_cf_id, parent_key) {
            Ok(Some(v)) if v == b"alive" => FilterDecision::Keep,
            _ => FilterDecision::Remove,
        }
    }
}

#[test]
fn compaction_point_reader_cross_cf_get_cf_and_dropped_cf() {
    let dir = TempDir::new().expect("tempdir");
    let db = open_test_db(dir.path());
    let temp_cf = db
        .create_column_family("temp_dropped", test_cf_opts())
        .expect("create temp");
    let dropped_cf_id = temp_cf.id();
    db.drop_column_family(&temp_cf).expect("drop temp");

    let filter = Arc::new(SubkeyCrossCfFilter {
        meta_cf_id: db.default_cf_handle().id(),
        dropped_cf_id,
        dropped_err_seen: Mutex::new(false),
    });
    let mut sub_opts = test_cf_opts();
    sub_opts.compaction_filter = Some(filter.clone());
    let sub_cf = db
        .create_column_family("subkey", sub_opts)
        .expect("create subkey");

    let wo = WriteOptions::default();
    db.put(&wo, b"k001", b"alive").expect("put meta");
    db.put_cf(&wo, &sub_cf, b"k001_f1", b"v1")
        .expect("put sub1");
    db.put_cf(&wo, &sub_cf, b"k002_f1", b"v2")
        .expect("put sub2");

    let gets_before = db.statistics().snapshot().op_counts[DbOp::Get as usize];
    db.compact_range_cf(&sub_cf, None, None)
        .expect("compact subkey");
    let gets_after = db.statistics().snapshot().op_counts[DbOp::Get as usize];

    assert_eq!(gets_before, gets_after);
    assert!(*filter.dropped_err_seen.lock());
    let ro = ReadOptions::default();
    assert_eq!(
        db.get_cf(&ro, &sub_cf, b"k001_f1").expect("get sub1"),
        Some(b"v1".to_vec())
    );
    assert_eq!(db.get_cf(&ro, &sub_cf, b"k002_f1").expect("get sub2"), None);
}

#[test]
fn compaction_point_reader_get_cf_checks_self_dropped() {
    let dir = TempDir::new().expect("tempdir");
    let db = open_test_db(dir.path());
    let cf = db
        .create_column_family("victim", test_cf_opts())
        .expect("create victim");
    let cf_data = db.inner().cf_registry.get_raw(cf.id()).expect("cf_data");
    let reader =
        crate::db::super_version::DbCompactionPointReader::new(Arc::clone(db.inner()), cf_data);
    db.drop_column_family(&cf).expect("drop victim");
    assert!(matches!(
        reader.get_cf(cf.id(), b"k"),
        Err(Error::ColumnFamilyDropped(id)) if id == cf.id()
    ));
}

#[test]
fn db_sync_wal_after_unsynced_rotation_survives_crash() {
    let dir = TempDir::new().expect("tempdir");
    let fault = Arc::new(FaultFs::new(Arc::new(PosixFs::new())));
    let drop_rule = FaultRule::DropUnsyncedOnCrash {
        path_prefix: dir.path().to_path_buf(),
    };
    fault.set_rules(vec![drop_rule.clone()]);
    let mut opts = test_db_opts();
    opts.fs = Some(fault.clone());
    opts.max_wal_size = 256;

    let db = open_test_db_with_opts(dir.path(), opts.clone());
    let wo = WriteOptions {
        sync: false,
        disable_wal: false,
        no_slowdown: false,
    };
    for i in 0..8u32 {
        db.put(&wo, format!("wk_{i:02}").as_bytes(), &[b'x'; 80])
            .expect("put");
    }
    fault.set_rules(vec![
        drop_rule.clone(),
        FaultRule::FailOnSync {
            path_prefix: dir.path().to_path_buf(),
        },
    ]);
    assert!(matches!(db.sync_wal(), Err(Error::Io(_))));

    fault.set_rules(vec![drop_rule]);
    db.sync_wal().expect("sync_wal ok");
    drop(db.inner().dir_lock.lock().take());
    std::mem::forget(db);
    fault.simulate_crash().expect("simulate crash");
    fault.clear_rules();

    let reopened = open_test_db_with_opts(dir.path(), opts);
    for i in 0..8u32 {
        let val = reopened
            .get(&ReadOptions::default(), format!("wk_{i:02}").as_bytes())
            .expect("get");
        assert_eq!(val, Some(vec![b'x'; 80]));
    }
}

#[test]
fn db_sync_wal_noop_without_wal_and_propagates_background_error() {
    let dir_no_wal = TempDir::new().expect("tempdir2");
    let mut no_wal_opts = test_db_opts();
    no_wal_opts.use_wal = false;
    let db_no_wal = DB::open(dir_no_wal.path(), no_wal_opts).expect("open no wal");
    db_no_wal.sync_wal().expect("no wal sync ok");
    drop(db_no_wal);

    let dir_bg = TempDir::new().expect("tempdir3");
    let fault_bg = Arc::new(FaultFs::new(Arc::new(PosixFs::new())));
    let mut opts_bg = test_db_opts();
    opts_bg.fs = Some(fault_bg.clone());
    let db_bg = DB::open_cf(
        dir_bg.path(),
        opts_bg,
        vec![ColumnFamilyDescriptor::new(DEFAULT_CF_NAME, test_cf_opts())],
    )
    .expect("open bg");
    db_bg
        .put(&WriteOptions::default(), b"bg_k", &[b'z'; 128])
        .expect("put bg");
    fault_bg.set_rules(vec![FaultRule::FailOnSync {
        path_prefix: dir_bg.path().to_path_buf(),
    }]);
    let flush_res = db_bg.flush();
    assert!(flush_res.is_err());
    db_bg.inner().set_background_error(flush_res.unwrap_err());
    assert!(db_bg.background_error().is_some());
    assert!(matches!(db_bg.sync_wal(), Err(Error::BackgroundError(_))));
}

fn assert_rotated_l1_tombstone_invariants(db: &DB, snap: &crate::db::Snapshot, deleted: &[u32]) {
    let ro = ReadOptions::default();
    let sv = db.inner().cf_registry.default_cf().load_super_version();
    let mut rotated_lvl_found = false;
    let mut surviving_boundary_checked = false;
    let mut iter = snap.iter(ro.clone()).expect("snap iter");
    for lvl in 1..sv.version.max_levels() {
        let files = sv.version.level(lvl);
        if files.len() < 3 {
            continue;
        }
        assert!(files.iter().filter(|f| f.has_range_tombstones).count() >= 2);
        for pair in files.windows(2) {
            assert!(pair[0].smallest_user_key() < pair[1].smallest_user_key());
            assert!(pair[0].largest_user_key() <= pair[1].smallest_user_key());
        }
        for f in &files[1..] {
            let boundary = f.smallest_user_key();
            assert!(snap.get(&ro, boundary).expect("snap boundary").is_some());
            iter.seek(boundary);
            assert!(iter.valid() && iter.key() == boundary);
            iter.seek_for_prev(boundary);
            assert!(iter.valid() && iter.key() == boundary);
            let idx: u32 = std::str::from_utf8(&boundary[1..])
                .expect("utf8")
                .parse()
                .expect("num");
            if !deleted.contains(&idx) {
                assert_eq!(db.get(&ro, boundary).expect("bget"), Some(vec![b'b'; 256]));
                surviving_boundary_checked = true;
            }
        }
        rotated_lvl_found = true;
    }
    assert!(rotated_lvl_found, "expected L1+ level with >= 3 SSTs");
    assert!(surviving_boundary_checked, "expected surviving boundary");
}

#[test]
fn range_tombstone_split_across_rotated_l1_ssts_preserves_boundary_reads() {
    let dir = TempDir::new().expect("tempdir");
    let mut cf_opts = test_cf_opts();
    cf_opts.compression = CompressionType::None;
    cf_opts.block_size = 256;
    cf_opts.target_file_size_base = 1024;
    cf_opts.max_subcompactions = 1;
    cf_opts.level0_compaction_trigger = 8;
    cf_opts.level0_slowdown_writes_trigger = 16;
    cf_opts.level0_stop_writes_trigger = 32;
    let db = DB::open_cf(
        dir.path(),
        test_db_opts(),
        vec![ColumnFamilyDescriptor::new(DEFAULT_CF_NAME, cf_opts)],
    )
    .expect("open");

    let wo = WriteOptions::default();
    for i in 0..24u32 {
        db.put(&wo, format!("k{i:03}").as_bytes(), &[b'a'; 256])
            .expect("put base");
    }
    db.flush().expect("flush base");
    db.compact_range(None, None).expect("compact base");

    // 持有活跃快照, 强制 L1+ 压实保留 RangeTombstone 而不丢弃
    let snap = db.snapshot();
    db.delete_range(&wo, b"k002", b"k022").expect("del range");
    let deleted = [3u32, 7, 11, 15, 19];
    for i in 0..24u32 {
        if !deleted.contains(&i) {
            db.put(&wo, format!("k{i:03}").as_bytes(), &[b'b'; 256])
                .expect("put override");
        }
    }
    db.compact_range(None, None).expect("compact l1");

    let ro = ReadOptions::default();
    for i in 0..24u32 {
        let key = format!("k{i:03}");
        assert_eq!(
            snap.get(&ro, key.as_bytes()).expect("sg"),
            Some(vec![b'a'; 256])
        );
        let expected = (!deleted.contains(&i)).then(|| vec![b'b'; 256]);
        assert_eq!(db.get(&ro, key.as_bytes()).expect("get"), expected);
    }
    assert_rotated_l1_tombstone_invariants(&db, &snap, &deleted);
}

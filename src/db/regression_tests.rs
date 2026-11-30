use std::sync::Arc;

use tempfile::TempDir;

use crate::common::{ColumnFamilyOptions, DbOptions, ReadOptions, WriteOptions};
use crate::db::background::gc_obsolete_files;
use crate::db::db_impl::DB;
use crate::db::options::ColumnFamilyDescriptor;
use crate::manifest::DEFAULT_CF_NAME;
use crate::sstable::sst_path;

fn test_db_opts() -> DbOptions {
    let mut opts = DbOptions::for_testing();
    opts.max_background_flushes = 1;
    opts.max_background_compactions = 1;
    opts
}

fn test_cf_opts() -> ColumnFamilyOptions {
    let mut cf = ColumnFamilyOptions::for_testing();
    cf.write_buffer_size = 64 * 1024;
    cf.level0_compaction_trigger = 1;
    cf.level_compaction_dynamic_level_bytes = false;
    cf
}

fn open_test_db(path: &std::path::Path) -> DB {
    DB::open_cf(
        path,
        test_db_opts(),
        vec![ColumnFamilyDescriptor::new(DEFAULT_CF_NAME, test_cf_opts())],
    )
    .expect("open")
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

    let old_sst_files = all_sst_files(&db.inner().default_cf.load_super_version().version);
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
    let pinned_default_ssts = all_sst_files(&db.inner().default_cf.load_super_version().version);
    assert!(!pinned_default_ssts.is_empty());

    // 1. arc_swap::Guard 存活期间不得清理旧 SST
    let guard = db.inner().default_cf.super_version.load();
    for i in 0..30u32 {
        db.delete(&wo, format!("g_{i:04}").as_bytes())
            .expect("delete");
    }
    db.compact_range(None, None).expect("compact deletes");
    for fnum in &pinned_default_ssts {
        assert!(sst_path(dir.path(), *fnum).exists());
    }
    drop(guard);
    gc_obsolete_files(db.inner());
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
        .get_cf_data(cf.id())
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
    let _ = Arc::strong_count(&db.inner().default_cf);
}

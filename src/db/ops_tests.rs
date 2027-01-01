//! `DB` 生命周期, 运维, 并发刷盘/压实与存储指标测试.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;

use tempfile::TempDir;

use crate::common::{ColumnFamilyOptions, DbOptions, ReadOptions, WriteOptions};
use crate::db::tests::ZeroDropFilter;
use crate::db::{ColumnFamilyDescriptor, DB, WriteBatch};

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
fn concurrent_snapshots_compaction_and_scans_preserve_versions_and_cleanup() {
    let dir = TempDir::new().expect("tempdir");
    let mut cf_opts = ColumnFamilyOptions::for_testing();
    cf_opts.write_buffer_size = 64 * 1024;
    let db = Arc::new(
        DB::open_cf(
            dir.path(),
            DbOptions::for_testing(),
            vec![ColumnFamilyDescriptor::new("default", cf_opts)],
        )
        .expect("open"),
    );
    let wo = WriteOptions::default();
    let ro = ReadOptions::default();
    for i in 0..64u32 {
        db.put(&wo, format!("k{i:02}").as_bytes(), b"v0")
            .expect("seed");
    }
    db.flush().expect("flush seed");
    let snap_v0 = db.snapshot();
    for i in 0..64u32 {
        db.put(&wo, format!("k{i:02}").as_bytes(), b"v1")
            .expect("v1");
    }
    db.flush().expect("flush v1");
    let snap_v1 = db.snapshot();

    let stop = Arc::new(AtomicBool::new(false));
    let mut readers = Vec::new();
    for _ in 0..2 {
        let db = Arc::clone(&db);
        let stop = Arc::clone(&stop);
        readers.push(thread::spawn(move || {
            let ro = ReadOptions::default();
            let mut round = 0u32;
            while !stop.load(Ordering::Relaxed) {
                let snap = db.snapshot();
                let key = format!("k{:02}", round % 64);
                let _ = snap.get(&ro, key.as_bytes()).expect("reader snapshot get");
                drop(snap);
                round += 1;
            }
        }));
    }
    let writer_db = Arc::clone(&db);
    let writer = thread::spawn(move || {
        let wo = WriteOptions::default();
        for round in 2..8u8 {
            for i in 0..64u32 {
                writer_db
                    .put(
                        &wo,
                        format!("k{i:02}").as_bytes(),
                        format!("v{round}").as_bytes(),
                    )
                    .expect("overwrite");
            }
            writer_db.flush().expect("flush round");
            writer_db.compact_range(None, None).expect("compact round");
        }
    });

    for _ in 0..16 {
        for i in 0..64u32 {
            let key = format!("k{i:02}");
            assert_eq!(
                snap_v0.get(&ro, key.as_bytes()).expect("v0"),
                Some(b"v0".to_vec())
            );
            assert_eq!(
                snap_v1.get(&ro, key.as_bytes()).expect("v1"),
                Some(b"v1".to_vec())
            );
        }
    }
    writer.join().expect("writer join");
    stop.store(true, Ordering::Relaxed);
    for h in readers {
        h.join().expect("reader join");
    }
    assert_eq!(
        snap_v0.get(&ro, b"k00").expect("v0 final"),
        Some(b"v0".to_vec())
    );
    assert_eq!(
        snap_v1.get(&ro, b"k63").expect("v1 final"),
        Some(b"v1".to_vec())
    );
    assert_eq!(db.storage_metrics().num_snapshots, 2);
    drop(snap_v0);
    drop(snap_v1);
    assert_eq!(db.storage_metrics().num_snapshots, 0);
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

#[test]
fn flush_cfs_barrier_persists_targets_and_reports_flushed_sequence() {
    let dir = TempDir::new().expect("tempdir");
    let mut opts = DbOptions::for_testing();
    opts.use_wal = false;
    let cf_opts = ColumnFamilyOptions::for_testing();
    let descriptors = vec![
        ColumnFamilyDescriptor::new("default", cf_opts.clone()),
        ColumnFamilyDescriptor::new("aux", cf_opts),
    ];
    {
        let db = DB::open_cf(dir.path(), opts.clone(), descriptors.clone()).expect("open");
        let default_cf = db.default_cf_handle();
        let aux_cf = db.cf_handle("aux").expect("aux handle");
        let wo = WriteOptions::default();
        assert_eq!(db.flushed_sequence_cf(&default_cf).expect("seq0"), 0);
        assert_eq!(db.flushed_sequence_cf(&aux_cf).expect("aux seq0"), 0);

        for i in 0..4u32 {
            db.put(&wo, format!("k{i}").as_bytes(), b"default-val")
                .expect("put default");
            db.put_cf(&wo, &aux_cf, format!("a{i}").as_bytes(), b"aux-val")
                .expect("put aux");
        }
        db.flush_cfs(&[&default_cf, &aux_cf])
            .expect("flush barrier");
        let s1 = db.flushed_sequence_cf(&default_cf).expect("seq1");
        let s2 = db.flushed_sequence_cf(&aux_cf).expect("aux seq1");
        assert!(s1 > 0 && s2 > 0, "both CFs must advance flushed_seq");
        assert!(db.durable_sequence() >= s1.max(s2));

        db.put(&wo, b"after_barrier", b"still-in-mem")
            .expect("put after barrier");
        db.flush_all_cfs().expect("flush all cfs");
        assert!(
            db.flushed_sequence_cf(&default_cf).expect("seq2")
                >= db.storage_metrics().latest_sequence
        );
    }

    let db2 = DB::open_cf(dir.path(), opts, descriptors).expect("reopen");
    let ro = ReadOptions::default();
    let aux_cf = db2.cf_handle("aux").expect("aux handle");
    for i in 0..4u32 {
        assert_eq!(
            db2.get(&ro, format!("k{i}").as_bytes())
                .expect("get default"),
            Some(b"default-val".to_vec())
        );
        assert_eq!(
            db2.get_cf(&ro, &aux_cf, format!("a{i}").as_bytes())
                .expect("get aux"),
            Some(b"aux-val".to_vec())
        );
    }
    assert_eq!(
        db2.get(&ro, b"after_barrier").expect("get after"),
        Some(b"still-in-mem".to_vec())
    );
}

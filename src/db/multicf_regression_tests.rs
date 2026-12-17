//! 多 `ColumnFamily`, `PrefixBloom`, 观测指标与 `WriteStall` 回归测试.

use std::sync::Arc;

use tempfile::TempDir;

use crate::common::{DbOp, Error, ReadOptions, WriteOptions};
use crate::db::WriteBatch;
use crate::db::db_impl::DB;
use crate::db::options::ColumnFamilyDescriptor;
use crate::db::regression_tests::{open_test_db, test_cf_opts, test_db_opts};
use crate::manifest::DEFAULT_CF_NAME;

#[test]
fn db_iter_pruning_and_cf_table_and_parallel_multicf() {
    let dir = TempDir::new().expect("tempdir");
    let mut cf_opts = test_cf_opts();
    cf_opts.level0_compaction_trigger = 16;
    cf_opts.level0_slowdown_writes_trigger = 20;
    cf_opts.level0_stop_writes_trigger = 36;
    let db = Arc::new(
        DB::open_cf(
            dir.path(),
            test_db_opts(),
            vec![
                ColumnFamilyDescriptor::new(DEFAULT_CF_NAME, cf_opts.clone()),
                ColumnFamilyDescriptor::new("sub", cf_opts.clone()),
            ],
        )
        .expect("open"),
    );
    let sub = db.cf_handle("sub").expect("sub");
    let wo = WriteOptions::default();

    // 1. Disjoint L0 SSTs + L1 SST + DeleteRange pruning
    db.put(&wo, b"a_01", b"v1").expect("put");
    db.put(&wo, b"a_02", b"v2").expect("put");
    db.flush().expect("f1");
    db.compact_range(None, None).expect("l1");

    db.put(&wo, b"m_01", b"mv1").expect("put");
    db.delete_range(&wo, b"m_01", b"m_02").expect("delr");
    db.flush().expect("f2");
    db.put(&wo, b"z_01", b"zv1").expect("put");
    db.flush().expect("f3");

    let ro_mid = ReadOptions {
        iterate_lower_bound: Some(bytes::Bytes::from_static(b"m_00")),
        iterate_upper_bound: Some(bytes::Bytes::from_static(b"z_00")),
        ..ReadOptions::default()
    };
    let mut it = db.iter(ro_mid).expect("iter");
    it.seek_to_first();
    assert!(!it.valid());
    let ro_tail = ReadOptions {
        iterate_lower_bound: Some(bytes::Bytes::from_static(b"y_00")),
        iterate_upper_bound: Some(bytes::Bytes::from_static(b"z_99")),
        ..ReadOptions::default()
    };
    let mut it_tail = db.iter(ro_tail).expect("iter tail");
    it_tail.seek_to_last();
    assert!(it_tail.valid());
    assert_eq!(it_tail.key(), b"z_01");
    assert_eq!(it_tail.value(), b"zv1");

    // 2. Concurrent multi-CF writes + long key (>256B) point seek
    let mut handles = Vec::new();
    for tid in 0..8u32 {
        let db_c = Arc::clone(&db);
        let sub_c = sub.clone();
        handles.push(std::thread::spawn(move || {
            let w = WriteOptions::default();
            for j in 0..20u32 {
                let mut wb = crate::WriteBatch::new();
                let mut long_k = vec![b'k'; 280];
                long_k[..4].copy_from_slice(&tid.to_be_bytes());
                long_k[4..8].copy_from_slice(&j.to_be_bytes());
                wb.put(&long_k, b"def_v");
                wb.put_cf(&sub_c, &long_k, b"sub_v");
                db_c.write(&w, wb).expect("wb");
            }
        }));
    }
    for h in handles {
        h.join().expect("join");
    }
    db.flush().expect("flush def");
    db.flush_cf(&sub).expect("flush sub");

    let ro = ReadOptions::default();
    let mut check_k = vec![b'k'; 280];
    check_k[..4].copy_from_slice(&5u32.to_be_bytes());
    check_k[4..8].copy_from_slice(&17u32.to_be_bytes());
    assert_eq!(
        db.get(&ro, &check_k).expect("get def").as_deref(),
        Some(b"def_v".as_slice())
    );
    assert_eq!(
        db.get_cf(&ro, &sub, &check_k).expect("get sub").as_deref(),
        Some(b"sub_v".as_slice())
    );

    // 3. cf_table create_cf / drop_cf sync
    let tmp_cf = db.create_column_family("tmp", cf_opts).expect("create");
    db.put_cf(&wo, &tmp_cf, b"tk", b"tv").expect("put tmp");
    assert_eq!(
        db.get_cf(&ro, &tmp_cf, b"tk").expect("get tmp").as_deref(),
        Some(b"tv".as_slice())
    );
    db.drop_column_family(&tmp_cf).expect("drop");
    assert!(matches!(
        db.get_cf(&ro, &tmp_cf, b"tk"),
        Err(Error::ColumnFamilyDropped(_))
    ));
}

#[test]
fn multicf_default_cf_writes_exceeding_total_wal_limit_no_stall() {
    let dir = TempDir::new().expect("tempdir");
    let mut db_opts = test_db_opts();
    db_opts.max_wal_size = 4096;
    db_opts.max_total_wal_size = 8192;
    let cf_opts = test_cf_opts();
    let db = DB::open_cf(
        dir.path(),
        db_opts,
        vec![
            ColumnFamilyDescriptor::new(DEFAULT_CF_NAME, cf_opts.clone()),
            ColumnFamilyDescriptor::new("sub", cf_opts.clone()),
            ColumnFamilyDescriptor::new("raft", cf_opts),
        ],
    )
    .expect("open");
    let sub = db.cf_handle("sub").expect("sub");
    let wo = WriteOptions::default();
    db.put_cf(&wo, &sub, b"cold_k", b"cold_v").expect("put sub");

    let val = [b'x'; 512];
    for i in 0..80u32 {
        db.put(&wo, format!("dk_{i:04}").as_bytes(), &val)
            .expect("put default");
    }
    let ro = ReadOptions::default();
    assert_eq!(
        db.get_cf(&ro, &sub, b"cold_k").expect("get sub").as_deref(),
        Some(b"cold_v".as_slice())
    );
    assert_eq!(
        db.get(&ro, b"dk_0079").expect("get def").as_deref(),
        Some(val.as_slice())
    );
}

#[test]
fn multicf_empty_cold_cf_does_not_pin_obsolete_wals() {
    let dir = TempDir::new().expect("tempdir");
    let mut db_opts = test_db_opts();
    db_opts.max_wal_size = 4096;
    db_opts.max_total_wal_size = 8192;
    let mut cf_opts = test_cf_opts();
    cf_opts.write_buffer_size = 64 * 1024;
    let db = DB::open_cf(
        dir.path(),
        db_opts,
        vec![
            ColumnFamilyDescriptor::new(DEFAULT_CF_NAME, cf_opts.clone()),
            ColumnFamilyDescriptor::new("sub", cf_opts.clone()),
            ColumnFamilyDescriptor::new("raft", cf_opts),
        ],
    )
    .expect("open");
    let wo = WriteOptions::default();
    let val = [b'x'; 512];
    for i in 0..300u32 {
        db.put(&wo, format!("dk_{i:04}").as_bytes(), &val)
            .expect("put default");
    }
    db.flush().expect("flush");
    let wals = std::fs::read_dir(dir.path())
        .expect("read_dir")
        .filter_map(|e| e.ok())
        .filter(|e| {
            e.file_name()
                .to_str()
                .is_some_and(|n| n.starts_with("wal_") && n.ends_with(".log"))
        })
        .count();
    assert!(
        wals <= 2,
        "empty cold CFs should not pin obsolete WALs, found {wals} files",
    );
}

#[test]
fn prefix_bloom_skips_unrelated_l0_sst_and_preserves_range_tombstones() {
    use crate::WriteBatch;
    use bytes::Bytes;

    struct ColonPrefix;
    impl crate::SliceTransform for ColonPrefix {
        fn name(&self) -> &str {
            "colon"
        }
        fn transform<'a>(&self, key: &'a [u8]) -> &'a [u8] {
            match key.iter().position(|&b| b == b':') {
                Some(idx) => &key[..=idx],
                None => key,
            }
        }
        fn in_domain(&self, key: &[u8]) -> bool {
            key.contains(&b':')
        }
    }

    let dir = TempDir::new().expect("tempdir");
    let mut cf_opts = test_cf_opts();
    cf_opts.prefix_extractor = Some(Arc::new(ColonPrefix));
    cf_opts.level0_compaction_trigger = 8;
    cf_opts.level0_slowdown_writes_trigger = 16;
    cf_opts.level0_stop_writes_trigger = 32;
    let db = DB::open_cf(
        dir.path(),
        test_db_opts(),
        vec![ColumnFamilyDescriptor::new(DEFAULT_CF_NAME, cf_opts)],
    )
    .expect("open");
    let cf = db.default_cf_handle();
    let wo = WriteOptions::default();

    // L0 SST #1: 仅含 p1: 与 p3:
    let mut wb1 = WriteBatch::new();
    wb1.put_cf_bytes(&cf, Bytes::from_static(b"p1:a"), Bytes::from_static(b"1"));
    wb1.put_cf_bytes(&cf, Bytes::from_static(b"p1:b"), Bytes::from_static(b"2"));
    wb1.put_cf_bytes(&cf, Bytes::from_static(b"p3:z"), Bytes::from_static(b"3"));
    db.write(&wo, wb1).expect("w1");
    db.flush().expect("flush1");

    // L0 SST #2: 仅含 p2:a 与跨区间范围墓碑 [p1:b, p1:c)
    let mut wb2 = WriteBatch::new();
    wb2.put_cf_bytes(&cf, Bytes::from_static(b"p2:a"), Bytes::from_static(b"20"));
    wb2.delete_range_cf_bytes(
        &cf,
        Bytes::from_static(b"p1:b"),
        Bytes::from_static(b"p1:c"),
    );
    db.write(&wo, wb2).expect("w2");
    db.flush().expect("flush2");

    // 扫描 p1: 区间 [p1:, p1;) 必须命中 p1:a 且被 L0 SST #2 的 RangeTombstone 正确屏蔽 p1:b
    let ro = ReadOptions {
        iterate_lower_bound: Some(Bytes::from_static(b"p1:")),
        iterate_upper_bound: Some(Bytes::from_static(b"p1;")),
        ..ReadOptions::default()
    };
    let mut it = db.iter(ro).expect("iter");
    it.seek(b"p1:");
    let mut got = Vec::new();
    while it.valid() && it.key() < b"p1;".as_slice() {
        got.push((it.key().to_vec(), it.value().to_vec()));
        it.next();
    }
    assert_eq!(got, vec![(b"p1:a".to_vec(), b"1".to_vec())]);

    // multi_get_pinned_cf 验证零拷贝多键点查
    let pinned = db
        .multi_get_pinned_cf(&ReadOptions::default(), &cf, &[b"p1:a", b"p1:b", b"p2:a"])
        .expect("mget");
    assert_eq!(pinned[0].as_deref(), Some(b"1".as_slice()));
    assert!(pinned[1].is_none());
    assert_eq!(pinned[2].as_deref(), Some(b"20".as_slice()));
}

#[test]
fn db_op_counts_and_durations_cover_all_write_and_read_primitives() {
    let dir = TempDir::new().expect("tempdir");
    let db = open_test_db(dir.path());
    let cf = db
        .create_column_family("extra", test_cf_opts())
        .expect("create extra cf");
    let wo = WriteOptions::default();
    let ro = ReadOptions::default();

    let before = db.statistics().snapshot();

    // 写入原语: default CF 与指定 CF 各执行 1 次
    db.put(&wo, b"k1", b"v1").expect("put");
    db.put_cf(&wo, &cf, b"k1", b"v1").expect("put_cf");
    db.merge(&wo, b"k1", b"m1").expect("merge");
    db.merge_cf(&wo, &cf, b"k1", b"m1").expect("merge_cf");
    db.delete(&wo, b"k1").expect("delete");
    db.delete_cf(&wo, &cf, b"k1").expect("delete_cf");
    db.delete_range(&wo, b"a", b"z").expect("delete_range");
    db.delete_range_cf(&wo, &cf, b"a", b"z")
        .expect("delete_range_cf");

    let mut wb = crate::WriteBatch::new();
    wb.put(b"kb", b"vb");
    db.write(&wo, wb).expect("write_batch");

    // 读取与快照原语
    let _ = db.get(&ro, b"kb").expect("get");
    let _ = db.multi_get(&ro, &[b"kb", b"missing"]).expect("multi_get");
    let _ = db.key_exists(&ro, b"kb").expect("key_exists");
    let snap = db.snapshot();
    let _ = snap.get(&ro, b"kb").expect("snap.get");
    let _ = snap.get_pinned(&ro, b"kb").expect("snap.get_pinned");
    let _it = db.iter(ro.clone()).expect("iter");
    let _snap_it = snap.iter(ro).expect("snap.iter");

    let after = db.statistics().snapshot();

    // 新库首次调用 (count == 0) 必命中 (count & 63) == 0 采样, 之后第 2 次不采样
    for (op, expected_count, expected_samples) in [
        (DbOp::Put, 2, 1),
        (DbOp::Merge, 2, 1),
        (DbOp::Delete, 2, 1),
        (DbOp::DeleteRange, 2, 1),
        (DbOp::WriteBatch, 1, 1),
        (DbOp::Get, 3, 1),
        (DbOp::MultiGet, 1, 1),
        (DbOp::KeyExists, 1, 1),
        (DbOp::Snapshot, 1, 1),
        (DbOp::Iter, 2, 1),
    ] {
        let idx = op as usize;
        assert_eq!(
            after.op_counts[idx] - before.op_counts[idx],
            expected_count,
            "op_counts delta mismatch for {op:?}"
        );
        assert_eq!(
            after.op_durations[idx].count - before.op_durations[idx].count,
            expected_samples,
            "op_durations sample count mismatch for {op:?}"
        );
    }
}

/// `[Regression]`: `Checkpoint` / `FileDeletionGuard` 释放后应立即补扫延迟回收的过期 `WAL`.
#[test]
fn file_deletion_guard_drop_purges_deferred_obsolete_wals() {
    let dir = TempDir::new().expect("tempdir");
    let mut opts = test_db_opts();
    opts.max_wal_size = 512;
    let db = DB::open(dir.path(), opts).expect("open db");
    let wo = WriteOptions::default();

    for i in 0..20u32 {
        db.put(&wo, format!("guard_k_{i:02}").as_bytes(), &[b'x'; 128])
            .expect("put");
    }

    let guard = db.inner().disable_file_deletions();
    db.flush().expect("flush under guard");

    let fs = crate::common::PosixFs::new();
    let during = crate::wal::scan_wal_files(&fs, dir.path()).expect("scan during guard");
    assert!(
        during.len() >= 2,
        "expected archived WALs retained during guard"
    );
    assert!(db.storage_metrics().wal_file_count >= 2);

    drop(guard);

    let after = crate::wal::scan_wal_files(&fs, dir.path()).expect("scan after guard drop");
    let disk_bytes: u64 = after.iter().map(|m| m.file_size).sum();
    assert_eq!(after.len(), 1);
    let m = db.storage_metrics();
    assert_eq!(m.wal_file_count, 1);
    assert_eq!(m.total_wal_bytes, disk_bytes);
}

/// `[Regression]`: 重启 `DB::open` 应立即清理编号 `< min_log_number` 的历史孤儿 `WAL`.
#[test]
fn open_db_purges_obsolete_wals_below_min_log() {
    let dir = TempDir::new().expect("tempdir");
    let wo = WriteOptions::default();
    {
        let db = DB::open(dir.path(), test_db_opts()).expect("open 1");
        db.put(&wo, b"k1", b"v1").expect("put");
        db.flush().expect("flush");
    }

    // 注入一个编号低于 min_log (000001) 的非空历史 WAL 模拟崩溃遗留
    let orphan_wal = crate::wal::wal_path(dir.path(), 1);
    std::fs::write(&orphan_wal, b"stale_wal_payload").expect("write orphan wal");
    assert!(orphan_wal.exists());

    let db2 = DB::open(dir.path(), test_db_opts()).expect("open 2");
    assert!(
        !orphan_wal.exists(),
        "orphan WAL < min_log should be purged on open"
    );
    let remaining = crate::wal::scan_wal_files(&crate::common::PosixFs::new(), dir.path())
        .expect("scan remaining wals");
    let m = db2.storage_metrics();
    assert_eq!(m.wal_file_count, remaining.len());
    assert_eq!(m.total_wal_bytes, 0);
}

/// `[Regression]`: 多 `ColumnFamily` 下宽松 CF 不得掩盖严格 CF 的 `WriteStall::Stop`.
#[test]
fn multicf_write_stall_stop_is_not_masked_by_looser_cf() {
    let dir = TempDir::new().expect("tempdir");
    let db_opts = test_db_opts();

    let mut strict_cf = test_cf_opts();
    strict_cf.max_write_buffer_number = 4;
    strict_cf.level0_compaction_trigger = 2;
    strict_cf.level0_slowdown_writes_trigger = 2;
    strict_cf.level0_stop_writes_trigger = 2;

    let mut loose_cf = test_cf_opts();
    loose_cf.max_write_buffer_number = 8;
    loose_cf.level0_compaction_trigger = 20;
    loose_cf.level0_slowdown_writes_trigger = 20;
    loose_cf.level0_stop_writes_trigger = 20;

    let db = DB::open_cf(
        dir.path(),
        db_opts,
        vec![
            ColumnFamilyDescriptor::new(DEFAULT_CF_NAME, strict_cf),
            ColumnFamilyDescriptor::new("loose", loose_cf),
        ],
    )
    .expect("open");
    let loose = db.cf_handle("loose").expect("loose");
    let wo = WriteOptions::default();

    // 暂停后台 Compaction 拾取以确定性累积 L0 文件数量 (先写 loose 再写 strict, 避免自死锁)
    let _hold_compact = db.inner().file_lifecycle.lock_compacting();
    for i in 0..3u32 {
        db.put_cf(&wo, &loose, format!("l_{i}").as_bytes(), b"v")
            .expect("put loose");
        db.flush_cf(&loose).expect("flush loose");
    }
    for i in 0..2u32 {
        db.put(&wo, format!("s_{i}").as_bytes(), b"v")
            .expect("put strict");
        db.flush().expect("flush strict");
    }

    let no_slow = WriteOptions {
        no_slowdown: true,
        ..WriteOptions::default()
    };
    let err = db
        .put_cf(&no_slow, &loose, b"blocked", b"v")
        .expect_err("strict CF Stop must reject no_slowdown write");
    assert!(matches!(err, Error::Busy(_)));
    drop(_hold_compact);
}

/// `[Regression]`: 3 列族复用预解析 `cf_mems` 与无收集流式应用 (单写与并发组提交跨 WAL 冻结恢复).
#[test]
fn multicf_three_cf_single_and_grouped_wal_freeze_streaming_apply() {
    let dir = TempDir::new().expect("tempdir");
    let mut db_opts = test_db_opts();
    db_opts.max_total_wal_size = 32 * 1024;
    db_opts.group_commit_batch_us = 10_000;

    let db = Arc::new(
        DB::open_cf(
            dir.path(),
            db_opts.clone(),
            vec![
                ColumnFamilyDescriptor::new(DEFAULT_CF_NAME, test_cf_opts()),
                ColumnFamilyDescriptor::new("subkey", test_cf_opts()),
                ColumnFamilyDescriptor::new("raft_meta", test_cf_opts()),
            ],
        )
        .expect("open 3 cf"),
    );
    let subkey = db.cf_handle("subkey").expect("subkey");
    let raft_meta = db.cf_handle("raft_meta").expect("raft_meta");
    let wo = WriteOptions::default();

    // 1. 单列族非 default 快速路径 + 三列族单批原子提交
    let mut single_non_default = WriteBatch::new();
    single_non_default.put_cf(&subkey, b"s0", b"v0");
    db.write(&wo, single_non_default)
        .expect("single non-default");

    let mut tri_batch = WriteBatch::new();
    tri_batch.put(b"d0", b"vd0");
    tri_batch.put_cf(&subkey, b"s1", b"vs1");
    tri_batch.put_cf(&raft_meta, b"r0", b"vr0");
    db.write(&wo, tri_batch).expect("tri batch");

    // 2. 8 线程并发三列族写入跨 max_total_wal_size 冻结
    let val = vec![b'x'; 2048];
    let mut handles = Vec::with_capacity(8);
    for tid in 0..8usize {
        let db_c = Arc::clone(&db);
        let sub_c = subkey.clone();
        let meta_c = raft_meta.clone();
        let v_c = val.clone();
        handles.push(std::thread::spawn(move || {
            for round in 0..6usize {
                let mut wb = WriteBatch::new();
                let tag = format!("t{tid}_r{round}");
                wb.put(tag.as_bytes(), &v_c);
                wb.put_cf(&sub_c, tag.as_bytes(), &v_c);
                wb.put_cf(&meta_c, tag.as_bytes(), b"applied");
                db_c.write(&WriteOptions::default(), wb)
                    .expect("concurrent tri cf write");
            }
        }));
    }
    for h in handles {
        h.join().expect("join");
    }
    drop(db);

    let reopened = DB::open_cf(
        dir.path(),
        db_opts,
        vec![
            ColumnFamilyDescriptor::new(DEFAULT_CF_NAME, test_cf_opts()),
            ColumnFamilyDescriptor::new("subkey", test_cf_opts()),
            ColumnFamilyDescriptor::new("raft_meta", test_cf_opts()),
        ],
    )
    .expect("reopen 3 cf");
    let sub2 = reopened.cf_handle("subkey").expect("subkey2");
    let meta2 = reopened.cf_handle("raft_meta").expect("raft_meta2");
    assert_eq!(
        reopened
            .get(&ReadOptions::default(), b"d0")
            .expect("d0")
            .as_deref(),
        Some(b"vd0".as_slice())
    );
    assert_eq!(
        reopened
            .get_cf(&ReadOptions::default(), &sub2, b"s0")
            .expect("s0")
            .as_deref(),
        Some(b"v0".as_slice())
    );
    assert_eq!(
        reopened
            .get_cf(&ReadOptions::default(), &sub2, b"s1")
            .expect("s1")
            .as_deref(),
        Some(b"vs1".as_slice())
    );
    assert_eq!(
        reopened
            .get_cf(&ReadOptions::default(), &meta2, b"r0")
            .expect("r0")
            .as_deref(),
        Some(b"vr0".as_slice())
    );
    for tid in 0..8usize {
        for round in 0..6usize {
            let tag = format!("t{tid}_r{round}");
            assert!(
                reopened
                    .get(&ReadOptions::default(), tag.as_bytes())
                    .expect("get def")
                    .is_some()
            );
            assert!(
                reopened
                    .get_cf(&ReadOptions::default(), &sub2, tag.as_bytes())
                    .expect("get sub")
                    .is_some()
            );
            assert_eq!(
                reopened
                    .get_cf(&ReadOptions::default(), &meta2, tag.as_bytes())
                    .expect("get meta")
                    .as_deref(),
                Some(b"applied".as_slice())
            );
        }
    }
}

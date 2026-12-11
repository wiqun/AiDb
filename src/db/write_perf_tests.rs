//! 写路径性能优化与回归白盒/集成接缝测试.

use std::sync::Arc;

use tempfile::TempDir;

use crate::common::{
    ColumnFamilyOptions, CompressionType, DbOptions, MergeOperator, MergeOutput, ReadOptions,
    Result, WriteOptions,
};
use crate::db::{ColumnFamilyDescriptor, DB, WriteBatch};
use crate::manifest::DEFAULT_CF_NAME;

struct AppendMerge;

impl MergeOperator for AppendMerge {
    fn name(&self) -> &'static str {
        "append-merge"
    }

    fn full_merge(
        &self,
        _key: &[u8],
        existing_value: Option<&[u8]>,
        operands: &[&[u8]],
    ) -> Result<MergeOutput> {
        let mut out = existing_value.map_or_else(Vec::new, |v| v.to_vec());
        for op in operands {
            out.extend_from_slice(op);
        }
        Ok(MergeOutput::Put(out))
    }
}

#[test]
fn flush_dedups_overwritten_keys_respecting_snapshots_and_merge() {
    // 1. 无快照高频覆写: 20 key 各覆写 50 次 (约 500 KiB) -> Flush 后必须去重为 20 条 (< 64 KiB)
    let dir1 = TempDir::new().expect("tempdir1");
    let mut cf1 = ColumnFamilyOptions::for_testing();
    cf1.write_buffer_size = 4 * 1024 * 1024;
    cf1.compression = CompressionType::None;
    let db1 = DB::open_cf(
        dir1.path(),
        DbOptions::for_testing(),
        vec![ColumnFamilyDescriptor::new(DEFAULT_CF_NAME, cf1)],
    )
    .expect("open db1");
    let wo = WriteOptions::default();
    let ro = ReadOptions::default();

    for round in 0..50u32 {
        let val = vec![b'a' + (round % 26) as u8; 512];
        for k in 0..20u32 {
            let key = format!("k_{k:02}");
            db1.put(&wo, key.as_bytes(), &val).expect("put");
        }
    }
    db1.flush().expect("flush db1");
    let flush_bytes = db1.statistics().snapshot().flush_written_bytes;
    assert!(
        flush_bytes < 64 * 1024,
        "expected deduped flush_written_bytes < 64 KiB, got {flush_bytes}"
    );
    let expected_last = vec![b'a' + (49 % 26) as u8; 512];
    for k in 0..20u32 {
        let key = format!("k_{k:02}");
        assert_eq!(
            db1.get(&ro, key.as_bytes()).expect("get"),
            Some(expected_last.clone())
        );
    }

    // 2. 活跃快照条带必须完整保留历史可见版本
    let dir2 = TempDir::new().expect("tempdir2");
    let mut cf2 = ColumnFamilyOptions::for_testing();
    cf2.write_buffer_size = 4 * 1024 * 1024;
    cf2.merge_operator = Some(Arc::new(AppendMerge));
    let db2 = DB::open_cf(
        dir2.path(),
        DbOptions::for_testing(),
        vec![ColumnFamilyDescriptor::new(DEFAULT_CF_NAME, cf2)],
    )
    .expect("open db2");

    db2.put(&wo, b"k1", b"v1").expect("put v1");
    let snap1 = db2.snapshot();
    db2.put(&wo, b"k1", b"v2").expect("put v2");
    let snap2 = db2.snapshot();
    db2.put(&wo, b"k1", b"v3").expect("put v3");
    db2.put(&wo, b"k1", b"v4").expect("put v4");

    // Delete 必须遮蔽下层 SST 中的旧值
    db2.put(&wo, b"kd", b"base").expect("put kd");
    db2.flush().expect("flush base");
    db2.delete(&wo, b"kd").expect("delete kd");

    // Merge 操作数必须在同一 MemTable Flush 中全部保留并正确折叠
    db2.put(&wo, b"km", b"0").expect("put km");
    db2.merge(&wo, b"km", b"1").expect("merge 1");
    db2.merge(&wo, b"km", b"2").expect("merge 2");

    db2.flush().expect("flush all");

    assert_eq!(snap1.get(&ro, b"k1").expect("s1"), Some(b"v1".to_vec()));
    assert_eq!(snap2.get(&ro, b"k1").expect("s2"), Some(b"v2".to_vec()));
    assert_eq!(db2.get(&ro, b"k1").expect("cur"), Some(b"v4".to_vec()));
    assert_eq!(db2.get(&ro, b"kd").expect("kd"), None);
    assert_eq!(db2.get(&ro, b"km").expect("km"), Some(b"012".to_vec()));
}

#[test]
fn write_batch_compact_roundtrip_and_stall_fast_path() {
    let dir = TempDir::new().expect("tempdir");
    let mut cf_opts = ColumnFamilyOptions::for_testing();
    cf_opts.level0_compaction_trigger = 1;
    cf_opts.level0_slowdown_writes_trigger = 1;
    cf_opts.level0_stop_writes_trigger = 4;
    cf_opts.merge_operator = Some(Arc::new(AppendMerge));

    let db = DB::open_cf(
        dir.path(),
        DbOptions::for_testing(),
        vec![ColumnFamilyDescriptor::new(
            DEFAULT_CF_NAME,
            cf_opts.clone(),
        )],
    )
    .expect("open");
    let extra = db
        .create_column_family("extra", cf_opts.clone())
        .expect("cf");
    let def = db.default_cf_handle();
    let wo = WriteOptions::default();
    let ro = ReadOptions::default();

    let mut batch = crate::db::WriteBatch::with_capacity(8);
    batch.put(b"k1", b"v1");
    batch.put(b"k2", b"v2");
    batch.delete(b"k2");
    batch.merge(b"km", b"a");
    batch.merge(b"km", b"b");
    batch.put_cf_bytes(
        &extra,
        bytes::Bytes::from_static(b"ek1"),
        bytes::Bytes::from_static(b"ev1"),
    );
    batch.delete_range(b"r0", b"r9");
    batch.put_cf(&def, b"r5", b"after");
    db.write(&wo, batch).expect("write compact batch");

    assert_eq!(db.get(&ro, b"k1").expect("k1"), Some(b"v1".to_vec()));
    assert_eq!(db.get(&ro, b"k2").expect("k2"), None);
    assert_eq!(db.get(&ro, b"km").expect("km"), Some(b"ab".to_vec()));
    assert_eq!(
        db.get_cf(&ro, &extra, b"ek1").expect("ek1"),
        Some(b"ev1".to_vec())
    );
    assert_eq!(db.get(&ro, b"r5").expect("r5"), Some(b"after".to_vec()));

    // Flush 产生 1 个 L0 SST 后, stall_fast_ok 必须精确失效并拦截 no_slowdown=true
    db.flush().expect("flush l0");
    let no_slow = WriteOptions {
        no_slowdown: true,
        ..Default::default()
    };
    let err = db
        .put(&no_slow, b"blocked", b"val")
        .expect_err("must reject when L0 >= trigger");
    assert!(matches!(err, crate::common::Error::Busy(_)));

    drop(db);
    let reopened = DB::open_cf(
        dir.path(),
        DbOptions::for_testing(),
        vec![
            ColumnFamilyDescriptor::new(DEFAULT_CF_NAME, cf_opts.clone()),
            ColumnFamilyDescriptor::new("extra", cf_opts),
        ],
    )
    .expect("reopen");
    assert_eq!(reopened.get(&ro, b"km").expect("km"), Some(b"ab".to_vec()));
    assert_eq!(
        reopened
            .get_cf(&ro, &reopened.cf_handle("extra").unwrap(), b"ek1")
            .expect("ek1"),
        Some(b"ev1".to_vec())
    );
}

#[test]
fn concurrent_writers_preserve_monotonic_visibility() {
    let dir = TempDir::new().expect("tempdir");
    let mut opts = DbOptions::for_testing();
    opts.group_commit_batch_us = 0;
    let db = Arc::new(DB::open(dir.path(), opts).expect("open"));
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let wo = WriteOptions::default();

    let mut writers = Vec::new();
    for tid in 0..4usize {
        let db_c = Arc::clone(&db);
        writers.push(std::thread::spawn(move || {
            for seq in 0..200u64 {
                let key = format!("cw_{tid}_{seq:04}");
                db_c.put(&wo, key.as_bytes(), &seq.to_le_bytes())
                    .expect("put");
            }
        }));
    }

    let mut readers = Vec::new();
    for _ in 0..2usize {
        let db_c = Arc::clone(&db);
        let stop_c = Arc::clone(&stop);
        readers.push(std::thread::spawn(move || {
            let ro = ReadOptions::default();
            while !stop_c.load(std::sync::atomic::Ordering::Relaxed) {
                for tid in 0..4usize {
                    let key = format!("cw_{tid}_0050");
                    if let Some(val) = db_c.get(&ro, key.as_bytes()).expect("get") {
                        assert_eq!(val.len(), 8);
                    }
                }
            }
        }));
    }

    for w in writers {
        w.join().expect("writer join");
    }
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    for r in readers {
        r.join().expect("reader join");
    }

    let ro = ReadOptions::default();
    for tid in 0..4usize {
        for seq in 0..200u64 {
            let key = format!("cw_{tid}_{seq:04}");
            assert_eq!(
                db.get(&ro, key.as_bytes()).expect("final get"),
                Some(seq.to_le_bytes().to_vec())
            );
        }
    }
}

#[test]
fn pipelined_concurrent_overwrite_with_frequent_flushes() {
    let dir = TempDir::new().expect("tempdir");
    let mut db_opts = DbOptions::for_testing();
    db_opts.max_background_flushes = 2;
    db_opts.max_background_compactions = 2;
    let mut cf_opts = ColumnFamilyOptions::for_testing();
    cf_opts.write_buffer_size = 64 * 1024;
    cf_opts.max_write_buffer_number = 4;

    let db = Arc::new(
        DB::open_cf(
            dir.path(),
            db_opts.clone(),
            vec![ColumnFamilyDescriptor::new(
                DEFAULT_CF_NAME,
                cf_opts.clone(),
            )],
        )
        .expect("open"),
    );
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let wo = WriteOptions::default();

    let mut writers = Vec::new();
    for tid in 0..4usize {
        let db_c = Arc::clone(&db);
        writers.push(std::thread::spawn(move || {
            for round in 0..400u64 {
                let k = format!("ov_{:04}", (tid * 17 + round as usize) % 128);
                let val = vec![b'a' + (round % 26) as u8; 512];
                db_c.put(&wo, k.as_bytes(), &val).expect("put");
            }
        }));
    }

    let mut readers = Vec::new();
    for _ in 0..2usize {
        let db_c = Arc::clone(&db);
        let stop_c = Arc::clone(&stop);
        readers.push(std::thread::spawn(move || {
            let ro = ReadOptions::default();
            while !stop_c.load(std::sync::atomic::Ordering::Relaxed) {
                for i in 0..32u32 {
                    let k = format!("ov_{i:04}");
                    if let Some(v) = db_c.get(&ro, k.as_bytes()).expect("get") {
                        assert_eq!(v.len(), 512);
                    }
                }
            }
        }));
    }

    for w in writers {
        w.join().expect("writer join");
    }
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    for r in readers {
        r.join().expect("reader join");
    }
    assert!(db.storage_metrics().flush_count >= 1);

    let ro = ReadOptions::default();
    let mut snapshot_vals = Vec::with_capacity(128);
    for i in 0..128u32 {
        let k = format!("ov_{i:04}");
        snapshot_vals.push((
            k.clone(),
            db.get(&ro, k.as_bytes()).expect("get before reopen"),
        ));
    }
    drop(db);

    let reopened = DB::open_cf(
        dir.path(),
        db_opts,
        vec![ColumnFamilyDescriptor::new(DEFAULT_CF_NAME, cf_opts)],
    )
    .expect("reopen");
    for (k, expected) in snapshot_vals {
        assert_eq!(
            reopened.get(&ro, k.as_bytes()).expect("get after reopen"),
            expected
        );
    }
}

#[test]
fn single_write_after_full_active_mem_rotates_wal_before_appending() {
    let dir = TempDir::new().expect("tempdir");
    let mut db_opts = DbOptions::for_testing();
    db_opts.max_background_flushes = 1;
    let mut cf_opts = ColumnFamilyOptions::for_testing();
    cf_opts.write_buffer_size = 64 * 1024;
    cf_opts.max_write_buffer_number = 4;

    let db = DB::open_cf(
        dir.path(),
        db_opts.clone(),
        vec![ColumnFamilyDescriptor::new(
            DEFAULT_CF_NAME,
            cf_opts.clone(),
        )],
    )
    .expect("open");
    let wo = WriteOptions::default();
    let ro = ReadOptions::default();

    db.put(&wo, b"seed", &[b's'; 64]).expect("seed put");
    let active_mem = Arc::clone(
        &db.inner()
            .cf_registry
            .default_cf()
            .super_version
            .load()
            .active_mem,
    );
    active_mem
        .put(b"fill_active", &[b'f'; 64 * 1024], 100)
        .expect("fill active");
    db.inner()
        .next_seq
        .fetch_max(101, std::sync::atomic::Ordering::Relaxed);
    db.inner()
        .committed_seq
        .fetch_max(100, std::sync::atomic::Ordering::Release);

    let sync_wo = WriteOptions {
        sync: true,
        ..Default::default()
    };
    db.put(&sync_wo, b"after_full", b"must_survive")
        .expect("put after full");

    // 等待后台 Flush 刷盘并回收旧 WAL
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let m = db.storage_metrics();
        let imm_empty = db
            .inner()
            .cf_registry
            .default_cf()
            .super_version
            .load()
            .imm_mems
            .is_empty();
        if m.flush_count >= 1 && imm_empty {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for background flush"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }

    drop(db);

    let reopened = DB::open_cf(
        dir.path(),
        db_opts,
        vec![ColumnFamilyDescriptor::new(DEFAULT_CF_NAME, cf_opts)],
    )
    .expect("reopen");
    assert_eq!(
        reopened.get(&ro, b"after_full").expect("get after reopen"),
        Some(b"must_survive".to_vec())
    );
}

#[test]
fn multicf_write_rotates_wal_before_appending_when_active_mem_full() {
    let dir = TempDir::new().expect("tempdir");
    let db_opts = DbOptions::for_testing();
    let mut cf_opts = ColumnFamilyOptions::for_testing();
    cf_opts.write_buffer_size = 64 * 1024;
    let db = DB::open_cf(
        dir.path(),
        db_opts,
        vec![
            ColumnFamilyDescriptor::new(DEFAULT_CF_NAME, cf_opts.clone()),
            ColumnFamilyDescriptor::new("sub", cf_opts),
        ],
    )
    .expect("open");
    let sub = db.cf_handle("sub").expect("sub");
    let wo = WriteOptions::default();

    db.put_cf(&wo, &sub, b"seed", &[b's'; 64]).expect("seed");
    let sub_cf = db.inner().cf_registry.get_live(sub.id()).expect("sub cf");
    let sub_mem = Arc::clone(&sub_cf.super_version.load().active_mem);
    sub_mem
        .put(b"fill_sub", &[b'f'; 64 * 1024], 100)
        .expect("fill sub");
    db.inner()
        .next_seq
        .fetch_max(101, std::sync::atomic::Ordering::Relaxed);
    db.inner()
        .committed_seq
        .fetch_max(100, std::sync::atomic::Ordering::Release);

    let wal_before = db
        .inner()
        .wal
        .lock()
        .as_ref()
        .expect("wal")
        .active_file_number();
    let wal_before_path = crate::wal::wal_path(dir.path(), wal_before);
    let wal_before_len = std::fs::metadata(&wal_before_path).expect("meta").len();

    let mut batch = WriteBatch::new();
    batch.put(b"def_k", b"def_v");
    batch.put_cf(&sub, b"sub_after_full", b"must_survive");
    db.write(
        &WriteOptions {
            sync: true,
            ..Default::default()
        },
        batch,
    )
    .expect("multicf write");

    // 写 WAL 前若已正确预冻结轮转, 新批不得追加进旧 WAL 文件
    let wal_len_after = std::fs::metadata(&wal_before_path)
        .expect("meta after")
        .len();
    assert_eq!(
        wal_len_after, wal_before_len,
        "multicf write must rotate WAL before appending when a target active_mem is full"
    );
}

#[test]
fn multicf_apply_ops_prevalidates_all_cfs_without_partial_uncommitted_state() {
    let dir = TempDir::new().expect("tempdir");
    let cf_opts = ColumnFamilyOptions::for_testing();
    let db = DB::open_cf(
        dir.path(),
        DbOptions::for_testing(),
        vec![
            ColumnFamilyDescriptor::new(DEFAULT_CF_NAME, cf_opts.clone()),
            ColumnFamilyDescriptor::new("sub", cf_opts),
        ],
    )
    .expect("open");
    let sub = db.cf_handle("sub").expect("sub");

    let sub_cf = db.inner().cf_registry.get_live(sub.id()).expect("sub cf");
    let _frozen = sub_cf.super_version.load().active_mem.freeze();

    let mut batch = WriteBatch::new();
    batch.delete_range(b"a", b"z");
    batch.put_cf(&sub, b"k", b"v");
    let payload = batch.into_payload();

    let cfs_guard = db.inner().cf_registry.read_cfs();
    let mut cf_mems = Vec::new();
    let err = crate::db::write_batch_apply::apply_ops_to_cf_mems(
        1,
        2,
        payload.iter_mem_ops(),
        &cfs_guard,
        &mut cf_mems,
    )
    .expect_err("frozen second CF must reject batch");
    assert!(matches!(err, crate::common::Error::InvalidState(_)));

    let def_mem = &db
        .inner()
        .cf_registry
        .default_cf()
        .super_version
        .load()
        .active_mem;
    assert!(def_mem.is_empty());
    assert!(!def_mem.has_range_tombstones());
    assert!(def_mem.raw_range_tombstones().is_empty());
}

#[test]
fn logical_write_bytes_counts_user_kv_even_when_wal_disabled() {
    let dir = TempDir::new().expect("tempdir");
    let db = DB::open(dir.path(), DbOptions::for_testing()).expect("open");
    let wo_no_wal = WriteOptions {
        disable_wal: true,
        ..Default::default()
    };
    db.put(&wo_no_wal, b"k123", b"v56789").expect("put");
    assert_eq!(db.statistics().snapshot().logical_write_bytes, 10);

    let mut batch = WriteBatch::new();
    batch.put(b"aa", b"bbb");
    batch.delete(b"cc");
    db.write(&wo_no_wal, batch).expect("batch");
    assert_eq!(db.statistics().snapshot().logical_write_bytes, 17);
}

#[test]
fn parallel_write_group_crossing_buffer_limit_freezes_without_followup_write() {
    let dir = TempDir::new().expect("tempdir");
    let mut db_opts = DbOptions::for_testing();
    db_opts.group_commit_batch_us = 20_000;
    db_opts.max_background_flushes = 1;
    let mut cf_opts = ColumnFamilyOptions::for_testing();
    cf_opts.write_buffer_size = 64 * 1024;
    cf_opts.max_write_buffer_number = 4;

    let db = Arc::new(
        DB::open_cf(
            dir.path(),
            db_opts,
            vec![ColumnFamilyDescriptor::new(DEFAULT_CF_NAME, cf_opts)],
        )
        .expect("open"),
    );

    // 4 线程 * 4 ops/batch = 16 ops (>= PARALLEL_MEMTABLE_MIN_OPS), 总载荷 > 32 KiB
    let barrier = Arc::new(std::sync::Barrier::new(4));
    let mut handles = Vec::new();
    for tid in 0..4usize {
        let db_c = Arc::clone(&db);
        let bar_c = Arc::clone(&barrier);
        handles.push(std::thread::spawn(move || {
            let mut batch = WriteBatch::new();
            let val = vec![b'x'; 4500];
            for j in 0..4usize {
                batch.put(format!("pf_{tid}_{j}").as_bytes(), &val);
            }
            bar_c.wait();
            db_c.write(&WriteOptions::default(), batch).expect("write");
        }));
    }
    for h in handles {
        h.join().expect("join");
    }

    // 组返回后无任何后续写入, 必须已触发冻结或已完成后台 Flush
    let m = db.storage_metrics();
    let has_imm = !db
        .inner()
        .cf_registry
        .default_cf()
        .super_version
        .load()
        .imm_mems
        .is_empty();
    assert!(
        has_imm || m.flush_count >= 1,
        "parallel write group crossing write_buffer_size must freeze without follow-up writes"
    );

    // 连续两波并行写组突发后, 所有键均可读且冻结/刷盘不丢失
    for wave in 0..2usize {
        let wave_bar = Arc::new(std::sync::Barrier::new(4));
        let mut wave_handles = Vec::new();
        for tid in 0..4usize {
            let db_c = Arc::clone(&db);
            let bar_c = Arc::clone(&wave_bar);
            wave_handles.push(std::thread::spawn(move || {
                let mut batch = WriteBatch::new();
                let val = vec![b'w'; 4500];
                for j in 0..4usize {
                    batch.put(format!("pf_w{wave}_{tid}_{j}").as_bytes(), &val);
                }
                bar_c.wait();
                db_c.write(&WriteOptions::default(), batch)
                    .expect("wave write");
            }));
        }
        for h in wave_handles {
            h.join().expect("wave join");
        }
    }
    let ro = ReadOptions::default();
    for wave in 0..2usize {
        for tid in 0..4usize {
            for j in 0..4usize {
                let k = format!("pf_w{wave}_{tid}_{j}");
                assert!(
                    db.get(&ro, k.as_bytes()).expect("get wave").is_some(),
                    "missing key {k} after two-wave parallel burst"
                );
            }
        }
    }
}

#[test]
fn grouped_write_after_wal_limit_freeze_uses_new_memtable() {
    let dir = TempDir::new().expect("tempdir");
    let mut db_opts = DbOptions::for_testing();
    db_opts.group_commit_batch_us = 50_000;
    db_opts.max_total_wal_size = 32 * 1024;
    let mut cf_opts = ColumnFamilyOptions::for_testing();
    cf_opts.write_buffer_size = 32 * 1024 * 1024;
    let db = Arc::new(
        DB::open_cf(
            dir.path(),
            db_opts,
            vec![ColumnFamilyDescriptor::new(DEFAULT_CF_NAME, cf_opts)],
        )
        .expect("open"),
    );

    // 8 线程并发 Put 8 KiB: WAL 总量超限冻结后, 同组写入必须落到新 MemTable
    let barrier = Arc::new(std::sync::Barrier::new(8));
    let handles: Vec<_> = (0..8usize)
        .map(|tid| {
            let db_c = Arc::clone(&db);
            let bar_c = Arc::clone(&barrier);
            std::thread::spawn(move || {
                let val = vec![b'x'; 8 * 1024];
                bar_c.wait();
                db_c.put(&WriteOptions::default(), format!("k{tid}").as_bytes(), &val)
            })
        })
        .collect();
    for h in handles {
        h.join()
            .expect("join")
            .expect("put must not hit frozen MemTable");
    }
    let ro = ReadOptions::default();
    for tid in 0..8usize {
        assert!(
            db.get(&ro, format!("k{tid}").as_bytes())
                .expect("get")
                .is_some()
        );
    }
}

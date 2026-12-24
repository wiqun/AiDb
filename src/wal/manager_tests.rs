use super::*;
use crate::common::PosixFs;

#[test]
fn wal_filename_parse_and_scan_sorted() {
    assert_eq!(parse_wal_filename("wal_000001.log"), Some(1));
    assert_eq!(parse_wal_filename("wal_123.log"), Some(123));
    assert_eq!(parse_wal_filename("wal_abc.log"), None);
    assert_eq!(parse_wal_filename("000001.sst"), None);

    let dir = tempfile::tempdir().unwrap();
    let fs = PosixFs::new();
    for name in ["wal_000010.log", "wal_000002.log", "000001.sst", "CURRENT"] {
        fs.create_writable(&dir.path().join(name)).unwrap();
    }
    let scanned = scan_wal_files(&fs, dir.path()).unwrap();
    let nums: Vec<u64> = scanned.iter().map(|m| m.file_number).collect();
    assert_eq!(nums, vec![2, 10]);
}

#[test]
fn wal_manager_write_rotate_and_purge() {
    let dir = tempfile::tempdir().unwrap();
    let fs = Arc::new(PosixFs::new());
    let stats = Arc::new(Statistics::new());
    let cfg = WalConfig {
        max_wal_size: 40,
        max_total_wal_size: 100,
        preallocate_size: 64 * 1024,
        sync_on_write: false,
    };

    let mut mgr = WALManager::open(fs.clone(), dir.path(), 1, cfg, Some(stats.clone())).unwrap();
    let ops = [BatchOpRef::Put {
        cf_id: 0,
        key: b"k1",
        value: &[b'x'; 50],
    }];
    let out = mgr.append_batch(1, &ops, true).unwrap();
    assert!(out.needs_rotate);
    assert_eq!(mgr.oldest_wal_number(), 1);

    mgr.rotate(2).unwrap();
    assert_eq!(mgr.active_file_number(), 2);
    // 旧文件必须已被截断至实际写入字节, 无预分配零尾
    assert_eq!(
        fs.metadata_len(&wal_path(dir.path(), 1)).unwrap(),
        out.bytes_written as u64
    );

    let out2 = mgr.append_batch(2, &ops, false).unwrap();
    assert!(out2.exceeds_total_wal_limit);

    // min_log_number=10 应只删除归档文件 1, 绝不删除当前活跃文件 2
    let removed = mgr.purge_obsolete(10).unwrap();
    assert_eq!(removed, vec![1]);
    assert!(!fs.exists(&wal_path(dir.path(), 1)));
    assert!(fs.exists(&wal_path(dir.path(), 2)));
    assert!(stats.snapshot().wal_written_bytes > 0);
    mgr.close().unwrap();
}

#[test]
fn wal_preallocate_spare_rotation_leaves_no_temp_and_recovers() {
    let dir = tempfile::tempdir().unwrap();
    let fs = Arc::new(PosixFs::new());
    let cfg = WalConfig {
        max_wal_size: 1,
        max_total_wal_size: 1024,
        preallocate_size: 128 * 1024,
        sync_on_write: false,
    };
    let mut mgr = WALManager::open(fs.clone(), dir.path(), 1, cfg, None).unwrap();
    let active_len = fs.metadata_len(&wal_path(dir.path(), 1)).unwrap();
    assert_eq!(active_len, cfg.preallocate_size);

    let out = mgr.append_batch(1, &put_op(b"k1"), true).unwrap();
    assert!(out.needs_rotate);
    mgr.rotate(2).unwrap();
    assert_eq!(
        fs.metadata_len(&wal_path(dir.path(), 1)).unwrap(),
        out.bytes_written as u64
    );
    assert_eq!(
        fs.metadata_len(&wal_path(dir.path(), 2)).unwrap(),
        cfg.preallocate_size
    );
    mgr.append_batch(2, &put_op(b"k2"), true).unwrap();
    mgr.close().unwrap();

    let leftovers: Vec<_> = fs
        .read_dir(dir.path())
        .unwrap()
        .into_iter()
        .filter(|p| is_spare_wal_temp(p))
        .collect();
    assert!(leftovers.is_empty(), "stale spare WAL temp: {leftovers:?}");

    let mut iter = crate::wal::WalRecoveryIter::open(fs, dir.path(), 1, None).unwrap();
    assert_eq!(iter.next_batch().unwrap().unwrap().file_number, 1);
    assert_eq!(iter.next_batch().unwrap().unwrap().file_number, 2);
    assert!(iter.next_batch().unwrap().is_none());
}

#[test]
fn wal_rotate_with_sync_false_skips_fsync() {
    let dir = tempfile::tempdir().unwrap();
    let posix = Arc::new(PosixFs::new());
    let fault = Arc::new(crate::common::FaultFs::new(posix));
    let mut mgr =
        WALManager::open(fault.clone(), dir.path(), 1, WalConfig::default(), None).unwrap();
    let ops = [BatchOpRef::Put {
        cf_id: 0,
        key: b"k",
        value: b"v",
    }];
    mgr.append_batch(1, &ops, false).unwrap();
    fault.set_rules(vec![crate::common::FaultRule::FailOnSync {
        path_prefix: dir.path().to_path_buf(),
    }]);
    mgr.rotate_with_sync(2, false).unwrap();
    assert_eq!(mgr.active_file_number(), 2);
    mgr.append_batch(2, &ops, false).unwrap();
    assert!(matches!(mgr.rotate(3), Err(Error::Io(_))));
}

#[test]
fn wal_take_obsolete_detaches_without_io() {
    let dir = tempfile::tempdir().unwrap();
    let fs = Arc::new(PosixFs::new());
    let mut mgr = WALManager::open(fs.clone(), dir.path(), 1, WalConfig::default(), None).unwrap();
    let ops = [BatchOpRef::Put {
        cf_id: 0,
        key: b"k1",
        value: &[b'v'; 32],
    }];
    let out = mgr.append_batch(1, &ops, false).unwrap();
    mgr.rotate_with_sync(2, false).unwrap();
    let out2 = mgr.append_batch(2, &ops, false).unwrap();
    assert_eq!(mgr.archived_wals().len(), 1);

    let taken = mgr.take_obsolete(2);
    assert_eq!(taken.len(), 1);
    assert_eq!(taken[0].file_number, 1);
    assert!(mgr.archived_wals().is_empty());
    assert_eq!(mgr.total_wal_bytes(), out2.bytes_written as u64);
    assert!(fs.exists(&wal_path(dir.path(), 1)));
    assert!(fs.exists(&wal_path(dir.path(), 2)));
    assert_eq!(taken[0].file_size, out.bytes_written as u64);
}

#[cfg(test)]
fn put_op(key: &[u8]) -> [BatchOpRef<'_>; 1] {
    [BatchOpRef::Put {
        cf_id: 0,
        key,
        value: b"v1",
    }]
}

#[test]
fn wal_sync_flushes_unsynced_archived_and_skips_taken_obsolete() {
    let dir = tempfile::tempdir().unwrap();
    let fault = Arc::new(crate::common::FaultFs::new(Arc::new(PosixFs::new())));
    fault.set_rules(vec![crate::common::FaultRule::DropUnsyncedOnCrash {
        path_prefix: dir.path().to_path_buf(),
    }]);
    let mut mgr =
        WALManager::open(fault.clone(), dir.path(), 1, WalConfig::default(), None).unwrap();
    mgr.append_batch(1, &put_op(b"k1"), false).unwrap();
    mgr.rotate_with_sync(2, false).unwrap();
    mgr.append_batch(2, &put_op(b"k2"), false).unwrap();
    mgr.rotate_with_sync(3, false).unwrap();
    mgr.append_batch(3, &put_op(b"k3"), false).unwrap();

    let _ = mgr.take_obsolete(2);
    fault.set_rules(vec![
        crate::common::FaultRule::DropUnsyncedOnCrash {
            path_prefix: dir.path().to_path_buf(),
        },
        crate::common::FaultRule::FailOnSync {
            path_prefix: wal_path(dir.path(), 2),
        },
    ]);
    assert!(matches!(mgr.sync(), Err(Error::Io(_))));

    // 保留对已淘汰文件 1 的 FailOnSync, 确认 sync() 绝不触碰它
    fault.set_rules(vec![
        crate::common::FaultRule::DropUnsyncedOnCrash {
            path_prefix: dir.path().to_path_buf(),
        },
        crate::common::FaultRule::FailOnSync {
            path_prefix: wal_path(dir.path(), 1),
        },
    ]);
    mgr.sync().unwrap();
    drop(mgr);
    fault.simulate_crash().unwrap();
    fault.clear_rules();

    let mut iter = crate::wal::WalRecoveryIter::open(fault, dir.path(), 2, None).unwrap();
    assert_eq!(iter.next_batch().unwrap().unwrap().file_number, 2);
    assert_eq!(iter.next_batch().unwrap().unwrap().file_number, 3);
    assert!(iter.next_batch().unwrap().is_none());
}

#[test]
fn wal_close_flushes_unsynced_archived_and_survives_crash() {
    let dir = tempfile::tempdir().unwrap();
    let fault = Arc::new(crate::common::FaultFs::new(Arc::new(PosixFs::new())));
    fault.set_rules(vec![crate::common::FaultRule::DropUnsyncedOnCrash {
        path_prefix: dir.path().to_path_buf(),
    }]);
    let mut mgr =
        WALManager::open(fault.clone(), dir.path(), 1, WalConfig::default(), None).unwrap();
    mgr.append_batch(1, &put_op(b"k1"), false).unwrap();
    mgr.rotate_with_sync(2, false).unwrap();
    mgr.append_batch(2, &put_op(b"k2"), false).unwrap();
    mgr.close().unwrap();

    fault.simulate_crash().unwrap();
    fault.clear_rules();

    let mut iter = crate::wal::WalRecoveryIter::open(fault, dir.path(), 1, None).unwrap();
    assert_eq!(iter.next_batch().unwrap().unwrap().file_number, 1);
    assert_eq!(iter.next_batch().unwrap().unwrap().file_number, 2);
    assert!(iter.next_batch().unwrap().is_none());
}

#[test]
fn wal_metrics_handle_tracks_open_append_rotate_and_obsolete() {
    let dir = tempfile::tempdir().unwrap();
    let fs = Arc::new(PosixFs::new());
    let cfg = WalConfig {
        max_wal_size: 40,
        max_total_wal_size: 1024,
        preallocate_size: 0,
        sync_on_write: false,
    };

    // 先写入 1 个历史 WAL 并关闭, 验证 reopen 时即包含归档文件与当前活跃文件
    let mut mgr1 = WALManager::open(fs.clone(), dir.path(), 1, cfg, None).unwrap();
    let out1 = mgr1.append_batch(1, &put_op(b"k1"), true).unwrap();
    mgr1.close().unwrap();

    let mut mgr2 = WALManager::open(fs.clone(), dir.path(), 2, cfg, None).unwrap();
    let handle = mgr2.metrics_handle();
    assert_eq!(handle.total_wal_bytes(), out1.bytes_written as u64);
    assert_eq!(handle.wal_file_count(), 2);

    let out2 = mgr2.append_batch(2, &put_op(b"k2"), false).unwrap();
    let expected_after_app2 = (out1.bytes_written + out2.bytes_written) as u64;
    assert_eq!(handle.total_wal_bytes(), expected_after_app2);
    assert_eq!(handle.wal_file_count(), 2);

    mgr2.rotate_with_sync(3, false).unwrap();
    assert_eq!(handle.total_wal_bytes(), expected_after_app2);
    assert_eq!(handle.wal_file_count(), 3);

    let out3 = mgr2.append_batch(3, &put_op(b"k3"), false).unwrap();
    let expected_after_app3 = expected_after_app2 + out3.bytes_written as u64;
    assert_eq!(handle.total_wal_bytes(), expected_after_app3);
    assert_eq!(handle.wal_file_count(), 3);

    let taken = mgr2.take_obsolete(2);
    assert_eq!(taken.len(), 1);
    assert_eq!(
        handle.total_wal_bytes(),
        (out2.bytes_written + out3.bytes_written) as u64
    );
    assert_eq!(handle.wal_file_count(), 2);

    let removed = mgr2.purge_obsolete(3).unwrap();
    assert_eq!(removed, vec![2]);
    assert_eq!(handle.total_wal_bytes(), out3.bytes_written as u64);
    assert_eq!(handle.wal_file_count(), 1);

    let disk_files = scan_wal_files(fs.as_ref(), dir.path()).unwrap();
    let disk_bytes: u64 = disk_files
        .iter()
        .filter(|m| m.file_number >= 2)
        .map(|m| m.file_size)
        .sum();
    assert_eq!(handle.total_wal_bytes(), disk_bytes);
    mgr2.close().unwrap();
}

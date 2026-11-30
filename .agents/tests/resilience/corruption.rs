//! SST 数据块损坏, WAL 中间帧损坏与 WAL 尾部截断自愈.

use std::fs::OpenOptions;
use std::io::{Read, Seek, SeekFrom, Write};

use aidb_blackbox_tests::contract::{
    ContractError, ContractReadOptions, ContractWriteOptions, EngineConfig, KvEngine, KvIterator,
};
use tempfile::TempDir;

fn flip_byte_at(path: &std::path::Path, offset: u64) {
    let mut f = OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .expect("open file for corruption");
    f.seek(SeekFrom::Start(offset)).expect("seek");
    let mut b = [0u8; 1];
    f.read_exact(&mut b).expect("read byte");
    b[0] ^= 0xFF;
    f.seek(SeekFrom::Start(offset)).expect("seek back");
    f.write_all(&b).expect("write flipped byte");
    f.sync_all().expect("sync corrupt");
}

fn assert_sst_corruption_detected<E: KvEngine>(db: &E) {
    let ro = ContractReadOptions {
        fill_cache: false,
        verify_checksums: true,
        ..Default::default()
    };
    for i in 0..300 {
        let k = format!("sst_corrupt_{i:04}");
        match db.get(&ro, k.as_bytes()) {
            Ok(Some(v)) => assert_eq!(
                v,
                vec![(i % 251) as u8; 512],
                "must never return dirty data"
            ),
            Ok(None) => panic!("key {k} silently vanished"),
            Err(ContractError::Corruption(_)) => return,
            Err(e) => panic!("unexpected error instead of Corruption: {e}"),
        }
    }
    let mut it = db.iter(&ro).expect("iter");
    it.seek_to_first();
    while it.valid() {
        it.next();
    }
    assert!(
        matches!(it.status(), Err(ContractError::Corruption(_))),
        "expected Corruption from SST tamper"
    );
}

/// 篡改 SST 数据块字节后读取必返 `Corruption` 错误.
pub fn corrupt_sst_block<E: KvEngine>() {
    let dir = TempDir::new().expect("tempdir");
    let cfg = EngineConfig::for_testing();
    let wo = ContractWriteOptions::default();
    {
        let db = E::open(dir.path(), &cfg).expect("open");
        for i in 0..300 {
            let k = format!("sst_corrupt_{i:04}");
            db.put(&wo, k.as_bytes(), &vec![(i % 251) as u8; 512])
                .expect("put");
        }
        db.flush().expect("flush");
    }
    let layout = E::discover_disk_layout(dir.path()).expect("layout");
    let sst = layout.sst_files.first().expect("expected at least 1 sst");
    let len = std::fs::metadata(sst).expect("meta").len();
    assert!(len > 256, "sst file too small: {len}");
    flip_byte_at(sst, len / 4);
    let db = E::open(dir.path(), &cfg).expect("reopen after sst tamper");
    assert_sst_corruption_detected(&db);
}

/// 篡改 WAL 中间帧字节后重启必返 `Corruption`.
pub fn corrupt_wal_middle_frame<E: KvEngine>() {
    let dir = TempDir::new().expect("tempdir");
    let mut cfg = EngineConfig::for_testing();
    cfg.write_buffer_size = 4 * 1024 * 1024;
    let wo = ContractWriteOptions {
        sync: true,
        ..Default::default()
    };

    {
        let db = E::open(dir.path(), &cfg).expect("open");
        for i in 0..100 {
            let k = format!("wal_mid_{i:04}");
            let v = vec![0x5Au8; 512];
            db.put(&wo, k.as_bytes(), &v).expect("put");
        }
    }

    let layout = E::discover_disk_layout(dir.path()).expect("layout");
    let wal = layout.wal_files.last().expect("expected non-empty wal");
    let len = std::fs::metadata(wal).expect("meta").len();
    assert!(len > 4096, "wal file too small: {len}");
    flip_byte_at(wal, len / 2);

    let res = E::open(dir.path(), &cfg);
    assert!(
        matches!(res, Err(ContractError::Corruption(_))),
        "expected Corruption on WAL middle tamper"
    );
}

/// WAL 尾部半写垃圾字节自动截断自愈, 前序已提交数据 100% 存活.
pub fn corrupt_wal_tail_heal<E: KvEngine>() {
    let dir = TempDir::new().expect("tempdir");
    let mut cfg = EngineConfig::for_testing();
    cfg.write_buffer_size = 4 * 1024 * 1024;
    let wo = ContractWriteOptions {
        sync: true,
        ..Default::default()
    };

    {
        let db = E::open(dir.path(), &cfg).expect("open");
        for i in 0..20 {
            let k = format!("wal_tail_{i:04}");
            let v = format!("safe_val_{i:04}");
            db.put(&wo, k.as_bytes(), v.as_bytes()).expect("put");
        }
    }

    let layout = E::discover_disk_layout(dir.path()).expect("layout");
    let wal = layout.wal_files.last().expect("expected non-empty wal");
    {
        let mut f = OpenOptions::new().append(true).open(wal).expect("open wal");
        f.write_all(&[0xDE, 0xAD, 0xBE, 0xEF, 0x01, 0x02, 0x03])
            .expect("append torn tail");
        f.sync_all().expect("sync tail");
    }

    let db = E::open(dir.path(), &cfg).expect("reopen must heal torn WAL tail");
    let ro = ContractReadOptions::default();
    for i in 0..20 {
        let k = format!("wal_tail_{i:04}");
        let expected = format!("safe_val_{i:04}").into_bytes();
        assert_eq!(db.get(&ro, k.as_bytes()).expect("get"), Some(expected));
    }
}

/// 篡改 `CURRENT` 指针文件后重开必返回错误, 绝不静默打开空库.
pub fn corrupt_current_file<E: KvEngine>() {
    let dir = TempDir::new().expect("tempdir");
    let cfg = EngineConfig::for_testing();
    let wo = ContractWriteOptions::default();
    {
        let db = E::open(dir.path(), &cfg).expect("open");
        db.put(&wo, b"k1", b"v1").expect("put");
        db.flush().expect("flush");
    }
    let current = dir.path().join("CURRENT");
    assert!(current.exists(), "CURRENT must exist");
    std::fs::write(&current, b"CORRUPT-MANIFEST-000000\n").expect("corrupt CURRENT");
    assert!(
        E::open(dir.path(), &cfg).is_err(),
        "opening DB with corrupted CURRENT must fail"
    );
}

dual_resilience_test!(corrupt_sst_block);
dual_resilience_test!(corrupt_wal_middle_frame);
dual_resilience_test!(corrupt_wal_tail_heal);
dual_resilience_test!(corrupt_current_file);

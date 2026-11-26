//! `STD-SNAP-01`, `STD-ITER-01`, `STD-DR-01`: Snapshot 隔离, 双向迭代器与 DeleteRange.

use std::collections::BTreeMap;

use aidb_blackbox_tests::contract::{
    ContractReadOptions, ContractWriteOptions, EngineConfig, KvEngine, KvIterator, KvSnapshot,
};
use tempfile::TempDir;

fn collect_forward<I: KvIterator>(iter: &mut I) -> Vec<(Vec<u8>, Vec<u8>)> {
    let mut out = Vec::new();
    while iter.valid() {
        out.push((iter.key().to_vec(), iter.value().to_vec()));
        iter.next();
    }
    iter.status().expect("iter status ok");
    out
}

fn collect_backward<I: KvIterator>(iter: &mut I) -> Vec<(Vec<u8>, Vec<u8>)> {
    let mut out = Vec::new();
    while iter.valid() {
        out.push((iter.key().to_vec(), iter.value().to_vec()));
        iter.prev();
    }
    iter.status().expect("iter status ok");
    out
}

/// `STD-SNAP-01`: 多 Snapshot 跨 Flush/Compaction 版本隔离.
pub fn std_snap_01_isolation_across_compaction<E: KvEngine>() {
    let dir = TempDir::new().expect("tempdir");
    let db = E::open(dir.path(), &EngineConfig::for_testing()).expect("open");
    let wo = ContractWriteOptions::default();
    let ro = ContractReadOptions::default();

    db.put(&wo, b"k1", b"v1").expect("put1");
    db.put(&wo, b"k2", b"v1").expect("put2");
    let snap1 = db.snapshot();

    db.put(&wo, b"k1", b"v2").expect("overwrite k1");
    db.delete(&wo, b"k2").expect("delete k2");
    db.put(&wo, b"k3", b"v2").expect("put3");
    let snap2 = db.snapshot();

    db.delete(&wo, b"k1").expect("delete k1");
    db.flush().expect("flush");
    db.compact_range(None, None).expect("compact");

    assert_eq!(snap1.get(&ro, b"k1").expect("s1 k1"), Some(b"v1".to_vec()));
    assert_eq!(snap1.get(&ro, b"k2").expect("s1 k2"), Some(b"v1".to_vec()));
    assert_eq!(snap1.get(&ro, b"k3").expect("s1 k3"), None);

    assert_eq!(snap2.get(&ro, b"k1").expect("s2 k1"), Some(b"v2".to_vec()));
    assert_eq!(snap2.get(&ro, b"k2").expect("s2 k2"), None);
    assert_eq!(snap2.get(&ro, b"k3").expect("s2 k3"), Some(b"v2".to_vec()));

    let mut s1_it = snap1.iter(&ro).expect("s1 iter");
    s1_it.seek_to_first();
    assert_eq!(
        collect_forward(&mut s1_it),
        vec![
            (b"k1".to_vec(), b"v1".to_vec()),
            (b"k2".to_vec(), b"v1".to_vec()),
        ]
    );
    assert_eq!(db.get(&ro, b"k1").expect("cur k1"), None);
    assert_eq!(db.get(&ro, b"k3").expect("cur k3"), Some(b"v2".to_vec()));
}

/// `STD-ITER-01`: 双向迭代器 (`seek_to_first`/`seek_to_last`/`seek`/`seek_for_prev`/转向/边界裁剪).
pub fn std_iter_01_bidirectional_and_bounds<E: KvEngine>() {
    let dir = TempDir::new().expect("tempdir");
    let db = E::open(dir.path(), &EngineConfig::for_testing()).expect("open");
    let wo = ContractWriteOptions::default();

    let mut oracle = BTreeMap::new();
    for i in (0..40).step_by(2) {
        let k = format!("key_{i:03}").into_bytes();
        let v = format!("val_{i:03}").into_bytes();
        db.put(&wo, &k, &v).expect("put");
        oracle.insert(k, v);
    }
    db.flush().expect("flush");
    for i in [4usize, 14, 24] {
        let k = format!("key_{i:03}").into_bytes();
        db.delete(&wo, &k).expect("del");
        oracle.remove(&k);
    }
    db.put(&wo, b"key_015", b"val_015").expect("put 15");
    oracle.insert(b"key_015".to_vec(), b"val_015".to_vec());

    let expected: Vec<_> = oracle.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
    let ro = ContractReadOptions::default();

    let mut it = db.iter(&ro).expect("iter");
    it.seek_to_first();
    assert_eq!(collect_forward(&mut it), expected);

    it.seek_to_last();
    let mut rev_expected = expected.clone();
    rev_expected.reverse();
    assert_eq!(collect_backward(&mut it), rev_expected);

    // `seek` 落空定位到大于目标的最小键; `seek_for_prev` 落空定位到小于目标的最大键
    it.seek(b"key_013");
    assert!(it.valid());
    assert_eq!(it.key(), b"key_015");
    it.prev();
    assert!(it.valid());
    assert_eq!(it.key(), b"key_012");

    it.seek_for_prev(b"key_017");
    assert!(it.valid());
    assert_eq!(it.key(), b"key_016");
    it.next();
    assert!(it.valid());
    assert_eq!(it.key(), b"key_018");

    // 越界边界测试
    it.seek(b"key_999");
    assert!(!it.valid());
    it.seek_for_prev(b"key_00");
    assert!(!it.valid());

    // 半开区间 `[lower_bound, upper_bound)` 裁剪
    let bounded_ro = ContractReadOptions {
        lower_bound: Some(b"key_010".to_vec()),
        upper_bound: Some(b"key_020".to_vec()),
        ..Default::default()
    };
    let bounded_expected: Vec<_> = expected
        .into_iter()
        .filter(|(k, _)| {
            k.as_slice() >= b"key_010".as_slice() && k.as_slice() < b"key_020".as_slice()
        })
        .collect();
    let mut bit = db.iter(&bounded_ro).expect("bounded iter");
    bit.seek_to_first();
    assert_eq!(collect_forward(&mut bit), bounded_expected);

    bit.seek_to_last();
    let mut bounded_rev = bounded_expected;
    bounded_rev.reverse();
    assert_eq!(collect_backward(&mut bit), bounded_rev);
}

/// `STD-DR-01`: `DeleteRange` 跨 MemTable/SST/Compaction 遮蔽旧版本、不遮蔽更新版本.
pub fn std_dr_01_delete_range_across_layers<E: KvEngine>() {
    let dir = TempDir::new().expect("tempdir");
    let cfg = EngineConfig::for_testing();
    let wo = ContractWriteOptions::default();
    let ro = ContractReadOptions::default();

    {
        let db = E::open(dir.path(), &cfg).expect("open");
        for i in 0..100 {
            db.put(&wo, format!("k_{i:04}").as_bytes(), b"v1")
                .expect("put");
        }
        db.flush().expect("flush1");

        let snap_before = db.snapshot();
        db.delete_range(&wo, b"k_0020", b"k_0080")
            .expect("delete_range");
        db.put(&wo, b"k_0050", b"v2_resurrected")
            .expect("resurrect k_0050");

        assert_eq!(
            snap_before.get(&ro, b"k_0030").expect("snap"),
            Some(b"v1".to_vec())
        );
        assert_eq!(db.get(&ro, b"k_0019").expect("k19"), Some(b"v1".to_vec()));
        assert_eq!(db.get(&ro, b"k_0020").expect("k20"), None);
        assert_eq!(
            db.get(&ro, b"k_0050").expect("k50"),
            Some(b"v2_resurrected".to_vec())
        );
        assert_eq!(db.get(&ro, b"k_0079").expect("k79"), None);
        assert_eq!(db.get(&ro, b"k_0080").expect("k80"), Some(b"v1".to_vec()));

        db.flush().expect("flush2");
        drop(snap_before);
        db.compact_range(None, None).expect("compact");

        let mut it = db.iter(&ro).expect("iter after compact");
        it.seek_to_first();
        let rows = collect_forward(&mut it);
        assert_eq!(rows.len(), 41);
        assert!(
            rows.iter()
                .any(|(k, v)| k == b"k_0050" && v == b"v2_resurrected")
        );
    }

    let db = E::open(dir.path(), &cfg).expect("reopen");
    assert_eq!(db.get(&ro, b"k_0020").expect("reopen k20"), None);
    assert_eq!(
        db.get(&ro, b"k_0050").expect("reopen k50"),
        Some(b"v2_resurrected".to_vec())
    );
    assert_eq!(
        db.get(&ro, b"k_0080").expect("reopen k80"),
        Some(b"v1".to_vec())
    );
}

dual_test!(std_snap_01_isolation_across_compaction);
dual_test!(std_iter_01_bidirectional_and_bounds);
dual_test!(std_dr_01_delete_range_across_layers);

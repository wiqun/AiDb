use super::*;

struct ConcatMerge;

impl MergeOperator for ConcatMerge {
    fn name(&self) -> &str {
        "concat"
    }

    fn full_merge(
        &self,
        _key: &[u8],
        existing: Option<&[u8]>,
        operands: &[&[u8]],
    ) -> Result<MergeOutput> {
        let mut out = existing.map(<[u8]>::to_vec).unwrap_or_default();
        for op in operands {
            out.extend_from_slice(op);
        }
        Ok(MergeOutput::Put(out))
    }
}

#[test]
fn apply_point_lookup_folds_partial_operands_across_layers() {
    let merge_op = ConcatMerge;
    let mut ops = Vec::new();
    assert!(matches!(
        apply_point_lookup(
            PointLookup::MergePartial {
                operands: vec![Bytes::from_static(b"2"), Bytes::from_static(b"3")],
            },
            b"k",
            Some(&merge_op),
            &mut ops,
        )
        .unwrap(),
        StepOutcome::Continue
    ));
    let outcome = apply_point_lookup(
        PointLookup::Found(Bytes::from_static(b"1")),
        b"k",
        Some(&merge_op),
        &mut ops,
    )
    .unwrap();
    assert!(matches!(
        outcome,
        StepOutcome::Value(Some(v)) if v == Bytes::from_static(b"123")
    ));
}

#[test]
fn super_version_direct_reader_slot_reuses_across_freeze_and_respects_eviction() {
    let dir = tempfile::TempDir::new().expect("tempdir");
    let db = crate::DB::open(dir.path(), crate::DbOptions::for_testing()).expect("open");
    let wo = crate::WriteOptions::default();
    let ro = ReadOptions::default();

    db.put(&wo, b"k1", b"v1").expect("put1");
    db.flush().expect("flush1");
    assert_eq!(db.get(&ro, b"k1").expect("get1"), Some(b"v1".to_vec()));

    let cf = db.inner().cf_registry.default_cf();
    let sv1 = cf.load_super_version();
    assert!(sv1.level_readers[0][0].get().is_some());

    // 仅冻结 MemTable 而不变更 SST Version 时, 新 SuperVersion 必须直接复用同一 level_readers
    db.put(&wo, b"k2", b"v2").expect("put2");
    db.inner().freeze_cf_data(cf, false, false).expect("freeze");
    let sv2 = cf.load_super_version();
    assert!(Arc::ptr_eq(&sv1.level_readers, &sv2.level_readers));
    assert_eq!(db.get(&ro, b"k1").expect("get1_2"), Some(b"v1".to_vec()));
    assert_eq!(db.get(&ro, b"k2").expect("get2"), Some(b"v2".to_vec()));

    // compact_range 淘汰旧 SST 并释放历史 SuperVersion 后, 旧文件可被正常回收
    drop(sv1);
    drop(sv2);
    db.compact_range(None, None).expect("compact");
    assert_eq!(db.get(&ro, b"k1").expect("get1_3"), Some(b"v1".to_vec()));
    drop(db);

    // 文件总数超出 max_open_files (16) 时不驻留 level_readers, 仍可正常读写
    let mut small_opts = crate::DbOptions::for_testing();
    small_opts.max_open_files = 16;
    let mut small_cf = crate::ColumnFamilyOptions::for_testing();
    small_cf.level0_compaction_trigger = 100;
    small_cf.level0_slowdown_writes_trigger = 100;
    small_cf.level0_stop_writes_trigger = 100;
    let dir2 = tempfile::TempDir::new().expect("tempdir2");
    let db2 = crate::DB::open_cf(
        dir2.path(),
        small_opts,
        vec![crate::ColumnFamilyDescriptor::new(
            crate::DEFAULT_CF_NAME,
            small_cf,
        )],
    )
    .expect("open2");
    for i in 0..17u32 {
        db2.put(&wo, format!("fk_{i:02}").as_bytes(), b"val")
            .expect("put");
        db2.flush().expect("flush");
    }
    assert_eq!(db2.get(&ro, b"fk_00").expect("get0"), Some(b"val".to_vec()));
    let sv2 = db2.inner().cf_registry.default_cf().load_super_version();
    assert!(
        sv2.level_readers
            .iter()
            .all(|lvl| lvl.iter().all(|s| s.get().is_none()))
    );
}

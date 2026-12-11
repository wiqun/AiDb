use std::sync::Arc;

use tempfile::TempDir;

use super::*;
use crate::common::{FaultFs, FaultRule, PosixFs, ReadOptions};
use crate::sstable::reader::{SSTableOpenOptions, SSTableReader, SstLookup};

#[test]
fn builder_rejects_out_of_order_or_duplicate_keys() {
    let dir = TempDir::new().expect("tempdir");
    let path = dir.path().join("order.sst");
    let fs = PosixFs;
    let writer = fs.create_writable(&path).expect("open");
    let mut builder =
        SSTableBuilder::new(writer, SSTableBuilderOptions::default()).expect("builder");

    let kb10 = encode_internal_key(b"b", 10, ValueType::Put);
    builder.add(&kb10, b"v1").expect("add b@10");

    let ka10 = encode_internal_key(b"a", 10, ValueType::Put);
    assert!(matches!(
        builder.add(&ka10, b"v"),
        Err(Error::InvalidArgument(_))
    ));
    assert!(matches!(
        builder.add(&kb10, b"v"),
        Err(Error::InvalidArgument(_))
    ));

    let kb9 = encode_internal_key(b"b", 9, ValueType::Put);
    builder.add(&kb9, b"v2").expect("add b@9");
    let out = builder.finish().expect("finish");
    assert_eq!(out.num_entries, 2);
}

#[test]
fn builder_empty_table_and_state_machine_guards() {
    let dir = TempDir::new().expect("tempdir");
    let path = dir.path().join("empty.sst");
    let fs = PosixFs;
    let writer = fs.create_writable(&path).expect("open");
    let builder = SSTableBuilder::new(writer, SSTableBuilderOptions::default()).expect("builder");
    let out = builder.finish().expect("empty finish");
    assert_eq!(out.num_entries, 0);
    assert!(out.file_size >= 48);

    let reader =
        SSTableReader::open(&fs, &path, SSTableOpenOptions::default()).expect("open empty sst");
    assert_eq!(reader.properties().num_entries, 0);
}

#[test]
fn builder_range_tombstone_expands_key_bounds() {
    let dir = TempDir::new().expect("tempdir");
    let path = dir.path().join("rt.sst");
    let fs = PosixFs;
    let writer = fs.create_writable(&path).expect("open");
    let mut builder =
        SSTableBuilder::new(writer, SSTableBuilderOptions::default()).expect("builder");

    builder
        .add(&encode_internal_key(b"m", 10, ValueType::Put), b"vm")
        .expect("add m");
    builder
        .add(&encode_internal_key(b"n", 11, ValueType::Put), b"vn")
        .expect("add n");
    builder
        .add_range_tombstone(RangeTombstone {
            start: Bytes::from_static(b"a"),
            end: Bytes::from_static(b"z"),
            sequence: 20,
        })
        .expect("add rt");

    let out = builder.finish().expect("finish");
    assert_eq!(
        out.smallest_key.as_deref().map(extract_user_key),
        Some(b"a".as_slice())
    );
    assert_eq!(
        out.largest_key.as_deref().map(extract_user_key),
        Some(b"z".as_slice())
    );
    assert_eq!(out.properties.num_range_deletions, 1);
}

#[test]
fn sst_file_writer_generates_seq_zero_sst() {
    let dir = TempDir::new().expect("tempdir");
    let path = dir.path().join("ext.sst");
    let fs = PosixFs;
    let mut writer = SstFileWriter::open(
        &fs,
        &path,
        SSTableBuilderOptions {
            block_size: 128,
            ..SSTableBuilderOptions::default()
        },
    )
    .expect("open");

    writer.put(b"k001", b"v1").expect("put k001");
    assert!(matches!(
        writer.put(b"k001", b"dup"),
        Err(Error::InvalidArgument(_))
    ));
    writer.delete(b"k002").expect("del k002");
    for i in 3..40u32 {
        writer
            .put(format!("k{i:03}").as_bytes(), b"payload-value")
            .expect("put");
    }
    let info = writer.finish().expect("finish");
    assert_eq!(info.num_entries, 39);
    assert_eq!(info.smallest_user_key, Some(Bytes::from_static(b"k001")));

    let reader = SSTableReader::open(
        &fs,
        &path,
        SSTableOpenOptions {
            global_seqno: Some(42),
            ..SSTableOpenOptions::default()
        },
    )
    .expect("open reader");
    assert_eq!(
        reader
            .get(&ReadOptions::default(), b"k001", 42)
            .expect("get k001"),
        SstLookup::Found(Bytes::from_static(b"v1"))
    );
    assert_eq!(
        reader
            .get(&ReadOptions::default(), b"k001", 41)
            .expect("get k001 old"),
        SstLookup::NotFound
    );
}

#[test]
fn builder_propagates_fault_fs_sync_error() {
    let dir = TempDir::new().expect("tempdir");
    let path = dir.path().join("fault.sst");
    let fault_fs = FaultFs::new(Arc::new(PosixFs));
    fault_fs.set_rules(vec![FaultRule::FailOnSync {
        path_prefix: path.clone(),
    }]);
    let writer = fault_fs.create_writable(&path).expect("open");
    let mut builder =
        SSTableBuilder::new(writer, SSTableBuilderOptions::default()).expect("builder");
    builder
        .add(&encode_internal_key(b"a", 1, ValueType::Put), b"v")
        .expect("add");
    let err = builder.finish().expect_err("must fail sync");
    assert!(matches!(err, Error::Io(_)));
}

#[test]
fn builder_honors_bloom_false_positive_rate_sizing() {
    let dir = TempDir::new().expect("tempdir");
    let fs = PosixFs;
    let build_with_fpr = |name: &str, fpr: f64| -> u64 {
        let cf = crate::common::ColumnFamilyOptions {
            bloom_false_positive_rate: fpr,
            ..Default::default()
        };
        let opts = SSTableBuilderOptions::from_cf_options(0, 0, &cf, 100);
        let path = dir.path().join(name);
        let writer = fs.create_writable(&path).expect("create");
        let mut b = SSTableBuilder::new(writer, opts).expect("builder");
        for i in 0..500u32 {
            let k = encode_internal_key(format!("k-{i:04}").as_bytes(), 1, ValueType::Put);
            b.add(&k, b"v").expect("add");
        }
        b.finish().expect("finish").properties.filter_size
    };

    let size_1pct = build_with_fpr("fpr_01.sst", 0.01);
    let size_001pct = build_with_fpr("fpr_0001.sst", 0.0001);
    assert!(
        size_001pct > size_1pct,
        "lower false positive rate (0.0001) must produce larger filter block than 0.01 (got {size_001pct} <= {size_1pct})"
    );
}

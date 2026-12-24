use tempfile::TempDir;

use super::*;
use crate::cache::BlockCacheConfig;
use crate::common::{FaultFs, FaultRule, PosixFs, RangeTombstone, encode_internal_key};
use crate::sstable::batch_read::DataBlockReadBatch;
use crate::sstable::builder::{SSTableBuilder, SSTableBuilderOptions};
use crate::sstable::filter::BlockedBloomFilterPolicy;

#[test]
fn reader_get_snapshot_visibility_and_lookup_states() {
    let dir = TempDir::new().expect("tempdir");
    let path = dir.path().join("mvcc.sst");
    let fs = PosixFs;
    let writer = fs.create_writable(&path).expect("open");
    let mut builder =
        SSTableBuilder::new(writer, SSTableBuilderOptions::default()).expect("builder");

    builder
        .add(&encode_internal_key(b"k", 40, ValueType::Put), b"v40")
        .expect("put 40");
    builder
        .add(&encode_internal_key(b"k", 30, ValueType::Merge), b"m30")
        .expect("merge 30");
    builder
        .add(&encode_internal_key(b"k", 20, ValueType::Delete), b"")
        .expect("del 20");
    builder
        .add(&encode_internal_key(b"k", 10, ValueType::Put), b"v10")
        .expect("put 10");
    builder.finish().expect("finish");

    let reader = SSTableReader::open(&fs, &path, SSTableOpenOptions::default()).expect("open");
    let ro = ReadOptions::default();

    assert_eq!(reader.get(&ro, b"k", 5).expect("5"), SstLookup::NotFound);
    assert_eq!(
        reader.get(&ro, b"k", 10).expect("10"),
        SstLookup::Found(Bytes::from_static(b"v10"))
    );
    assert_eq!(reader.get(&ro, b"k", 20).expect("20"), SstLookup::Deleted);
    assert_eq!(
        reader.get(&ro, b"k", 30).expect("30"),
        SstLookup::MergeWithDeletion {
            operands: vec![Bytes::from_static(b"m30")],
        }
    );
    assert_eq!(
        reader.get(&ro, b"k", 40).expect("40"),
        SstLookup::Found(Bytes::from_static(b"v40"))
    );
}

#[test]
fn reader_get_resolves_multi_block_merge_chains_and_range_tombstone_shadowing() {
    let dir = TempDir::new().expect("tempdir");
    let path = dir.path().join("merge_chain.sst");
    let fs = PosixFs;
    let writer = fs.create_writable(&path).expect("open");
    let mut builder = SSTableBuilder::new(
        writer,
        SSTableBuilderOptions {
            block_size: 64,
            ..SSTableBuilderOptions::default()
        },
    )
    .expect("builder");

    // Key "a": Merge(30) + Merge(20) + Put(10) spanning multiple blocks
    builder
        .add(&encode_internal_key(b"a", 30, ValueType::Merge), b"m2")
        .expect("a m2");
    builder
        .add(&encode_internal_key(b"a", 20, ValueType::Merge), b"m1")
        .expect("a m1");
    builder
        .add(&encode_internal_key(b"a", 10, ValueType::Put), b"base")
        .expect("a base");

    // Key "b": pure Merge(20) + Merge(10)
    builder
        .add(&encode_internal_key(b"b", 20, ValueType::Merge), b"b2")
        .expect("b2");
    builder
        .add(&encode_internal_key(b"b", 10, ValueType::Merge), b"b1")
        .expect("b1");

    // Key "c": Merge(30) above RangeTombstone(20) covering Put(10)
    builder
        .add(&encode_internal_key(b"c", 30, ValueType::Merge), b"c30")
        .expect("c30");
    builder
        .add(&encode_internal_key(b"c", 10, ValueType::Put), b"c10")
        .expect("c10");
    builder
        .add_range_tombstone(RangeTombstone {
            start: Bytes::from_static(b"c"),
            end: Bytes::from_static(b"d"),
            sequence: 20,
        })
        .expect("rt");
    builder.finish().expect("finish");

    let reader = SSTableReader::open(&fs, &path, SSTableOpenOptions::default()).expect("open");
    let ro = ReadOptions::default();

    assert_eq!(
        reader.get(&ro, b"a", 30).expect("a"),
        SstLookup::MergeWithBase {
            base: Bytes::from_static(b"base"),
            operands: vec![Bytes::from_static(b"m1"), Bytes::from_static(b"m2")],
        }
    );
    assert_eq!(
        reader.get(&ro, b"b", 20).expect("b"),
        SstLookup::MergePartial {
            operands: vec![Bytes::from_static(b"b1"), Bytes::from_static(b"b2")],
        }
    );
    assert_eq!(
        reader.get(&ro, b"c", 30).expect("c"),
        SstLookup::MergeWithDeletion {
            operands: vec![Bytes::from_static(b"c30")],
        }
    );
}

#[test]
fn reader_get_respects_range_tombstone_and_external_global_seqno() {
    let dir = TempDir::new().expect("tempdir");
    let path = dir.path().join("rdel.sst");
    let fs = PosixFs;
    let writer = fs.create_writable(&path).expect("open");
    let mut builder =
        SSTableBuilder::new(writer, SSTableBuilderOptions::default()).expect("builder");

    builder
        .add(&encode_internal_key(b"k", 30, ValueType::Put), b"v30")
        .expect("put 30");
    builder
        .add(&encode_internal_key(b"k", 10, ValueType::Put), b"v10")
        .expect("put 10");
    builder
        .add_range_tombstone(RangeTombstone {
            start: Bytes::from_static(b"a"),
            end: Bytes::from_static(b"z"),
            sequence: 20,
        })
        .expect("rt");
    builder.finish().expect("finish");

    let reader = SSTableReader::open(&fs, &path, SSTableOpenOptions::default()).expect("open");
    let ro = ReadOptions::default();
    assert_eq!(
        reader.get(&ro, b"k", 15).expect("15"),
        SstLookup::Found(Bytes::from_static(b"v10"))
    );
    assert_eq!(reader.get(&ro, b"k", 25).expect("25"), SstLookup::Deleted);
    assert_eq!(
        reader.get(&ro, b"k", 35).expect("35"),
        SstLookup::Found(Bytes::from_static(b"v30"))
    );

    // ExternalSst with seq == 0 normalized to global_seqno = 50 at open time
    let ext_path = dir.path().join("ext_rdel.sst");
    let ext_writer = fs.create_writable(&ext_path).expect("ext open");
    let mut ext_builder =
        SSTableBuilder::new(ext_writer, SSTableBuilderOptions::default()).expect("ext builder");
    ext_builder
        .add_range_tombstone(RangeTombstone {
            start: Bytes::from_static(b"a"),
            end: Bytes::from_static(b"z"),
            sequence: 0,
        })
        .expect("ext rt");
    ext_builder.finish().expect("ext finish");

    let ext_reader = SSTableReader::open(
        &fs,
        &ext_path,
        SSTableOpenOptions {
            global_seqno: Some(50),
            ..SSTableOpenOptions::default()
        },
    )
    .expect("ext open");
    assert_eq!(
        ext_reader.get(&ro, b"k", 40).expect("before global_seqno"),
        SstLookup::NotFound
    );
    assert_eq!(
        ext_reader.get(&ro, b"k", 50).expect("at global_seqno"),
        SstLookup::Deleted
    );
    assert_eq!(
        ext_reader.range_tombstones().max_covering_seq(b"k", 100),
        Some(50)
    );
}

#[test]
fn reader_bloom_filter_skips_missing_keys() {
    let dir = TempDir::new().expect("tempdir");
    let path = dir.path().join("bloom.sst");
    let fs = PosixFs;
    let writer = fs.create_writable(&path).expect("open");
    let mut builder =
        SSTableBuilder::new(writer, SSTableBuilderOptions::default()).expect("builder");
    for i in 0..500u32 {
        let k = encode_internal_key(format!("present-{i:04}").as_bytes(), 1, ValueType::Put);
        builder.add(&k, b"val").expect("add");
    }
    builder.finish().expect("finish");

    let stats = Arc::new(Statistics::new());
    let reader = SSTableReader::open(
        &fs,
        &path,
        SSTableOpenOptions {
            statistics: Some(Arc::clone(&stats)),
            ..SSTableOpenOptions::default()
        },
    )
    .expect("open");

    let ro = ReadOptions::default();
    for i in 0..200u32 {
        let res = reader
            .get(&ro, format!("absent-{i:04}").as_bytes(), 1)
            .expect("get");
        assert_eq!(res, SstLookup::NotFound);
    }
    assert!(stats.snapshot().bloom_useful > 180);
}

#[test]
fn reader_cache_fill_and_pin_behavior() {
    let dir = TempDir::new().expect("tempdir");
    let path = dir.path().join("cache.sst");
    let fs = PosixFs;
    let writer = fs.create_writable(&path).expect("open");
    let mut builder = SSTableBuilder::new(
        writer,
        SSTableBuilderOptions {
            block_size: 128,
            ..SSTableBuilderOptions::default()
        },
    )
    .expect("builder");
    for i in 0..50u32 {
        let k = encode_internal_key(format!("ck-{i:04}").as_bytes(), 1, ValueType::Put);
        builder.add(&k, b"cache-payload").expect("add");
    }
    builder.finish().expect("finish");

    let stats = Arc::new(Statistics::new());
    let block_cache = BlockCache::new(
        BlockCacheConfig::with_capacity(1024 * 1024),
        Some(Arc::clone(&stats)),
    )
    .expect("cache");
    let table_cache = Arc::new(TableCache::new(16));

    let reader = SSTableReader::open(
        &fs,
        &path,
        SSTableOpenOptions {
            file_number: 7,
            block_cache: Some(Arc::clone(&block_cache)),
            block_cache_namespace: block_cache.new_namespace_id(),
            table_cache: Some(Arc::clone(&table_cache)),
            table_cache_namespace: table_cache.new_namespace_id(),
            statistics: Some(Arc::clone(&stats)),
            ..SSTableOpenOptions::default()
        },
    )
    .expect("open");

    let no_fill = ReadOptions {
        fill_cache: false,
        ..ReadOptions::default()
    };
    let _ = reader.get(&no_fill, b"ck-0001", 1).expect("get no fill");
    let insertions_before = block_cache.stats().insertions;

    let fill = ReadOptions::default();
    let _ = reader.get(&fill, b"ck-0001", 1).expect("get fill 1");
    let insertions_after = block_cache.stats().insertions;
    assert_eq!(insertions_after, insertions_before + 1);

    let _ = reader.get(&fill, b"ck-0001", 1).expect("get fill 2");
    assert!(block_cache.stats().hits >= 1);
}

#[test]
fn reader_fault_fs_propagation() {
    let dir = TempDir::new().expect("tempdir");
    let path = dir.path().join("fault_read.sst");
    let posix = Arc::new(PosixFs);
    let writer = posix.create_writable(&path).expect("open");
    let mut builder =
        SSTableBuilder::new(writer, SSTableBuilderOptions::default()).expect("builder");
    builder
        .add(&encode_internal_key(b"a", 1, ValueType::Put), b"val")
        .expect("add");
    builder.finish().expect("finish");

    let fault_fs = FaultFs::new(posix);
    let reader = SSTableReader::open(&fault_fs, &path, SSTableOpenOptions::default())
        .expect("open before fault");

    fault_fs.set_rules(vec![FaultRule::InjectReadCorruption {
        path_prefix: path.clone(),
        offset: 0,
        xor_mask: 0xff,
    }]);
    let err = reader
        .get(&ReadOptions::default(), b"a", 1)
        .expect_err("must fail corruption");
    assert!(matches!(err, Error::Corruption(_)));
}

#[test]
fn sstable_reads_legacy_blocked_bloom_and_prefix_bloom() {
    struct TwoBytePrefix;
    impl crate::common::SliceTransform for TwoBytePrefix {
        fn name(&self) -> &str {
            "two_byte"
        }
        fn transform<'a>(&self, key: &'a [u8]) -> &'a [u8] {
            &key[..2.min(key.len())]
        }
        fn in_domain(&self, key: &[u8]) -> bool {
            key.len() >= 2
        }
    }

    let dir = TempDir::new().expect("tempdir");
    let fs = PosixFs;

    let legacy_path = dir.path().join("legacy.sst");
    let w1 = fs.create_writable(&legacy_path).expect("w1");
    let mut b1 = SSTableBuilder::new(
        w1,
        SSTableBuilderOptions {
            filter_policy: Some(Arc::new(BlockedBloomFilterPolicy::default())),
            ..SSTableBuilderOptions::default()
        },
    )
    .expect("b1");
    b1.add(&encode_internal_key(b"aa:1", 1, ValueType::Put), b"v1")
        .expect("add1");
    b1.finish().expect("finish1");
    let r1 = SSTableReader::open(&fs, &legacy_path, SSTableOpenOptions::default()).expect("r1");
    assert_eq!(
        r1.get(&ReadOptions::default(), b"aa:1", 1).expect("get1"),
        SstLookup::Found(Bytes::from_static(b"v1"))
    );
    assert_eq!(
        r1.get(&ReadOptions::default(), b"bb:1", 1).expect("miss1"),
        SstLookup::NotFound
    );

    let pf_path = dir.path().join("prefix.sst");
    let w2 = fs.create_writable(&pf_path).expect("w2");
    let mut b2 = SSTableBuilder::new(
        w2,
        SSTableBuilderOptions {
            prefix_extractor: Some(Arc::new(TwoBytePrefix)),
            ..SSTableBuilderOptions::default()
        },
    )
    .expect("b2");
    b2.add(&encode_internal_key(b"p1:a", 1, ValueType::Put), b"va")
        .expect("add2");
    b2.finish().expect("finish2");
    let r2 = SSTableReader::open(&fs, &pf_path, SSTableOpenOptions::default()).expect("r2");
    assert!(r2.prefix_may_match(b"p1"));
    assert!(!r2.prefix_may_match(b"p9"));
}

#[test]
fn reader_get_miss_counts_single_block_cache_miss_and_lookup() {
    let dir = TempDir::new().expect("tempdir");
    let path = dir.path().join("single_miss.sst");
    let fs = PosixFs;
    let writer = fs.create_writable(&path).expect("open");
    let mut builder = SSTableBuilder::new(
        writer,
        SSTableBuilderOptions {
            block_size: 128,
            ..SSTableBuilderOptions::default()
        },
    )
    .expect("builder");
    for i in 0..50u32 {
        let k = encode_internal_key(format!("ck-{i:04}").as_bytes(), 1, ValueType::Put);
        builder.add(&k, b"cache-payload").expect("add");
    }
    builder.finish().expect("finish");

    let stats = Arc::new(Statistics::new());
    let block_cache = BlockCache::new(
        BlockCacheConfig::with_capacity(1024 * 1024),
        Some(Arc::clone(&stats)),
    )
    .expect("cache");
    let reader = SSTableReader::open(
        &fs,
        &path,
        SSTableOpenOptions {
            file_number: 9,
            block_cache: Some(Arc::clone(&block_cache)),
            block_cache_namespace: block_cache.new_namespace_id(),
            statistics: Some(Arc::clone(&stats)),
            ..SSTableOpenOptions::default()
        },
    )
    .expect("open");

    let before_cache = block_cache.stats();
    let before_stats = stats.snapshot();

    // 冷读 ck-0001: 仅应记 1 次 lookup, 1 次 miss, 1 次 insertion
    let fill = ReadOptions::default();
    assert_eq!(
        reader.get(&fill, b"ck-0001", 1).expect("get fill 1"),
        SstLookup::Found(Bytes::from_static(b"cache-payload"))
    );
    let after_cold = block_cache.stats();
    let after_cold_stats = stats.snapshot();
    assert_eq!(after_cold.lookups - before_cache.lookups, 1);
    assert_eq!(after_cold.misses - before_cache.misses, 1);
    assert_eq!(after_cold.insertions - before_cache.insertions, 1);
    assert_eq!(
        after_cold_stats.block_cache_data_misses - before_stats.block_cache_data_misses,
        1
    );

    // 热读 ck-0001: 仅应记 1 次 lookup, 1 次 hit, 0 次 miss
    assert_eq!(
        reader.get(&fill, b"ck-0001", 1).expect("get fill 2"),
        SstLookup::Found(Bytes::from_static(b"cache-payload"))
    );
    let after_hot = block_cache.stats();
    assert_eq!(after_hot.lookups - after_cold.lookups, 1);
    assert_eq!(after_hot.hits - after_cold.hits, 1);
    assert_eq!(after_hot.misses - after_cold.misses, 0);

    // fill_cache = false 冷读另一块 ck-0049: 仅应记 1 次 lookup, 1 次 miss, 0 次 insertion
    let no_fill = ReadOptions {
        fill_cache: false,
        ..ReadOptions::default()
    };
    assert_eq!(
        reader.get(&no_fill, b"ck-0049", 1).expect("get no fill"),
        SstLookup::Found(Bytes::from_static(b"cache-payload"))
    );
    let after_nofill = block_cache.stats();
    assert_eq!(after_nofill.lookups - after_hot.lookups, 1);
    assert_eq!(after_nofill.misses - after_hot.misses, 1);
    assert_eq!(after_nofill.insertions - after_hot.insertions, 0);
}

#[test]
fn reader_get_batched_collects_merge_chain_blocks_across_rounds() {
    let dir = TempDir::new().expect("tempdir");
    let path = dir.path().join("batched_merge_chain.sst");
    let fs = PosixFs;
    let writer = fs.create_writable(&path).expect("open");
    let mut builder = SSTableBuilder::new(
        writer,
        SSTableBuilderOptions {
            block_size: 64,
            ..SSTableBuilderOptions::default()
        },
    )
    .expect("builder");
    builder
        .add(&encode_internal_key(b"a", 30, ValueType::Merge), b"m2")
        .expect("m2");
    builder
        .add(&encode_internal_key(b"a", 20, ValueType::Merge), b"m1")
        .expect("m1");
    builder
        .add(&encode_internal_key(b"a", 10, ValueType::Put), b"base")
        .expect("base");
    builder.finish().expect("finish");

    let reader = SSTableReader::open(&fs, &path, SSTableOpenOptions::default()).expect("open");
    let ro = ReadOptions::default();
    let mut batch = DataBlockReadBatch::new();
    let mut rounds = 0usize;
    let lookup = loop {
        rounds += 1;
        match reader
            .get_batched(b"a", 30, &mut batch)
            .expect("get_batched")
        {
            BatchedSstGet::Ready(lookup) => break lookup,
            BatchedSstGet::NeedsRead(_) => {
                assert!(batch.has_pending());
                batch.execute_pending(&fs, &ro);
            }
        }
        assert!(rounds < 16, "merge chain batching must make progress");
    };
    assert!(
        rounds >= 2,
        "merge chain should require more than one block"
    );
    assert_eq!(
        lookup,
        SstLookup::MergeWithBase {
            base: Bytes::from_static(b"base"),
            operands: vec![Bytes::from_static(b"m1"), Bytes::from_static(b"m2")],
        }
    );
    assert_eq!(reader.get(&ro, b"a", 30).expect("sync get"), lookup);
}

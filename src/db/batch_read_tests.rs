//! ADR-0019 批量读接入白盒与故障测试: 多键点查聚合, 顺序预读与压实输入批量读.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use tempfile::TempDir;

use crate::cache::{BlockCache, BlockCacheConfig};
use crate::common::test_util::RecordingFs;
use crate::common::{
    ColumnFamilyOptions, CompressionType, DbOptions, Error, FaultFs, FaultRule, FileSystem,
    MergeOperator, MergeOutput, PosixFs, ReadOptions, Result, WriteOptions,
};
use crate::db::{ColumnFamilyDescriptor, DB, DBSharedResources};
use crate::manifest::DEFAULT_CF_NAME;
use crate::sstable::parse_sst_filename;

fn small_block_cf_opts() -> ColumnFamilyOptions {
    let mut cf = ColumnFamilyOptions::for_testing();
    cf.block_size = 256;
    cf.compression = CompressionType::None;
    cf.level0_compaction_trigger = 100;
    cf.level0_slowdown_writes_trigger = 100;
    cf.level0_stop_writes_trigger = 100;
    cf
}

fn open_batch_db(
    dir: &TempDir,
    fs: Arc<dyn FileSystem>,
    cf_opts: ColumnFamilyOptions,
    block_cache: Option<Arc<BlockCache>>,
) -> DB {
    let mut opts = DbOptions::for_testing();
    opts.fs = Some(fs);
    opts.max_background_flushes = 1;
    opts.max_background_compactions = 1;
    DB::open_cf_with_resources(
        dir.path(),
        opts,
        vec![ColumnFamilyDescriptor::new(DEFAULT_CF_NAME, cf_opts)],
        DBSharedResources {
            block_cache,
            ..DBSharedResources::default()
        },
    )
    .expect("open db")
}

fn sst_numbers(dir: &TempDir) -> Vec<u64> {
    let mut nums: Vec<u64> = std::fs::read_dir(dir.path())
        .expect("read dir")
        .filter_map(|entry| entry.ok())
        .filter_map(|entry| parse_sst_filename(&entry.file_name().to_string_lossy()))
        .collect();
    nums.sort();
    nums
}

#[test]
fn multi_get_batches_cache_misses_across_sst_files_and_reuses_block_cache() {
    let dir = TempDir::new().expect("tempdir");
    let recording = Arc::new(RecordingFs::new(Arc::new(PosixFs::new())));
    let counters = recording.state();
    let cache = BlockCache::new(BlockCacheConfig::with_capacity(1024 * 1024), None).expect("cache");
    let db = open_batch_db(
        &dir,
        Arc::clone(&recording) as Arc<dyn FileSystem>,
        small_block_cf_opts(),
        Some(cache),
    );
    let wo = WriteOptions::default();

    let mut keys = Vec::new();
    let mut vals = Vec::new();
    for i in 0..8u8 {
        let k = format!("a{i:02}").into_bytes();
        let v = vec![b'a' + i; 300];
        db.put(&wo, &k, &v).expect("put a");
        keys.push(k);
        vals.push(v);
    }
    db.flush().expect("flush 1");
    for i in 0..8u8 {
        let k = format!("b{i:02}").into_bytes();
        let v = vec![b'A' + i; 300];
        db.put(&wo, &k, &v).expect("put b");
        keys.push(k);
        vals.push(v);
    }
    db.flush().expect("flush 2");

    let sv = db.inner().cf_registry.default_cf().load_super_version();
    assert_eq!(
        sv.version.level(0).len(),
        2,
        "two flushed SST files expected"
    );
    drop(sv);

    let key_refs: Vec<&[u8]> = keys.iter().map(Vec::as_slice).collect();
    counters.reset();
    let ro = ReadOptions::default();
    let out = db
        .multi_get_pinned_cf(&ro, &db.default_cf_handle(), &key_refs)
        .expect("multi_get");
    assert_eq!(out.len(), keys.len());
    for (idx, slot) in out.iter().enumerate() {
        assert_eq!(
            slot.as_ref().map(|s| s.as_bytes()),
            Some(vals[idx].as_slice())
        );
    }
    assert_eq!(
        counters.fs_batch_calls.load(Ordering::Relaxed),
        1,
        "all cache misses across files must submit one filesystem batch"
    );
    assert!(
        counters.fs_batch_requests.load(Ordering::Relaxed) >= 2,
        "batch must carry multiple spans"
    );
    assert!(
        counters.fs_batch_max_spans.load(Ordering::Relaxed) >= 2,
        "batch must carry multiple spans"
    );

    counters.reset();
    let out2 = db
        .multi_get_pinned_cf(&ro, &db.default_cf_handle(), &key_refs)
        .expect("multi_get 2");
    assert_eq!(out2.len(), keys.len());
    for (idx, slot) in out2.iter().enumerate() {
        assert_eq!(
            slot.as_ref().map(|s| s.as_bytes()),
            Some(vals[idx].as_slice())
        );
    }
    assert_eq!(
        counters.fs_batch_calls.load(Ordering::Relaxed),
        0,
        "warm BlockCache hits must not submit filesystem batch reads"
    );
}

#[test]
fn multi_get_batches_duplicate_block_keys_once() {
    let dir = TempDir::new().expect("tempdir");
    let recording = Arc::new(RecordingFs::new(Arc::new(PosixFs::new())));
    let counters = recording.state();
    let cache = BlockCache::new(BlockCacheConfig::with_capacity(1024 * 1024), None).expect("cache");
    let db = open_batch_db(
        &dir,
        Arc::clone(&recording) as Arc<dyn FileSystem>,
        small_block_cf_opts(),
        Some(cache),
    );
    let wo = WriteOptions::default();
    for i in 0..3u8 {
        db.put(&wo, &[b'd', b'0' + i], &[b'v'; 64]).expect("put");
    }
    db.flush().expect("flush");
    counters.reset();
    let ro = ReadOptions::default();
    let out = db
        .multi_get(&ro, &[b"d0", b"d0", b"d1", b"d0"])
        .expect("multi_get");
    assert_eq!(
        out,
        vec![
            Some(vec![b'v'; 64]),
            Some(vec![b'v'; 64]),
            Some(vec![b'v'; 64]),
            Some(vec![b'v'; 64]),
        ]
    );
    assert_eq!(counters.fs_batch_calls.load(Ordering::Relaxed), 1);
    assert_eq!(
        counters.fs_batch_requests.load(Ordering::Relaxed),
        1,
        "all keys in the same data block must share one submitted read"
    );
}

#[test]
fn multi_get_batch_partial_failure_isolation_and_fault_fs_crc() {
    // 1. 批量提交中单个 span 失败不中断其他项的解码与缓存回填.
    let dir = TempDir::new().expect("tempdir");
    let recording = Arc::new(RecordingFs::new(Arc::new(PosixFs::new())));
    let counters = recording.state();
    let cache = BlockCache::new(BlockCacheConfig::with_capacity(1024 * 1024), None).expect("cache");
    let db = open_batch_db(
        &dir,
        Arc::clone(&recording) as Arc<dyn FileSystem>,
        small_block_cf_opts(),
        Some(cache),
    );
    let wo = WriteOptions::default();
    let k1 = b"pf_a00".to_vec();
    let k2 = b"pf_b00".to_vec();
    let v1 = vec![b'1'; 300];
    let v2 = vec![b'2'; 300];
    db.put(&wo, &k1, &v1).expect("put k1");
    db.flush().expect("flush 1");
    db.put(&wo, &k2, &v2).expect("put k2");
    db.flush().expect("flush 2");

    let refs = [k1.as_slice(), k2.as_slice()];
    let ro = ReadOptions::default();
    counters.reset();
    counters.set_fs_batch_fail_span(Some(1));
    let err = db
        .multi_get(&ro, &refs)
        .expect_err("one failed span must surface as multi_get error");
    assert!(matches!(err, Error::Io(_)), "unexpected error: {err:?}");

    counters.set_fs_batch_fail_span(None);
    counters.reset();
    let out = db.multi_get(&ro, &refs).expect("second batch succeeds");
    assert_eq!(out, vec![Some(v1), Some(v2)]);
    assert_eq!(
        counters.fs_batch_requests.load(Ordering::Relaxed),
        1,
        "only the previously failed key should miss after the successful key was cached"
    );

    // 2. FaultFs 注入块字节损坏: 批量读仍执行 CRC32C 校验并暴露 Error::Corruption, 清规则后可恢复.
    let dir2 = TempDir::new().expect("tempdir2");
    let fault = Arc::new(FaultFs::new(Arc::new(PosixFs::new())));
    let cache2 =
        BlockCache::new(BlockCacheConfig::with_capacity(1024 * 1024), None).expect("cache2");
    let db2 = open_batch_db(
        &dir2,
        Arc::clone(&fault) as Arc<dyn FileSystem>,
        small_block_cf_opts(),
        Some(cache2),
    );
    let fk1 = b"fc_a00".to_vec();
    let fk2 = b"fc_b00".to_vec();
    let fv1 = vec![b'3'; 300];
    let fv2 = vec![b'4'; 300];
    db2.put(&wo, &fk1, &fv1).expect("put fk1");
    db2.flush().expect("flush fk1");
    db2.put(&wo, &fk2, &fv2).expect("put fk2");
    db2.flush().expect("flush fk2");

    let ssts = sst_numbers(&dir2);
    assert_eq!(ssts.len(), 2);
    let corrupted = dir2.path().join(format!("{:06}.sst", ssts[1]));
    fault.set_rules(vec![FaultRule::InjectReadCorruption {
        path_prefix: corrupted,
        offset: 0,
        xor_mask: 0xff,
    }]);
    let frefs = [fk1.as_slice(), fk2.as_slice()];
    let err = db2
        .multi_get(&ro, &frefs)
        .expect_err("corrupted data block must fail CRC");
    assert!(
        matches!(err, Error::Corruption(_)),
        "unexpected error: {err:?}"
    );

    fault.clear_rules();
    let recovered = db2
        .multi_get(&ro, &frefs)
        .expect("clean batch read after corruption cleared");
    assert_eq!(recovered, vec![Some(fv1), Some(fv2)]);
}

struct SumMerge;

impl MergeOperator for SumMerge {
    fn name(&self) -> &str {
        "batch-sum"
    }

    fn full_merge(
        &self,
        _key: &[u8],
        existing: Option<&[u8]>,
        operands: &[&[u8]],
    ) -> Result<MergeOutput> {
        let mut acc = existing
            .and_then(|b| std::str::from_utf8(b).ok())
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or(0);
        for op in operands {
            acc += std::str::from_utf8(op)
                .ok()
                .and_then(|s| s.parse::<i64>().ok())
                .unwrap_or(0);
        }
        Ok(MergeOutput::Put(acc.to_string().into_bytes()))
    }
}

#[test]
fn multi_get_batch_preserves_merge_delete_range_and_cross_layer_semantics() {
    let dir = TempDir::new().expect("tempdir");
    let mut cf_opts = small_block_cf_opts();
    cf_opts.merge_operator = Some(Arc::new(SumMerge));
    let db = open_batch_db(
        &dir,
        Arc::new(PosixFs::new()) as Arc<dyn FileSystem>,
        cf_opts,
        None,
    );
    let wo = WriteOptions::default();
    let ro = ReadOptions::default();

    db.put(&wo, b"m", b"10").expect("base");
    db.put(&wo, b"keep", b"v1").expect("keep");
    db.put(&wo, b"del", b"x").expect("del");
    db.put(&wo, b"rg", b"r").expect("rg");
    db.flush().expect("flush 1");

    db.merge(&wo, b"m", b"5").expect("merge 5");
    db.merge(&wo, b"m", b"3").expect("merge 3");
    db.delete(&wo, b"del").expect("delete");
    db.delete_range(&wo, b"rg", b"rh").expect("delete range");
    db.put(&wo, b"keep", b"v2").expect("keep2");
    db.flush().expect("flush 2");
    db.merge(&wo, b"m", b"2").expect("active mem merge");

    let refs: [&[u8]; 6] = [b"m", b"keep", b"del", b"rg", b"missing", b"m"];
    let out = db.multi_get(&ro, &refs).expect("multi get");
    assert_eq!(
        out,
        vec![
            Some(b"20".to_vec()),
            Some(b"v2".to_vec()),
            None,
            None,
            None,
            Some(b"20".to_vec()),
        ]
    );
    let pinned = db
        .multi_get_pinned_cf(&ro, &db.default_cf_handle(), &refs)
        .expect("multi get pinned");
    assert_eq!(
        pinned[0].as_ref().map(|s| s.as_bytes()),
        Some(b"20".as_slice())
    );
    assert_eq!(
        pinned[5].as_ref().map(|s| s.as_bytes()),
        Some(b"20".as_slice())
    );

    // Snapshot point reads still observe pre-overwrite value while batch multi_get sees latest.
    let snap = db.snapshot();
    assert_eq!(
        snap.get(&ro, b"keep").expect("snap keep"),
        Some(b"v2".to_vec())
    );
    db.put(&wo, b"keep", b"v3").expect("keep3");
    assert_eq!(
        db.multi_get(&ro, &[b"keep".as_slice(), b"m".as_slice()])
            .expect("multi"),
        vec![Some(b"v3".to_vec()), Some(b"20".to_vec())]
    );
    assert_eq!(
        snap.get(&ro, b"keep").expect("snap keep unchanged"),
        Some(b"v2".to_vec())
    );
}

#[test]
fn forward_scan_and_compaction_input_use_batched_readahead() {
    let dir = TempDir::new().expect("tempdir");
    let recording = Arc::new(RecordingFs::new(Arc::new(PosixFs::new())));
    let counters = recording.state();
    let db = open_batch_db(
        &dir,
        Arc::clone(&recording) as Arc<dyn FileSystem>,
        small_block_cf_opts(),
        None,
    );
    let wo = WriteOptions::default();
    let val = vec![b'S'; 200];
    for i in 0..160u32 {
        db.put(&wo, format!("scan-{i:04}").as_bytes(), &val)
            .expect("put");
    }
    db.flush().expect("flush");

    counters.reset();
    let mut iter = db
        .iter(ReadOptions {
            fill_cache: false,
            ..ReadOptions::default()
        })
        .expect("iter");
    iter.seek_to_first();
    let mut count = 0u32;
    while iter.valid() {
        assert_eq!(iter.key(), format!("scan-{count:04}").as_bytes());
        assert_eq!(iter.value(), val.as_slice());
        count += 1;
        iter.next();
    }
    assert_eq!(count, 160);
    iter.status().expect("scan status");
    drop(iter);
    assert!(
        counters.ra_batch_calls.load(Ordering::Relaxed) > 0,
        "forward scan must use batch read_multi_at"
    );
    assert!(
        counters.ra_batch_max_spans.load(Ordering::Relaxed) >= 2,
        "forward scan readahead must aggregate multiple block spans"
    );

    counters.reset();
    db.compact_range(None, None).expect("compact");
    assert!(
        counters.ra_batch_calls.load(Ordering::Relaxed) > 0,
        "compaction input scan must use batch read_multi_at"
    );
    assert!(
        counters.ra_batch_max_spans.load(Ordering::Relaxed) >= 2,
        "compaction input prefetch must aggregate multiple block spans"
    );

    let ro = ReadOptions::default();
    let keys: Vec<Vec<u8>> = (0..160u32)
        .map(|i| format!("scan-{i:04}").into_bytes())
        .collect();
    let key_refs: Vec<&[u8]> = keys.iter().map(Vec::as_slice).collect();
    let got = db
        .multi_get(&ro, &key_refs)
        .expect("post-compaction multi_get");
    assert_eq!(got.len(), 160);
    assert!(got.iter().all(|v| v.as_deref() == Some(val.as_slice())));
}

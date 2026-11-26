//! 外部 crate 公开 API 编译与端到端冒烟集成测试 (`use aidb::*;`).

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use aidb::{
    BlockCache, BlockCacheConfig, Checkpoint, ColumnFamilyDescriptor, ColumnFamilyOptions,
    CompactionFilter, CompactionPointReader, CompactionRemovalListener, DB, DBSharedResources,
    DbOptions, FilterDecision, IngestExternalFileOptions, MergeOperator, MergeOutput, PosixFs,
    ReadOptions, Result, SSTableBuilderOptions, SstFileWriter, TableCache, WriteBatch,
    WriteBufferManager, WriteOptions,
};
use tempfile::TempDir;

struct AppendMerge;
impl MergeOperator for AppendMerge {
    fn name(&self) -> &str {
        "append"
    }
    fn full_merge(
        &self,
        _key: &[u8],
        existing: Option<&[u8]>,
        operands: &[&[u8]],
    ) -> Result<MergeOutput> {
        let mut out = existing.map(|v| v.to_vec()).unwrap_or_default();
        for op in operands {
            out.extend_from_slice(op);
        }
        Ok(MergeOutput::Put(out))
    }
}

struct DropPrefixFilter;
impl CompactionFilter for DropPrefixFilter {
    fn filter(&self, _level: usize, user_key: &[u8], _value: &[u8]) -> FilterDecision {
        if user_key.starts_with(b"tmp_") {
            FilterDecision::Remove
        } else {
            FilterDecision::Keep
        }
    }

    fn filter_with_reader(
        &self,
        level: usize,
        user_key: &[u8],
        value: &[u8],
        reader: &dyn CompactionPointReader,
    ) -> FilterDecision {
        let _ = reader.get(b"probe");
        self.filter(level, user_key, value)
    }
}

struct CountRemovalListener(Arc<AtomicUsize>);
impl CompactionRemovalListener for CountRemovalListener {
    fn on_latest_put_removed(&self, _cf_id: u32, _user_key: &[u8]) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }
}

#[test]
fn public_api_core_lifecycle_and_features() {
    let dir = TempDir::new().expect("tempdir");
    let removed = Arc::new(AtomicUsize::new(0));
    let mut cf_opts = ColumnFamilyOptions::for_testing();
    cf_opts.merge_operator = Some(Arc::new(AppendMerge));
    cf_opts.compaction_filter = Some(Arc::new(DropPrefixFilter));
    cf_opts.compaction_removal_listener = Some(Arc::new(CountRemovalListener(removed.clone())));

    let resources = DBSharedResources {
        block_cache: Some(
            BlockCache::new(BlockCacheConfig::with_capacity(1024 * 1024), None).expect("bc"),
        ),
        table_cache: Some(Arc::new(TableCache::new(32))),
        write_buffer_manager: Some(Arc::new(WriteBufferManager::new(4 * 1024 * 1024, false))),
    };

    let db = DB::open_cf_with_resources(
        dir.path(),
        DbOptions::for_testing(),
        vec![ColumnFamilyDescriptor::new("default", cf_opts)],
        resources,
    )
    .expect("open");

    let custom_cf = db
        .create_column_family("kv_meta", ColumnFamilyOptions::for_testing())
        .expect("create cf");

    let wo = WriteOptions::default();
    let ro = ReadOptions::default();
    let mut batch = WriteBatch::new();
    batch.put(b"k1", b"a");
    batch.merge(b"k1", b"b");
    batch.put(b"tmp_1", b"drop");
    batch.put(b"r1", b"v1");
    batch.put_cf(&custom_cf, b"ck", b"cv");
    db.write(&wo, batch).expect("write batch");
    db.delete_range(&wo, b"r0", b"r2").expect("delete_range");

    let snap = db.snapshot();
    db.delete(&wo, b"k1").expect("delete");
    assert_eq!(
        snap.get(&ro, b"k1").expect("snap get"),
        Some(b"ab".to_vec())
    );
    assert_eq!(
        db.get_pinned_cf(&ro, &custom_cf, b"ck")
            .expect("pinned")
            .as_deref(),
        Some(b"cv".as_slice())
    );
    assert!(!db.key_exists(&ro, b"r1").expect("r1 deleted"));
    assert_eq!(
        db.multi_get(&ro, &[b"k1", b"r1"]).expect("mget"),
        vec![None, None]
    );

    let mut iter = snap.iter(ro.clone()).expect("iter");
    iter.seek_to_first();
    assert!(iter.valid());
    iter.seek_to_last();
    assert!(iter.valid());
    iter.status().expect("iter ok");

    db.compact_range(None, None).expect("compact");
    assert_eq!(removed.load(Ordering::Relaxed), 1);
    assert!(db.statistics().snapshot().compaction_written_bytes > 0);
    assert!(db.background_error().is_none());

    drop(iter);
    drop(snap);
    db.drop_column_family(&custom_cf).expect("drop cf");
    drop(db);

    let cfs = DB::list_column_families(dir.path(), &DbOptions::for_testing()).expect("list cfs");
    assert_eq!(cfs, vec!["default".to_string()]);
}

#[test]
fn public_api_checkpoint_and_external_sst_ingest() {
    let dir = TempDir::new().expect("tempdir");
    let db_dir = dir.path().join("db");
    let ckpt_dir = dir.path().join("ckpt");
    let ext_sst = dir.path().join("ext.sst");

    let db = DB::open(&db_dir, DbOptions::for_testing()).expect("open");
    db.put(&WriteOptions::default(), b"base", b"1")
        .expect("put");
    db.flush().expect("flush");
    Checkpoint::create(&db, &ckpt_dir).expect("checkpoint");

    let mut writer =
        SstFileWriter::open(&PosixFs, &ext_sst, SSTableBuilderOptions::default()).expect("sst");
    writer.put(b"ext_k", b"ext_v").expect("put");
    writer.finish().expect("finish");

    let cf = db.default_cf_handle();
    db.ingest_external_file(&cf, &[ext_sst], IngestExternalFileOptions::default())
        .expect("ingest");
    assert_eq!(
        db.get(&ReadOptions::default(), b"ext_k").expect("get"),
        Some(b"ext_v".to_vec())
    );

    let ckpt_db = DB::open(&ckpt_dir, DbOptions::for_testing()).expect("open ckpt");
    assert_eq!(
        ckpt_db.get(&ReadOptions::default(), b"base").expect("get"),
        Some(b"1".to_vec())
    );
    assert_eq!(
        ckpt_db.get(&ReadOptions::default(), b"ext_k").expect("get"),
        None
    );
}

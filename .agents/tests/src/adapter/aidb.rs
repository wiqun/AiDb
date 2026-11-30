//! `AiDb` 引擎契约适配器 (仅通过 `use aidb::*;` 公开 API 驱动).

use std::path::{Path, PathBuf};
use std::sync::Arc;

use aidb::{
    BlockCache, BlockCacheConfig, Checkpoint, ColumnFamilyDescriptor, ColumnFamilyHandle,
    ColumnFamilyOptions, CompactionFilter, CompactionPointReader, CompactionRemovalListener,
    CompressionType, DB, DBIterator, DBSharedResources, DbOptions, Error, FilterDecision,
    IngestExternalFileOptions, MergeOperator, MergeOutput, PosixFs, ReadOptions,
    SSTableBuilderOptions, Snapshot, SstFileWriter, Statistics, WriteBatch, WriteBufferManager,
    WriteOptions,
};
use bytes::Bytes;

use crate::contract::{
    CfSpec, ContractBatchOp, ContractCompactionFilter, ContractCompression, ContractError,
    ContractFilterDecision, ContractIngestOptions, ContractMergeOperator, ContractReadOptions,
    ContractResult, ContractWriteBatch, ContractWriteOptions, DiskLayout, EngineConfig,
    EngineStatsSnapshot, ExternalSstWriter, KvEngine, KvEngineExtensions, KvIterator, KvSnapshot,
    SharedResourceConfig,
    extensions::{
        ExtCfSpec, ExtCompactionFilterWithReader, ExtDeleteMergeOperator, ExtPointReader,
        ExtRemovalListener,
    },
};

fn map_err(err: Error) -> ContractError {
    match err {
        Error::Io(e) => ContractError::Io(e.to_string()),
        Error::Corruption(msg) => ContractError::Corruption(msg),
        Error::Busy(msg) => {
            if msg.to_ascii_lowercase().contains("lock") {
                ContractError::Locked(msg)
            } else {
                ContractError::Busy(msg)
            }
        }
        Error::NotFound => ContractError::NotFound,
        Error::InvalidArgument(msg) | Error::InvalidState(msg) => {
            ContractError::InvalidArgument(msg)
        }
        Error::ColumnFamilyDropped(id) => ContractError::CfDropped(format!("cf_id={id}")),
        Error::BackgroundError(msg) => ContractError::BackgroundError(msg),
    }
}

fn map_compression(c: ContractCompression) -> CompressionType {
    match c {
        ContractCompression::None => CompressionType::None,
        ContractCompression::Lz4 => CompressionType::Lz4,
        ContractCompression::Snappy => CompressionType::Snappy,
    }
}

fn map_read_opts(opts: &ContractReadOptions) -> ReadOptions {
    ReadOptions {
        fill_cache: opts.fill_cache,
        verify_checksums: opts.verify_checksums,
        iterate_lower_bound: opts.lower_bound.clone().map(Bytes::from),
        iterate_upper_bound: opts.upper_bound.clone().map(Bytes::from),
    }
}

fn map_write_opts(opts: &ContractWriteOptions) -> WriteOptions {
    WriteOptions {
        sync: opts.sync,
        disable_wal: opts.disable_wal,
        no_slowdown: opts.no_slowdown,
    }
}

fn map_db_opts(cfg: &EngineConfig, stats: Arc<Statistics>) -> DbOptions {
    DbOptions {
        create_if_missing: cfg.create_if_missing,
        error_if_exists: cfg.error_if_exists,
        max_open_files: cfg.max_open_files,
        use_wal: cfg.use_wal,
        max_background_flushes: cfg.max_background_flushes,
        max_background_compactions: cfg.max_background_compactions,
        delayed_write_rate_bytes_per_sec: cfg.delayed_write_rate_bytes_per_sec,
        statistics: Some(stats),
        ..DbOptions::default()
    }
}

fn map_cf_opts(cfg: &EngineConfig) -> ColumnFamilyOptions {
    ColumnFamilyOptions {
        write_buffer_size: cfg.write_buffer_size,
        max_write_buffer_number: cfg.max_write_buffer_number,
        block_size: cfg.block_size,
        compression: map_compression(cfg.compression),
        bloom_false_positive_rate: cfg.bloom_false_positive_rate,
        level0_compaction_trigger: cfg.level0_compaction_trigger,
        level0_slowdown_writes_trigger: cfg.level0_slowdown_writes_trigger,
        level0_stop_writes_trigger: cfg.level0_stop_writes_trigger,
        tombstone_compaction_ratio: cfg.tombstone_compaction_ratio,
        ..ColumnFamilyOptions::default()
    }
}

struct MergeBridge(Arc<dyn ContractMergeOperator>);

impl MergeOperator for MergeBridge {
    fn name(&self) -> &str {
        self.0.name()
    }

    fn full_merge(
        &self,
        user_key: &[u8],
        existing_value: Option<&[u8]>,
        operands: &[&[u8]],
    ) -> aidb::Result<MergeOutput> {
        self.0
            .full_merge(user_key, existing_value, operands)
            .map(MergeOutput::Put)
            .ok_or_else(|| Error::Corruption("merge operator returned error".into()))
    }

    fn partial_merge(&self, user_key: &[u8], operands: &[&[u8]]) -> aidb::Result<Option<Vec<u8>>> {
        Ok(self.0.partial_merge(user_key, operands))
    }
}

struct FilterBridge(Arc<dyn ContractCompactionFilter>);

impl CompactionFilter for FilterBridge {
    fn filter(&self, level: usize, user_key: &[u8], value: &[u8]) -> FilterDecision {
        match self.0.filter(level, user_key, value) {
            ContractFilterDecision::Keep => FilterDecision::Keep,
            ContractFilterDecision::Remove => FilterDecision::Remove,
        }
    }
}

struct PointReaderBridge<'a>(&'a dyn CompactionPointReader);

impl ExtPointReader for PointReaderBridge<'_> {
    fn get(&self, user_key: &[u8]) -> ContractResult<Option<Vec<u8>>> {
        self.0.get(user_key).map_err(map_err)
    }
}

struct ExtFilterBridge(Arc<dyn ExtCompactionFilterWithReader>);

impl CompactionFilter for ExtFilterBridge {
    fn filter(&self, _level: usize, _user_key: &[u8], _value: &[u8]) -> FilterDecision {
        FilterDecision::Keep
    }

    fn filter_with_reader(
        &self,
        level: usize,
        user_key: &[u8],
        value: &[u8],
        reader: &dyn CompactionPointReader,
    ) -> FilterDecision {
        let proxy = PointReaderBridge(reader);
        match self.0.filter_with_reader(level, user_key, value, &proxy) {
            ContractFilterDecision::Keep => FilterDecision::Keep,
            ContractFilterDecision::Remove => FilterDecision::Remove,
        }
    }
}

struct ExtListenerBridge(Arc<dyn ExtRemovalListener>);

impl CompactionRemovalListener for ExtListenerBridge {
    fn on_latest_put_removed(&self, cf_id: u32, user_key: &[u8]) {
        self.0.on_latest_put_removed(cf_id, user_key);
    }
}

struct ExtMergeBridge(Arc<dyn ExtDeleteMergeOperator>);

impl MergeOperator for ExtMergeBridge {
    fn name(&self) -> &str {
        self.0.name()
    }

    fn full_merge(
        &self,
        user_key: &[u8],
        existing_value: Option<&[u8]>,
        operands: &[&[u8]],
    ) -> aidb::Result<MergeOutput> {
        match self.0.full_merge(user_key, existing_value, operands) {
            Some(v) => Ok(MergeOutput::Put(v)),
            None => Ok(MergeOutput::Delete),
        }
    }
}

pub struct AiDbIter(DBIterator);

impl KvIterator for AiDbIter {
    fn valid(&self) -> bool {
        self.0.valid()
    }

    fn seek_to_first(&mut self) {
        self.0.seek_to_first();
    }

    fn seek_to_last(&mut self) {
        self.0.seek_to_last();
    }

    fn seek(&mut self, target: &[u8]) {
        self.0.seek(target);
    }

    fn seek_for_prev(&mut self, target: &[u8]) {
        self.0.seek_for_prev(target);
    }

    fn next(&mut self) {
        self.0.next();
    }

    fn prev(&mut self) {
        self.0.prev();
    }

    fn key(&self) -> &[u8] {
        self.0.key()
    }

    fn value(&self) -> &[u8] {
        self.0.value()
    }

    fn status(&self) -> ContractResult<()> {
        self.0.status().map_err(map_err)
    }
}

pub struct AiDbSnapshot<'a> {
    db: &'a DB,
    snap: Snapshot,
}

impl<'a> KvSnapshot<'a> for AiDbSnapshot<'a> {
    type Iter<'b>
        = AiDbIter
    where
        Self: 'b;

    fn get_cf(
        &self,
        cf: &str,
        opts: &ContractReadOptions,
        key: &[u8],
    ) -> ContractResult<Option<Vec<u8>>> {
        let handle = AiDbAdapter::resolve_cf(self.db, cf)?;
        self.snap
            .get_cf(&handle, &map_read_opts(opts), key)
            .map_err(map_err)
    }

    fn iter_cf(&self, cf: &str, opts: &ContractReadOptions) -> ContractResult<Self::Iter<'_>> {
        let handle = AiDbAdapter::resolve_cf(self.db, cf)?;
        self.snap
            .iter_cf(&handle, map_read_opts(opts))
            .map(AiDbIter)
            .map_err(map_err)
    }
}

pub struct AiDbSstWriter(SstFileWriter);

impl ExternalSstWriter for AiDbSstWriter {
    fn put(&mut self, key: &[u8], value: &[u8]) -> ContractResult<()> {
        self.0.put(key, value).map_err(map_err)
    }

    fn delete(&mut self, key: &[u8]) -> ContractResult<()> {
        self.0.delete(key).map_err(map_err)
    }

    fn finish(self) -> ContractResult<()> {
        self.0.finish().map(|_| ()).map_err(map_err)
    }
}

#[derive(Clone)]
pub struct AiDbSharedResources {
    pub inner: DBSharedResources,
}

/// `AiDb` 后端适配器.
pub struct AiDbAdapter {
    db: DB,
    block_cache: Option<Arc<BlockCache>>,
    uses_external_cache: bool,
    notes: String,
}

impl AiDbAdapter {
    fn resolve_cf(db: &DB, name: &str) -> ContractResult<ColumnFamilyHandle> {
        if name == "default" {
            return Ok(db.default_cf_handle());
        }
        db.cf_handle(name)
            .ok_or_else(|| ContractError::CfDropped(name.to_string()))
    }

    fn build_default_shared_resources(
        db_cfg: &EngineConfig,
        stats: Arc<Statistics>,
    ) -> ContractResult<DBSharedResources> {
        let bc_cfg = BlockCacheConfig {
            capacity: db_cfg.block_cache_capacity,
            high_pri_pool_ratio: db_cfg.high_pri_pool_ratio,
            ..BlockCacheConfig::default()
        };
        let bc = BlockCache::new(bc_cfg, Some(stats)).map_err(map_err)?;
        Ok(DBSharedResources {
            block_cache: Some(bc),
            table_cache: None,
            write_buffer_manager: None,
        })
    }

    fn build_cf_descriptors(cfs: Vec<CfSpec>) -> Vec<ColumnFamilyDescriptor> {
        cfs.into_iter()
            .map(|spec| {
                let mut cf_opts = map_cf_opts(&spec.config);
                if let Some(m) = spec.merge_operator {
                    cf_opts.merge_operator = Some(Arc::new(MergeBridge(m)));
                }
                if let Some(f) = spec.compaction_filter {
                    cf_opts.compaction_filter = Some(Arc::new(FilterBridge(f)));
                }
                ColumnFamilyDescriptor::new(spec.name, cf_opts)
            })
            .collect()
    }
}

impl KvEngine for AiDbAdapter {
    const ENGINE_NAME: &'static str = "AiDb";

    type SharedResources = AiDbSharedResources;
    type Snapshot<'a> = AiDbSnapshot<'a>;
    type Iter<'a> = AiDbIter;
    type SstWriter = AiDbSstWriter;

    fn new_shared_resources(cfg: &SharedResourceConfig) -> ContractResult<Self::SharedResources> {
        let bc_cfg = BlockCacheConfig {
            capacity: cfg.block_cache_capacity,
            high_pri_pool_ratio: cfg.high_pri_pool_ratio,
            ..BlockCacheConfig::default()
        };
        let block_cache = Some(BlockCache::new(bc_cfg, None).map_err(map_err)?);
        let write_buffer_manager = cfg
            .write_buffer_manager_bytes
            .map(|sz| Arc::new(WriteBufferManager::new(sz, cfg.allow_stall)));
        Ok(AiDbSharedResources {
            inner: DBSharedResources {
                block_cache,
                table_cache: None,
                write_buffer_manager,
            },
        })
    }

    fn open_cf(
        path: &Path,
        db_cfg: &EngineConfig,
        cfs: Vec<CfSpec>,
        resources: Option<Self::SharedResources>,
    ) -> ContractResult<Self> {
        let stats = Arc::new(Statistics::new());
        let db_opts = map_db_opts(db_cfg, Arc::clone(&stats));
        let uses_external_cache = resources.is_some();
        let res = match resources {
            Some(r) => r.inner,
            None => Self::build_default_shared_resources(db_cfg, Arc::clone(&stats))?,
        };
        let block_cache = res.block_cache.clone();
        let descriptors = Self::build_cf_descriptors(cfs);
        let db = DB::open_cf_with_resources(path, db_opts, descriptors, res).map_err(map_err)?;
        let notes = format!(
            "AiDb: BlockCache={}B (high_pri={:.2}, 64 shards), block_size={}B, compression={:?}, bloom_fp={}",
            db_cfg.block_cache_capacity,
            db_cfg.high_pri_pool_ratio,
            db_cfg.block_size,
            db_cfg.compression,
            db_cfg.bloom_false_positive_rate
        );
        Ok(Self {
            db,
            block_cache,
            uses_external_cache,
            notes,
        })
    }

    fn list_column_families(path: &Path, cfg: &EngineConfig) -> ContractResult<Vec<String>> {
        let opts = map_db_opts(cfg, Arc::new(Statistics::new()));
        DB::list_column_families(path, &opts).map_err(map_err)
    }

    fn create_column_family(&self, spec: CfSpec) -> ContractResult<()> {
        let mut cf_opts = map_cf_opts(&spec.config);
        if let Some(m) = spec.merge_operator {
            cf_opts.merge_operator = Some(Arc::new(MergeBridge(m)));
        }
        if let Some(f) = spec.compaction_filter {
            cf_opts.compaction_filter = Some(Arc::new(FilterBridge(f)));
        }
        self.db
            .create_column_family(&spec.name, cf_opts)
            .map(|_| ())
            .map_err(map_err)
    }

    fn drop_column_family(&self, name: &str) -> ContractResult<()> {
        let handle = Self::resolve_cf(&self.db, name)?;
        self.db.drop_column_family(&handle).map_err(map_err)
    }

    fn put_cf(
        &self,
        cf: &str,
        opts: &ContractWriteOptions,
        key: &[u8],
        value: &[u8],
    ) -> ContractResult<()> {
        let handle = Self::resolve_cf(&self.db, cf)?;
        self.db
            .put_cf(&map_write_opts(opts), &handle, key, value)
            .map_err(map_err)
    }

    fn delete_cf(&self, cf: &str, opts: &ContractWriteOptions, key: &[u8]) -> ContractResult<()> {
        let handle = Self::resolve_cf(&self.db, cf)?;
        self.db
            .delete_cf(&map_write_opts(opts), &handle, key)
            .map_err(map_err)
    }

    fn merge_cf(
        &self,
        cf: &str,
        opts: &ContractWriteOptions,
        key: &[u8],
        operand: &[u8],
    ) -> ContractResult<()> {
        let handle = Self::resolve_cf(&self.db, cf)?;
        self.db
            .merge_cf(&map_write_opts(opts), &handle, key, operand)
            .map_err(map_err)
    }

    fn delete_range_cf(
        &self,
        cf: &str,
        opts: &ContractWriteOptions,
        start: &[u8],
        end: &[u8],
    ) -> ContractResult<()> {
        let handle = Self::resolve_cf(&self.db, cf)?;
        self.db
            .delete_range_cf(&map_write_opts(opts), &handle, start, end)
            .map_err(map_err)
    }

    fn write(&self, opts: &ContractWriteOptions, batch: ContractWriteBatch) -> ContractResult<()> {
        let mut wb = WriteBatch::with_capacity(batch.len());
        for op in batch.ops {
            match op {
                ContractBatchOp::Put { cf, key, value } => {
                    let h = Self::resolve_cf(&self.db, &cf)?;
                    wb.put_cf(&h, &key, &value);
                }
                ContractBatchOp::Delete { cf, key } => {
                    let h = Self::resolve_cf(&self.db, &cf)?;
                    wb.delete_cf(&h, &key);
                }
                ContractBatchOp::Merge { cf, key, operand } => {
                    let h = Self::resolve_cf(&self.db, &cf)?;
                    wb.merge_cf(&h, &key, &operand);
                }
                ContractBatchOp::DeleteRange { cf, start, end } => {
                    let h = Self::resolve_cf(&self.db, &cf)?;
                    wb.delete_range_cf(&h, &start, &end);
                }
            }
        }
        self.db.write(&map_write_opts(opts), wb).map_err(map_err)
    }

    fn get_cf(
        &self,
        cf: &str,
        opts: &ContractReadOptions,
        key: &[u8],
    ) -> ContractResult<Option<Vec<u8>>> {
        let handle = Self::resolve_cf(&self.db, cf)?;
        self.db
            .get_cf(&map_read_opts(opts), &handle, key)
            .map_err(map_err)
    }

    fn get_pinned_cf(
        &self,
        cf: &str,
        opts: &ContractReadOptions,
        key: &[u8],
    ) -> ContractResult<Option<Bytes>> {
        let handle = Self::resolve_cf(&self.db, cf)?;
        self.db
            .get_pinned_cf(&map_read_opts(opts), &handle, key)
            .map(|opt| opt.map(|p| p.into_bytes()))
            .map_err(map_err)
    }

    fn multi_get_cf(
        &self,
        cf: &str,
        opts: &ContractReadOptions,
        keys: &[&[u8]],
    ) -> ContractResult<Vec<Option<Vec<u8>>>> {
        let handle = Self::resolve_cf(&self.db, cf)?;
        self.db
            .multi_get_cf(&map_read_opts(opts), &handle, keys)
            .map_err(map_err)
    }

    fn key_exists_cf(
        &self,
        cf: &str,
        opts: &ContractReadOptions,
        key: &[u8],
    ) -> ContractResult<bool> {
        let handle = Self::resolve_cf(&self.db, cf)?;
        self.db
            .key_exists_cf(&map_read_opts(opts), &handle, key)
            .map_err(map_err)
    }

    fn snapshot(&self) -> Self::Snapshot<'_> {
        AiDbSnapshot {
            db: &self.db,
            snap: self.db.snapshot(),
        }
    }

    fn iter_cf(&self, cf: &str, opts: &ContractReadOptions) -> ContractResult<Self::Iter<'_>> {
        let handle = Self::resolve_cf(&self.db, cf)?;
        self.db
            .iter_cf(&handle, map_read_opts(opts))
            .map(AiDbIter)
            .map_err(map_err)
    }

    fn flush_cf(&self, cf: &str) -> ContractResult<()> {
        let handle = Self::resolve_cf(&self.db, cf)?;
        self.db.flush_cf(&handle).map_err(map_err)
    }

    fn compact_range_cf(
        &self,
        cf: &str,
        start: Option<&[u8]>,
        end: Option<&[u8]>,
    ) -> ContractResult<()> {
        let handle = Self::resolve_cf(&self.db, cf)?;
        self.db
            .compact_range_cf(&handle, start, end)
            .map_err(map_err)
    }

    fn create_checkpoint(&self, dest: &Path) -> ContractResult<()> {
        Checkpoint::create(&self.db, dest).map_err(map_err)
    }

    fn create_sst_writer(path: &Path, cfg: &EngineConfig) -> ContractResult<Self::SstWriter> {
        let opts = SSTableBuilderOptions {
            block_size: cfg.block_size,
            compression: map_compression(cfg.compression),
            ..SSTableBuilderOptions::default()
        };
        SstFileWriter::open(&PosixFs, path, opts)
            .map(AiDbSstWriter)
            .map_err(map_err)
    }

    fn ingest_external_file_cf(
        &self,
        cf: &str,
        paths: &[PathBuf],
        opts: &ContractIngestOptions,
    ) -> ContractResult<()> {
        let handle = Self::resolve_cf(&self.db, cf)?;
        let ingest_opts = IngestExternalFileOptions {
            move_files: opts.move_files,
            allow_global_seqno: opts.allow_global_seqno,
            allow_blocking_flush: opts.allow_blocking_flush,
        };
        self.db
            .ingest_external_file(&handle, paths, ingest_opts)
            .map_err(map_err)
    }

    fn stats_snapshot(&self) -> EngineStatsSnapshot {
        let s = self.db.statistics().snapshot();
        let (hits, misses) = if self.uses_external_cache {
            if let Some(bc) = &self.block_cache {
                let cs = bc.stats();
                (cs.hits, cs.misses)
            } else {
                (0, 0)
            }
        } else {
            (
                s.block_cache_high_pri_hits + s.block_cache_data_hits,
                s.block_cache_high_pri_misses + s.block_cache_data_misses,
            )
        };
        EngineStatsSnapshot {
            block_cache_hits: hits,
            block_cache_misses: misses,
            block_cache_high_pri_hits: (!self.uses_external_cache)
                .then_some(s.block_cache_high_pri_hits),
            block_cache_high_pri_misses: (!self.uses_external_cache)
                .then_some(s.block_cache_high_pri_misses),
            block_cache_data_hits: (!self.uses_external_cache).then_some(s.block_cache_data_hits),
            block_cache_data_misses: (!self.uses_external_cache)
                .then_some(s.block_cache_data_misses),
            compaction_written_bytes: s.compaction_written_bytes,
            wal_written_bytes: s.wal_written_bytes,
            flush_written_bytes: s.flush_written_bytes,
            tombstone_compactions: Some(s.tombstone_compactions),
            write_stall_rejects: Some(s.write_stall_no_slowdown_rejects),
        }
    }

    fn discover_disk_layout(dir: &Path) -> ContractResult<DiskLayout> {
        let mut wal_files = Vec::new();
        let mut sst_files = Vec::new();
        for entry in std::fs::read_dir(dir).map_err(|e| ContractError::Io(e.to_string()))? {
            let entry = entry.map_err(|e| ContractError::Io(e.to_string()))?;
            let path = entry.path();
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if name.starts_with("wal_") && name.ends_with(".log") {
                wal_files.push(path);
            } else if name.ends_with(".sst") {
                sst_files.push(path);
            }
        }
        wal_files.sort();
        sst_files.sort();
        Ok(DiskLayout {
            wal_files,
            sst_files,
        })
    }

    fn active_config_notes(&self) -> String {
        self.notes.clone()
    }
}

impl KvEngineExtensions for AiDbAdapter {
    fn open_with_extensions(
        path: &Path,
        db_cfg: &EngineConfig,
        cfs: Vec<ExtCfSpec>,
    ) -> ContractResult<Self> {
        let stats = Arc::new(Statistics::new());
        let db_opts = map_db_opts(db_cfg, Arc::clone(&stats));
        let bc_cfg = BlockCacheConfig {
            capacity: db_cfg.block_cache_capacity,
            high_pri_pool_ratio: db_cfg.high_pri_pool_ratio,
            ..BlockCacheConfig::default()
        };
        let bc = BlockCache::new(bc_cfg, Some(Arc::clone(&stats))).map_err(map_err)?;
        let res = DBSharedResources {
            block_cache: Some(bc.clone()),
            table_cache: None,
            write_buffer_manager: None,
        };
        let descriptors = cfs
            .into_iter()
            .map(|spec| {
                let mut cf_opts = map_cf_opts(&spec.config);
                if let Some(f) = spec.filter_with_reader {
                    cf_opts.compaction_filter = Some(Arc::new(ExtFilterBridge(f)));
                }
                if let Some(l) = spec.removal_listener {
                    cf_opts.compaction_removal_listener = Some(Arc::new(ExtListenerBridge(l)));
                }
                if let Some(m) = spec.delete_merge_operator {
                    cf_opts.merge_operator = Some(Arc::new(ExtMergeBridge(m)));
                }
                ColumnFamilyDescriptor::new(spec.name, cf_opts)
            })
            .collect();
        let db = DB::open_cf_with_resources(path, db_opts, descriptors, res).map_err(map_err)?;
        Ok(Self {
            db,
            block_cache: Some(bc),
            uses_external_cache: false,
            notes: "AiDb with extensions".to_string(),
        })
    }
}

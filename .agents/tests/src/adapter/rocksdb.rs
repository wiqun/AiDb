//! `RocksDB` 黄金标尺引擎契约适配器 (`rocksdb-backend` feature).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use bytes::Bytes;
use rocksdb::checkpoint::Checkpoint;
use rocksdb::compaction_filter::Decision;
use rocksdb::statistics::Ticker;
use rocksdb::{
    BlockBasedOptions, Cache, ColumnFamilyDescriptor, DBCompactionStyle,
    DBRawIteratorWithThreadMode, DBWithThreadMode, Error, ErrorKind, FlushOptions,
    IngestExternalFileOptions, MergeOperands, MultiThreaded, Options, ReadOptions,
    SnapshotWithThreadMode, SstFileWriter, WriteBatch, WriteBufferManager, WriteOptions,
};

use crate::contract::{
    CfSpec, ContractBatchOp, ContractCompactionFilter, ContractCompression, ContractError,
    ContractFilterDecision, ContractIngestOptions, ContractMergeOperator, ContractReadOptions,
    ContractResult, ContractWriteBatch, ContractWriteOptions, DiskLayout, EngineConfig,
    EngineStatsSnapshot, ExternalSstWriter, KvEngine, KvIterator, KvSnapshot, SharedResourceConfig,
};

type Rdb = DBWithThreadMode<MultiThreaded>;

fn map_err(err: Error) -> ContractError {
    let msg = err.into_string();
    let lower = msg.to_ascii_lowercase();
    if lower.contains("lock") {
        return ContractError::Locked(msg);
    }
    ContractError::Io(msg)
}

fn map_kind_err(err: Error) -> ContractError {
    let kind = err.kind();
    let msg = err.into_string();
    let lower = msg.to_ascii_lowercase();
    match kind {
        ErrorKind::Corruption => ContractError::Corruption(msg),
        ErrorKind::Incomplete | ErrorKind::Busy => ContractError::Busy(msg),
        ErrorKind::NotFound => ContractError::NotFound,
        ErrorKind::InvalidArgument => ContractError::InvalidArgument(msg),
        ErrorKind::IOError if lower.contains("lock") => ContractError::Locked(msg),
        _ if lower.contains("lock") => ContractError::Locked(msg),
        _ => ContractError::Io(msg),
    }
}

fn map_compression(c: ContractCompression) -> rocksdb::DBCompressionType {
    match c {
        ContractCompression::None => rocksdb::DBCompressionType::None,
        ContractCompression::Lz4 => rocksdb::DBCompressionType::Lz4,
        ContractCompression::Snappy => rocksdb::DBCompressionType::Snappy,
    }
}

fn build_read_opts(opts: &ContractReadOptions) -> ReadOptions {
    let mut ro = ReadOptions::default();
    ro.fill_cache(opts.fill_cache);
    ro.set_verify_checksums(opts.verify_checksums);
    if let Some(lo) = &opts.lower_bound {
        ro.set_iterate_lower_bound(lo.clone());
    }
    if let Some(hi) = &opts.upper_bound {
        ro.set_iterate_upper_bound(hi.clone());
    }
    ro
}

fn build_write_opts(opts: &ContractWriteOptions) -> WriteOptions {
    let mut wo = WriteOptions::default();
    wo.set_sync(opts.sync);
    wo.disable_wal(opts.disable_wal);
    wo.set_no_slowdown(opts.no_slowdown);
    wo
}

fn apply_shared_to_opts(
    opts: &mut Options,
    cache: &Cache,
    wbm: Option<&WriteBufferManager>,
    cfg: &EngineConfig,
) {
    let mut bbo = BlockBasedOptions::default();
    bbo.set_block_size(cfg.block_size);
    bbo.set_block_cache(cache);
    bbo.set_cache_index_and_filter_blocks(true);
    bbo.set_pin_l0_filter_and_index_blocks_in_cache(true);
    if cfg.bloom_false_positive_rate > 0.0 && cfg.bloom_false_positive_rate < 1.0 {
        let ln2 = std::f64::consts::LN_2;
        let bits = (-cfg.bloom_false_positive_rate.ln() / (ln2 * ln2)).max(2.0);
        bbo.set_bloom_filter(bits, false);
    }
    opts.set_block_based_table_factory(&bbo);
    if let Some(m) = wbm {
        opts.set_write_buffer_manager(m);
    }
}

fn build_cf_opts(
    cfg: &EngineConfig,
    cache: &Cache,
    wbm: Option<&WriteBufferManager>,
    merge: Option<Arc<dyn ContractMergeOperator>>,
    filter: Option<Arc<dyn ContractCompactionFilter>>,
) -> Options {
    let mut opts = Options::default();
    opts.set_compaction_style(DBCompactionStyle::Level);
    opts.set_write_buffer_size(cfg.write_buffer_size);
    opts.set_max_write_buffer_number(cfg.max_write_buffer_number as i32);
    opts.set_compression_type(map_compression(cfg.compression));
    opts.set_level_zero_file_num_compaction_trigger(cfg.level0_compaction_trigger as i32);
    opts.set_level_zero_slowdown_writes_trigger(cfg.level0_slowdown_writes_trigger as i32);
    opts.set_level_zero_stop_writes_trigger(cfg.level0_stop_writes_trigger as i32);
    apply_shared_to_opts(&mut opts, cache, wbm, cfg);

    if let Some(m) = merge {
        let m_full = Arc::clone(&m);
        let m_part = Arc::clone(&m);
        let name = m.name().to_string();
        opts.set_merge_operator(
            &name,
            move |key: &[u8], existing: Option<&[u8]>, ops: &MergeOperands| {
                let collected: Vec<&[u8]> = ops.into_iter().collect();
                m_full.full_merge(key, existing, &collected)
            },
            move |key: &[u8], _existing: Option<&[u8]>, ops: &MergeOperands| {
                let collected: Vec<&[u8]> = ops.into_iter().collect();
                m_part.partial_merge(key, &collected)
            },
        );
    }

    if let Some(f) = filter {
        let name = f.name().to_string();
        opts.set_compaction_filter(&name, move |level: u32, key: &[u8], value: &[u8]| {
            match f.filter(level as usize, key, value) {
                ContractFilterDecision::Keep => Decision::Keep,
                ContractFilterDecision::Remove => Decision::Remove,
            }
        });
    }
    opts
}

fn build_db_opts(cfg: &EngineConfig, cache: &Cache, wbm: Option<&WriteBufferManager>) -> Options {
    let mut opts = build_cf_opts(cfg, cache, wbm, None, None);
    opts.create_if_missing(cfg.create_if_missing);
    opts.set_error_if_exists(cfg.error_if_exists);
    opts.set_max_open_files(cfg.max_open_files as i32);
    opts.set_max_background_jobs(
        (cfg.max_background_flushes + cfg.max_background_compactions) as i32,
    );
    opts.set_use_fsync(false);
    opts.set_wal_recovery_mode(rocksdb::DBRecoveryMode::TolerateCorruptedTailRecords);
    opts.enable_statistics();
    opts
}

pub struct RocksDbIter<'a>(DBRawIteratorWithThreadMode<'a, Rdb>);

impl KvIterator for RocksDbIter<'_> {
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
        self.0.key().unwrap_or(&[])
    }

    fn value(&self) -> &[u8] {
        self.0.value().unwrap_or(&[])
    }

    fn status(&self) -> ContractResult<()> {
        self.0.status().map_err(map_kind_err)
    }
}

pub struct RocksDbSnapshot<'a> {
    db: &'a Rdb,
    snap: SnapshotWithThreadMode<'a, Rdb>,
}

impl<'a> KvSnapshot<'a> for RocksDbSnapshot<'a> {
    type Iter<'b>
        = RocksDbIter<'b>
    where
        Self: 'b;

    fn get_cf(
        &self,
        cf: &str,
        opts: &ContractReadOptions,
        key: &[u8],
    ) -> ContractResult<Option<Vec<u8>>> {
        let handle = self
            .db
            .cf_handle(cf)
            .ok_or_else(|| ContractError::CfDropped(cf.to_string()))?;
        self.snap
            .get_cf_opt(&handle, key, build_read_opts(opts))
            .map_err(map_kind_err)
    }

    fn iter_cf(&self, cf: &str, opts: &ContractReadOptions) -> ContractResult<Self::Iter<'_>> {
        let handle = self
            .db
            .cf_handle(cf)
            .ok_or_else(|| ContractError::CfDropped(cf.to_string()))?;
        Ok(RocksDbIter(
            self.snap
                .raw_iterator_cf_opt(&handle, build_read_opts(opts)),
        ))
    }
}

pub struct RocksDbSstWriter {
    writer: SstFileWriter<'static>,
    path: PathBuf,
}

impl ExternalSstWriter for RocksDbSstWriter {
    fn put(&mut self, key: &[u8], value: &[u8]) -> ContractResult<()> {
        self.writer.put(key, value).map_err(map_kind_err)
    }

    fn delete(&mut self, key: &[u8]) -> ContractResult<()> {
        self.writer.delete(key).map_err(map_kind_err)
    }

    fn finish(mut self) -> ContractResult<()> {
        let _ = &self.path;
        self.writer.finish().map_err(map_kind_err)
    }
}

#[derive(Clone)]
pub struct RocksDbSharedResources {
    pub cache: Cache,
    pub wbm: Option<WriteBufferManager>,
}

/// `RocksDB` 黄金标尺后端适配器.
pub struct RocksDbAdapter {
    db: Rdb,
    db_opts: Options,
    cache: Cache,
    wbm: Option<WriteBufferManager>,
    use_wal: bool,
    notes: String,
    _cf_configs: HashMap<String, EngineConfig>,
}

impl RocksDbAdapter {
    fn ensure_wal_opt(&self, opts: &ContractWriteOptions) -> WriteOptions {
        let mut wo = build_write_opts(opts);
        if !self.use_wal {
            wo.disable_wal(true);
        }
        wo
    }
}

impl KvEngine for RocksDbAdapter {
    const ENGINE_NAME: &'static str = "RocksDB";

    type SharedResources = RocksDbSharedResources;
    type Snapshot<'a> = RocksDbSnapshot<'a>;
    type Iter<'a> = RocksDbIter<'a>;
    type SstWriter = RocksDbSstWriter;

    fn new_shared_resources(cfg: &SharedResourceConfig) -> ContractResult<Self::SharedResources> {
        let cache = Cache::new_lru_cache(cfg.block_cache_capacity);
        let wbm = cfg
            .write_buffer_manager_bytes
            .map(|sz| WriteBufferManager::new_write_buffer_manager(sz, cfg.allow_stall));
        Ok(RocksDbSharedResources { cache, wbm })
    }

    fn open_cf(
        path: &Path,
        db_cfg: &EngineConfig,
        cfs: Vec<CfSpec>,
        resources: Option<Self::SharedResources>,
    ) -> ContractResult<Self> {
        let (cache, wbm) = match resources {
            Some(r) => (r.cache, r.wbm),
            None => (Cache::new_lru_cache(db_cfg.block_cache_capacity), None),
        };
        let mut db_opts = build_db_opts(db_cfg, &cache, wbm.as_ref());
        if !path.join("CURRENT").exists() && db_cfg.create_if_missing {
            db_opts.create_missing_column_families(true);
        }
        let mut cf_configs = HashMap::new();
        let descriptors: Vec<_> = cfs
            .into_iter()
            .map(|spec| {
                let opts = build_cf_opts(
                    &spec.config,
                    &cache,
                    wbm.as_ref(),
                    spec.merge_operator,
                    spec.compaction_filter,
                );
                cf_configs.insert(spec.name.clone(), spec.config);
                ColumnFamilyDescriptor::new(spec.name, opts)
            })
            .collect();
        let db = Rdb::open_cf_descriptors(&db_opts, path, descriptors).map_err(map_kind_err)?;
        let suffix = if cfg!(target_os = "macos") {
            "; macOS sync=true caveat: librocksdb-sys lacks HAVE_FULLFSYNC (fdatasync vs Rust F_FULLFSYNC)"
        } else {
            ""
        };
        let notes = format!(
            "RocksDB: LRU BlockCache={}B (crate default high_pri), block_size={}B, compression={:?}, bloom_fp={}{suffix}",
            db_cfg.block_cache_capacity,
            db_cfg.block_size,
            db_cfg.compression,
            db_cfg.bloom_false_positive_rate
        );
        Ok(Self {
            db,
            db_opts,
            cache,
            wbm,
            use_wal: db_cfg.use_wal,
            notes,
            _cf_configs: cf_configs,
        })
    }

    fn list_column_families(path: &Path, cfg: &EngineConfig) -> ContractResult<Vec<String>> {
        let cache = Cache::new_lru_cache(cfg.block_cache_capacity);
        let opts = build_db_opts(cfg, &cache, None);
        Rdb::list_cf(&opts, path).map_err(map_kind_err)
    }

    fn create_column_family(&self, spec: CfSpec) -> ContractResult<()> {
        let opts = build_cf_opts(
            &spec.config,
            &self.cache,
            self.wbm.as_ref(),
            spec.merge_operator,
            spec.compaction_filter,
        );
        self.db.create_cf(&spec.name, &opts).map_err(map_kind_err)
    }

    fn drop_column_family(&self, name: &str) -> ContractResult<()> {
        if name == "default" {
            return Err(ContractError::InvalidArgument(
                "cannot drop default column family".into(),
            ));
        }
        self.db.drop_cf(name).map_err(map_kind_err)
    }

    fn put_cf(
        &self,
        cf: &str,
        opts: &ContractWriteOptions,
        key: &[u8],
        value: &[u8],
    ) -> ContractResult<()> {
        let h = self
            .db
            .cf_handle(cf)
            .ok_or_else(|| ContractError::CfDropped(cf.to_string()))?;
        self.db
            .put_cf_opt(&h, key, value, &self.ensure_wal_opt(opts))
            .map_err(map_kind_err)
    }

    fn delete_cf(&self, cf: &str, opts: &ContractWriteOptions, key: &[u8]) -> ContractResult<()> {
        let h = self
            .db
            .cf_handle(cf)
            .ok_or_else(|| ContractError::CfDropped(cf.to_string()))?;
        self.db
            .delete_cf_opt(&h, key, &self.ensure_wal_opt(opts))
            .map_err(map_kind_err)
    }

    fn merge_cf(
        &self,
        cf: &str,
        opts: &ContractWriteOptions,
        key: &[u8],
        operand: &[u8],
    ) -> ContractResult<()> {
        let h = self
            .db
            .cf_handle(cf)
            .ok_or_else(|| ContractError::CfDropped(cf.to_string()))?;
        self.db
            .merge_cf_opt(&h, key, operand, &self.ensure_wal_opt(opts))
            .map_err(map_kind_err)
    }

    fn delete_range_cf(
        &self,
        cf: &str,
        opts: &ContractWriteOptions,
        start: &[u8],
        end: &[u8],
    ) -> ContractResult<()> {
        let h = self
            .db
            .cf_handle(cf)
            .ok_or_else(|| ContractError::CfDropped(cf.to_string()))?;
        let mut wb = WriteBatch::default();
        wb.delete_range_cf(&h, start, end);
        self.db
            .write_opt(wb, &self.ensure_wal_opt(opts))
            .map_err(map_kind_err)
    }

    fn write(&self, opts: &ContractWriteOptions, batch: ContractWriteBatch) -> ContractResult<()> {
        let mut wb = WriteBatch::default();
        for op in batch.ops {
            match op {
                ContractBatchOp::Put { cf, key, value } => {
                    let h = self.db.cf_handle(&cf).ok_or(ContractError::CfDropped(cf))?;
                    wb.put_cf(&h, key, value);
                }
                ContractBatchOp::Delete { cf, key } => {
                    let h = self.db.cf_handle(&cf).ok_or(ContractError::CfDropped(cf))?;
                    wb.delete_cf(&h, key);
                }
                ContractBatchOp::Merge { cf, key, operand } => {
                    let h = self.db.cf_handle(&cf).ok_or(ContractError::CfDropped(cf))?;
                    wb.merge_cf(&h, key, operand);
                }
                ContractBatchOp::DeleteRange { cf, start, end } => {
                    let h = self.db.cf_handle(&cf).ok_or(ContractError::CfDropped(cf))?;
                    wb.delete_range_cf(&h, start, end);
                }
            }
        }
        self.db
            .write_opt(wb, &self.ensure_wal_opt(opts))
            .map_err(map_kind_err)
    }

    fn get_cf(
        &self,
        cf: &str,
        opts: &ContractReadOptions,
        key: &[u8],
    ) -> ContractResult<Option<Vec<u8>>> {
        let h = self
            .db
            .cf_handle(cf)
            .ok_or_else(|| ContractError::CfDropped(cf.to_string()))?;
        self.db
            .get_cf_opt(&h, key, &build_read_opts(opts))
            .map_err(map_kind_err)
    }

    fn get_pinned_cf(
        &self,
        cf: &str,
        opts: &ContractReadOptions,
        key: &[u8],
    ) -> ContractResult<Option<Bytes>> {
        let h = self
            .db
            .cf_handle(cf)
            .ok_or_else(|| ContractError::CfDropped(cf.to_string()))?;
        self.db
            .get_pinned_cf_opt(&h, key, &build_read_opts(opts))
            .map(|opt| opt.map(|p| Bytes::copy_from_slice(&p)))
            .map_err(map_kind_err)
    }

    fn multi_get_cf(
        &self,
        cf: &str,
        opts: &ContractReadOptions,
        keys: &[&[u8]],
    ) -> ContractResult<Vec<Option<Vec<u8>>>> {
        let h = self
            .db
            .cf_handle(cf)
            .ok_or_else(|| ContractError::CfDropped(cf.to_string()))?;
        let pairs: Vec<_> = keys.iter().map(|k| (&h, *k)).collect();
        let results = self.db.multi_get_cf_opt(pairs, &build_read_opts(opts));
        let mut out = Vec::with_capacity(results.len());
        for res in results {
            out.push(res.map_err(map_kind_err)?);
        }
        Ok(out)
    }

    fn key_exists_cf(
        &self,
        cf: &str,
        opts: &ContractReadOptions,
        key: &[u8],
    ) -> ContractResult<bool> {
        Ok(self.get_pinned_cf(cf, opts, key)?.is_some())
    }

    fn snapshot(&self) -> Self::Snapshot<'_> {
        RocksDbSnapshot {
            db: &self.db,
            snap: self.db.snapshot(),
        }
    }

    fn iter_cf(&self, cf: &str, opts: &ContractReadOptions) -> ContractResult<Self::Iter<'_>> {
        let h = self
            .db
            .cf_handle(cf)
            .ok_or_else(|| ContractError::CfDropped(cf.to_string()))?;
        Ok(RocksDbIter(
            self.db.raw_iterator_cf_opt(&h, build_read_opts(opts)),
        ))
    }

    fn flush_cf(&self, cf: &str) -> ContractResult<()> {
        let h = self
            .db
            .cf_handle(cf)
            .ok_or_else(|| ContractError::CfDropped(cf.to_string()))?;
        let mut fopts = FlushOptions::default();
        fopts.set_wait(true);
        self.db.flush_cf_opt(&h, &fopts).map_err(map_kind_err)
    }

    fn compact_range_cf(
        &self,
        cf: &str,
        start: Option<&[u8]>,
        end: Option<&[u8]>,
    ) -> ContractResult<()> {
        let h = self
            .db
            .cf_handle(cf)
            .ok_or_else(|| ContractError::CfDropped(cf.to_string()))?;
        self.db.compact_range_cf(&h, start, end);
        Ok(())
    }

    fn create_checkpoint(&self, dest: &Path) -> ContractResult<()> {
        let ckpt = Checkpoint::new(&self.db).map_err(map_kind_err)?;
        ckpt.create_checkpoint(dest).map_err(map_kind_err)
    }

    fn create_sst_writer(path: &Path, cfg: &EngineConfig) -> ContractResult<Self::SstWriter> {
        let mut opts = Options::default();
        opts.set_compression_type(map_compression(cfg.compression));
        let leaked_opts: &'static Options = Box::leak(Box::new(opts));
        let writer = SstFileWriter::create(leaked_opts);
        writer.open(path).map_err(map_kind_err)?;
        Ok(RocksDbSstWriter {
            writer,
            path: path.to_path_buf(),
        })
    }

    fn ingest_external_file_cf(
        &self,
        cf: &str,
        paths: &[PathBuf],
        opts: &ContractIngestOptions,
    ) -> ContractResult<()> {
        let h = self
            .db
            .cf_handle(cf)
            .ok_or_else(|| ContractError::CfDropped(cf.to_string()))?;
        let mut iopts = IngestExternalFileOptions::default();
        iopts.set_move_files(opts.move_files);
        iopts.set_allow_global_seqno(opts.allow_global_seqno);
        iopts.set_allow_blocking_flush(opts.allow_blocking_flush);
        self.db
            .ingest_external_file_cf_opts(&h, &iopts, paths.to_vec())
            .map_err(map_kind_err)
    }

    fn stats_snapshot(&self) -> EngineStatsSnapshot {
        let hits = self.db_opts.get_ticker_count(Ticker::BlockCacheHit);
        let misses = self.db_opts.get_ticker_count(Ticker::BlockCacheMiss);
        let compact_written = self.db_opts.get_ticker_count(Ticker::CompactWriteBytes);
        let wal_written = self.db_opts.get_ticker_count(Ticker::WalFileBytes);
        let flush_written = self.db_opts.get_ticker_count(Ticker::FlushWriteBytes);
        let _ = map_err;
        EngineStatsSnapshot {
            block_cache_hits: hits,
            block_cache_misses: misses,
            block_cache_high_pri_hits: Some(
                self.db_opts.get_ticker_count(Ticker::BlockCacheIndexHit)
                    + self.db_opts.get_ticker_count(Ticker::BlockCacheFilterHit),
            ),
            block_cache_high_pri_misses: Some(
                self.db_opts.get_ticker_count(Ticker::BlockCacheIndexMiss)
                    + self.db_opts.get_ticker_count(Ticker::BlockCacheFilterMiss),
            ),
            block_cache_data_hits: Some(self.db_opts.get_ticker_count(Ticker::BlockCacheDataHit)),
            block_cache_data_misses: Some(
                self.db_opts.get_ticker_count(Ticker::BlockCacheDataMiss),
            ),
            compaction_written_bytes: compact_written,
            wal_written_bytes: wal_written,
            flush_written_bytes: flush_written,
            tombstone_compactions: None,
            write_stall_rejects: None,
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
            if let Some(stem) = name.strip_suffix(".log")
                && !stem.is_empty()
                && stem.bytes().all(|b| b.is_ascii_digit())
            {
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

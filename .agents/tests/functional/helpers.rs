//! 常规功能黑盒测试辅助: 仅通过 `aidb::*` 公开 API 驱动.

#![allow(dead_code)]

use std::path::Path;
use std::sync::Arc;

use aidb::{
    BlockCache, BlockCacheConfig, ColumnFamilyDescriptor, ColumnFamilyHandle, ColumnFamilyOptions,
    CompactionFilter, CompressionType, DB, DBSharedResources, DbOptions, Error, FilterDecision,
    MergeOperator, MergeOutput, ReadOptions, Result, Statistics, WriteBufferManager,
};

pub fn test_db_opts() -> DbOptions {
    DbOptions {
        create_if_missing: true,
        error_if_exists: false,
        max_open_files: 64,
        use_wal: true,
        max_background_flushes: 1,
        max_background_compactions: 1,
        delayed_write_rate_bytes_per_sec: 16 * 1024 * 1024,
        ..DbOptions::default()
    }
}

pub fn test_cf_opts() -> ColumnFamilyOptions {
    ColumnFamilyOptions {
        write_buffer_size: 64 * 1024,
        max_write_buffer_number: 3,
        block_size: 512,
        compression: CompressionType::None,
        bloom_false_positive_rate: 0.01,
        level0_compaction_trigger: 2,
        level0_slowdown_writes_trigger: 4,
        level0_stop_writes_trigger: 8,
        tombstone_compaction_ratio: 0.25,
        ..ColumnFamilyOptions::default()
    }
}

pub fn open_default(path: &Path, db_opts: DbOptions, cf_opts: ColumnFamilyOptions) -> Result<DB> {
    let stats = Arc::new(Statistics::new());
    let mut opts = db_opts;
    opts.statistics = Some(Arc::clone(&stats));
    let bc = BlockCache::new(
        BlockCacheConfig {
            capacity: 256 * 1024,
            high_pri_pool_ratio: 0.25,
            ..BlockCacheConfig::default()
        },
        Some(stats),
    )?;
    let res = DBSharedResources {
        block_cache: Some(bc),
        table_cache: None,
        write_buffer_manager: None,
    };
    let desc = ColumnFamilyDescriptor::new("default", cf_opts);
    DB::open_cf_with_resources(path, opts, vec![desc], res)
}

pub fn open_cfs(
    path: &Path,
    db_opts: DbOptions,
    cfs: Vec<(&str, ColumnFamilyOptions)>,
    resources: Option<DBSharedResources>,
) -> Result<DB> {
    let stats = Arc::new(Statistics::new());
    let mut opts = db_opts;
    opts.statistics = Some(Arc::clone(&stats));
    let res = match resources {
        Some(r) => r,
        None => DBSharedResources {
            block_cache: Some(BlockCache::new(
                BlockCacheConfig {
                    capacity: 256 * 1024,
                    high_pri_pool_ratio: 0.25,
                    ..BlockCacheConfig::default()
                },
                Some(stats),
            )?),
            table_cache: None,
            write_buffer_manager: None,
        },
    };
    let descs = cfs
        .into_iter()
        .map(|(n, o)| ColumnFamilyDescriptor::new(n, o))
        .collect();
    DB::open_cf_with_resources(path, opts, descs, res)
}

pub fn shared_resources(cache_bytes: usize, wbm_bytes: usize) -> Result<DBSharedResources> {
    let bc = BlockCache::new(
        BlockCacheConfig {
            capacity: cache_bytes,
            high_pri_pool_ratio: 0.25,
            ..BlockCacheConfig::default()
        },
        None,
    )?;
    Ok(DBSharedResources {
        block_cache: Some(bc),
        table_cache: None,
        write_buffer_manager: Some(Arc::new(WriteBufferManager::new(wbm_bytes, false))),
    })
}

pub fn cf_handle(db: &DB, name: &str) -> Result<ColumnFamilyHandle> {
    if name == "default" {
        return Ok(db.default_cf_handle());
    }
    db.cf_handle(name)
        .ok_or_else(|| Error::InvalidArgument(format!("missing cf: {name}")))
}

pub fn collect_forward(db: &DB, ro: &ReadOptions) -> Vec<(Vec<u8>, Vec<u8>)> {
    let mut it = db.iter(ro.clone()).expect("iter");
    it.seek_to_first();
    let mut out = Vec::new();
    while it.valid() {
        out.push((it.key().to_vec(), it.value().to_vec()));
        it.next();
    }
    it.status().expect("iter status ok");
    out
}

pub struct I64AddMerge;
impl MergeOperator for I64AddMerge {
    fn name(&self) -> &str {
        "i64_add"
    }

    fn full_merge(
        &self,
        _key: &[u8],
        existing: Option<&[u8]>,
        operands: &[&[u8]],
    ) -> Result<MergeOutput> {
        let mut acc = existing
            .and_then(|v| v.try_into().ok().map(i64::from_le_bytes))
            .unwrap_or(0);
        for op in operands {
            let delta = i64::from_le_bytes(
                (*op)
                    .try_into()
                    .map_err(|_| Error::Corruption("bad i64".into()))?,
            );
            acc = acc.wrapping_add(delta);
        }
        Ok(MergeOutput::Put(acc.to_le_bytes().to_vec()))
    }
}

pub struct DelimitedAppendMerge(pub u8);
impl MergeOperator for DelimitedAppendMerge {
    fn name(&self) -> &str {
        "delimited_append"
    }

    fn full_merge(
        &self,
        _key: &[u8],
        existing: Option<&[u8]>,
        operands: &[&[u8]],
    ) -> Result<MergeOutput> {
        let mut out = existing.map(|v| v.to_vec()).unwrap_or_default();
        for op in operands {
            if !out.is_empty() {
                out.push(self.0);
            }
            out.extend_from_slice(op);
        }
        Ok(MergeOutput::Put(out))
    }
}

pub struct PrefixDropFilter;
impl CompactionFilter for PrefixDropFilter {
    fn filter(&self, _level: usize, key: &[u8], _value: &[u8]) -> FilterDecision {
        if key.starts_with(b"tmp_") {
            FilterDecision::Remove
        } else {
            FilterDecision::Keep
        }
    }
}

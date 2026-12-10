//! 容错与稳定性黑盒测试辅助: 仅通过 `aidb::*` 公开 API 驱动.

#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::sync::Arc;

use aidb::{
    BlockCache, BlockCacheConfig, ColumnFamilyDescriptor, ColumnFamilyHandle, ColumnFamilyOptions,
    CompressionType, DB, DBSharedResources, DbOptions, Error, MergeOperator, MergeOutput, Result,
    Statistics,
};

pub struct DiskLayout {
    pub wal_files: Vec<PathBuf>,
    pub sst_files: Vec<PathBuf>,
}

pub fn discover_disk_layout(dir: &Path) -> Result<DiskLayout> {
    let mut wal_files = Vec::new();
    let mut sst_files = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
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
    open_cfs(path, db_opts, vec![("default", cf_opts)])
}

pub fn open_cfs(
    path: &Path,
    db_opts: DbOptions,
    cfs: Vec<(&str, ColumnFamilyOptions)>,
) -> Result<DB> {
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
    let descs = cfs
        .into_iter()
        .map(|(n, o)| ColumnFamilyDescriptor::new(n, o))
        .collect();
    DB::open_cf_with_resources(path, opts, descs, res)
}

pub fn cf_handle(db: &DB, name: &str) -> Result<ColumnFamilyHandle> {
    if name == "default" {
        return Ok(db.default_cf_handle());
    }
    db.cf_handle(name)
        .ok_or_else(|| Error::InvalidArgument(format!("missing cf: {name}")))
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

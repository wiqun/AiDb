//! 只读 LSM 存储运行态观测指标采集 (`StorageMetrics`, `CfMetrics`, `CfLevelMetrics`).

use std::sync::Arc;
use std::sync::atomic::Ordering;

use crate::db::inner::DbInner;
use crate::db::super_version::ColumnFamilyData;

/// 单列族单层级 SST 文件统计.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CfLevelMetrics {
    pub level: usize,
    pub file_count: usize,
    pub total_bytes: u64,
}

/// 单列族 LSM 运行态与缓存统计.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CfMetrics {
    pub cf_id: u32,
    pub name: String,
    pub levels: Vec<CfLevelMetrics>,
    pub total_sst_bytes: u64,
    pub estimate_num_keys: u64,
    pub active_memtable_bytes: u64,
    pub immutable_memtable_count: usize,
    pub immutable_memtable_bytes: u64,
    pub pending_compaction_bytes: u64,
    pub live_super_versions: usize,
}

/// 数据库全局只读运行态统计快照.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StorageMetrics {
    pub latest_sequence: u64,
    pub num_snapshots: usize,
    pub num_running_flushes: usize,
    pub num_running_compactions: usize,
    pub flush_count: u64,
    pub compaction_count: u64,
    pub has_background_error: bool,
    pub total_sst_bytes: u64,
    pub total_wal_bytes: u64,
    pub wal_file_count: usize,
    pub column_families: Vec<CfMetrics>,
}

/// 采集当前实例的无锁/轻锁只读运行态快照.
pub(crate) fn collect_storage_metrics(inner: &DbInner) -> StorageMetrics {
    let mut cfs = Vec::new();
    inner.cf_registry.for_each_live(|cf| {
        cfs.push(Arc::clone(cf));
    });

    let mut column_families = Vec::with_capacity(cfs.len());
    let mut total_sst_bytes = 0u64;
    for cf in &cfs {
        let cf_metrics = collect_cf_metrics(cf);
        total_sst_bytes = total_sst_bytes.saturating_add(cf_metrics.total_sst_bytes);
        column_families.push(cf_metrics);
    }

    let (num_running_flushes, num_running_compactions) = inner
        .scheduler
        .lock()
        .as_ref()
        .map_or((0, 0), |s| s.running_counts());
    let (total_wal_bytes, wal_file_count) = inner
        .wal_metrics
        .as_ref()
        .map_or((0, 0), |m| (m.total_wal_bytes(), m.wal_file_count()));

    StorageMetrics {
        latest_sequence: inner.committed_seq.load(Ordering::Acquire),
        num_snapshots: inner.snapshots.active_count(),
        num_running_flushes,
        num_running_compactions,
        flush_count: inner.statistics.flush_count.load(Ordering::Relaxed),
        compaction_count: inner.statistics.compaction_count.load(Ordering::Relaxed),
        has_background_error: inner.has_bg_error(),
        total_sst_bytes,
        total_wal_bytes,
        wal_file_count,
        column_families,
    }
}

fn collect_cf_metrics(cf: &ColumnFamilyData) -> CfMetrics {
    let sv = cf.load_super_version();
    let max_levels = sv.version.max_levels();
    let mut levels = Vec::with_capacity(max_levels);
    let mut total_sst_bytes = 0u64;
    let mut estimate_num_keys = sv.active_mem.stats().entry_count;

    for imm in &sv.imm_mems {
        estimate_num_keys = estimate_num_keys.saturating_add(imm.stats().entry_count);
    }

    for lvl in 0..max_levels {
        let files = sv.version.level(lvl);
        let mut level_bytes = 0u64;
        for f in files {
            level_bytes = level_bytes.saturating_add(f.file_size);
            let live = f.num_entries.saturating_sub(f.num_deletions);
            estimate_num_keys = estimate_num_keys.saturating_add(live);
        }
        total_sst_bytes = total_sst_bytes.saturating_add(level_bytes);
        levels.push(CfLevelMetrics {
            level: lvl,
            file_count: files.len(),
            total_bytes: level_bytes,
        });
    }

    let active_memtable_bytes = sv.active_mem.approximate_memory_usage() as u64;
    let immutable_memtable_count = sv.imm_mems.len();
    let immutable_memtable_bytes: u64 = sv
        .imm_mems
        .iter()
        .map(|m| m.approximate_memory_usage() as u64)
        .sum();
    let live_super_versions = cf
        .live_svs
        .lock()
        .iter()
        .filter(|w| w.strong_count() > 0)
        .count();

    CfMetrics {
        cf_id: cf.id,
        name: cf.name.clone(),
        levels,
        total_sst_bytes,
        estimate_num_keys,
        active_memtable_bytes,
        immutable_memtable_count,
        immutable_memtable_bytes,
        pending_compaction_bytes: sv.pending_compaction_bytes,
        live_super_versions,
    }
}

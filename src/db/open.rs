//! `DB` 实例打开, 多列族装配, 目录独占锁与 `WAL` 流式恢复逻辑.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Instant;

use parking_lot::Mutex;

use crate::cache::TableCache;
use crate::common::{
    ColumnFamilyOptions, DbOptions, Error, FileSystem, PosixFs, Result, SequenceNumber, Statistics,
};
use crate::db::background::BackgroundScheduler;
use crate::db::db_impl::DB;
use crate::db::inner::DbInner;
use crate::db::options::{ColumnFamilyDescriptor, DBSharedResources};
use crate::db::snapshot::SnapshotList;
use crate::db::super_version::ColumnFamilyData;
use crate::db::write_stall::WriteStallController;
use crate::db::write_thread::WriteThread;
use crate::manifest::{
    CreateColumnFamilyEdit, DEFAULT_CF_NAME, ManifestConfig, VersionEdit, VersionSet,
    current_exists,
};
use crate::memtable::MemTable;
use crate::sstable::SstReaderCache;
use crate::wal::{BatchOp, WALManager, WalConfig, WalRecoveryIter, scan_wal_files};

/// 打开或创建多列族数据库实例, 执行目录加锁, `MANIFEST` 恢复与 `WAL` 重放.
pub(crate) fn open_db(
    path: impl AsRef<Path>,
    opts: DbOptions,
    cf_descriptors: Vec<ColumnFamilyDescriptor>,
    resources: DBSharedResources,
) -> Result<DB> {
    opts.validate()?;
    for desc in &cf_descriptors {
        desc.options.validate()?;
    }

    let dir = path.as_ref().to_path_buf();
    let fs: Arc<dyn FileSystem> = opts.fs.clone().unwrap_or_else(|| Arc::new(PosixFs::new()));
    let stats = opts
        .statistics
        .clone()
        .unwrap_or_else(|| Arc::new(Statistics::new()));

    let exists = current_exists(fs.as_ref(), &dir);
    if exists && opts.error_if_exists {
        return Err(Error::InvalidState(format!(
            "database already exists at {}",
            dir.display()
        )));
    }
    if !exists && !opts.create_if_missing {
        return Err(Error::NotFound);
    }
    fs.create_dir_all(&dir)?;

    // 持有目录独占 LOCK (与 use_wal 解耦)
    let dir_lock = fs.lock_exclusive(&dir.join("LOCK"))?;

    let default_max_levels = cf_descriptors
        .iter()
        .find(|d| d.name == DEFAULT_CF_NAME)
        .map_or(7, |d| d.options.max_levels);
    let manifest_cfg = ManifestConfig {
        max_manifest_size: opts.max_manifest_size,
        default_max_levels,
        use_fsync: opts.use_fsync,
    };

    let mut vs = if exists {
        let manifest_started = Instant::now();
        let recovered = VersionSet::recover(Arc::clone(&fs), &dir, manifest_cfg)?;
        stats.recovery_manifest_duration_us.store(
            manifest_started.elapsed().as_micros() as u64,
            Ordering::Relaxed,
        );
        recovered
    } else {
        VersionSet::create_new(Arc::clone(&fs), &dir, manifest_cfg)?
    };

    let (cfs_map, cf_names) = init_column_families(&mut vs, cf_descriptors, exists)?;

    let min_log = vs.min_log_number();
    let mut max_seq = vs.last_sequence();
    if opts.use_wal {
        let wal_started = Instant::now();
        let mut wal_iter =
            WalRecoveryIter::open(Arc::clone(&fs), &dir, min_log, Some(Arc::clone(&stats)))?;
        while let Some(batch) = wal_iter.next_batch()? {
            let first_seq = batch.record.first_seq;
            for (cur_seq, op) in (first_seq..).zip(batch.record.ops) {
                let cf_id = op_cf_id(&op);
                let (cf_min_log, cf_flushed_seq) = vs
                    .cf_meta(cf_id)
                    .map_or((u64::MAX, u64::MAX), |m| (m.log_number, m.flushed_seq));
                if batch.file_number >= cf_min_log
                    && cur_seq > cf_flushed_seq
                    && let Some(cf) = cfs_map.get(&cf_id)
                    && !cf.is_dropped()
                {
                    let st = cf.state.lock();
                    apply_op_to_memtable(&st.active_mem, op, cur_seq)?;
                }
                max_seq = max_seq.max(cur_seq);
            }
        }
        stats
            .recovery_wal_replay_duration_us
            .store(wal_started.elapsed().as_micros() as u64, Ordering::Relaxed);
    }

    let max_existing_wal = scan_wal_files(fs.as_ref(), &dir)?
        .last()
        .map_or(0, |m| m.file_number);
    if max_existing_wal > 0 {
        vs.advance_next_file_number(max_existing_wal.saturating_add(1));
    }

    let new_wal_num = vs.alloc_file_number();
    let wal_mgr = if opts.use_wal {
        let wal_cfg = WalConfig {
            max_wal_size: opts.max_wal_size,
            max_total_wal_size: opts.max_total_wal_size,
            preallocate_size: 0,
            sync_on_write: false,
        };
        let mut mgr = WALManager::open(
            Arc::clone(&fs),
            &dir,
            new_wal_num,
            wal_cfg,
            Some(Arc::clone(&stats)),
        )?;
        mgr.purge_obsolete(min_log)?;
        Some(mgr)
    } else {
        None
    };

    let block_cache = resources.block_cache;
    let block_cache_ns = block_cache.as_ref().map_or(0, |c| c.new_namespace_id());
    let table_cache = resources
        .table_cache
        .or_else(|| Some(Arc::new(TableCache::new(opts.max_open_files))));
    let table_cache_ns = table_cache.as_ref().map_or(0, |c| c.new_namespace_id());

    let wal_metrics = wal_mgr.as_ref().map(WALManager::metrics_handle);

    let cf_registry = crate::db::cf_registry::ColumnFamilyRegistry::new(cfs_map, cf_names)?;
    let next_file_number = vs.next_file_number_handle();
    let reader_cache = Arc::new(SstReaderCache::new(opts.max_open_files));

    let file_lifecycle = crate::db::file_lifecycle::FileLifecycle::new(
        dir.clone(),
        Arc::clone(&fs),
        Arc::clone(&reader_cache),
        table_cache.clone(),
        table_cache_ns,
    );

    let inner = Arc::new(DbInner {
        db_dir: dir,
        fs,
        db_options: opts.clone(),
        statistics: Arc::clone(&stats),
        block_cache,
        block_cache_namespace: block_cache_ns,
        table_cache,
        table_cache_namespace: table_cache_ns,
        reader_cache,
        write_buffer_manager: resources.write_buffer_manager,
        next_file_number,
        version_set: Mutex::new(vs),
        wal: Mutex::new(wal_mgr),
        wal_metrics,
        cf_registry,
        committed_seq: Arc::new(AtomicU64::new(max_seq)),
        next_seq: AtomicU64::new(max_seq + 1),
        snapshots: SnapshotList::default(),
        write_stall: WriteStallController::new(
            opts.delayed_write_rate_bytes_per_sec,
            Some(Arc::clone(&stats)),
        ),
        stall_fast_ok: AtomicBool::new(true),
        freeze_needed: AtomicBool::new(false),
        write_thread: WriteThread::new(opts.group_commit_batch_us),
        file_lifecycle,
        bg_error: Mutex::new(None),
        has_bg_error: AtomicBool::new(false),
        shutting_down: AtomicBool::new(false),
        scheduler: Mutex::new(None),
        dir_lock: Mutex::new(Some(dir_lock)),
    });

    inner.refresh_stall_fast_flag();
    let sched = BackgroundScheduler::start(
        Arc::clone(&inner),
        opts.max_background_flushes,
        opts.max_background_compactions,
    );
    *inner.scheduler.lock() = Some(sched);

    Ok(DB::from_inner(inner))
}

#[allow(clippy::type_complexity)]
fn init_column_families(
    vs: &mut VersionSet,
    cf_descriptors: Vec<ColumnFamilyDescriptor>,
    exists: bool,
) -> Result<(BTreeMap<u32, Arc<ColumnFamilyData>>, HashMap<String, u32>)> {
    let mut desc_map: HashMap<String, ColumnFamilyOptions> = HashMap::new();
    for d in cf_descriptors {
        desc_map.insert(d.name, d.options);
    }
    let mut cfs_map = BTreeMap::new();
    let mut cf_names = HashMap::new();
    for meta in vs.live_column_families() {
        let cf_opts = desc_map.remove(&meta.name).ok_or_else(|| {
            Error::InvalidArgument(format!(
                "missing ColumnFamilyDescriptor for existing CF `{}`",
                meta.name
            ))
        })?;
        let data = Arc::new(ColumnFamilyData::new(
            meta.id,
            meta.name.clone(),
            cf_opts,
            Arc::clone(&meta.version),
            meta.log_number,
            false,
        ));
        cf_names.insert(meta.name.clone(), meta.id);
        cfs_map.insert(meta.id, data);
    }
    if !exists {
        for (name, cf_opts) in desc_map {
            let cf_id = vs.alloc_cf_id();
            vs.log_and_apply(VersionEdit {
                created_cfs: vec![CreateColumnFamilyEdit {
                    cf_id,
                    name: name.clone(),
                    max_levels: cf_opts.max_levels,
                }],
                ..Default::default()
            })?;
            let ver = vs.current_version(cf_id)?;
            let data = Arc::new(ColumnFamilyData::new(
                cf_id,
                name.clone(),
                cf_opts,
                ver,
                0,
                false,
            ));
            cf_names.insert(name, cf_id);
            cfs_map.insert(cf_id, data);
        }
    } else if !desc_map.is_empty() {
        let unknown: Vec<String> = desc_map.into_keys().collect();
        return Err(Error::InvalidArgument(format!(
            "unknown ColumnFamilyDescriptor(s) on existing DB: {unknown:?}"
        )));
    }
    Ok((cfs_map, cf_names))
}

/// 枚举当前 `MANIFEST` 中所有未删除的 `ColumnFamily` 名称.
pub(crate) fn list_cfs(path: impl AsRef<Path>, opts: &DbOptions) -> Result<Vec<String>> {
    let fs: Arc<dyn FileSystem> = opts.fs.clone().unwrap_or_else(|| Arc::new(PosixFs::new()));
    let vs = VersionSet::recover(
        fs,
        path.as_ref(),
        ManifestConfig {
            max_manifest_size: opts.max_manifest_size,
            default_max_levels: 7,
            use_fsync: opts.use_fsync,
        },
    )?;
    Ok(vs
        .live_column_families()
        .into_iter()
        .map(|m| m.name.clone())
        .collect())
}

pub(crate) fn op_cf_id(op: &BatchOp) -> u32 {
    match op {
        BatchOp::Put { cf_id, .. }
        | BatchOp::Delete { cf_id, .. }
        | BatchOp::Merge { cf_id, .. }
        | BatchOp::DeleteRange { cf_id, .. } => *cf_id,
    }
}

pub(crate) fn apply_op_to_memtable(
    mem: &MemTable,
    op: BatchOp,
    seq: SequenceNumber,
) -> Result<usize> {
    match op {
        BatchOp::Put { key, value, .. } => mem.put_bytes(&key, value, seq),
        BatchOp::Delete { key, .. } => mem.delete(&key, seq),
        BatchOp::Merge { key, operand, .. } => mem.merge_bytes(&key, operand, seq),
        BatchOp::DeleteRange { start, end, .. } => mem.delete_range(&start, &end, seq),
    }
}

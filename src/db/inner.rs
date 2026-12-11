//! `DB` 共享内核状态 (`DbInner`), 写入批执行, MemTable 冻结与背压采样.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

use bytes::Bytes;
use parking_lot::Mutex;

use crate::cache::{BlockCache, TableCache, WriteBufferManager};
use crate::common::{
    DbOptions, Error, FileLock, FileSystem, ReadOptions, Result, SequenceNumber, Statistics,
};
use crate::db::background::BackgroundScheduler;
use crate::db::cf_registry::ColumnFamilyRegistry;
use crate::db::file_lifecycle::{FileDeletionGuard, FileLifecycle};
use crate::db::iterator::DBIterator;
use crate::db::options::ColumnFamilyHandle;
use crate::db::snapshot::SnapshotList;
use crate::db::super_version::{ColumnFamilyData, SstReadEnv, lookup_in_super_version};
use crate::db::write_batch::WritePayload;
use crate::db::write_stall::{StallDecision, StallPressure, WriteStallController};
use crate::db::write_thread::WriteThread;
use crate::manifest::{DEFAULT_CF_ID, DEFAULT_CF_NAME, VersionSet};
use crate::memtable::MemTable;
use crate::sstable::SstReaderCache;
use crate::wal::{WALManager, WalMetricsHandle};

pub(super) const PARALLEL_MEMTABLE_MIN_OPS: usize = 16;

/// 并行 `MemTable` 写组目标列族与内存表集合.
pub(crate) enum ParallelTargets {
    Single {
        cf: Arc<ColumnFamilyData>,
        mem: Arc<MemTable>,
    },
    Multi(Vec<(u32, Arc<ColumnFamilyData>, Arc<MemTable>)>),
}

/// 并行 `MemTable` 写组共享上下文.
pub(crate) struct ParallelMemGroup {
    pub targets: ParallelTargets,
    pub last_seq: SequenceNumber,
    pub any_sync: bool,
    pub total_delta: AtomicUsize,
}

/// 单个并行 `MemTable` 写入槽位任务描述符.
pub(crate) struct ParallelMemTask {
    pub group: Arc<ParallelMemGroup>,
    pub start_seq: SequenceNumber,
}

/// `DB` 共享内核状态 (由 `DB` 与 `Snapshot` 共同持有).
pub(crate) struct DbInner {
    pub db_dir: PathBuf,
    pub fs: Arc<dyn FileSystem>,
    pub db_options: DbOptions,
    pub statistics: Arc<Statistics>,
    pub block_cache: Option<Arc<BlockCache>>,
    pub block_cache_namespace: u64,
    pub table_cache: Option<Arc<TableCache>>,
    pub table_cache_namespace: u64,
    pub reader_cache: Arc<SstReaderCache>,
    pub write_buffer_manager: Option<Arc<WriteBufferManager>>,
    pub next_file_number: Arc<AtomicU64>,
    pub version_set: Mutex<VersionSet>,
    pub wal: Mutex<Option<WALManager>>,
    pub wal_metrics: Option<WalMetricsHandle>,
    pub(crate) cf_registry: ColumnFamilyRegistry,
    pub committed_seq: Arc<AtomicU64>,
    pub next_seq: AtomicU64,
    pub snapshots: SnapshotList,
    pub write_stall: WriteStallController,
    pub stall_fast_ok: AtomicBool,
    pub write_thread: WriteThread<WritePayload, ParallelMemTask>,
    pub(crate) file_lifecycle: FileLifecycle,
    pub bg_error: Mutex<Option<Error>>,
    pub has_bg_error: AtomicBool,
    pub shutting_down: AtomicBool,
    pub scheduler: Mutex<Option<BackgroundScheduler>>,
    pub dir_lock: Mutex<Option<Box<dyn FileLock>>>,
}

impl DbInner {
    #[inline]
    pub fn alloc_file_number(&self) -> u64 {
        self.next_file_number.fetch_add(1, Ordering::Relaxed)
    }

    pub fn is_shutting_down(&self) -> bool {
        self.shutting_down.load(Ordering::Acquire)
    }

    pub fn has_bg_error(&self) -> bool {
        self.has_bg_error.load(Ordering::Acquire)
    }

    pub fn get_bg_error(&self) -> Option<Error> {
        if !self.has_bg_error() {
            return None;
        }
        self.bg_error.lock().as_ref().map(Error::clone_error)
    }

    pub fn set_background_error(&self, err: Error) {
        let mut guard = self.bg_error.lock();
        if guard.is_none() {
            let wrapped = match err {
                e @ Error::BackgroundError(_) => e,
                other => Error::BackgroundError(other.to_string()),
            };
            *guard = Some(wrapped);
            self.has_bg_error.store(true, Ordering::Release);
        }
        drop(guard);
        self.write_stall.notify_progress();
        self.cf_registry.for_each_all(|cf| {
            let _st = cf.state.lock();
            cf.flush_cv.notify_all();
        });
    }

    pub fn default_cf(&self) -> Result<ColumnFamilyHandle> {
        Ok(ColumnFamilyHandle::new(
            DEFAULT_CF_ID,
            DEFAULT_CF_NAME.to_string(),
        ))
    }

    pub fn sst_env(&self) -> SstReadEnv<'_> {
        SstReadEnv {
            db_dir: &self.db_dir,
            fs: &self.fs,
            block_cache: self.block_cache.as_ref(),
            block_cache_namespace: self.block_cache_namespace,
            table_cache: self.table_cache.as_ref(),
            table_cache_namespace: self.table_cache_namespace,
            reader_cache: &self.reader_cache,
            statistics: Some(&self.statistics),
        }
    }

    pub fn get_cf_at(
        &self,
        cf_id: u32,
        read_opts: &ReadOptions,
        user_key: &[u8],
        read_seq: SequenceNumber,
    ) -> Result<Option<Bytes>> {
        self.cf_registry.with_live_sv(cf_id, |sv| {
            lookup_in_super_version(sv, &self.sst_env(), read_opts, user_key, read_seq)
        })?
    }

    pub fn iter_cf_at(
        self: &Arc<Self>,
        cf_id: u32,
        read_opts: ReadOptions,
        read_seq: SequenceNumber,
    ) -> Result<DBIterator> {
        let cf = self.cf_registry.get_live(cf_id)?;
        let sv = cf.load_super_version();
        DBIterator::open(Arc::clone(self), sv, &self.sst_env(), read_opts, read_seq)
    }

    /// 暂停物理文件删除 (RAII 守卫释放归零后按需触发延迟补扫).
    pub(crate) fn disable_file_deletions(self: &Arc<Self>) -> FileDeletionGuard {
        self.file_lifecycle.disable_deletions(Arc::clone(self))
    }

    /// 尝试执行一次延迟过期 `SSTable` 物理回收.
    pub(crate) fn try_gc(&self) {
        self.file_lifecycle
            .try_gc(&self.version_set, &self.cf_registry);
    }

    /// 在未禁用文件删除时摘除并清理编号 `< min_log` 的已归档 `WAL` 文件.
    pub(crate) fn purge_obsolete_wals_if_enabled(&self, min_log: u64) {
        if self.file_lifecycle.is_deletions_disabled() {
            return;
        }
        let obsolete_wals = {
            let mut wal_guard = self.wal.lock();
            if self.file_lifecycle.is_deletions_disabled() {
                return;
            }
            wal_guard
                .as_mut()
                .map(|wal| wal.take_obsolete(min_log))
                .unwrap_or_default()
        };
        for meta in obsolete_wals {
            if self.fs.exists(&meta.path) {
                let _ = self.fs.remove_file(&meta.path);
            }
        }
    }

    pub fn schedule_flush(&self, cf_id: u32) {
        if let Some(sched) = self.scheduler.lock().as_ref() {
            sched.schedule_flush(cf_id);
        }
    }

    pub fn schedule_compaction(&self, cf_id: u32) {
        if let Some(sched) = self.scheduler.lock().as_ref() {
            sched.schedule_compaction(cf_id);
        }
    }

    pub fn wait_for_compaction_idle(&self) {
        let sig = self.scheduler.lock().as_ref().map(|s| s.comp_idle_signal());
        if let Some(state) = sig {
            crate::db::background::wait_idle(&state);
        }
    }

    /// 无竞争单写直通路径 (零 `Arc<WriteSlot>` 与临时 `Vec` 分配).
    pub fn execute_single_write(
        &self,
        payload: WritePayload,
        sync: bool,
        disable_wal: bool,
    ) -> Result<()> {
        if let Some(err) = self.get_bg_error() {
            return Err(err);
        }
        if payload.all_default_cf() {
            let total_ops = payload.len() as u64;
            if total_ops == 0 {
                return Ok(());
            }
            let first_seq = self.next_seq.fetch_add(total_ops, Ordering::Relaxed);
            let last_seq = first_seq + total_ops - 1;
            if self.db_options.use_wal && !disable_wal {
                self.write_wal_iter(first_seq, payload.len(), payload.iter_wal_refs(), sync)?;
            }
            let default_cf = self.cf_registry.default_cf();
            let sv = default_cf.super_version.load();
            let active_mem = &sv.active_mem;
            let delta = active_mem.apply_batch(
                first_seq,
                payload.len(),
                payload.iter_mem_ops().map(|(_, op)| op),
            )?;
            return self.finish_single_cf_commit(last_seq, delta, default_cf, active_mem, sync);
        }

        // 存在额外列族或跨列族写时走标准多 CF 路径
        self.execute_multi_cf_ops(payload, sync, disable_wal)
    }

    pub(super) fn finish_single_cf_commit(
        &self,
        last_seq: SequenceNumber,
        delta: usize,
        cf: &ColumnFamilyData,
        active_mem: &MemTable,
        sync: bool,
    ) -> Result<()> {
        self.reserve_mem_delta(delta);
        self.committed_seq.store(last_seq, Ordering::Release);
        self.maybe_freeze_cf(cf, active_mem, sync)
    }

    pub(super) fn finish_mem_commit(
        &self,
        last_seq: SequenceNumber,
        total_delta: usize,
        cf_mems: &[(u32, Arc<ColumnFamilyData>, Arc<MemTable>)],
        any_sync: bool,
    ) -> Result<()> {
        self.reserve_mem_delta(total_delta);
        self.committed_seq.store(last_seq, Ordering::Release);
        for (_, cf, active_mem) in cf_mems {
            self.maybe_freeze_cf(cf, active_mem, any_sync)?;
        }
        Ok(())
    }

    fn execute_multi_cf_ops(
        &self,
        payload: WritePayload,
        sync: bool,
        disable_wal: bool,
    ) -> Result<()> {
        let cfs_guard = self.cf_registry.read_cfs();
        for (cid, _) in payload.iter_mem_ops() {
            if !cfs_guard.get(&cid).is_some_and(|c| !c.is_dropped()) {
                return Err(Error::ColumnFamilyDropped(cid));
            }
        }
        let total_ops = payload.len() as u64;
        if total_ops == 0 {
            return Ok(());
        }
        let first_seq = self.next_seq.fetch_add(total_ops, Ordering::Relaxed);
        let last_seq = first_seq + total_ops - 1;
        if self.db_options.use_wal && !disable_wal {
            self.write_wal_iter(first_seq, payload.len(), payload.iter_wal_refs(), sync)?;
        }
        let mut cf_mems = Vec::new();
        let total_delta =
            self.apply_ops_to_cf_mems(first_seq, payload.iter_mem_ops(), &cfs_guard, &mut cf_mems)?;
        self.finish_mem_commit(last_seq, total_delta, &cf_mems, sync)
    }

    pub(super) fn write_wal_iter<'a, I>(
        &self,
        first_seq: SequenceNumber,
        op_count: usize,
        ops: I,
        sync: bool,
    ) -> Result<()>
    where
        I: IntoIterator<Item = crate::wal::BatchOpRef<'a>>,
    {
        let mut wal_guard = self.wal.lock();
        if let Some(wal) = wal_guard.as_mut() {
            let outcome = wal.append_batch_iter(first_seq, op_count, ops, sync)?;
            self.statistics
                .logical_write_bytes
                .fetch_add(outcome.bytes_written as u64, Ordering::Relaxed);
            if outcome.needs_rotate {
                let next_wal = self.alloc_file_number();
                wal.rotate_with_sync(next_wal, sync)?;
            }
            if outcome.exceeds_total_wal_limit {
                drop(wal_guard);
                if self.cf_registry.has_extra_cfs() {
                    if let Some((cold_cf, _)) = self.version_set.lock().coldest_cf_for_wal()
                        && let Ok(cf) = self.cf_registry.get_live(cold_cf)
                        && Self::should_freeze_for_wal_limit(&cf, true)
                        && let Err(e) = self.freeze_cf_data(&cf, true, sync)
                    {
                        self.set_background_error(e);
                    }
                } else {
                    let default_cf = self.cf_registry.default_cf();
                    if Self::should_freeze_for_wal_limit(default_cf, false)
                        && let Err(e) = self.freeze_cf_data(default_cf, true, sync)
                    {
                        self.set_background_error(e);
                    }
                }
            }
        }
        Ok(())
    }

    fn should_freeze_for_wal_limit(cf: &ColumnFamilyData, is_extra_cf_cold: bool) -> bool {
        let sv = cf.super_version.load();
        if sv.active_mem.is_empty() || !sv.imm_mems.is_empty() {
            return false;
        }
        is_extra_cf_cold || sv.active_mem.approximate_memory_usage() >= 4096
    }

    pub(super) fn maybe_freeze_cf(
        &self,
        cf: &ColumnFamilyData,
        active_mem: &MemTable,
        sync_wal: bool,
    ) -> Result<()> {
        let wbm_flush = self
            .write_buffer_manager
            .as_ref()
            .is_some_and(|w| w.should_flush());
        let should_freeze = active_mem.approximate_memory_usage() >= cf.options.write_buffer_size
            || (wbm_flush && !active_mem.is_empty());
        if should_freeze && let Err(e) = self.freeze_cf_data(cf, true, sync_wal) {
            self.set_background_error(e.clone_error());
            return Err(e);
        }
        Ok(())
    }

    pub fn rotate_wal_if_non_empty(&self, sync_old: bool) -> Result<u64> {
        if !self.db_options.use_wal {
            return Ok(0);
        }
        let mut wal_guard = self.wal.lock();
        let Some(wal) = wal_guard.as_mut() else {
            return Ok(0);
        };
        if wal.active_wal_bytes() > 0 {
            let next_wal = self.alloc_file_number();
            wal.rotate_with_sync(next_wal, sync_old)?;
        }
        Ok(wal.active_file_number())
    }

    pub fn freeze_cf_data(
        &self,
        cf: &ColumnFamilyData,
        schedule_bg: bool,
        sync_wal: bool,
    ) -> Result<u64> {
        {
            let st = cf.state.lock();
            if st.active_mem.is_empty() {
                return Ok(st.imm_mems.first().map_or(0, |m| m.id()));
            }
        }

        let active_wal = self.rotate_wal_if_non_empty(sync_wal)?;

        let (frozen_id, imm_bytes) = {
            let mut st = cf.state.lock();
            if st.active_mem.is_empty() {
                return Ok(st.imm_mems.first().map_or(0, |m| m.id()));
            }
            let imm = Arc::new(st.active_mem.freeze());
            let frozen_id = imm.id();
            let imm_bytes = imm.approximate_memory_usage();
            st.imm_mems.insert(0, imm);
            let mem_id = st.next_mem_id;
            st.next_mem_id += 1;
            st.active_mem = Arc::new(MemTable::new(mem_id, active_wal));
            cf.install_super_version_locked(&mut st);
            (frozen_id, imm_bytes)
        };

        self.refresh_stall_fast_flag();
        if let Some(wbm) = &self.write_buffer_manager {
            wbm.schedule_free_mem(imm_bytes);
        }
        if schedule_bg {
            self.schedule_flush(cf.id);
        }
        Ok(frozen_id)
    }

    #[inline]
    pub fn can_bypass_write_stall(&self) -> bool {
        self.stall_fast_ok.load(Ordering::Acquire)
            && !self.has_bg_error()
            && self
                .write_buffer_manager
                .as_ref()
                .is_none_or(|w| !w.should_stall())
    }

    pub fn refresh_stall_fast_flag(&self) {
        let ok = matches!(
            WriteStallController::evaluate(&self.sample_stall_pressure()),
            StallDecision::None
        );
        self.stall_fast_ok.store(ok, Ordering::Release);
    }

    #[inline]
    pub(super) fn reserve_mem_delta(&self, delta: usize) {
        if delta > 0
            && let Some(wbm) = &self.write_buffer_manager
        {
            wbm.reserve_mem(delta);
        }
    }

    pub fn sample_stall_pressure(&self) -> StallPressure {
        let mut p = StallPressure {
            write_buffer_full: self
                .write_buffer_manager
                .as_ref()
                .is_some_and(|w| w.should_stall()),
            ..Default::default()
        };
        if !self.cf_registry.has_extra_cfs() {
            let default_cf = self.cf_registry.default_cf();
            let sv = default_cf.super_version.load();
            if sv.imm_mems.len() >= default_cf.options.max_write_buffer_number.saturating_sub(1) {
                p.imm_mem_full = true;
            }
            p.l0_count = sv.version.level(0).len();
            p.l0_slowdown_trigger = default_cf.options.level0_slowdown_writes_trigger;
            p.l0_stop_trigger = default_cf.options.level0_stop_writes_trigger;
            p.pending_compaction_bytes = sv.pending_compaction_bytes;
            p.soft_pending_limit = default_cf.options.soft_pending_compaction_bytes_limit;
            p.hard_pending_limit = default_cf.options.hard_pending_compaction_bytes_limit;
            return p;
        }
        self.cf_registry.for_each_live(|cf| {
            let sv = cf.super_version.load();
            if sv.imm_mems.len() >= cf.options.max_write_buffer_number.saturating_sub(1) {
                p.imm_mem_full = true;
            }
            let l0 = sv.version.level(0).len();
            if l0 >= cf.options.level0_stop_writes_trigger
                || (p.l0_stop_trigger == 0 || l0 > p.l0_count)
            {
                p.l0_count = p.l0_count.max(l0);
                p.l0_slowdown_trigger = cf.options.level0_slowdown_writes_trigger;
                p.l0_stop_trigger = cf.options.level0_stop_writes_trigger;
            }
            p.pending_compaction_bytes =
                p.pending_compaction_bytes.max(sv.pending_compaction_bytes);
            p.soft_pending_limit = cf.options.soft_pending_compaction_bytes_limit;
            p.hard_pending_limit = cf.options.hard_pending_compaction_bytes_limit;
        });
        p
    }
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use crate::{
        ColumnFamilyDescriptor, ColumnFamilyOptions, DB, DEFAULT_CF_NAME, DbOptions, WriteOptions,
    };

    #[test]
    fn wal_total_limit_does_not_thrash_freeze_when_imm_already_pending() {
        let dir = TempDir::new().expect("tempdir");
        let mut db_opts = DbOptions::for_testing();
        db_opts.max_wal_size = 2048;
        db_opts.max_total_wal_size = 4096;

        let mut cf_opts = ColumnFamilyOptions::for_testing();
        cf_opts.write_buffer_size = 64 * 1024 * 1024;
        cf_opts.max_write_buffer_number = 8;

        let db = DB::open_cf(
            dir.path(),
            db_opts,
            vec![ColumnFamilyDescriptor::new(DEFAULT_CF_NAME, cf_opts)],
        )
        .expect("open db");
        let wo = WriteOptions::default();
        let val = [b'w'; 512];
        for i in 0..30u32 {
            db.put(&wo, format!("wal_lim_{i:03}").as_bytes(), &val)
                .expect("put");
        }

        let default_cf = db.inner().cf_registry.default_cf();
        let sv = default_cf.super_version.load();
        assert!(
            sv.imm_mems.len() <= 1,
            "pending imm_mems should prevent repeated WAL-limit freeze thrashing, got {}",
            sv.imm_mems.len()
        );
    }
}

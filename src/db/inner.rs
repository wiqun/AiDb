//! `DB` 共享内核状态 (`DbInner`), 写入批执行, MemTable 冻结与背压采样.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

use arc_swap::ArcSwap;
use bytes::Bytes;
use parking_lot::{Mutex, RwLock};

use crate::cache::{BlockCache, TableCache, WriteBufferManager};
use crate::common::{
    DbOptions, Error, FileLock, FileSystem, ReadOptions, Result, SequenceNumber, Statistics,
};
use crate::db::background::BackgroundScheduler;
use crate::db::iterator::DBIterator;
use crate::db::open::op_cf_id;
use crate::db::options::ColumnFamilyHandle;
use crate::db::snapshot::SnapshotList;
use crate::db::super_version::{ColumnFamilyData, SstReadEnv, lookup_in_super_version};
use crate::db::write_batch::WritePayload;
use crate::db::write_group::as_mem_op;
use crate::db::write_stall::{StallPressure, WriteStallController};
use crate::db::write_thread::{WriteThread, clone_error};
use crate::manifest::{DEFAULT_CF_ID, DEFAULT_CF_NAME, VersionSet};
use crate::memtable::MemTable;
use crate::sstable::SstReaderCache;
use crate::wal::{BatchOp, WALManager};

pub(super) const PARALLEL_MEMTABLE_MIN_OPS: usize = 16;

/// 并行 `MemTable` 写组共享上下文.
pub(crate) struct ParallelMemGroup {
    pub cf_mems: Vec<(u32, Arc<ColumnFamilyData>, Arc<MemTable>)>,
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
    pub default_cf: Arc<ColumnFamilyData>,
    pub has_extra_cfs: AtomicBool,
    pub cfs: RwLock<BTreeMap<u32, Arc<ColumnFamilyData>>>,
    pub cf_table: ArcSwap<Vec<Option<Arc<ColumnFamilyData>>>>,
    pub cf_names: RwLock<HashMap<String, u32>>,
    pub committed_seq: Arc<AtomicU64>,
    pub next_seq: AtomicU64,
    pub snapshots: SnapshotList,
    pub write_stall: WriteStallController,
    pub write_thread: WriteThread<WritePayload, ParallelMemTask>,
    pub compacting_files: Mutex<std::collections::HashSet<u64>>,
    pub obsolete_ssts: Mutex<Vec<u64>>,
    pub has_obsolete_ssts: AtomicBool,
    pub file_deletions_disabled: AtomicUsize,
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
        self.bg_error.lock().as_ref().map(clone_error)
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
        for cf in self.cfs.read().values() {
            let _st = cf.state.lock();
            cf.flush_cv.notify_all();
        }
    }

    pub fn default_cf(&self) -> Result<ColumnFamilyHandle> {
        Ok(ColumnFamilyHandle::new(
            DEFAULT_CF_ID,
            DEFAULT_CF_NAME.to_string(),
        ))
    }

    pub fn get_cf_data(&self, cf_id: u32) -> Option<Arc<ColumnFamilyData>> {
        if cf_id == DEFAULT_CF_ID {
            return Some(Arc::clone(&self.default_cf));
        }
        let table = self.cf_table.load();
        if let Some(slot) = table.get(cf_id as usize) {
            return slot.clone();
        }
        self.cfs.read().get(&cf_id).cloned()
    }

    pub fn sync_cf_table(&self, cfs: &BTreeMap<u32, Arc<ColumnFamilyData>>) {
        self.cf_table.store(Arc::new(build_cf_table(cfs)));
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
        if cf_id == DEFAULT_CF_ID {
            let sv = self.default_cf.super_version.load();
            return lookup_in_super_version(&sv, &self.sst_env(), read_opts, user_key, read_seq);
        }
        let table = self.cf_table.load();
        if let Some(entry) = table.get(cf_id as usize) {
            let Some(cf) = entry.as_ref().filter(|c| !c.is_dropped()) else {
                return Err(Error::ColumnFamilyDropped(cf_id));
            };
            let sv = cf.super_version.load();
            return lookup_in_super_version(&sv, &self.sst_env(), read_opts, user_key, read_seq);
        }
        let cf = self
            .cfs
            .read()
            .get(&cf_id)
            .cloned()
            .filter(|c| !c.is_dropped())
            .ok_or(Error::ColumnFamilyDropped(cf_id))?;
        let sv = cf.super_version.load();
        lookup_in_super_version(&sv, &self.sst_env(), read_opts, user_key, read_seq)
    }

    pub fn iter_cf_at(
        self: &Arc<Self>,
        cf_id: u32,
        read_opts: ReadOptions,
        read_seq: SequenceNumber,
    ) -> Result<DBIterator> {
        let cf = self
            .get_cf_data(cf_id)
            .filter(|c| !c.is_dropped())
            .ok_or(Error::ColumnFamilyDropped(cf_id))?;
        let sv = cf.load_super_version();
        DBIterator::open(Arc::clone(self), sv, &self.sst_env(), read_opts, read_seq)
    }

    /// 登记待延迟回收的过期 SST 文件编号并置位快速检查标志.
    pub fn mark_obsolete_ssts(&self, files: impl IntoIterator<Item = u64>) {
        let mut obs = self.obsolete_ssts.lock();
        let before = obs.len();
        obs.extend(files);
        if obs.len() > before {
            self.has_obsolete_ssts.store(true, Ordering::Release);
        }
    }

    /// 暂停物理文件删除 (RAII 守卫释放归零后按需触发延迟补扫).
    pub fn disable_file_deletions(self: &Arc<Self>) -> FileDeletionGuard {
        self.file_deletions_disabled.fetch_add(1, Ordering::AcqRel);
        FileDeletionGuard {
            db: Arc::clone(self),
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
        let ops = payload.as_slice();
        if ops.iter().all(|op| op_cf_id(op) == DEFAULT_CF_ID) {
            let total_ops = ops.len() as u64;
            if total_ops == 0 {
                return Ok(());
            }
            let first_seq = self.next_seq.fetch_add(total_ops, Ordering::Relaxed);
            let last_seq = first_seq + total_ops - 1;
            if self.db_options.use_wal && !disable_wal {
                self.write_wal_iter(first_seq, ops.len(), ops.iter().map(BatchOp::as_ref), sync)?;
            }
            let active_mem = Arc::clone(&self.default_cf.super_version.load().active_mem);
            let delta = active_mem.apply_batch(first_seq, ops.len(), ops.iter().map(as_mem_op))?;
            return self.finish_single_cf_commit(
                last_seq,
                delta,
                &self.default_cf,
                &active_mem,
                sync,
            );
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
        let ops = payload.as_slice();
        let cfs_guard = self.cfs.read();
        for op in ops {
            let cid = op_cf_id(op);
            if !cfs_guard.get(&cid).is_some_and(|c| !c.is_dropped()) {
                return Err(Error::ColumnFamilyDropped(cid));
            }
        }
        let total_ops = ops.len() as u64;
        if total_ops == 0 {
            return Ok(());
        }
        let first_seq = self.next_seq.fetch_add(total_ops, Ordering::Relaxed);
        let last_seq = first_seq + total_ops - 1;
        if self.db_options.use_wal && !disable_wal {
            self.write_wal_iter(first_seq, ops.len(), ops.iter().map(BatchOp::as_ref), sync)?;
        }
        let mut cf_mems = Vec::new();
        let total_delta =
            self.apply_ops_to_cf_mems(first_seq, ops.iter(), &cfs_guard, &mut cf_mems)?;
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
                if self.has_extra_cfs.load(Ordering::Acquire) {
                    if let Some((cold_cf, _)) = self.version_set.lock().coldest_cf_for_wal()
                        && let Some(cf) = self.get_cf_data(cold_cf).filter(|c| !c.is_dropped())
                        && let Err(e) = self.freeze_cf_data(&cf, true, sync)
                    {
                        self.set_background_error(e);
                    }
                } else if let Err(e) = self.freeze_cf_data(&self.default_cf, true, sync) {
                    self.set_background_error(e);
                }
            }
        }
        Ok(())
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
            self.set_background_error(clone_error(&e));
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

        if let Some(wbm) = &self.write_buffer_manager {
            wbm.schedule_free_mem(imm_bytes);
        }
        if schedule_bg {
            self.schedule_flush(cf.id);
        }
        Ok(frozen_id)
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
        if !self.has_extra_cfs.load(Ordering::Acquire) {
            let sv = self.default_cf.super_version.load();
            if sv.imm_mems.len()
                >= self
                    .default_cf
                    .options
                    .max_write_buffer_number
                    .saturating_sub(1)
            {
                p.imm_mem_full = true;
            }
            p.l0_count = sv.version.level(0).len();
            p.l0_slowdown_trigger = self.default_cf.options.level0_slowdown_writes_trigger;
            p.l0_stop_trigger = self.default_cf.options.level0_stop_writes_trigger;
            p.pending_compaction_bytes = sv.pending_compaction_bytes;
            p.soft_pending_limit = self.default_cf.options.soft_pending_compaction_bytes_limit;
            p.hard_pending_limit = self.default_cf.options.hard_pending_compaction_bytes_limit;
            return p;
        }
        for cf in self.cfs.read().values() {
            if cf.is_dropped() {
                continue;
            }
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
        }
        p
    }
}

pub(crate) fn build_cf_table(
    cfs: &BTreeMap<u32, Arc<ColumnFamilyData>>,
) -> Vec<Option<Arc<ColumnFamilyData>>> {
    const MAX_TABLE_LEN: usize = 1024;
    let max_id = cfs.keys().next_back().copied().unwrap_or(0) as usize;
    let len = (max_id + 1).min(MAX_TABLE_LEN);
    let mut table = vec![None; len];
    for (&id, cf) in cfs {
        if (id as usize) < len {
            table[id as usize] = Some(Arc::clone(cf));
        }
    }
    table
}

/// 暂停过期 SST 物理删除的 RAII 守卫 (用于 `Checkpoint` 硬链接窗口).
pub(crate) struct FileDeletionGuard {
    db: Arc<DbInner>,
}

impl Drop for FileDeletionGuard {
    fn drop(&mut self) {
        if self
            .db
            .file_deletions_disabled
            .fetch_sub(1, Ordering::AcqRel)
            == 1
            && !self.db.is_shutting_down()
            && self.db.has_obsolete_ssts.load(Ordering::Acquire)
        {
            crate::db::background::gc_obsolete_files(&self.db);
        }
    }
}

//! `DB` 共享内核状态 (`DbInner`), 写入批执行, MemTable 冻结与背压采样.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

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
use crate::db::write_stall::{StallPressure, WriteStallController};
use crate::db::write_thread::{GroupOutcome, LeaderGuard, WriteSlot, WriteThread, clone_error};
use crate::manifest::{DEFAULT_CF_ID, DEFAULT_CF_NAME, VersionSet};
use crate::memtable::{MemBatchOp, MemTable};
use crate::sstable::SstReaderCache;
use crate::wal::{BatchOp, WALManager};

const PARALLEL_MEMTABLE_MIN_OPS: usize = 16;

/// 并行 `MemTable` 写组共享上下文.
pub(crate) struct ParallelMemGroup {
    pub slots: Vec<Arc<WriteSlot<WritePayload, ParallelMemTask>>>,
    pub active_mem: Arc<MemTable>,
    pub last_seq: SequenceNumber,
    pub any_sync: bool,
    pub remaining: AtomicUsize,
    pub total_delta: AtomicUsize,
    pub first_err: Mutex<Option<Error>>,
}

/// 单个并行 `MemTable` 写入槽位任务描述符.
pub(crate) struct ParallelMemTask {
    pub group: Arc<ParallelMemGroup>,
    pub start_seq: SequenceNumber,
    pub slot_idx: usize,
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
        self.cfs.read().get(&cf_id).cloned()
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
        let cf = self
            .get_cf_data(cf_id)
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
        if !self.has_extra_cfs.load(Ordering::Acquire)
            && ops.iter().all(|op| op_cf_id(op) == DEFAULT_CF_ID)
        {
            let total_ops = ops.len() as u64;
            if total_ops == 0 {
                return Ok(());
            }
            let first_seq = self.next_seq.fetch_add(total_ops, Ordering::Relaxed);
            let last_seq = first_seq + total_ops - 1;
            if self.db_options.use_wal && !disable_wal {
                self.write_wal_iter(
                    first_seq,
                    ops.len(),
                    ops.iter().map(BatchOp::as_ref),
                    sync,
                    None,
                )?;
            }
            let active_mem = Arc::clone(&self.default_cf.super_version.load().active_mem);
            let delta = active_mem.apply_batch(first_seq, ops.len(), ops.iter().map(as_mem_op))?;
            self.reserve_mem_delta(delta);
            self.committed_seq.store(last_seq, Ordering::Release);
            self.maybe_freeze_cf(&self.default_cf, &active_mem, sync)?;
            return Ok(());
        }

        // 存在额外列族或跨列族写时走标准多 CF 路径
        self.execute_multi_cf_ops(payload, sync, disable_wal)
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
            self.write_wal_iter(
                first_seq,
                ops.len(),
                ops.iter().map(BatchOp::as_ref),
                sync,
                Some(&cfs_guard),
            )?;
        }
        let mut cf_mems = Vec::new();
        let total_delta =
            self.apply_ops_to_cf_mems(first_seq, ops.iter(), &cfs_guard, &mut cf_mems)?;
        self.reserve_mem_delta(total_delta);
        self.committed_seq.store(last_seq, Ordering::Release);
        for (_, cf, active_mem) in cf_mems {
            self.maybe_freeze_cf(&cf, &active_mem, sync)?;
        }
        Ok(())
    }

    fn apply_ops_to_cf_mems<'a, I>(
        &self,
        first_seq: SequenceNumber,
        ops: I,
        cfs_guard: &BTreeMap<u32, Arc<ColumnFamilyData>>,
        cf_mems: &mut Vec<(u32, Arc<ColumnFamilyData>, Arc<MemTable>)>,
    ) -> Result<usize>
    where
        I: IntoIterator<Item = &'a BatchOp>,
    {
        let mut total_delta = 0usize;
        for (cur_seq, op) in (first_seq..).zip(ops) {
            let cid = op_cf_id(op);
            let pos = if let Some(p) = cf_mems.iter().position(|(id, _, _)| *id == cid) {
                p
            } else if let Some(cf) = cfs_guard.get(&cid) {
                let mem = Arc::clone(&cf.super_version.load().active_mem);
                cf_mems.push((cid, Arc::clone(cf), mem));
                cf_mems.len() - 1
            } else {
                continue;
            };
            total_delta +=
                cf_mems[pos]
                    .2
                    .apply_batch(cur_seq, 1, std::iter::once(as_mem_op(op)))?;
        }
        Ok(total_delta)
    }

    pub fn execute_write_group_adaptive(
        &self,
        slots: &[Arc<WriteSlot<WritePayload, ParallelMemTask>>],
        lg: &mut LeaderGuard<'_, WritePayload, ParallelMemTask>,
    ) -> GroupOutcome {
        if let Some(err) = self.get_bg_error() {
            return GroupOutcome::Serial(Err(err));
        }
        if !self.has_extra_cfs.load(Ordering::Acquire) {
            let all_default = slots.iter().all(|s| {
                s.payload
                    .as_ref()
                    .is_none_or(|p| p.as_slice().iter().all(|op| op_cf_id(op) == DEFAULT_CF_ID))
            });
            if all_default {
                return self.execute_default_cf_group_adaptive(slots, lg);
            }
        }
        GroupOutcome::Serial(self.execute_multi_cf_write_group(slots))
    }

    fn execute_multi_cf_write_group(
        &self,
        slots: &[Arc<WriteSlot<WritePayload, ParallelMemTask>>],
    ) -> Result<Vec<Result<()>>> {
        let cfs_guard = self.cfs.read();
        let mut total_ops = 0u64;
        let mut wal_count = 0usize;
        let mut any_sync = false;
        let mut results = Vec::with_capacity(slots.len());
        let mut valid_slots = Vec::with_capacity(slots.len());

        for s in slots {
            any_sync |= s.sync;
            let Some(ops) = s.payload.as_ref().map(WritePayload::as_slice) else {
                results.push(Ok(()));
                valid_slots.push(false);
                continue;
            };
            let mut bad: Option<Error> = None;
            for op in ops {
                let cid = op_cf_id(op);
                if !cfs_guard.get(&cid).is_some_and(|c| !c.is_dropped()) {
                    bad = Some(Error::ColumnFamilyDropped(cid));
                    break;
                }
            }
            if let Some(err) = bad {
                results.push(Err(err));
                valid_slots.push(false);
            } else {
                total_ops += ops.len() as u64;
                if !s.disable_wal {
                    wal_count += ops.len();
                }
                results.push(Ok(()));
                valid_slots.push(true);
            }
        }

        if total_ops == 0 {
            return Ok(results);
        }

        let first_seq = self.next_seq.fetch_add(total_ops, Ordering::Relaxed);
        let last_seq = first_seq + total_ops - 1;
        if self.db_options.use_wal && wal_count > 0 {
            let iter = slots
                .iter()
                .enumerate()
                .filter(|&(i, s)| valid_slots[i] && !s.disable_wal)
                .flat_map(|(_, s)| slot_ops(s).iter().map(BatchOp::as_ref));
            self.write_wal_iter(first_seq, wal_count, iter, any_sync, Some(&cfs_guard))?;
        }

        let mut cf_mems = Vec::new();
        let ops = slots
            .iter()
            .enumerate()
            .filter(|&(i, _)| valid_slots[i])
            .flat_map(|(_, s)| slot_ops(s).iter());
        let total_delta = self.apply_ops_to_cf_mems(first_seq, ops, &cfs_guard, &mut cf_mems)?;
        self.reserve_mem_delta(total_delta);

        self.committed_seq.store(last_seq, Ordering::Release);
        for (_, cf, active_mem) in cf_mems {
            self.maybe_freeze_cf(&cf, &active_mem, any_sync)?;
        }
        Ok(results)
    }

    fn execute_default_cf_group_adaptive(
        &self,
        slots: &[Arc<WriteSlot<WritePayload, ParallelMemTask>>],
        lg: &mut LeaderGuard<'_, WritePayload, ParallelMemTask>,
    ) -> GroupOutcome {
        let mut total_ops = 0u64;
        let mut wal_count = 0usize;
        let mut any_sync = false;
        for s in slots {
            any_sync |= s.sync;
            if let Some(p) = s.payload.as_ref() {
                total_ops += p.len() as u64;
                if !s.disable_wal {
                    wal_count += p.len();
                }
            }
        }
        if total_ops == 0 {
            return GroupOutcome::Serial(Ok((0..slots.len()).map(|_| Ok(())).collect()));
        }

        let first_seq = self.next_seq.fetch_add(total_ops, Ordering::Relaxed);
        let last_seq = first_seq + total_ops - 1;
        if self.db_options.use_wal && wal_count > 0 {
            let iter = slots
                .iter()
                .filter(|s| !s.disable_wal)
                .flat_map(|s| slot_ops(s).iter().map(BatchOp::as_ref));
            if let Err(e) = self.write_wal_iter(first_seq, wal_count, iter, any_sync, None) {
                return GroupOutcome::Serial(Err(e));
            }
        }

        let active_mem = Arc::clone(&self.default_cf.super_version.load().active_mem);
        if slots.len() >= 2 && total_ops >= PARALLEL_MEMTABLE_MIN_OPS as u64 {
            let group = Arc::new(ParallelMemGroup {
                slots: slots.to_vec(),
                active_mem,
                last_seq,
                any_sync,
                remaining: AtomicUsize::new(slots.len()),
                total_delta: AtomicUsize::new(0),
                first_err: Mutex::new(None),
            });
            lg.disarm();
            let mut cur_seq = first_seq + slot_ops(&slots[0]).len() as u64;
            for (idx, s) in slots.iter().enumerate().skip(1) {
                let len = slot_ops(s).len() as u64;
                WriteThread::dispatch_parallel(
                    s,
                    ParallelMemTask {
                        group: Arc::clone(&group),
                        start_seq: cur_seq,
                        slot_idx: idx,
                    },
                );
                cur_seq += len;
            }
            let res = self.run_parallel_mem_task(
                &slots[0],
                &ParallelMemTask {
                    group,
                    start_seq: first_seq,
                    slot_idx: 0,
                },
            );
            return GroupOutcome::ParallelDone(res);
        }

        let ops_iter = slots.iter().flat_map(|s| slot_ops(s).iter().map(as_mem_op));
        let total_delta = match active_mem.apply_batch(first_seq, total_ops as usize, ops_iter) {
            Ok(d) => d,
            Err(e) => return GroupOutcome::Serial(Err(e)),
        };
        self.reserve_mem_delta(total_delta);
        self.committed_seq.store(last_seq, Ordering::Release);
        if let Err(e) = self.maybe_freeze_cf(&self.default_cf, &active_mem, any_sync) {
            return GroupOutcome::Serial(Err(e));
        }
        GroupOutcome::Serial(Ok((0..slots.len()).map(|_| Ok(())).collect()))
    }

    pub fn run_parallel_mem_task(
        &self,
        slot: &Arc<WriteSlot<WritePayload, ParallelMemTask>>,
        task: &ParallelMemTask,
    ) -> Result<()> {
        if let Some(p) = slot.payload.as_ref() {
            let ops = p.as_slice();
            match task.group.active_mem.apply_batch(
                task.start_seq,
                ops.len(),
                ops.iter().map(as_mem_op),
            ) {
                Ok(delta) => {
                    if delta > 0 {
                        task.group.total_delta.fetch_add(delta, Ordering::Relaxed);
                    }
                }
                Err(e) => {
                    let mut g = task.group.first_err.lock();
                    if g.is_none() {
                        *g = Some(e);
                    }
                }
            }
        }
        slot.reset_for_commit();

        if task.group.remaining.fetch_sub(1, Ordering::AcqRel) == 1 {
            let group_err = task.group.first_err.lock().take();
            let final_res = match group_err {
                Some(e) => Err(e),
                None => {
                    let total_delta = task.group.total_delta.load(Ordering::Relaxed);
                    self.reserve_mem_delta(total_delta);
                    self.committed_seq
                        .store(task.group.last_seq, Ordering::Release);
                    self.maybe_freeze_cf(
                        &self.default_cf,
                        &task.group.active_mem,
                        task.group.any_sync,
                    )
                }
            };
            self.write_thread.release_leadership();
            match &final_res {
                Ok(()) => {
                    for (idx, s) in task.group.slots.iter().enumerate() {
                        if idx != task.slot_idx {
                            WriteThread::complete_slot_ok(s);
                        }
                    }
                }
                Err(e) => {
                    for (idx, s) in task.group.slots.iter().enumerate() {
                        if idx != task.slot_idx {
                            WriteThread::complete_slot_err(s, clone_error(e));
                        }
                    }
                }
            }
            return final_res;
        }

        self.write_thread.await_done(slot, !slot.sync)
    }

    fn write_wal_iter<'a, I>(
        &self,
        first_seq: SequenceNumber,
        op_count: usize,
        ops: I,
        sync: bool,
        cfs_guard: Option<&BTreeMap<u32, Arc<ColumnFamilyData>>>,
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
                if let Some(cfs) = cfs_guard {
                    if let Some((cold_cf, _)) = self.version_set.lock().coldest_cf_for_wal() {
                        self.freeze_cf_if_non_empty(cold_cf, cfs, sync);
                    }
                } else if let Err(e) = self.freeze_cf_data(&self.default_cf, true, sync) {
                    self.set_background_error(e);
                }
            }
        }
        Ok(())
    }

    fn maybe_freeze_cf(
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

    pub fn freeze_cf_if_non_empty(
        &self,
        cf_id: u32,
        cfs_guard: &BTreeMap<u32, Arc<ColumnFamilyData>>,
        sync_wal: bool,
    ) {
        let Some(cf) = cfs_guard.get(&cf_id).filter(|c| !c.is_dropped()) else {
            return;
        };
        if let Err(e) = self.freeze_cf_data(cf, true, sync_wal) {
            self.set_background_error(e);
        }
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
    fn reserve_mem_delta(&self, delta: usize) {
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

#[inline]
fn slot_ops(slot: &WriteSlot<WritePayload, ParallelMemTask>) -> &[BatchOp] {
    slot.payload
        .as_ref()
        .map_or(&[][..], WritePayload::as_slice)
}

fn as_mem_op(op: &BatchOp) -> MemBatchOp<'_> {
    match op {
        BatchOp::Put { key, value, .. } => MemBatchOp::Put(key, value.clone()),
        BatchOp::Delete { key, .. } => MemBatchOp::Delete(key),
        BatchOp::Merge { key, operand, .. } => MemBatchOp::Merge(key, operand.clone()),
        BatchOp::DeleteRange { start, end, .. } => MemBatchOp::DeleteRange(start, end),
    }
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

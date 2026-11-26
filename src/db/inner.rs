//! `DB` 共享内核状态 (`DbInner`), 写入批执行, MemTable 冻结与背压采样.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use bytes::Bytes;
use parking_lot::{Mutex, RwLock};

use crate::cache::{BlockCache, TableCache, WriteBufferManager};
use crate::common::{
    DbOptions, Error, FileLock, FileSystem, ReadOptions, Result, SequenceNumber, Statistics,
};
use crate::compaction::CompactionPicker;
use crate::db::background::BackgroundScheduler;
use crate::db::iterator::DBIterator;
use crate::db::open::{apply_op_to_memtable, op_cf_id};
use crate::db::options::ColumnFamilyHandle;
use crate::db::snapshot::SnapshotList;
use crate::db::super_version::{ColumnFamilyData, SstReadEnv, lookup_in_super_version};
use crate::db::write_stall::{StallPressure, WriteStallController};
use crate::db::write_thread::{WriteSlot, WriteThread, clone_error};
use crate::manifest::{DEFAULT_CF_ID, DEFAULT_CF_NAME, VersionSet};
use crate::memtable::MemTable;
use crate::wal::{BatchOp, WALManager};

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
    pub write_buffer_manager: Option<Arc<WriteBufferManager>>,
    pub version_set: Mutex<VersionSet>,
    pub wal: Mutex<Option<WALManager>>,
    pub cfs: RwLock<BTreeMap<u32, Arc<ColumnFamilyData>>>,
    pub cf_names: RwLock<HashMap<String, u32>>,
    pub committed_seq: Arc<AtomicU64>,
    pub next_seq: AtomicU64,
    pub snapshots: SnapshotList,
    pub write_stall: WriteStallController,
    pub write_thread: WriteThread<Vec<BatchOp>>,
    pub compacting_files: Mutex<std::collections::HashSet<u64>>,
    pub obsolete_ssts: Mutex<Vec<u64>>,
    pub bg_error: Mutex<Option<Error>>,
    pub has_bg_error: AtomicBool,
    pub shutting_down: AtomicBool,
    pub scheduler: Mutex<Option<BackgroundScheduler>>,
    pub dir_lock: Mutex<Option<Box<dyn FileLock>>>,
}

impl DbInner {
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
    }

    pub fn default_cf(&self) -> Result<ColumnFamilyHandle> {
        Ok(ColumnFamilyHandle::new(
            DEFAULT_CF_ID,
            DEFAULT_CF_NAME.to_string(),
        ))
    }

    pub fn get_cf_data(&self, cf_id: u32) -> Option<Arc<ColumnFamilyData>> {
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
        let cf = self
            .get_cf_data(cf_id)
            .filter(|c| !c.is_dropped())
            .ok_or(Error::ColumnFamilyDropped(cf_id))?;
        let sv = cf.load_super_version();
        lookup_in_super_version(&sv, &self.sst_env(), read_opts, user_key, read_seq)
    }

    pub fn iter_cf_at(
        &self,
        cf_id: u32,
        read_opts: ReadOptions,
        read_seq: SequenceNumber,
    ) -> Result<DBIterator> {
        let cf = self
            .get_cf_data(cf_id)
            .filter(|c| !c.is_dropped())
            .ok_or(Error::ColumnFamilyDropped(cf_id))?;
        let sv = cf.load_super_version();
        DBIterator::open(sv, &self.sst_env(), read_opts, read_seq)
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

    pub fn execute_write_group(
        &self,
        slots: &mut [Arc<WriteSlot<Vec<BatchOp>>>],
    ) -> Result<Vec<Result<()>>> {
        if let Some(err) = self.get_bg_error() {
            return Err(err);
        }

        let cfs_guard = self.cfs.read();
        let mut total_ops = 0u64;
        let mut any_sync = false;
        let mut wal_ops = Vec::new();
        let mut results = Vec::with_capacity(slots.len());
        let mut valid_slots = Vec::with_capacity(slots.len());

        for s in slots.iter() {
            any_sync |= s.sync;
            let Some(ops) = s.payload.as_ref() else {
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
                    for op in ops {
                        wal_ops.push(op.as_ref());
                    }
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

        if self.db_options.use_wal && !wal_ops.is_empty() {
            let mut wal_guard = self.wal.lock();
            if let Some(wal) = wal_guard.as_mut() {
                let outcome = wal.append_batch(first_seq, &wal_ops, any_sync)?;
                self.statistics
                    .logical_write_bytes
                    .fetch_add(outcome.bytes_written as u64, Ordering::Relaxed);
                if outcome.needs_rotate {
                    let next_wal = self.version_set.lock().alloc_file_number();
                    wal.rotate(next_wal)?;
                }
                if outcome.exceeds_total_wal_limit
                    && let Some((cold_cf, _)) = self.version_set.lock().coldest_cf_for_wal()
                {
                    drop(wal_guard);
                    self.freeze_cf_if_non_empty(cold_cf, &cfs_guard);
                }
            }
        }

        let active_wal_num = self
            .wal
            .lock()
            .as_ref()
            .map_or(0, |w| w.active_file_number());

        let mut cur_seq = first_seq;
        let mut touched_cfs: Vec<u32> = Vec::new();
        for (idx, s) in slots.iter().enumerate() {
            if !valid_slots[idx] {
                continue;
            }
            let Some(ops) = s.payload.as_ref() else {
                continue;
            };
            for op in ops {
                let cid = op_cf_id(op);
                if let Some(cf) = cfs_guard.get(&cid) {
                    let st = cf.state.lock();
                    let delta = apply_op_to_memtable(&st.active_mem, op.clone(), cur_seq)?;
                    if let Some(wbm) = &self.write_buffer_manager {
                        wbm.reserve_mem(delta);
                    }
                    if !touched_cfs.contains(&cid) {
                        touched_cfs.push(cid);
                    }
                }
                cur_seq += 1;
            }
        }

        self.committed_seq.store(last_seq, Ordering::Release);

        let wbm_flush = self
            .write_buffer_manager
            .as_ref()
            .is_some_and(|w| w.should_flush());
        for cid in touched_cfs {
            if let Some(cf) = cfs_guard.get(&cid) {
                let should_freeze = {
                    let st = cf.state.lock();
                    st.active_mem.approximate_memory_usage() >= cf.options.write_buffer_size
                        || (wbm_flush && !st.active_mem.is_empty())
                };
                if should_freeze {
                    self.freeze_cf_data(cf, active_wal_num, true);
                }
            }
        }

        Ok(results)
    }

    pub fn freeze_cf_if_non_empty(
        &self,
        cf_id: u32,
        cfs_guard: &BTreeMap<u32, Arc<ColumnFamilyData>>,
    ) {
        let Some(cf) = cfs_guard.get(&cf_id).filter(|c| !c.is_dropped()) else {
            return;
        };
        let active_wal = self
            .wal
            .lock()
            .as_ref()
            .map_or(0, |w| w.active_file_number());
        self.freeze_cf_data(cf, active_wal, true);
    }

    pub fn freeze_cf_data(&self, cf: &ColumnFamilyData, active_wal: u64, schedule_bg: bool) {
        let mut st = cf.state.lock();
        if st.active_mem.is_empty() {
            return;
        }
        let imm = Arc::new(st.active_mem.freeze());
        let imm_bytes = imm.approximate_memory_usage();
        st.imm_mems.insert(0, imm);
        let mem_id = st.next_mem_id;
        st.next_mem_id += 1;
        st.active_mem = Arc::new(MemTable::new(mem_id, active_wal));
        cf.install_super_version_locked(&mut st);
        if let Some(wbm) = &self.write_buffer_manager {
            wbm.schedule_free_mem(imm_bytes);
        }
        if schedule_bg {
            self.schedule_flush(cf.id);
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
        for cf in self.cfs.read().values() {
            if cf.is_dropped() {
                continue;
            }
            let sv = cf.load_super_version();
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
            let pending =
                CompactionPicker::estimate_pending_compaction_bytes(&sv.version, &cf.options);
            p.pending_compaction_bytes = p.pending_compaction_bytes.max(pending);
            p.soft_pending_limit = cf.options.soft_pending_compaction_bytes_limit;
            p.hard_pending_limit = cf.options.hard_pending_compaction_bytes_limit;
        }
        p
    }
}

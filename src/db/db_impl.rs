//! `DB` 顶层实例编排, 多列族生命周期, WAL 恢复与读写控制面.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Instant;

use bytes::Bytes;
use parking_lot::{Mutex, RwLock};

use crate::cache::{BlockCache, TableCache, WriteBufferManager};
use crate::common::{
    ColumnFamilyOptions, DbOp, DbOptions, Error, FileLock, FileSystem, ReadOptions, Result,
    SequenceNumber, Statistics, WriteOptions,
};
use crate::compaction::{CompactionPicker, CompactionTask};
use crate::db::background::{
    BackgroundScheduler, CompactionStep, execute_compaction_one, execute_flush_one,
    gc_obsolete_files,
};
use crate::db::checkpoint_ingest::{Checkpoint, ingest_external_files};
use crate::db::iterator::DBIterator;
use crate::db::open::{apply_op_to_memtable, list_cfs, op_cf_id, open_db};
use crate::db::options::{
    ColumnFamilyDescriptor, ColumnFamilyHandle, DBSharedResources, IngestExternalFileOptions,
    PinnableSlice,
};
use crate::db::snapshot::{Snapshot, SnapshotList};
use crate::db::super_version::{ColumnFamilyData, SstReadEnv, lookup_in_super_version};
use crate::db::write_batch::WriteBatch;
use crate::db::write_stall::{StallPressure, WriteStallController};
use crate::db::write_thread::{WriteThread, clone_error};
use crate::manifest::{
    CreateColumnFamilyEdit, DEFAULT_CF_ID, DEFAULT_CF_NAME, VersionEdit, VersionSet,
};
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
}

/// 纯同步嵌入式 LSM-Tree 存储引擎顶层入口 (`DB`).
pub struct DB {
    inner: Arc<DbInner>,
}

impl DB {
    pub(crate) fn from_inner(inner: Arc<DbInner>) -> Self {
        Self { inner }
    }

    /// 打开或创建仅含默认列族 `"default"` 的数据库实例.
    pub fn open(path: impl AsRef<Path>, opts: DbOptions) -> Result<Self> {
        let cfs = vec![ColumnFamilyDescriptor::new(
            DEFAULT_CF_NAME,
            ColumnFamilyOptions::default(),
        )];
        Self::open_cf_with_resources(path, opts, cfs, DBSharedResources::default())
    }

    /// 打开或创建显式声明的多列族数据库实例.
    pub fn open_cf(
        path: impl AsRef<Path>,
        opts: DbOptions,
        cf_descriptors: Vec<ColumnFamilyDescriptor>,
    ) -> Result<Self> {
        Self::open_cf_with_resources(path, opts, cf_descriptors, DBSharedResources::default())
    }

    /// 使用显式共享/隔离资源包 (`BlockCache` / `TableCache` / `WriteBufferManager`) 打开数据库.
    pub fn open_cf_with_resources(
        path: impl AsRef<Path>,
        opts: DbOptions,
        cf_descriptors: Vec<ColumnFamilyDescriptor>,
        resources: DBSharedResources,
    ) -> Result<Self> {
        open_db(path, opts, cf_descriptors, resources)
    }

    /// 枚举当前 `MANIFEST` 中所有未删除的 `ColumnFamily` 名称.
    pub fn list_column_families(path: impl AsRef<Path>, opts: &DbOptions) -> Result<Vec<String>> {
        list_cfs(path, opts)
    }

    pub(crate) fn inner(&self) -> &Arc<DbInner> {
        &self.inner
    }

    pub fn default_cf_handle(&self) -> ColumnFamilyHandle {
        ColumnFamilyHandle::new(DEFAULT_CF_ID, DEFAULT_CF_NAME.to_string())
    }

    pub fn cf_handle(&self, name: &str) -> Option<ColumnFamilyHandle> {
        let id = *self.inner.cf_names.read().get(name)?;
        Some(ColumnFamilyHandle::new(id, name.to_string()))
    }

    pub fn create_column_family(
        &self,
        name: &str,
        options: ColumnFamilyOptions,
    ) -> Result<ColumnFamilyHandle> {
        options.validate()?;
        if let Some(err) = self.inner.get_bg_error() {
            return Err(err);
        }
        if self.inner.cf_names.read().contains_key(name) {
            return Err(Error::InvalidArgument(format!(
                "column family `{name}` already exists"
            )));
        }

        let mut vs = self.inner.version_set.lock();
        let cf_id = vs.alloc_cf_id();
        vs.log_and_apply(VersionEdit {
            created_cfs: vec![CreateColumnFamilyEdit {
                cf_id,
                name: name.to_string(),
                max_levels: options.max_levels,
            }],
            ..Default::default()
        })?;
        let ver = vs.current_version(cf_id)?;
        let active_wal = self
            .inner
            .wal
            .lock()
            .as_ref()
            .map_or(0, |w| w.active_file_number());
        let data = Arc::new(ColumnFamilyData::new(
            cf_id,
            name.to_string(),
            options,
            ver,
            active_wal,
            false,
        ));
        self.inner.cfs.write().insert(cf_id, data);
        self.inner.cf_names.write().insert(name.to_string(), cf_id);
        Ok(ColumnFamilyHandle::new(cf_id, name.to_string()))
    }

    pub fn drop_column_family(&self, cf: &ColumnFamilyHandle) -> Result<()> {
        if cf.id() == DEFAULT_CF_ID {
            return Err(Error::InvalidArgument(
                "cannot drop default column family".into(),
            ));
        }
        let cf_data = self
            .inner
            .get_cf_data(cf.id())
            .ok_or_else(|| Error::ColumnFamilyDropped(cf.id()))?;
        cf_data.dropped.store(true, Ordering::Release);
        self.inner.cf_names.write().remove(cf.name());

        let old_files = {
            let ver = Arc::clone(&cf_data.load_super_version().version);
            let mut nums = Vec::new();
            for lvl in 0..ver.max_levels() {
                for f in ver.level(lvl) {
                    nums.push(f.file_number);
                }
            }
            nums
        };

        self.inner.version_set.lock().log_and_apply(VersionEdit {
            dropped_cfs: vec![cf.id()],
            ..Default::default()
        })?;
        self.inner.obsolete_ssts.lock().extend(old_files);
        gc_obsolete_files(&self.inner);
        Ok(())
    }

    // ---- 写入原语 ----

    pub fn put(&self, opts: &WriteOptions, key: &[u8], value: &[u8]) -> Result<()> {
        let mut batch = WriteBatch::with_capacity(1);
        batch.put(key, value);
        self.write(opts, batch)
    }

    pub fn put_cf(
        &self,
        opts: &WriteOptions,
        cf: &ColumnFamilyHandle,
        key: &[u8],
        value: &[u8],
    ) -> Result<()> {
        let mut batch = WriteBatch::with_capacity(1);
        batch.put_cf(cf, key, value);
        self.write(opts, batch)
    }

    pub fn delete(&self, opts: &WriteOptions, key: &[u8]) -> Result<()> {
        let mut batch = WriteBatch::with_capacity(1);
        batch.delete(key);
        self.write(opts, batch)
    }

    pub fn delete_cf(
        &self,
        opts: &WriteOptions,
        cf: &ColumnFamilyHandle,
        key: &[u8],
    ) -> Result<()> {
        let mut batch = WriteBatch::with_capacity(1);
        batch.delete_cf(cf, key);
        self.write(opts, batch)
    }

    pub fn merge(&self, opts: &WriteOptions, key: &[u8], operand: &[u8]) -> Result<()> {
        let mut batch = WriteBatch::with_capacity(1);
        batch.merge(key, operand);
        self.write(opts, batch)
    }

    pub fn merge_cf(
        &self,
        opts: &WriteOptions,
        cf: &ColumnFamilyHandle,
        key: &[u8],
        operand: &[u8],
    ) -> Result<()> {
        let mut batch = WriteBatch::with_capacity(1);
        batch.merge_cf(cf, key, operand);
        self.write(opts, batch)
    }

    pub fn delete_range(&self, opts: &WriteOptions, start: &[u8], end: &[u8]) -> Result<()> {
        let mut batch = WriteBatch::with_capacity(1);
        batch.delete_range(start, end);
        self.write(opts, batch)
    }

    pub fn delete_range_cf(
        &self,
        opts: &WriteOptions,
        cf: &ColumnFamilyHandle,
        start: &[u8],
        end: &[u8],
    ) -> Result<()> {
        let mut batch = WriteBatch::with_capacity(1);
        batch.delete_range_cf(cf, start, end);
        self.write(opts, batch)
    }

    pub fn write(&self, opts: &WriteOptions, batch: WriteBatch) -> Result<()> {
        if let Some(err) = self.inner.get_bg_error() {
            return Err(err);
        }
        if batch.is_empty() {
            return Ok(());
        }
        let approx_bytes = batch.approx_bytes();
        self.inner.write_stall.acquire_permission(
            approx_bytes,
            opts.no_slowdown,
            || self.sample_stall_pressure(),
            || self.inner.get_bg_error(),
        )?;

        self.inner
            .write_thread
            .submit(batch.into_ops(), opts.sync, opts.disable_wal, |slots| {
                self.execute_write_group(slots)
            })
    }

    fn execute_write_group(
        &self,
        slots: &mut [Arc<crate::db::write_thread::WriteSlot<Vec<BatchOp>>>],
    ) -> Result<Vec<Result<()>>> {
        if let Some(err) = self.inner.get_bg_error() {
            return Err(err);
        }

        let cfs_guard = self.inner.cfs.read();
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

        let first_seq = self.inner.next_seq.fetch_add(total_ops, Ordering::Relaxed);
        let last_seq = first_seq + total_ops - 1;

        if self.inner.db_options.use_wal && !wal_ops.is_empty() {
            let mut wal_guard = self.inner.wal.lock();
            if let Some(wal) = wal_guard.as_mut() {
                let outcome = wal.append_batch(first_seq, &wal_ops, any_sync)?;
                self.inner
                    .statistics
                    .logical_write_bytes
                    .fetch_add(outcome.bytes_written as u64, Ordering::Relaxed);
                if outcome.needs_rotate {
                    let next_wal = self.inner.version_set.lock().alloc_file_number();
                    wal.rotate(next_wal)?;
                }
                if outcome.exceeds_total_wal_limit
                    && let Some((cold_cf, _)) = self.inner.version_set.lock().coldest_cf_for_wal()
                {
                    drop(wal_guard);
                    self.freeze_cf_if_non_empty(cold_cf, &cfs_guard);
                }
            }
        }

        let active_wal_num = self
            .inner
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
                    if let Some(wbm) = &self.inner.write_buffer_manager {
                        wbm.reserve_mem(delta);
                    }
                    if !touched_cfs.contains(&cid) {
                        touched_cfs.push(cid);
                    }
                }
                cur_seq += 1;
            }
        }

        self.inner.committed_seq.store(last_seq, Ordering::Release);

        let wbm_flush = self
            .inner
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

    fn freeze_cf_if_non_empty(&self, cf_id: u32, cfs_guard: &BTreeMap<u32, Arc<ColumnFamilyData>>) {
        let Some(cf) = cfs_guard.get(&cf_id).filter(|c| !c.is_dropped()) else {
            return;
        };
        let active_wal = self
            .inner
            .wal
            .lock()
            .as_ref()
            .map_or(0, |w| w.active_file_number());
        self.freeze_cf_data(cf, active_wal, true);
    }

    fn freeze_cf_data(&self, cf: &ColumnFamilyData, active_wal: u64, schedule_bg: bool) {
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
        if let Some(wbm) = &self.inner.write_buffer_manager {
            wbm.schedule_free_mem(imm_bytes);
        }
        if schedule_bg {
            self.inner.schedule_flush(cf.id);
        }
    }

    fn sample_stall_pressure(&self) -> StallPressure {
        let mut p = StallPressure {
            write_buffer_full: self
                .inner
                .write_buffer_manager
                .as_ref()
                .is_some_and(|w| w.should_stall()),
            ..Default::default()
        };
        for cf in self.inner.cfs.read().values() {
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

    // ---- 读取与快照原语 ----

    pub fn get(&self, opts: &ReadOptions, key: &[u8]) -> Result<Option<Vec<u8>>> {
        self.get_cf(opts, &self.default_cf_handle(), key)
    }

    pub fn get_cf(
        &self,
        opts: &ReadOptions,
        cf: &ColumnFamilyHandle,
        key: &[u8],
    ) -> Result<Option<Vec<u8>>> {
        Ok(self.get_pinned_cf(opts, cf, key)?.map(|p| p.to_vec()))
    }

    pub fn get_pinned(&self, opts: &ReadOptions, key: &[u8]) -> Result<Option<PinnableSlice>> {
        self.get_pinned_cf(opts, &self.default_cf_handle(), key)
    }

    pub fn get_pinned_cf(
        &self,
        opts: &ReadOptions,
        cf: &ColumnFamilyHandle,
        key: &[u8],
    ) -> Result<Option<PinnableSlice>> {
        let start = Instant::now();
        let seq = self.inner.committed_seq.load(Ordering::Acquire);
        let res = self
            .inner
            .get_cf_at(cf.id(), opts, key, seq)?
            .map(PinnableSlice);
        self.inner.statistics.op_counts[DbOp::Get as usize].fetch_add(1, Ordering::Relaxed);
        self.inner.statistics.op_durations[DbOp::Get as usize]
            .record(start.elapsed().as_micros() as u64);
        Ok(res)
    }

    pub fn multi_get(&self, opts: &ReadOptions, keys: &[&[u8]]) -> Result<Vec<Option<Vec<u8>>>> {
        self.multi_get_cf(opts, &self.default_cf_handle(), keys)
    }

    pub fn multi_get_cf(
        &self,
        opts: &ReadOptions,
        cf: &ColumnFamilyHandle,
        keys: &[&[u8]],
    ) -> Result<Vec<Option<Vec<u8>>>> {
        let cf_data = self
            .inner
            .get_cf_data(cf.id())
            .filter(|c| !c.is_dropped())
            .ok_or_else(|| Error::ColumnFamilyDropped(cf.id()))?;
        let sv = cf_data.load_super_version();
        let seq = self.inner.committed_seq.load(Ordering::Acquire);
        let env = self.inner.sst_env();
        let mut out = Vec::with_capacity(keys.len());
        for &k in keys {
            let v = lookup_in_super_version(&sv, &env, opts, k, seq)?.map(|b| b.to_vec());
            out.push(v);
        }
        self.inner.statistics.op_counts[DbOp::MultiGet as usize].fetch_add(1, Ordering::Relaxed);
        Ok(out)
    }

    pub fn key_exists(&self, opts: &ReadOptions, key: &[u8]) -> Result<bool> {
        self.key_exists_cf(opts, &self.default_cf_handle(), key)
    }

    pub fn key_exists_cf(
        &self,
        opts: &ReadOptions,
        cf: &ColumnFamilyHandle,
        key: &[u8],
    ) -> Result<bool> {
        let seq = self.inner.committed_seq.load(Ordering::Acquire);
        let exists = self.inner.get_cf_at(cf.id(), opts, key, seq)?.is_some();
        self.inner.statistics.op_counts[DbOp::KeyExists as usize].fetch_add(1, Ordering::Relaxed);
        Ok(exists)
    }

    pub fn snapshot(&self) -> Snapshot {
        let seq = self.inner.committed_seq.load(Ordering::Acquire);
        self.inner.statistics.op_counts[DbOp::Snapshot as usize].fetch_add(1, Ordering::Relaxed);
        Snapshot::new(Arc::clone(&self.inner), seq)
    }

    pub fn iter(&self, opts: ReadOptions) -> Result<DBIterator> {
        self.iter_cf(&self.default_cf_handle(), opts)
    }

    pub fn iter_cf(&self, cf: &ColumnFamilyHandle, opts: ReadOptions) -> Result<DBIterator> {
        let seq = self.inner.committed_seq.load(Ordering::Acquire);
        self.inner.iter_cf_at(cf.id(), opts, seq)
    }

    // ---- 运维与刷盘压实 ----

    pub fn flush(&self) -> Result<()> {
        self.flush_cf(&self.default_cf_handle())
    }

    pub fn flush_cf(&self, cf: &ColumnFamilyHandle) -> Result<()> {
        if let Some(err) = self.inner.get_bg_error() {
            return Err(err);
        }
        let cf_data = self
            .inner
            .get_cf_data(cf.id())
            .filter(|c| !c.is_dropped())
            .ok_or_else(|| Error::ColumnFamilyDropped(cf.id()))?;
        let active_wal = self
            .inner
            .wal
            .lock()
            .as_ref()
            .map_or(0, |w| w.active_file_number());
        self.freeze_cf_data(&cf_data, active_wal, false);
        while execute_flush_one(&self.inner, cf.id())? {}
        Ok(())
    }

    pub fn compact_range(&self, start: Option<&[u8]>, end: Option<&[u8]>) -> Result<()> {
        self.compact_range_cf(&self.default_cf_handle(), start, end)
    }

    pub fn compact_range_cf(
        &self,
        cf: &ColumnFamilyHandle,
        start: Option<&[u8]>,
        end: Option<&[u8]>,
    ) -> Result<()> {
        if let Some(err) = self.inner.get_bg_error() {
            return Err(err);
        }
        self.flush_cf(cf)?;
        let cf_data = self
            .inner
            .get_cf_data(cf.id())
            .filter(|c| !c.is_dropped())
            .ok_or_else(|| Error::ColumnFamilyDropped(cf.id()))?;

        let max_levels = cf_data.options.max_levels;
        for lvl in 0..max_levels {
            let out_lvl = if lvl + 1 < max_levels { lvl + 1 } else { lvl };
            loop {
                let version = Arc::clone(&cf_data.load_super_version().version);
                let busy = self.inner.compacting_files.lock().clone();
                let task: Option<CompactionTask> = CompactionPicker::pick_manual_compaction(
                    cf.id(),
                    &version,
                    &cf_data.options,
                    lvl,
                    out_lvl,
                    start,
                    end,
                    &busy,
                );
                let Some(t) = task else {
                    break;
                };
                match execute_compaction_one(&self.inner, cf.id(), Some(t))? {
                    CompactionStep::Idle | CompactionStep::Done { in_place: true } => break,
                    CompactionStep::Done { in_place: false } => {}
                }
            }
        }
        Ok(())
    }

    pub fn create_checkpoint(&self, checkpoint_dir: impl AsRef<Path>) -> Result<()> {
        Checkpoint::create(self, checkpoint_dir.as_ref())
    }

    pub fn ingest_external_file(
        &self,
        cf: &ColumnFamilyHandle,
        paths: &[PathBuf],
        opts: IngestExternalFileOptions,
    ) -> Result<()> {
        ingest_external_files(self, cf, paths, opts)
    }

    pub fn statistics(&self) -> &Arc<Statistics> {
        &self.inner.statistics
    }

    pub fn background_error(&self) -> Option<Error> {
        self.inner.get_bg_error()
    }
}

impl Drop for DB {
    fn drop(&mut self) {
        self.inner.shutting_down.store(true, Ordering::Release);
        self.inner.write_stall.notify_progress();
        if let Some(mut sched) = self.inner.scheduler.lock().take() {
            sched.shutdown();
        }
        if let Some(wal) = self.inner.wal.lock().take() {
            let _ = wal.close();
        }
        let _ = self.inner.dir_lock.lock().take();
    }
}

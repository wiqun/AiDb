//! `DB` 顶层公开接口门面与生命周期控制.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Instant;

use bytes::Bytes;

use crate::common::{
    ColumnFamilyOptions, DbOp, DbOptions, Error, ReadOptions, Result, Statistics, WriteOptions,
};
use crate::compaction::{CompactionPicker, CompactionTask};
use crate::db::background::{
    CompactionStep, execute_compaction_one, execute_flush_one, gc_obsolete_files,
};
use crate::db::checkpoint_ingest::{Checkpoint, delete_files_in_range, ingest_external_files};
use crate::db::inner::DbInner;
use crate::db::iterator::DBIterator;
use crate::db::open::{list_cfs, open_db};
use crate::db::options::{
    ColumnFamilyDescriptor, ColumnFamilyHandle, DBSharedResources, IngestExternalFileOptions,
    PinnableSlice,
};
use crate::db::snapshot::Snapshot;
use crate::db::super_version::{ColumnFamilyData, lookup_in_super_version};
use crate::db::write_batch::{WriteBatch, WritePayload};
use crate::manifest::{
    CreateColumnFamilyEdit, DEFAULT_CF_ID, DEFAULT_CF_NAME, Version, VersionEdit,
};
use crate::wal::BatchOp;

/// 纯同步嵌入式 LSM-Tree 存储引擎顶层入口 (`DB`).
pub struct DB {
    inner: Arc<DbInner>,
}

impl DB {
    pub(crate) fn from_inner(inner: Arc<DbInner>) -> Self {
        Self { inner }
    }

    pub(crate) fn inner(&self) -> &Arc<DbInner> {
        &self.inner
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

        let (cf_id, ver) = {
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
            (cf_id, ver)
        };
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
        {
            let mut cfs = self.inner.cfs.write();
            cfs.insert(cf_id, data);
            self.inner.sync_cf_table(&cfs);
        }
        self.inner.cf_names.write().insert(name.to_string(), cf_id);
        self.inner.has_extra_cfs.store(true, Ordering::Release);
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
            .filter(|c| !c.is_dropped())
            .ok_or_else(|| Error::ColumnFamilyDropped(cf.id()))?;
        cf_data.dropped.store(true, Ordering::Release);
        {
            let cfs = self.inner.cfs.read();
            self.inner.sync_cf_table(&cfs);
        }
        self.inner.cf_names.write().remove(cf.name());

        self.inner.version_set.lock().log_and_apply(VersionEdit {
            dropped_cfs: vec![cf.id()],
            ..Default::default()
        })?;

        let old_files = {
            let mut st = cf_data.state.lock();
            let mut nums = Vec::new();
            for lvl in 0..st.version.max_levels() {
                for f in st.version.level(lvl) {
                    nums.push(f.file_number);
                }
            }
            st.imm_mems.clear();
            st.version = Arc::new(Version::new(cf_data.options.max_levels));
            cf_data.install_super_version_locked(&mut st);
            nums
        };
        self.inner.mark_obsolete_ssts(old_files);
        gc_obsolete_files(&self.inner);
        Ok(())
    }

    // ---- 写入原语 ----

    pub fn put(&self, opts: &WriteOptions, key: &[u8], value: &[u8]) -> Result<()> {
        let approx_bytes = key.len() + value.len() + 16;
        self.write_payload(
            opts,
            WritePayload::Single(BatchOp::Put {
                cf_id: DEFAULT_CF_ID,
                key: Bytes::copy_from_slice(key),
                value: Bytes::copy_from_slice(value),
            }),
            approx_bytes,
        )
    }

    pub fn put_cf(
        &self,
        opts: &WriteOptions,
        cf: &ColumnFamilyHandle,
        key: &[u8],
        value: &[u8],
    ) -> Result<()> {
        let approx_bytes = key.len() + value.len() + 16;
        self.write_payload(
            opts,
            WritePayload::Single(BatchOp::Put {
                cf_id: cf.id(),
                key: Bytes::copy_from_slice(key),
                value: Bytes::copy_from_slice(value),
            }),
            approx_bytes,
        )
    }

    pub fn delete(&self, opts: &WriteOptions, key: &[u8]) -> Result<()> {
        let approx_bytes = key.len() + 12;
        self.write_payload(
            opts,
            WritePayload::Single(BatchOp::Delete {
                cf_id: DEFAULT_CF_ID,
                key: Bytes::copy_from_slice(key),
            }),
            approx_bytes,
        )
    }

    pub fn delete_cf(
        &self,
        opts: &WriteOptions,
        cf: &ColumnFamilyHandle,
        key: &[u8],
    ) -> Result<()> {
        let approx_bytes = key.len() + 12;
        self.write_payload(
            opts,
            WritePayload::Single(BatchOp::Delete {
                cf_id: cf.id(),
                key: Bytes::copy_from_slice(key),
            }),
            approx_bytes,
        )
    }

    pub fn merge(&self, opts: &WriteOptions, key: &[u8], operand: &[u8]) -> Result<()> {
        let approx_bytes = key.len() + operand.len() + 16;
        self.write_payload(
            opts,
            WritePayload::Single(BatchOp::Merge {
                cf_id: DEFAULT_CF_ID,
                key: Bytes::copy_from_slice(key),
                operand: Bytes::copy_from_slice(operand),
            }),
            approx_bytes,
        )
    }

    pub fn merge_cf(
        &self,
        opts: &WriteOptions,
        cf: &ColumnFamilyHandle,
        key: &[u8],
        operand: &[u8],
    ) -> Result<()> {
        let approx_bytes = key.len() + operand.len() + 16;
        self.write_payload(
            opts,
            WritePayload::Single(BatchOp::Merge {
                cf_id: cf.id(),
                key: Bytes::copy_from_slice(key),
                operand: Bytes::copy_from_slice(operand),
            }),
            approx_bytes,
        )
    }

    pub fn delete_range(&self, opts: &WriteOptions, start: &[u8], end: &[u8]) -> Result<()> {
        let approx_bytes = start.len() + end.len() + 16;
        self.write_payload(
            opts,
            WritePayload::Single(BatchOp::DeleteRange {
                cf_id: DEFAULT_CF_ID,
                start: Bytes::copy_from_slice(start),
                end: Bytes::copy_from_slice(end),
            }),
            approx_bytes,
        )
    }

    pub fn delete_range_cf(
        &self,
        opts: &WriteOptions,
        cf: &ColumnFamilyHandle,
        start: &[u8],
        end: &[u8],
    ) -> Result<()> {
        let approx_bytes = start.len() + end.len() + 16;
        self.write_payload(
            opts,
            WritePayload::Single(BatchOp::DeleteRange {
                cf_id: cf.id(),
                start: Bytes::copy_from_slice(start),
                end: Bytes::copy_from_slice(end),
            }),
            approx_bytes,
        )
    }

    pub fn write(&self, opts: &WriteOptions, batch: WriteBatch) -> Result<()> {
        if batch.is_empty() {
            return Ok(());
        }
        let started = std::time::Instant::now();
        let approx_bytes = batch.approx_bytes();
        let res = self.write_payload(opts, WritePayload::Batch(batch.into_ops()), approx_bytes);
        if res.is_ok() {
            let elapsed_us = started.elapsed().as_micros() as u64;
            self.inner.statistics.op_counts[DbOp::WriteBatch as usize]
                .fetch_add(1, Ordering::Relaxed);
            self.inner.statistics.op_durations[DbOp::WriteBatch as usize].record(elapsed_us);
        }
        res
    }

    fn write_payload(
        &self,
        opts: &WriteOptions,
        payload: WritePayload,
        approx_bytes: usize,
    ) -> Result<()> {
        if let Some(err) = self.inner.get_bg_error() {
            return Err(err);
        }
        if payload.is_empty() {
            return Ok(());
        }
        self.inner.write_stall.acquire_permission(
            approx_bytes,
            opts.no_slowdown,
            || self.inner.sample_stall_pressure(),
            || self.inner.get_bg_error(),
        )?;

        self.inner.write_thread.submit_adaptive(
            payload,
            opts.sync,
            opts.disable_wal,
            |p, sync, disable_wal| self.inner.execute_single_write(p, sync, disable_wal),
            |slots| self.inner.execute_write_group_adaptive(slots),
            |slot, task| self.inner.run_parallel_mem_task(slot, task),
            |task| self.inner.finalize_parallel_mem_task(task),
        )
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
        let count =
            self.inner.statistics.op_counts[DbOp::Get as usize].fetch_add(1, Ordering::Relaxed);
        let sample = (count & 63) == 0;
        let start = sample.then(Instant::now);
        let seq = self.inner.committed_seq.load(Ordering::Acquire);
        let res = self
            .inner
            .get_cf_at(cf.id(), opts, key, seq)?
            .map(PinnableSlice);
        if let Some(t0) = start {
            self.inner.statistics.op_durations[DbOp::Get as usize]
                .record(t0.elapsed().as_micros() as u64);
        }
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
        let pinned = self.multi_get_pinned_cf(opts, cf, keys)?;
        Ok(pinned
            .into_iter()
            .map(|opt| opt.map(|p| p.to_vec()))
            .collect())
    }

    /// 无锁一致多键点查, 返回零拷贝 `PinnableSlice` (单次 `SuperVersion` + 单次 `committed_seq`).
    pub fn multi_get_pinned_cf(
        &self,
        opts: &ReadOptions,
        cf: &ColumnFamilyHandle,
        keys: &[&[u8]],
    ) -> Result<Vec<Option<PinnableSlice>>> {
        let sv_owned;
        let sv = if cf.id() == DEFAULT_CF_ID {
            self.inner.default_cf.super_version.load()
        } else {
            let cf_data = self
                .inner
                .get_cf_data(cf.id())
                .filter(|c| !c.is_dropped())
                .ok_or_else(|| Error::ColumnFamilyDropped(cf.id()))?;
            sv_owned = cf_data;
            sv_owned.super_version.load()
        };
        let seq = self.inner.committed_seq.load(Ordering::Acquire);
        let env = self.inner.sst_env();
        let mut out = Vec::with_capacity(keys.len());
        for &k in keys {
            let v = lookup_in_super_version(&sv, &env, opts, k, seq)?.map(PinnableSlice);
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

    /// 显式将尚未刷盘的归档与活跃 `WAL` 及目录元数据同步落盘 (`use_wal = false` 时为空操作).
    pub fn sync_wal(&self) -> Result<()> {
        if let Some(err) = self.inner.get_bg_error() {
            return Err(err);
        }
        let mut wal_guard = self.inner.wal.lock();
        if let Some(wal) = wal_guard.as_mut() {
            wal.sync()?;
        }
        Ok(())
    }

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

        let target_mem_id = self
            .inner
            .write_thread
            .run_exclusive(|| self.inner.freeze_cf_data(&cf_data, false, false))?;
        if target_mem_id == 0 {
            return Ok(());
        }

        loop {
            if let Some(err) = self.inner.get_bg_error() {
                return Err(err);
            }
            if self.inner.is_shutting_down() {
                return Err(Error::InvalidState("DB is shutting down".into()));
            }
            {
                let mut st = cf_data.state.lock();
                if st.last_flushed_mem_id >= target_mem_id
                    || !st.imm_mems.iter().any(|m| m.id() <= target_mem_id)
                {
                    break;
                }
                if st.flushing_mem_id.is_some() {
                    while st.flushing_mem_id.is_some()
                        && st.last_flushed_mem_id < target_mem_id
                        && st.imm_mems.iter().any(|m| m.id() <= target_mem_id)
                        && !self.inner.has_bg_error()
                        && !self.inner.is_shutting_down()
                    {
                        cf_data.flush_cv.wait(&mut st);
                    }
                    continue;
                }
            }
            let _ = execute_flush_one(&self.inner, cf.id())?;
        }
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
        self.inner.wait_for_compaction_idle();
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

    /// 卸载半开区间 `[begin_key, end_key)` 内完全落入且无 `RangeTombstone` 的 `L1+` `SSTable`.
    pub fn delete_files_in_range_cf(
        &self,
        cf: &ColumnFamilyHandle,
        begin_key: &[u8],
        end_key: &[u8],
    ) -> Result<usize> {
        delete_files_in_range(self, cf, begin_key, end_key)
    }

    pub fn statistics(&self) -> &Arc<Statistics> {
        &self.inner.statistics
    }

    pub fn storage_metrics(&self) -> crate::db::metrics::StorageMetrics {
        crate::db::metrics::collect_storage_metrics(&self.inner)
    }

    pub fn background_error(&self) -> Option<Error> {
        self.inner.get_bg_error()
    }
}

impl Drop for DB {
    fn drop(&mut self) {
        self.inner.shutting_down.store(true, Ordering::Release);
        self.inner.write_stall.notify_progress();
        for cf in self.inner.cfs.read().values() {
            let _st = cf.state.lock();
            cf.flush_cv.notify_all();
        }
        let sched = self.inner.scheduler.lock().take();
        if let Some(mut sched) = sched {
            sched.shutdown();
        }
        if self.inner.has_obsolete_ssts.load(Ordering::Acquire) {
            gc_obsolete_files(&self.inner);
        }
        let wal = self.inner.wal.lock().take();
        if let Some(wal) = wal {
            let _ = wal.close();
        }
        let dir_lock = self.inner.dir_lock.lock().take();
        drop(dir_lock);
    }
}

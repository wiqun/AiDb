//! `DB` 顶层公开接口门面与生命周期控制.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Instant;

use bytes::Bytes;

use crate::common::{
    ColumnFamilyOptions, DbOp, DbOptions, Error, ReadOptions, Result, SequenceNumber, Statistics,
    WriteOptions,
};
use crate::db::background::{
    CompactionStep, ManualCompactionSpec, execute_compaction_one, execute_flush_one,
};
use crate::db::batch_lookup::{
    BatchedLookupCursor, SuperVersionLookup, lookup_in_super_version_batched, resume_batched_lookup,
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
use crate::manifest::{CreateColumnFamilyEdit, DEFAULT_CF_ID, DEFAULT_CF_NAME, VersionEdit};
use crate::sstable::batch_read::DataBlockReadBatch;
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
        self.inner.cf_registry.handle_by_name(name)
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
        if self.inner.cf_registry.contains_name(name) {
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
        self.inner.cf_registry.insert(data);
        Ok(ColumnFamilyHandle::new(cf_id, name.to_string()))
    }

    pub fn drop_column_family(&self, cf: &ColumnFamilyHandle) -> Result<()> {
        if cf.id() == DEFAULT_CF_ID {
            return Err(Error::InvalidArgument(
                "cannot drop default column family".into(),
            ));
        }
        let cf_data = self.inner.cf_registry.get_live(cf.id())?;
        self.inner.cf_registry.mark_dropped(&cf_data, cf.name());
        self.inner
            .file_lifecycle
            .commit_drop_cf(&self.inner.version_set, &cf_data)?;
        self.inner.refresh_stall_fast_flag();
        self.inner.try_gc();
        Ok(())
    }

    // ---- 写入原语 ----

    pub fn put(&self, opts: &WriteOptions, key: &[u8], value: &[u8]) -> Result<()> {
        let approx_bytes = key.len() + value.len() + 16;
        let payload = WritePayload::single_put(DEFAULT_CF_ID, key, value)?;
        self.write_payload_op(DbOp::Put, opts, payload, approx_bytes)
    }

    pub fn put_cf(
        &self,
        opts: &WriteOptions,
        cf: &ColumnFamilyHandle,
        key: &[u8],
        value: &[u8],
    ) -> Result<()> {
        let approx_bytes = key.len() + value.len() + 16;
        let payload = WritePayload::single_put(cf.id(), key, value)?;
        self.write_payload_op(DbOp::Put, opts, payload, approx_bytes)
    }

    pub fn delete(&self, opts: &WriteOptions, key: &[u8]) -> Result<()> {
        let approx_bytes = key.len() + 12;
        self.write_single_op(
            DbOp::Delete,
            opts,
            BatchOp::Delete {
                cf_id: DEFAULT_CF_ID,
                key: Bytes::copy_from_slice(key),
            },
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
        self.write_single_op(
            DbOp::Delete,
            opts,
            BatchOp::Delete {
                cf_id: cf.id(),
                key: Bytes::copy_from_slice(key),
            },
            approx_bytes,
        )
    }

    pub fn merge(&self, opts: &WriteOptions, key: &[u8], operand: &[u8]) -> Result<()> {
        let approx_bytes = key.len() + operand.len() + 16;
        self.write_single_op(
            DbOp::Merge,
            opts,
            BatchOp::Merge {
                cf_id: DEFAULT_CF_ID,
                key: Bytes::copy_from_slice(key),
                operand: Bytes::copy_from_slice(operand),
            },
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
        self.write_single_op(
            DbOp::Merge,
            opts,
            BatchOp::Merge {
                cf_id: cf.id(),
                key: Bytes::copy_from_slice(key),
                operand: Bytes::copy_from_slice(operand),
            },
            approx_bytes,
        )
    }

    pub fn delete_range(&self, opts: &WriteOptions, start: &[u8], end: &[u8]) -> Result<()> {
        let approx_bytes = start.len() + end.len() + 16;
        self.write_single_op(
            DbOp::DeleteRange,
            opts,
            BatchOp::DeleteRange {
                cf_id: DEFAULT_CF_ID,
                start: Bytes::copy_from_slice(start),
                end: Bytes::copy_from_slice(end),
            },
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
        self.write_single_op(
            DbOp::DeleteRange,
            opts,
            BatchOp::DeleteRange {
                cf_id: cf.id(),
                start: Bytes::copy_from_slice(start),
                end: Bytes::copy_from_slice(end),
            },
            approx_bytes,
        )
    }

    fn write_single_op(
        &self,
        op: DbOp,
        opts: &WriteOptions,
        batch_op: BatchOp,
        approx_bytes: usize,
    ) -> Result<()> {
        self.write_payload_op(op, opts, WritePayload::Single(batch_op), approx_bytes)
    }

    fn write_payload_op(
        &self,
        op: DbOp,
        opts: &WriteOptions,
        payload: WritePayload,
        approx_bytes: usize,
    ) -> Result<()> {
        let start = self.begin_op_sample(op);
        self.write_payload(opts, payload, approx_bytes)?;
        self.finish_op_sample(op, start);
        Ok(())
    }

    pub fn write(&self, opts: &WriteOptions, batch: WriteBatch) -> Result<()> {
        batch.validate_bounds()?;
        if batch.is_empty() {
            return Ok(());
        }
        let start = self.begin_op_sample(DbOp::WriteBatch);
        let approx_bytes = batch.approx_bytes();
        let res = self.write_payload(opts, batch.into_payload(), approx_bytes);
        if res.is_ok() {
            self.finish_op_sample(DbOp::WriteBatch, start);
        }
        res
    }

    fn write_payload(
        &self,
        opts: &WriteOptions,
        payload: WritePayload,
        approx_bytes: usize,
    ) -> Result<()> {
        self.inner
            .write_pipeline
            .submit(&self.inner, opts, payload, approx_bytes)
    }

    // ---- 读取与快照原语 ----

    pub fn get(&self, opts: &ReadOptions, key: &[u8]) -> Result<Option<Vec<u8>>> {
        Ok(self
            .get_pinned_by_id(DEFAULT_CF_ID, opts, key)?
            .map(|p| p.to_vec()))
    }

    pub fn get_cf(
        &self,
        opts: &ReadOptions,
        cf: &ColumnFamilyHandle,
        key: &[u8],
    ) -> Result<Option<Vec<u8>>> {
        Ok(self
            .get_pinned_by_id(cf.id(), opts, key)?
            .map(|p| p.to_vec()))
    }

    pub fn get_pinned(&self, opts: &ReadOptions, key: &[u8]) -> Result<Option<PinnableSlice>> {
        self.get_pinned_by_id(DEFAULT_CF_ID, opts, key)
    }

    #[inline]
    fn begin_op_sample(&self, op: DbOp) -> Option<Instant> {
        self.inner.statistics.begin_op_sample(op)
    }

    #[inline]
    fn finish_op_sample(&self, op: DbOp, start: Option<Instant>) {
        self.inner.statistics.finish_op_sample(op, start);
    }

    pub fn get_pinned_cf(
        &self,
        opts: &ReadOptions,
        cf: &ColumnFamilyHandle,
        key: &[u8],
    ) -> Result<Option<PinnableSlice>> {
        self.get_pinned_by_id(cf.id(), opts, key)
    }

    fn get_pinned_by_id(
        &self,
        cf_id: u32,
        opts: &ReadOptions,
        key: &[u8],
    ) -> Result<Option<PinnableSlice>> {
        let start = self.begin_op_sample(DbOp::Get);
        let seq = self.inner.committed_seq.load(Ordering::Acquire);
        let res = self
            .inner
            .get_cf_at(cf_id, opts, key, seq)?
            .map(PinnableSlice);
        self.finish_op_sample(DbOp::Get, start);
        Ok(res)
    }

    pub fn multi_get(&self, opts: &ReadOptions, keys: &[&[u8]]) -> Result<Vec<Option<Vec<u8>>>> {
        let pinned = self.multi_get_pinned_by_id(DEFAULT_CF_ID, opts, keys)?;
        Ok(pinned
            .into_iter()
            .map(|opt| opt.map(|p| p.to_vec()))
            .collect())
    }

    pub fn multi_get_cf(
        &self,
        opts: &ReadOptions,
        cf: &ColumnFamilyHandle,
        keys: &[&[u8]],
    ) -> Result<Vec<Option<Vec<u8>>>> {
        let pinned = self.multi_get_pinned_by_id(cf.id(), opts, keys)?;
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
        self.multi_get_pinned_by_id(cf.id(), opts, keys)
    }

    fn multi_get_pinned_by_id(
        &self,
        cf_id: u32,
        opts: &ReadOptions,
        keys: &[&[u8]],
    ) -> Result<Vec<Option<PinnableSlice>>> {
        let start = self.begin_op_sample(DbOp::MultiGet);
        let seq = self.inner.committed_seq.load(Ordering::Acquire);
        let env = self.inner.sst_env();
        let out = self
            .inner
            .cf_registry
            .with_live_sv(cf_id, |sv| -> Result<_> {
                if keys.len() <= 1 {
                    let mut out = Vec::with_capacity(keys.len());
                    for &k in keys {
                        let v = lookup_in_super_version(sv, &env, opts, k, seq)?.map(PinnableSlice);
                        out.push(v);
                    }
                    return Ok(out);
                }

                enum KeyState {
                    Pending(BatchedLookupCursor),
                    Done(Option<Bytes>),
                    Failed(Error),
                }

                let mut states: Vec<KeyState> = (0..keys.len())
                    .map(|_| KeyState::Pending(BatchedLookupCursor::new()))
                    .collect();
                let mut batch = DataBlockReadBatch::new();
                loop {
                    let mut any_pending = false;
                    for (idx, &k) in keys.iter().enumerate() {
                        let step = match &mut states[idx] {
                            KeyState::Pending(cursor) if cursor.has_prepared() => {
                                resume_batched_lookup(sv, &env, k, seq, cursor, &mut batch)
                            }
                            KeyState::Pending(cursor) => lookup_in_super_version_batched(
                                sv, &env, k, seq, cursor, &mut batch,
                            ),
                            KeyState::Done(_) | KeyState::Failed(_) => continue,
                        };
                        match step {
                            Ok(SuperVersionLookup::Ready(v)) => states[idx] = KeyState::Done(v),
                            Ok(SuperVersionLookup::NeedsRead) => any_pending = true,
                            Err(err) => states[idx] = KeyState::Failed(err),
                        }
                    }
                    if !any_pending {
                        break;
                    }
                    if !batch.has_pending() {
                        return Err(Error::InvalidState(
                            "batched multi_get made no read progress".into(),
                        ));
                    }
                    batch.execute_pending(env.fs.as_ref(), opts);
                }

                let mut out = Vec::with_capacity(keys.len());
                let mut first_err: Option<Error> = None;
                for state in states {
                    match state {
                        KeyState::Done(v) => out.push(v.map(PinnableSlice)),
                        KeyState::Failed(err) => {
                            if first_err.is_none() {
                                first_err = Some(err);
                            }
                            out.push(None);
                        }
                        KeyState::Pending(_) => {
                            return Err(Error::InvalidState(
                                "pending batched multi_get key after convergence".into(),
                            ));
                        }
                    }
                }
                if let Some(err) = first_err {
                    return Err(err);
                }
                Ok(out)
            })??;
        self.finish_op_sample(DbOp::MultiGet, start);
        Ok(out)
    }

    pub fn key_exists(&self, opts: &ReadOptions, key: &[u8]) -> Result<bool> {
        self.key_exists_by_id(DEFAULT_CF_ID, opts, key)
    }

    pub fn key_exists_cf(
        &self,
        opts: &ReadOptions,
        cf: &ColumnFamilyHandle,
        key: &[u8],
    ) -> Result<bool> {
        self.key_exists_by_id(cf.id(), opts, key)
    }

    fn key_exists_by_id(&self, cf_id: u32, opts: &ReadOptions, key: &[u8]) -> Result<bool> {
        let start = self.begin_op_sample(DbOp::KeyExists);
        let seq = self.inner.committed_seq.load(Ordering::Acquire);
        let exists = self.inner.get_cf_at(cf_id, opts, key, seq)?.is_some();
        self.finish_op_sample(DbOp::KeyExists, start);
        Ok(exists)
    }

    pub fn snapshot(&self) -> Snapshot {
        let start = self.begin_op_sample(DbOp::Snapshot);
        let seq = self.inner.committed_seq.load(Ordering::Acquire);
        let snap = Snapshot::new(Arc::clone(&self.inner), seq);
        self.finish_op_sample(DbOp::Snapshot, start);
        snap
    }

    pub fn iter(&self, opts: ReadOptions) -> Result<DBIterator> {
        self.iter_by_id(DEFAULT_CF_ID, opts)
    }

    pub fn iter_cf(&self, cf: &ColumnFamilyHandle, opts: ReadOptions) -> Result<DBIterator> {
        self.iter_by_id(cf.id(), opts)
    }

    fn iter_by_id(&self, cf_id: u32, opts: ReadOptions) -> Result<DBIterator> {
        let start = self.begin_op_sample(DbOp::Iter);
        let seq = self.inner.committed_seq.load(Ordering::Acquire);
        let iter = self.inner.iter_cf_at(cf_id, opts, seq)?;
        self.finish_op_sample(DbOp::Iter, start);
        Ok(iter)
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

    /// 显式刷盘单个列族并等待其 `ImmutableMemTable` 落盘与 `Manifest` 持久化完成.
    pub fn flush_cf(&self, cf: &ColumnFamilyHandle) -> Result<()> {
        if let Some(err) = self.inner.get_bg_error() {
            return Err(err);
        }
        let cf_data = self.inner.cf_registry.get_live(cf.id())?;
        let target_mem_id = self
            .inner
            .write_pipeline
            .run_exclusive(|| self.inner.freeze_cf_data(&cf_data, false, false))?;
        self.wait_flush_cf_to(&cf_data, target_mem_id)
    }

    /// 多列族刷盘屏障: 在单次写管线独占屏障内冻结全部目标列族活跃 `MemTable`, 再等待它们全部落盘并提交 `Manifest`.
    ///
    /// 调用返回后, 调用前已提交到任一目标列族的全部写入均位于持久化 `SSTable` 与 `Manifest` 中; 与调用并发的新写入可能进入新活跃 `MemTable`.
    pub fn flush_cfs(&self, cfs: &[&ColumnFamilyHandle]) -> Result<()> {
        if let Some(err) = self.inner.get_bg_error() {
            return Err(err);
        }
        if cfs.is_empty() {
            return Ok(());
        }
        let mut targets = Vec::with_capacity(cfs.len());
        let mut seen_ids = Vec::with_capacity(cfs.len());
        for cf in cfs {
            if seen_ids.contains(&cf.id()) {
                continue;
            }
            let cf_data = self.inner.cf_registry.get_live(cf.id())?;
            seen_ids.push(cf.id());
            targets.push(cf_data);
        }
        let target_ids = self.inner.write_pipeline.run_exclusive(|| {
            let mut ids = Vec::with_capacity(targets.len());
            for cf_data in &targets {
                let id = self.inner.freeze_cf_data(cf_data, false, false)?;
                ids.push(id);
            }
            Ok(ids)
        })?;
        for (cf_data, target_mem_id) in targets.iter().zip(target_ids) {
            self.wait_flush_cf_to(cf_data, target_mem_id)?;
        }
        Ok(())
    }

    /// 刷盘全部存活列族 (含列族元数据与 `Manifest`), 供上层构造跨列族持久化屏障.
    pub fn flush_all_cfs(&self) -> Result<()> {
        let mut handles = Vec::new();
        self.inner.cf_registry.for_each_live(|cf| {
            handles.push(ColumnFamilyHandle::new(cf.id, cf.name.clone()));
        });
        let refs: Vec<&ColumnFamilyHandle> = handles.iter().collect();
        self.flush_cfs(&refs)
    }

    /// 读取指定列族已通过 `Manifest` 持久化的刷盘序列号水位.
    pub fn flushed_sequence_cf(&self, cf: &ColumnFamilyHandle) -> Result<SequenceNumber> {
        let _cf_data = self.inner.cf_registry.get_live(cf.id())?;
        let vs = self.inner.version_set.lock();
        Ok(vs.cf_meta(cf.id()).map_or(0, |meta| meta.flushed_seq))
    }

    /// 读取当前 `Manifest` 已持久化的全局 `last_sequence` 上界.
    pub fn durable_sequence(&self) -> SequenceNumber {
        self.inner.version_set.lock().last_sequence()
    }

    fn wait_flush_cf_to(&self, cf_data: &Arc<ColumnFamilyData>, target_mem_id: u64) -> Result<()> {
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
            let _ = execute_flush_one(&self.inner, cf_data.id)?;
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
        let cf_data = self.inner.cf_registry.get_live(cf.id())?;

        let max_levels = cf_data.options.max_levels;
        for lvl in 0..max_levels {
            let out_lvl = if lvl + 1 < max_levels { lvl + 1 } else { lvl };
            loop {
                let spec = ManualCompactionSpec {
                    input_level: lvl,
                    output_level: out_lvl,
                    start,
                    end,
                };
                match execute_compaction_one(&self.inner, cf.id(), Some(spec))? {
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
        self.inner.write_pipeline.notify_progress();
        self.inner.cf_registry.for_each_all(|cf| {
            let _st = cf.state.lock();
            cf.flush_cv.notify_all();
        });
        let sched = self.inner.scheduler.lock().take();
        if let Some(mut sched) = sched {
            sched.shutdown();
        }
        self.inner.try_gc();
        let wal = self.inner.wal.lock().take();
        if let Some(wal) = wal {
            let _ = wal.close();
        }
        let dir_lock = self.inner.dir_lock.lock().take();
        drop(dir_lock);
    }
}

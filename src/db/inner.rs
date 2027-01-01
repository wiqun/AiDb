//! `DB` 共享内核状态 (`DbInner`), 写入批执行, MemTable 冻结与背压采样.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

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
use crate::db::write_pipeline::WritePipeline;
use crate::manifest::{DEFAULT_CF_ID, DEFAULT_CF_NAME, VersionSet};
use crate::memtable::MemTable;
use crate::sstable::SstReaderCache;
use crate::wal::{WALManager, WalMetricsHandle};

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
    pub(crate) write_pipeline: WritePipeline,
    pub(crate) file_lifecycle: FileLifecycle,
    pub bg_error: Mutex<Option<Error>>,
    pub has_bg_error: AtomicBool,
    pub wal_limit_freeze_pending: AtomicBool,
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
        self.write_pipeline.notify_progress();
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
        let env = self.sst_env();
        DBIterator::open(Arc::clone(self), &cf, sv, &env, read_opts, read_seq)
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
        self.maybe_freeze_cf(cf, active_mem, sync)?;
        self.maybe_freeze_for_wal_limit(sync);
        Ok(())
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
        self.maybe_freeze_for_wal_limit(any_sync);
        Ok(())
    }

    #[inline]
    pub(super) fn record_logical_write_bytes(&self, bytes: u64) {
        if bytes > 0 {
            self.statistics
                .logical_write_bytes
                .fetch_add(bytes, Ordering::Relaxed);
        }
    }

    pub(super) fn write_wal_payloads<'a, I>(
        &self,
        first_seq: SequenceNumber,
        wal_count: usize,
        payloads: I,
        sync: bool,
    ) -> Result<()>
    where
        I: IntoIterator<Item = &'a WritePayload>,
    {
        let mut stack: [&[u8]; 16] = [&[]; 16];
        let mut n = 0usize;
        let mut iter = payloads.into_iter();
        while let Some(p) = iter.next() {
            if n < 16
                && let Some(body) = p.wal_preencoded_body()
            {
                stack[n] = body;
                n += 1;
            } else {
                return self.write_wal_payloads_slow(
                    first_seq,
                    wal_count,
                    &stack[..n],
                    p,
                    iter,
                    sync,
                );
            }
        }
        self.write_wal_slices(first_seq, wal_count, &stack[..n], sync)
    }

    fn write_wal_payloads_slow<'a, I>(
        &self,
        first_seq: SequenceNumber,
        wal_count: usize,
        prefix: &[&'a [u8]],
        first_non_fast: &'a WritePayload,
        rest: I,
        sync: bool,
    ) -> Result<()>
    where
        I: Iterator<Item = &'a WritePayload>,
    {
        enum Seg {
            Direct(usize),
            Scratch(usize, usize),
        }
        let mut scratch = Vec::new();
        let mut direct_bodies: Vec<&[u8]> = prefix.to_vec();
        let mut segs: Vec<Seg> = (0..prefix.len()).map(Seg::Direct).collect();
        for p in std::iter::once(first_non_fast).chain(rest) {
            if let Some(body) = p.wal_preencoded_body() {
                segs.push(Seg::Direct(direct_bodies.len()));
                direct_bodies.push(body);
            } else {
                let start = scratch.len();
                p.encode_wal_body_to(&mut scratch)?;
                segs.push(Seg::Scratch(start, scratch.len()));
            }
        }
        let slices: Vec<&[u8]> = segs
            .into_iter()
            .map(|seg| match seg {
                Seg::Direct(idx) => direct_bodies[idx],
                Seg::Scratch(st, en) => &scratch[st..en],
            })
            .collect();
        self.write_wal_slices(first_seq, wal_count, &slices, sync)
    }

    fn write_wal_slices(
        &self,
        first_seq: SequenceNumber,
        op_count: usize,
        body_slices: &[&[u8]],
        sync: bool,
    ) -> Result<()> {
        let mut wal_guard = self.wal.lock();
        if let Some(wal) = wal_guard.as_mut() {
            let outcome = wal.append_preencoded_slices(first_seq, op_count, body_slices, sync)?;
            self.finish_wal_outcome(wal_guard, outcome, sync);
        }
        Ok(())
    }

    fn finish_wal_outcome(
        &self,
        mut wal_guard: parking_lot::MutexGuard<'_, Option<WALManager>>,
        outcome: crate::wal::AppendOutcome,
        sync: bool,
    ) {
        if outcome.needs_rotate
            && let Some(wal) = wal_guard.as_mut()
        {
            let next_wal = self.alloc_file_number();
            if let Err(e) = wal.rotate_with_sync(next_wal, sync) {
                self.set_background_error(e);
                return;
            }
        }
        if outcome.exceeds_total_wal_limit {
            // 延后至 MemTable 应用之后再触发跨 CF 冻结, 确保新 MemTable 的 log_number 不超前于本批 WAL
            self.wal_limit_freeze_pending.store(true, Ordering::Release);
        }
    }

    /// 在本批操作已落入 `MemTable` 后, 响应总 WAL 超限标记冻结最冷列族以回收旧 WAL.
    pub(super) fn maybe_freeze_for_wal_limit(&self, sync: bool) {
        if !self.wal_limit_freeze_pending.swap(false, Ordering::AcqRel) {
            return;
        }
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

    #[inline]
    pub(super) fn should_freeze_mem(&self, cf: &ColumnFamilyData, active_mem: &MemTable) -> bool {
        let wbm_flush = self
            .write_buffer_manager
            .as_ref()
            .is_some_and(|w| w.should_flush());
        active_mem.approximate_memory_usage() >= cf.options.write_buffer_size
            || (wbm_flush && !active_mem.is_empty())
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
        if self.should_freeze_mem(cf, active_mem)
            && let Err(e) = self.freeze_cf_data(cf, true, sync_wal)
        {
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
            st.active_mem = Arc::new(MemTable::new_with_bloom(
                mem_id,
                active_wal,
                cf.options.memtable_bloom_ratio,
                cf.options.write_buffer_size,
            ));
            cf.install_super_version_locked(&mut st);
            (frozen_id, imm_bytes)
        };

        self.write_pipeline.on_cf_frozen(self);
        if let Some(wbm) = &self.write_buffer_manager {
            wbm.schedule_free_mem(imm_bytes);
        }
        if schedule_bg {
            self.schedule_flush(cf.id);
        }
        Ok(frozen_id)
    }

    pub fn refresh_stall_fast_flag(&self) {
        self.write_pipeline.refresh_stall_fast_flag(self);
    }

    #[inline]
    pub(super) fn reserve_mem_delta(&self, delta: usize) {
        if delta > 0
            && let Some(wbm) = &self.write_buffer_manager
        {
            wbm.reserve_mem(delta);
        }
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

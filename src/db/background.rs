//! 事件驱动后台 Flush / Compaction 线程池与后置清理调度.

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::thread::{self, JoinHandle};

use parking_lot::{Condvar, Mutex};

use crate::common::{
    CompactionPointReader, InternalIterator, Result, SequenceNumber, ValueType, extract_sequence,
    extract_user_key, extract_value_type,
};
use crate::compaction::{
    CompactionExecutionContext, CompactionJob, CompactionPicker, CompactionTask, MergingIterator,
};
use crate::db::inner::DbInner;
use crate::db::super_version::{ColumnFamilyData, DbCompactionPointReader};
use crate::manifest::{FileMetaData, Version, VersionEdit};
use crate::memtable::ImmutableMemTable;
use crate::sstable::{SSTableBuilder, SSTableBuilderOptions, sst_path};

pub(crate) struct QueueInner {
    queue: VecDeque<u32>,
    in_flight: usize,
    shutting_down: bool,
}

/// 事件驱动的 Flush 与 Compaction 后台双池调度器 (`Condvar` 驱动, 零固定轮询).
pub struct BackgroundScheduler {
    flush_state: Arc<(Mutex<QueueInner>, Condvar, Condvar)>,
    comp_state: Arc<(Mutex<QueueInner>, Condvar, Condvar)>,
    flush_threads: Vec<JoinHandle<()>>,
    comp_threads: Vec<JoinHandle<()>>,
}

impl BackgroundScheduler {
    pub(crate) fn start(db: Arc<DbInner>, num_flush: usize, num_compaction: usize) -> Self {
        let flush_state = Arc::new((
            Mutex::new(QueueInner {
                queue: VecDeque::new(),
                in_flight: 0,
                shutting_down: false,
            }),
            Condvar::new(),
            Condvar::new(),
        ));
        let comp_state = Arc::new((
            Mutex::new(QueueInner {
                queue: VecDeque::new(),
                in_flight: 0,
                shutting_down: false,
            }),
            Condvar::new(),
            Condvar::new(),
        ));

        let mut flush_threads = Vec::with_capacity(num_flush);
        for i in 0..num_flush {
            let db_c = Arc::clone(&db);
            let st_c = Arc::clone(&flush_state);
            flush_threads.push(
                thread::Builder::new()
                    .name(format!("aidb-flush-{i}"))
                    .spawn(move || worker_loop(st_c, move |cf_id| run_flush_loop(&db_c, cf_id)))
                    .unwrap_or_else(|_| thread::spawn(|| {})),
            );
        }

        let mut comp_threads = Vec::with_capacity(num_compaction);
        for i in 0..num_compaction {
            let db_c = Arc::clone(&db);
            let st_c = Arc::clone(&comp_state);
            comp_threads.push(
                thread::Builder::new()
                    .name(format!("aidb-compact-{i}"))
                    .spawn(move || {
                        worker_loop(st_c, move |cf_id| run_compaction_loop(&db_c, cf_id))
                    })
                    .unwrap_or_else(|_| thread::spawn(|| {})),
            );
        }

        Self {
            flush_state,
            comp_state,
            flush_threads,
            comp_threads,
        }
    }

    pub fn schedule_flush(&self, cf_id: u32) {
        let (lock, work_cv, _) = &*self.flush_state;
        let mut g = lock.lock();
        if !g.shutting_down && !g.queue.contains(&cf_id) {
            g.queue.push_back(cf_id);
            work_cv.notify_one();
        }
    }

    pub fn schedule_compaction(&self, cf_id: u32) {
        let (lock, work_cv, _) = &*self.comp_state;
        let mut g = lock.lock();
        if !g.shutting_down && !g.queue.contains(&cf_id) {
            g.queue.push_back(cf_id);
            work_cv.notify_one();
        }
    }

    pub(crate) fn running_counts(&self) -> (usize, usize) {
        let flushes = self.flush_state.0.lock().in_flight;
        let compactions = self.comp_state.0.lock().in_flight;
        (flushes, compactions)
    }

    pub(crate) fn comp_idle_signal(&self) -> Arc<(Mutex<QueueInner>, Condvar, Condvar)> {
        Arc::clone(&self.comp_state)
    }

    pub fn shutdown(&mut self) {
        for state in [&self.flush_state, &self.comp_state] {
            let (lock, work_cv, idle_cv) = &**state;
            let mut g = lock.lock();
            g.shutting_down = true;
            work_cv.notify_all();
            idle_cv.notify_all();
        }
        for h in self.flush_threads.drain(..) {
            let _ = h.join();
        }
        for h in self.comp_threads.drain(..) {
            let _ = h.join();
        }
    }
}

pub(crate) fn wait_idle(state: &(Mutex<QueueInner>, Condvar, Condvar)) {
    let (lock, _, idle_cv) = state;
    let mut g = lock.lock();
    while !g.shutting_down && (!g.queue.is_empty() || g.in_flight > 0) {
        idle_cv.wait(&mut g);
    }
}

fn worker_loop<F>(state: Arc<(Mutex<QueueInner>, Condvar, Condvar)>, mut run: F)
where
    F: FnMut(u32),
{
    let (lock, work_cv, idle_cv) = &*state;
    loop {
        let cf_id = {
            let mut g = lock.lock();
            while g.queue.is_empty() && !g.shutting_down {
                work_cv.wait(&mut g);
            }
            if g.shutting_down {
                idle_cv.notify_all();
                return;
            }
            let Some(id) = g.queue.pop_front() else {
                continue;
            };
            g.in_flight += 1;
            id
        };

        run(cf_id);

        let mut g = lock.lock();
        g.in_flight = g.in_flight.saturating_sub(1);
        if g.queue.is_empty() && g.in_flight == 0 {
            idle_cv.notify_all();
        }
    }
}

fn run_flush_loop(db: &Arc<DbInner>, cf_id: u32) {
    loop {
        if db.is_shutting_down() || db.has_bg_error() {
            return;
        }
        match execute_flush_one(db, cf_id) {
            Ok(true) => continue,
            Ok(false) => return,
            Err(e) => {
                db.set_background_error(e);
                return;
            }
        }
    }
}

fn run_compaction_loop(db: &Arc<DbInner>, cf_id: u32) {
    loop {
        if db.is_shutting_down() || db.has_bg_error() {
            return;
        }
        match execute_compaction_one(db, cf_id, None) {
            Ok(CompactionStep::Done { in_place: false }) => continue,
            Ok(CompactionStep::Done { in_place: true } | CompactionStep::Idle) => return,
            Err(e) => {
                db.set_background_error(e);
                return;
            }
        }
    }
}

/// 刷盘指定 `ColumnFamily` 当前全部已冻结 `ImmutableMemTable` (多表合并为单个 L0 `SSTable`).
pub(crate) fn execute_flush_one(db: &Arc<DbInner>, cf_id: u32) -> Result<bool> {
    let Some(cf) = db.cf_registry.get_raw(cf_id) else {
        return Ok(false);
    };
    if cf.is_dropped() {
        return Ok(false);
    }

    let (imms, max_id, total_mem_bytes, next_log_num) = {
        let mut st = cf.state.lock();
        if st.flushing_mem_id.is_some() || st.imm_mems.is_empty() {
            return Ok(false);
        }
        let max_id = st.imm_mems.iter().map(|m| m.id()).max().unwrap_or(0);
        let total_bytes: usize = st
            .imm_mems
            .iter()
            .map(|m| m.approximate_memory_usage())
            .sum();
        let imms = st.imm_mems.clone();
        st.flushing_mem_id = Some(max_id);
        let next_log = st.active_mem.log_number();
        (imms, max_id, total_bytes, next_log)
    };

    let has_more_imm = match flush_imms_to_sst(db, &cf, &imms, max_id, next_log_num) {
        Ok(more) => more,
        Err(e) => {
            let mut st = cf.state.lock();
            st.flushing_mem_id = None;
            cf.flush_cv.notify_all();
            return Err(e);
        }
    };

    if let Some(wbm) = &db.write_buffer_manager {
        wbm.free_mem(total_mem_bytes);
    }
    db.refresh_stall_fast_flag();
    db.write_pipeline.notify_progress();
    db.try_gc();
    if has_more_imm && !db.is_shutting_down() {
        db.schedule_flush(cf_id);
    }
    db.schedule_compaction(cf_id);
    Ok(true)
}

fn flush_imms_to_sst(
    db: &Arc<DbInner>,
    cf: &Arc<ColumnFamilyData>,
    imms: &[Arc<ImmutableMemTable>],
    max_id: u64,
    next_log_num: u64,
) -> Result<bool> {
    let imm_max_seq = imms.iter().map(|m| m.stats().max_seq).max().unwrap_or(0);
    let mut edit = VersionEdit::default();
    edit.cf_log_numbers.push((cf.id, next_log_num));
    if imm_max_seq > 0 {
        edit.cf_flushed_seqs.push((cf.id, imm_max_seq));
        edit.last_sequence = Some(imm_max_seq);
    }

    let mut written_file_num: Option<u64> = None;

    if imms.iter().any(|m| !m.is_empty()) {
        let fnum = db.alloc_file_number();
        let path = sst_path(&db.db_dir, fnum);
        let res = write_imms_sst(db, cf, imms, fnum, &path);
        match res {
            Ok(meta) => {
                db.statistics
                    .flush_written_bytes
                    .fetch_add(meta.file_size, Ordering::Relaxed);
                written_file_num = Some(fnum);
                edit.added_files.push((cf.id, 0, meta));
            }
            Err(e) => {
                let _ = db.fs.remove_file(&path);
                return Err(e);
            }
        }
    }

    if let Some(active_wal) = db.wal.lock().as_ref().map(|w| w.active_file_number())
        && active_wal > 0
    {
        db.cf_registry.for_each_live(|other_cf| {
            if other_cf.id == cf.id {
                return;
            }
            let st = other_cf.state.lock();
            if st.active_mem.is_empty() && st.imm_mems.is_empty() && st.flushing_mem_id.is_none() {
                edit.cf_log_numbers.push((other_cf.id, active_wal));
            }
        });
    }

    let orphan_ssts: Vec<u64> = written_file_num.into_iter().collect();
    let (min_log, has_more_imm) = db.file_lifecycle.commit_cf_version_edit(
        &db.version_set,
        cf,
        edit,
        &orphan_ssts,
        Vec::new(),
        |vs, st| {
            st.flushing_mem_id = None;
            st.last_flushed_mem_id = st.last_flushed_mem_id.max(max_id);
            st.imm_mems.retain(|m| m.id() > max_id);
            let more = !st.imm_mems.is_empty();
            cf.flush_cv.notify_all();
            (vs.min_log_number(), more)
        },
    )?;
    db.statistics.flush_count.fetch_add(1, Ordering::Relaxed);
    db.purge_obsolete_wals_if_enabled(min_log);
    Ok(has_more_imm)
}

fn write_imms_sst(
    db: &Arc<DbInner>,
    cf: &ColumnFamilyData,
    imms: &[Arc<ImmutableMemTable>],
    file_number: u64,
    path: &std::path::Path,
) -> Result<Arc<FileMetaData>> {
    let wf = db.fs.create_writable(path)?;
    let now = unix_now_secs();
    let opts = SSTableBuilderOptions::from_cf_options(cf.id, 0, &cf.options, now)
        .with_use_fsync(db.db_options.use_fsync);
    let mut builder = SSTableBuilder::new(wf, opts)?;

    let snapshots = db.snapshots.active_sequences();
    let mut dedup = FlushDedupState::new(&snapshots);

    if imms.len() == 1 {
        imms[0].for_each_entry(|uk, seq, vtype, val| -> Result<()> {
            if dedup.should_emit(uk, seq, vtype) {
                builder.add_parts(uk, seq, vtype, val)?;
            }
            Ok(())
        })?;
    } else {
        let children: Vec<Box<dyn InternalIterator>> = imms
            .iter()
            .filter(|m| !m.is_empty())
            .map(|m| Box::new(m.iter()) as Box<dyn InternalIterator>)
            .collect();
        let mut miter = MergingIterator::new(children);
        miter.seek_to_first();
        while miter.valid() {
            let raw_key = miter.key();
            let uk = extract_user_key(raw_key);
            let seq = extract_sequence(raw_key)?;
            let vtype = extract_value_type(raw_key)?;
            if dedup.should_emit(uk, seq, vtype) {
                builder.add(raw_key, miter.value())?;
            }
            miter.next();
        }
        miter.status()?;
    }

    for imm in imms {
        for rt in imm.raw_range_tombstones() {
            builder.add_range_tombstone(rt)?;
        }
    }

    let out = builder.finish()?;
    crate::compaction::build_file_meta(file_number, out, "empty flush SST")
}

struct FlushDedupState<'a> {
    snapshots: &'a [SequenceNumber],
    last_user_key: Vec<u8>,
    last_stripe: usize,
    skip_current_stripe: bool,
}

impl<'a> FlushDedupState<'a> {
    fn new(snapshots: &'a [SequenceNumber]) -> Self {
        Self {
            snapshots,
            last_user_key: Vec::with_capacity(64),
            last_stripe: 0,
            skip_current_stripe: false,
        }
    }

    /// 按活跃快照条带判断是否保留当前条目; 同条带内 `Put`/`Delete` 之后的旧版本可安全丢弃.
    fn should_emit(&mut self, uk: &[u8], seq: SequenceNumber, vtype: ValueType) -> bool {
        let stripe = if self.snapshots.is_empty() {
            0
        } else {
            self.snapshots.partition_point(|&s| s < seq)
        };

        if uk != self.last_user_key.as_slice() {
            self.last_user_key.clear();
            self.last_user_key.extend_from_slice(uk);
            self.last_stripe = stripe;
            self.skip_current_stripe = false;
        } else if stripe != self.last_stripe {
            self.last_stripe = stripe;
            self.skip_current_stripe = false;
        } else if self.skip_current_stripe {
            return false;
        }

        if matches!(vtype, ValueType::Put | ValueType::Delete) {
            self.skip_current_stripe = true;
        }
        true
    }
}

/// 手动范围压实规格 (在持锁加载权威 `Version` 后才执行拾取, 消除 TOCTOU).
#[derive(Debug, Clone, Copy)]
pub(crate) struct ManualCompactionSpec<'a> {
    pub(crate) input_level: usize,
    pub(crate) output_level: usize,
    pub(crate) start: Option<&'a [u8]>,
    pub(crate) end: Option<&'a [u8]>,
}

/// 单次 Compaction 调度结果.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CompactionStep {
    Idle,
    Done { in_place: bool },
}

/// 为指定 `ColumnFamily` 执行一次 Compaction (`manual_spec` 非空时在锁内拾取手动任务).
pub(crate) fn execute_compaction_one(
    db: &Arc<DbInner>,
    cf_id: u32,
    manual_spec: Option<ManualCompactionSpec<'_>>,
) -> Result<CompactionStep> {
    let Some(cf) = db.cf_registry.get_raw(cf_id) else {
        return Ok(CompactionStep::Idle);
    };
    if cf.is_dropped() {
        return Ok(CompactionStep::Idle);
    }

    let now = unix_now_secs();
    let (task, version, acquired_range) = {
        let mut busy = db.file_lifecycle.lock_compacting();
        let version = Arc::clone(&cf.load_super_version().version);
        let picked = match manual_spec {
            Some(spec) => CompactionPicker::pick_manual_compaction(
                cf_id,
                &version,
                &cf.options,
                spec.input_level,
                spec.output_level,
                spec.start,
                spec.end,
                &busy.files,
            ),
            None => {
                CompactionPicker::pick_compaction(cf_id, &version, &cf.options, &busy.files, now)
            }
        };
        let Some(task) = picked else {
            return Ok(CompactionStep::Idle);
        };
        let Some(range) = busy.try_acquire(&task) else {
            return Ok(CompactionStep::Idle);
        };
        (task, version, range)
    };

    let in_place = task.input_level == task.output_level;
    let task_files: Vec<u64> = task
        .input_files
        .iter()
        .chain(task.output_level_files.iter())
        .map(|f| f.file_number)
        .collect();

    let res = run_compaction_job(db, &cf, task, version, now);
    db.file_lifecycle
        .release_compacting(&task_files, acquired_range.as_ref());

    let output = res?;
    db.refresh_stall_fast_flag();
    db.write_pipeline.notify_progress();
    db.try_gc();

    if let Some(listener) = &cf.options.compaction_removal_listener {
        for key in &output.removed_latest_puts {
            listener.on_latest_put_removed(cf_id, key);
        }
    }
    Ok(CompactionStep::Done { in_place })
}

fn run_compaction_job(
    db: &Arc<DbInner>,
    cf: &Arc<ColumnFamilyData>,
    task: CompactionTask,
    version: Arc<Version>,
    now: u64,
) -> Result<crate::compaction::CompactionOutput> {
    let snapshots = db.snapshots.active_sequences();
    let db_c = Arc::clone(db);
    let point_reader: Arc<dyn CompactionPointReader> =
        Arc::new(DbCompactionPointReader::new(Arc::clone(db), Arc::clone(cf)));

    let env = db.sst_env();
    let base_open_options = env.base_open_options(&cf.options);

    let ctx = CompactionExecutionContext {
        db_dir: db.db_dir.clone(),
        fs: Arc::clone(&db.fs),
        cf_options: cf.options.clone(),
        base_open_options,
        snapshot_seqs: snapshots,
        next_file_number: Arc::new(move || db_c.alloc_file_number()),
        point_reader: Some(point_reader),
        statistics: Some(Arc::clone(&db.statistics)),
        now_secs: now,
    };

    let output = CompactionJob::new(task, version, ctx).run()?;

    let deleted_for_gc: Vec<u64> = if !output.is_trivial_move {
        output
            .edit
            .deleted_files
            .iter()
            .map(|&(_, _, num)| num)
            .collect()
    } else {
        Vec::new()
    };

    let orphan_ssts: Vec<u64> = if output.is_trivial_move {
        Vec::new()
    } else {
        output.output_files.iter().map(|f| f.file_number).collect()
    };
    db.file_lifecycle.commit_cf_version_edit(
        &db.version_set,
        cf,
        output.edit.clone(),
        &orphan_ssts,
        deleted_for_gc,
        |_, _| (),
    )?;
    db.statistics
        .compaction_count
        .fetch_add(1, Ordering::Relaxed);
    Ok(output)
}

pub(crate) fn unix_now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;
    use crate::{
        ColumnFamilyDescriptor, ColumnFamilyOptions, DB, DEFAULT_CF_NAME, DbOptions, ReadOptions,
        WriteOptions,
    };

    #[test]
    fn multi_imm_flush_merges_into_single_l0_and_preserves_snapshots() {
        let dir = TempDir::new().expect("tempdir");
        let mut db_opts = DbOptions::for_testing();
        db_opts.max_background_flushes = 1;
        let mut cf_opts = ColumnFamilyOptions::for_testing();
        cf_opts.write_buffer_size = 64 * 1024 * 1024;
        cf_opts.max_write_buffer_number = 8;
        cf_opts.level0_compaction_trigger = 8;
        cf_opts.level0_slowdown_writes_trigger = 16;
        cf_opts.level0_stop_writes_trigger = 32;

        let db = DB::open_cf(
            dir.path(),
            db_opts,
            vec![ColumnFamilyDescriptor::new(DEFAULT_CF_NAME, cf_opts)],
        )
        .expect("open");
        let wo = WriteOptions::default();
        let ro = ReadOptions::default();
        let cf = db.inner().cf_registry.default_cf();

        db.put(&wo, b"k1", b"v1").expect("p1");
        db.put(&wo, b"k2", b"v2").expect("p2");
        let snap = db.snapshot();
        db.inner().freeze_cf_data(cf, false, false).expect("f1");

        db.put(&wo, b"k1", b"v1_mid").expect("p3");
        db.delete(&wo, b"k2").expect("d2");
        db.inner().freeze_cf_data(cf, false, false).expect("f2");

        db.put(&wo, b"k1", b"v1_new").expect("p4");
        db.inner().freeze_cf_data(cf, false, false).expect("f3");

        assert_eq!(cf.load_super_version().imm_mems.len(), 3);
        let did_flush = execute_flush_one(db.inner(), cf.id).expect("flush");
        assert!(did_flush);
        assert!(!execute_flush_one(db.inner(), cf.id).expect("idle after merged flush"));

        let sv = cf.load_super_version();
        assert!(sv.imm_mems.is_empty());
        assert_eq!(sv.version.level(0).len(), 1);
        assert_eq!(db.get(&ro, b"k1").expect("g1"), Some(b"v1_new".to_vec()));
        assert_eq!(db.get(&ro, b"k2").expect("g2"), None);
        assert_eq!(snap.get(&ro, b"k1").expect("s1"), Some(b"v1".to_vec()));
        assert_eq!(snap.get(&ro, b"k2").expect("s2"), Some(b"v2".to_vec()));
    }
}

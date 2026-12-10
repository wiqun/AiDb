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
    CompactionExecutionContext, CompactionJob, CompactionPicker, CompactionTask,
};
use crate::db::inner::DbInner;
use crate::db::super_version::{ColumnFamilyData, DbCompactionPointReader};
use crate::manifest::{FileMetaData, Version, VersionEdit};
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

/// 刷盘指定 `ColumnFamily` 最旧的未刷盘 `ImmutableMemTable`.
pub(crate) fn execute_flush_one(db: &Arc<DbInner>, cf_id: u32) -> Result<bool> {
    let Some(cf) = db.cf_registry.get_raw(cf_id) else {
        return Ok(false);
    };
    if cf.is_dropped() {
        return Ok(false);
    }

    let (imm, mem_bytes, next_log_num) = {
        let mut st = cf.state.lock();
        if st.flushing_mem_id.is_some() {
            return Ok(false);
        }
        let Some(candidate) = st.imm_mems.last().cloned() else {
            return Ok(false);
        };
        st.flushing_mem_id = Some(candidate.id());
        let next_log = if st.imm_mems.len() >= 2 {
            st.imm_mems[st.imm_mems.len() - 2].log_number()
        } else {
            st.active_mem.log_number()
        };
        let mem_bytes = candidate.approximate_memory_usage();
        (candidate, mem_bytes, next_log)
    };

    let has_more_imm = match flush_imm_to_sst(db, &cf, &imm, next_log_num) {
        Ok(more) => more,
        Err(e) => {
            let mut st = cf.state.lock();
            st.flushing_mem_id = None;
            cf.flush_cv.notify_all();
            return Err(e);
        }
    };

    if let Some(wbm) = &db.write_buffer_manager {
        wbm.free_mem(mem_bytes);
    }
    db.refresh_stall_fast_flag();
    db.write_stall.notify_progress();
    db.try_gc();
    if has_more_imm && !db.is_shutting_down() {
        db.schedule_flush(cf_id);
    }
    db.schedule_compaction(cf_id);
    Ok(true)
}

fn flush_imm_to_sst(
    db: &Arc<DbInner>,
    cf: &Arc<ColumnFamilyData>,
    imm: &Arc<crate::memtable::ImmutableMemTable>,
    next_log_num: u64,
) -> Result<bool> {
    let imm_max_seq = imm.stats().max_seq;
    let mut edit = VersionEdit::default();
    edit.cf_log_numbers.push((cf.id, next_log_num));
    if imm_max_seq > 0 {
        edit.cf_flushed_seqs.push((cf.id, imm_max_seq));
        edit.last_sequence = Some(imm_max_seq);
    }

    let mut written_file_num: Option<u64> = None;

    if !imm.is_empty() {
        let fnum = db.alloc_file_number();
        let path = sst_path(&db.db_dir, fnum);
        let res = write_imm_sst(db, cf, imm, fnum, &path);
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
            st.last_flushed_mem_id = st.last_flushed_mem_id.max(imm.id());
            st.imm_mems.retain(|m| m.id() != imm.id());
            let more = !st.imm_mems.is_empty();
            cf.flush_cv.notify_all();
            (vs.min_log_number(), more)
        },
    )?;
    db.statistics.flush_count.fetch_add(1, Ordering::Relaxed);
    db.purge_obsolete_wals_if_enabled(min_log);
    Ok(has_more_imm)
}

fn write_imm_sst(
    db: &Arc<DbInner>,
    cf: &ColumnFamilyData,
    imm: &crate::memtable::ImmutableMemTable,
    file_number: u64,
    path: &std::path::Path,
) -> Result<Arc<FileMetaData>> {
    let wf = db.fs.create_writable(path)?;
    let now = unix_now_secs();
    let mut builder = SSTableBuilder::new(
        wf,
        SSTableBuilderOptions::from_cf_options(cf.id, 0, &cf.options, now),
    )?;

    let snapshots = db.snapshots.active_sequences();
    let mut iter = imm.iter();
    add_deduped_imm_entries(&mut iter, &snapshots, &mut builder)?;

    for rt in imm.raw_range_tombstones() {
        builder.add_range_tombstone(rt)?;
    }

    let out = builder.finish()?;
    crate::compaction::build_file_meta(file_number, out, "empty flush SST")
}

/// 按活跃快照条带跳过同 `user_key` 已被 `Put`/`Delete` 遮蔽的旧版本; `Merge` 操作数全量保留.
fn add_deduped_imm_entries(
    iter: &mut crate::memtable::MemTableIterator,
    snapshots: &[SequenceNumber],
    builder: &mut SSTableBuilder,
) -> Result<()> {
    let mut last_user_key = Vec::new();
    let mut last_stripe = 0usize;
    let mut skip_current_stripe = false;

    iter.seek_to_first();
    while iter.valid() {
        let raw_key = iter.key();
        let uk = extract_user_key(raw_key);
        let seq = extract_sequence(raw_key)?;
        let vtype = extract_value_type(raw_key)?;
        let stripe = if snapshots.is_empty() {
            0
        } else {
            snapshots.partition_point(|&s| s < seq)
        };

        if uk != last_user_key.as_slice() {
            last_user_key.clear();
            last_user_key.extend_from_slice(uk);
            last_stripe = stripe;
            skip_current_stripe = false;
        } else if stripe != last_stripe {
            last_stripe = stripe;
            skip_current_stripe = false;
        } else if skip_current_stripe {
            iter.next();
            continue;
        }

        builder.add(raw_key, iter.value())?;
        if matches!(vtype, ValueType::Put | ValueType::Delete) {
            skip_current_stripe = true;
        }
        iter.next();
    }
    iter.status()
}

/// 单次 Compaction 调度结果.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CompactionStep {
    Idle,
    Done { in_place: bool },
}

/// 为指定 `ColumnFamily` 执行一次 Compaction (`manual_task` 非空时直接执行手动任务).
pub(crate) fn execute_compaction_one(
    db: &Arc<DbInner>,
    cf_id: u32,
    manual_task: Option<CompactionTask>,
) -> Result<CompactionStep> {
    let Some(cf) = db.cf_registry.get_raw(cf_id) else {
        return Ok(CompactionStep::Idle);
    };
    if cf.is_dropped() {
        return Ok(CompactionStep::Idle);
    }

    let now = unix_now_secs();
    let (task, version) = {
        let mut busy = db.file_lifecycle.lock_compacting();
        let version = Arc::clone(&cf.load_super_version().version);
        let picked = match manual_task {
            Some(t) => {
                let all_present_and_free = t
                    .input_files
                    .iter()
                    .chain(t.output_level_files.iter())
                    .all(|f| {
                        !busy.contains(&f.file_number) && version.contains_file(f.file_number)
                    });
                if all_present_and_free { Some(t) } else { None }
            }
            None => CompactionPicker::pick_compaction(cf_id, &version, &cf.options, &busy, now),
        };
        let Some(task) = picked else {
            return Ok(CompactionStep::Idle);
        };
        for f in task
            .input_files
            .iter()
            .chain(task.output_level_files.iter())
        {
            busy.insert(f.file_number);
        }
        (task, version)
    };

    let in_place = task.input_level == task.output_level;
    let task_files: Vec<u64> = task
        .input_files
        .iter()
        .chain(task.output_level_files.iter())
        .map(|f| f.file_number)
        .collect();

    let res = run_compaction_job(db, &cf, task, version, now);
    db.file_lifecycle.release_compacting(&task_files);

    let output = res?;
    db.refresh_stall_fast_flag();
    db.write_stall.notify_progress();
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

//! 事件驱动后台 Flush / Compaction 线程池与后置清理调度.

use std::collections::{HashSet, VecDeque};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::thread::{self, JoinHandle};

use parking_lot::{Condvar, Mutex};

use crate::common::{CompactionPointReader, InternalIterator, Result};
use crate::compaction::{
    CompactionExecutionContext, CompactionJob, CompactionPicker, CompactionTask,
};
use crate::db::inner::DbInner;
use crate::db::super_version::{ColumnFamilyData, DbCompactionPointReader};
use crate::manifest::{FileMetaData, Version, VersionEdit};
use crate::sstable::{
    BlockedBloom2FilterPolicy, FilterPolicy, SSTableBuilder, SSTableBuilderOptions, sst_path,
};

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

    pub fn wait_for_flush_idle(&self) {
        wait_idle(&self.flush_state);
    }

    pub fn wait_for_compaction_idle(&self) {
        wait_idle(&self.comp_state);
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
    let Some(cf) = db.get_cf_data(cf_id) else {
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
    db.write_stall.notify_progress();
    if db.has_obsolete_ssts.load(Ordering::Acquire) {
        gc_obsolete_files(db);
    }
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
    let mut new_meta: Option<Arc<FileMetaData>> = None;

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
                edit.added_files.push((cf.id, 0, Arc::clone(&meta)));
                new_meta = Some(meta);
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
        let cfs_guard = db.cfs.read();
        for other_cf in cfs_guard.values() {
            if other_cf.id == cf.id || other_cf.is_dropped() {
                continue;
            }
            let st = other_cf.state.lock();
            if st.active_mem.is_empty() && st.imm_mems.is_empty() && st.flushing_mem_id.is_none() {
                edit.cf_log_numbers.push((other_cf.id, active_wal));
            }
        }
    }

    let min_log = {
        let mut vs = db.version_set.lock();
        if let Err(e) = vs.log_and_apply(edit) {
            if let Some(fnum) = written_file_num {
                let _ = db.fs.remove_file(&sst_path(&db.db_dir, fnum));
            }
            return Err(e);
        }
        vs.min_log_number()
    };

    let has_more_imm = {
        let mut st = cf.state.lock();
        st.flushing_mem_id = None;
        st.last_flushed_mem_id = st.last_flushed_mem_id.max(imm.id());
        st.imm_mems.retain(|m| m.id() != imm.id());
        if let Some(meta) = new_meta {
            st.version = Arc::new(st.version.apply_edits(&[(0, meta)], &[])?);
        }
        cf.install_super_version_locked(&mut st);
        let more = !st.imm_mems.is_empty();
        cf.flush_cv.notify_all();
        more
    };

    if db.file_deletions_disabled.load(Ordering::Acquire) == 0 {
        let obsolete_wals = {
            let mut wal_guard = db.wal.lock();
            wal_guard
                .as_mut()
                .map(|wal| wal.take_obsolete(min_log))
                .unwrap_or_default()
        };
        for meta in obsolete_wals {
            if db.fs.exists(&meta.path) {
                let _ = db.fs.remove_file(&meta.path);
            }
        }
    }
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
    let compression = cf
        .options
        .compression_per_level
        .first()
        .copied()
        .unwrap_or(cf.options.compression);
    let filter_policy: Option<Arc<dyn FilterPolicy>> = if cf.options.bloom_false_positive_rate > 0.0
    {
        Some(Arc::new(BlockedBloom2FilterPolicy::default()))
    } else {
        None
    };

    let now = unix_now_secs();
    let mut builder = SSTableBuilder::new(
        wf,
        SSTableBuilderOptions {
            cf_id: cf.id,
            block_size: cf.options.block_size,
            block_restart_interval: cf.options.block_restart_interval,
            enable_block_hash_index: cf.options.enable_block_hash_index,
            compression,
            filter_policy,
            prefix_extractor: cf.options.prefix_extractor.clone(),
            creation_time: now,
            oldest_key_time: now,
        },
    )?;

    let mut iter = imm.iter();
    iter.seek_to_first();
    while iter.valid() {
        builder.add(iter.key(), iter.value())?;
        iter.next();
    }
    iter.status()?;

    for rt in imm.raw_range_tombstones() {
        builder.add_range_tombstone(rt)?;
    }

    let out = builder.finish()?;
    let smallest_key = out
        .smallest_key
        .ok_or_else(|| crate::common::Error::InvalidState("empty flush SST".into()))?;
    let largest_key = out
        .largest_key
        .ok_or_else(|| crate::common::Error::InvalidState("empty flush SST".into()))?;
    Ok(Arc::new(FileMetaData {
        file_number,
        file_size: out.file_size,
        smallest_key,
        largest_key,
        num_entries: out.properties.num_entries,
        num_deletions: out.properties.num_deletions,
        num_range_deletions: out.properties.num_range_deletions,
        num_merge_operands: out.properties.num_merges,
        creation_time_secs: out.properties.creation_time,
        global_seqno: 0,
        has_range_tombstones: out.properties.num_range_deletions > 0,
    }))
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
    let Some(cf) = db.get_cf_data(cf_id) else {
        return Ok(CompactionStep::Idle);
    };
    if cf.is_dropped() {
        return Ok(CompactionStep::Idle);
    }

    let now = unix_now_secs();
    let (task, version) = {
        let mut busy = db.compacting_files.lock();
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
    {
        let mut busy = db.compacting_files.lock();
        for fnum in &task_files {
            busy.remove(fnum);
        }
    }

    let output = res?;
    db.write_stall.notify_progress();
    gc_obsolete_files(db);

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
    let base_open_options = env.open_options(
        &FileMetaData {
            file_number: 0,
            file_size: 0,
            smallest_key: Default::default(),
            largest_key: Default::default(),
            num_entries: 0,
            num_deletions: 0,
            num_range_deletions: 0,
            num_merge_operands: 0,
            creation_time_secs: 0,
            global_seqno: 0,
            has_range_tombstones: false,
        },
        &cf.options,
    );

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

    {
        let mut vs = db.version_set.lock();
        if let Err(e) = vs.log_and_apply(output.edit.clone()) {
            if !output.is_trivial_move {
                for f in &output.output_files {
                    let _ = db.fs.remove_file(&sst_path(&db.db_dir, f.file_number));
                }
            }
            return Err(e);
        }
    }

    let mut deleted_for_gc = Vec::new();
    {
        let mut st = cf.state.lock();
        let adds: Vec<(usize, Arc<FileMetaData>)> = output
            .edit
            .added_files
            .iter()
            .map(|&(_, lvl, ref meta)| (lvl, Arc::clone(meta)))
            .collect();
        let dels: Vec<(usize, u64)> = output
            .edit
            .deleted_files
            .iter()
            .map(|&(_, lvl, num)| (lvl, num))
            .collect();
        if !output.is_trivial_move {
            deleted_for_gc.extend(dels.iter().map(|&(_, n)| n));
        }
        st.version = Arc::new(st.version.apply_edits(&adds, &dels)?);
        cf.install_super_version_locked(&mut st);
    }

    if !deleted_for_gc.is_empty() {
        db.mark_obsolete_ssts(deleted_for_gc);
    }
    Ok(output)
}

/// 延迟清理已脱离 `VersionSet` 且无在途引用的旧 SST 文件.
pub(crate) fn gc_obsolete_files(db: &Arc<DbInner>) {
    if db.file_deletions_disabled.load(Ordering::Acquire) > 0
        || !db.has_obsolete_ssts.load(Ordering::Acquire)
    {
        return;
    }

    let live = db.version_set.lock().live_file_numbers();
    let busy = db.compacting_files.lock().clone();
    let mut sv_refs = HashSet::new();
    for cf in db.cfs.read().values() {
        cf.collect_all_referenced_files(&mut sv_refs);
    }

    let to_delete = {
        let mut obs = db.obsolete_ssts.lock();
        if db.file_deletions_disabled.load(Ordering::Acquire) > 0 {
            return;
        }
        let mut retained = Vec::new();
        let mut doomed = Vec::new();
        for fnum in obs.drain(..) {
            if live.contains(&fnum) || busy.contains(&fnum) || sv_refs.contains(&fnum) {
                retained.push(fnum);
            } else {
                doomed.push(fnum);
            }
        }
        *obs = retained;
        db.has_obsolete_ssts
            .store(!obs.is_empty(), Ordering::Release);
        doomed
    };

    for fnum in to_delete {
        let _ = db.fs.remove_file(&sst_path(&db.db_dir, fnum));
        db.reader_cache.evict(fnum);
        if let Some(tc) = &db.table_cache {
            tc.evict(&crate::cache::TableCacheKey {
                namespace_id: db.table_cache_namespace,
                file_number: fnum,
            });
        }
    }
}

pub(crate) fn unix_now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

//! 文件生命周期与 `VersionSet` 原子提交协调器 (`FileLifecycle`).
//!
//! 统一封装 `compacting_files` 租借, `FileDeletionGuard` 暂停窗口, `VersionSet` 锁序提交
//! (`version_set -> [compacting_files] -> cf.state`) 与延迟物理 `SSTable` 回收.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use parking_lot::{Mutex, MutexGuard};

use crate::cache::{TableCache, TableCacheKey};
use crate::common::{FileSystem, Result};
use crate::compaction::CompactionTask;
use crate::db::cf_registry::ColumnFamilyRegistry;
use crate::db::inner::DbInner;
use crate::db::super_version::{CfMutableState, ColumnFamilyData};
use crate::manifest::{Version, VersionEdit, VersionSet};
use crate::sstable::{SstReaderCache, sst_path};

#[derive(Debug, Clone)]
pub(crate) struct CompactingRange {
    pub(crate) cf_id: u32,
    pub(crate) output_level: usize,
    pub(crate) min_key: Vec<u8>,
    pub(crate) max_key: Vec<u8>,
}

#[derive(Default)]
pub(crate) struct CompactingState {
    pub(crate) files: HashSet<u64>,
    pub(crate) ranges: Vec<CompactingRange>,
}

impl CompactingState {
    pub(crate) fn try_acquire(&mut self, task: &CompactionTask) -> Option<Option<CompactingRange>> {
        let has_file_conflict = task
            .input_files
            .iter()
            .chain(task.output_level_files.iter())
            .any(|f| self.files.contains(&f.file_number));
        if has_file_conflict {
            return None;
        }
        let range = if task.output_level >= 1 {
            let r = task_user_key_range(task)?;
            let overlaps = self.ranges.iter().any(|existing| {
                existing.cf_id == r.cf_id
                    && existing.output_level == r.output_level
                    && r.max_key.as_slice() >= existing.min_key.as_slice()
                    && r.min_key.as_slice() <= existing.max_key.as_slice()
            });
            if overlaps {
                return None;
            }
            Some(r)
        } else {
            None
        };
        for f in task
            .input_files
            .iter()
            .chain(task.output_level_files.iter())
        {
            self.files.insert(f.file_number);
        }
        if let Some(ref r) = range {
            self.ranges.push(r.clone());
        }
        Some(range)
    }

    pub(crate) fn release(&mut self, file_numbers: &[u64], range: Option<&CompactingRange>) {
        for fnum in file_numbers {
            self.files.remove(fnum);
        }
        if let Some(r) = range
            && let Some(pos) = self.ranges.iter().position(|existing| {
                existing.cf_id == r.cf_id
                    && existing.output_level == r.output_level
                    && existing.min_key == r.min_key
                    && existing.max_key == r.max_key
            })
        {
            self.ranges.swap_remove(pos);
        }
    }
}

fn task_user_key_range(task: &CompactionTask) -> Option<CompactingRange> {
    let mut iter = task
        .input_files
        .iter()
        .chain(task.output_level_files.iter());
    let first = iter.next()?;
    let mut min_key = first.smallest_user_key().to_vec();
    let mut max_key = first.largest_user_key().to_vec();
    for f in iter {
        if f.smallest_user_key() < min_key.as_slice() {
            min_key = f.smallest_user_key().to_vec();
        }
        if f.largest_user_key() > max_key.as_slice() {
            max_key = f.largest_user_key().to_vec();
        }
    }
    Some(CompactingRange {
        cf_id: task.cf_id,
        output_level: task.output_level,
        min_key,
        max_key,
    })
}

/// 集中管理 `compacting_files`, `obsolete_ssts`, `FileDeletionGuard` 与 `VersionSet` 原子提交流程.
pub(crate) struct FileLifecycle {
    db_dir: PathBuf,
    fs: Arc<dyn FileSystem>,
    reader_cache: Arc<SstReaderCache>,
    table_cache: Option<Arc<TableCache>>,
    table_cache_namespace: u64,
    compacting: Mutex<CompactingState>,
    obsolete_ssts: Mutex<Vec<u64>>,
    has_obsolete_ssts: AtomicBool,
    file_deletions_disabled: AtomicUsize,
}

impl FileLifecycle {
    pub(crate) fn new(
        db_dir: PathBuf,
        fs: Arc<dyn FileSystem>,
        reader_cache: Arc<SstReaderCache>,
        table_cache: Option<Arc<TableCache>>,
        table_cache_namespace: u64,
    ) -> Self {
        Self {
            db_dir,
            fs,
            reader_cache,
            table_cache,
            table_cache_namespace,
            compacting: Mutex::new(CompactingState::default()),
            obsolete_ssts: Mutex::new(Vec::new()),
            has_obsolete_ssts: AtomicBool::new(false),
            file_deletions_disabled: AtomicUsize::new(0),
        }
    }

    pub(crate) fn is_deletions_disabled(&self) -> bool {
        self.file_deletions_disabled.load(Ordering::Acquire) > 0
    }

    pub(crate) fn disable_deletions(&self, db: Arc<DbInner>) -> FileDeletionGuard {
        self.file_deletions_disabled.fetch_add(1, Ordering::AcqRel);
        FileDeletionGuard { db }
    }

    pub(crate) fn mark_obsolete(&self, files: impl IntoIterator<Item = u64>) {
        let mut obs = self.obsolete_ssts.lock();
        let before = obs.len();
        obs.extend(files);
        if obs.len() > before {
            self.has_obsolete_ssts.store(true, Ordering::Release);
        }
    }

    pub(crate) fn lock_compacting(&self) -> MutexGuard<'_, CompactingState> {
        self.compacting.lock()
    }

    pub(crate) fn snapshot_compacting(&self) -> HashSet<u64> {
        self.compacting.lock().files.clone()
    }

    pub(crate) fn release_compacting(&self, file_numbers: &[u64], range: Option<&CompactingRange>) {
        self.compacting.lock().release(file_numbers, range);
    }

    /// 统一 `VersionSet` 原子提交入口 (`version_set -> cf.state`):
    /// 提交 `edit` 并安装权威 `SuperVersion`; 失败时自动清理新写孤儿 SST, 成功时登记过期 SST.
    pub(crate) fn commit_cf_version_edit<R>(
        &self,
        version_set: &Mutex<VersionSet>,
        cf: &ColumnFamilyData,
        edit: VersionEdit,
        orphan_ssts_on_err: &[u64],
        obsolete_on_ok: Vec<u64>,
        on_state_locked: impl FnOnce(&VersionSet, &mut CfMutableState) -> R,
    ) -> Result<R> {
        let out = {
            let mut vs = version_set.lock();
            if let Err(e) = vs.log_and_apply(edit) {
                for &fnum in orphan_ssts_on_err {
                    let _ = self.fs.remove_file(&sst_path(&self.db_dir, fnum));
                }
                return Err(e);
            }
            let canonical_ver = vs.current_version(cf.id)?;
            let mut st = cf.state.lock();
            st.version = canonical_ver;
            let res = on_state_locked(&vs, &mut st);
            cf.install_super_version_locked(&mut st);
            res
        };
        if !obsolete_on_ok.is_empty() {
            self.mark_obsolete(obsolete_on_ok);
        }
        Ok(out)
    }

    /// 统一 `drop_column_family` 提交入口, 严格保持 `version_set -> cf.state` 锁序并原子安装空 `SuperVersion`.
    pub(crate) fn commit_drop_cf(
        &self,
        version_set: &Mutex<VersionSet>,
        cf_data: &ColumnFamilyData,
    ) -> Result<()> {
        let old_files = {
            let mut vs = version_set.lock();
            vs.log_and_apply(VersionEdit {
                dropped_cfs: vec![cf_data.id],
                ..Default::default()
            })?;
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
        if !old_files.is_empty() {
            self.mark_obsolete(old_files);
        }
        Ok(())
    }

    /// 统一 `delete_files_in_range` 提交入口 (`version_set -> compacting_files -> cf.state`).
    pub(crate) fn commit_range_unload(
        &self,
        version_set: &Mutex<VersionSet>,
        cf_data: &ColumnFamilyData,
        begin_key: &[u8],
        end_key: &[u8],
    ) -> Result<usize> {
        let (deleted_files, deleted_nums) = {
            let mut vs = version_set.lock();
            let busy = self.compacting.lock();
            let cur_ver = vs.current_version(cf_data.id)?;
            let mut edits = Vec::new();
            let mut nums = Vec::new();
            for lvl in 1..cur_ver.max_levels() {
                for f in cur_ver.level(lvl) {
                    if !busy.files.contains(&f.file_number)
                        && !f.has_range_tombstones
                        && f.smallest_user_key() >= begin_key
                        && f.largest_user_key() < end_key
                    {
                        edits.push((cf_data.id, lvl, f.file_number));
                        nums.push(f.file_number);
                    }
                }
            }
            if !edits.is_empty() {
                vs.log_and_apply(VersionEdit {
                    deleted_files: edits,
                    ..Default::default()
                })?;
                let canonical_ver = vs.current_version(cf_data.id)?;
                let mut st = cf_data.state.lock();
                st.version = canonical_ver;
                cf_data.install_super_version_locked(&mut st);
            }
            (nums.len(), nums)
        };
        if !deleted_nums.is_empty() {
            self.mark_obsolete(deleted_nums);
        }
        Ok(deleted_files)
    }

    /// 延迟清理已脱离 `VersionSet` 且无在途引用的旧 SST 文件 (无过期文件或删盘暂停时原子快退).
    pub(crate) fn try_gc(
        &self,
        version_set: &Mutex<VersionSet>,
        cf_registry: &ColumnFamilyRegistry,
    ) {
        if self.is_deletions_disabled() || !self.has_obsolete_ssts.load(Ordering::Acquire) {
            return;
        }
        let live = version_set.lock().live_file_numbers();
        let busy = self.snapshot_compacting();
        let mut sv_refs = HashSet::new();
        cf_registry.for_each_all(|cf| {
            cf.collect_all_referenced_files(&mut sv_refs);
        });

        let to_delete = {
            let mut obs = self.obsolete_ssts.lock();
            if self.is_deletions_disabled() {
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
            self.has_obsolete_ssts
                .store(!obs.is_empty(), Ordering::Release);
            doomed
        };

        for fnum in to_delete {
            let _ = self.fs.remove_file(&sst_path(&self.db_dir, fnum));
            self.reader_cache.evict(fnum);
            if let Some(tc) = &self.table_cache {
                tc.evict(&TableCacheKey {
                    namespace_id: self.table_cache_namespace,
                    file_number: fnum,
                });
            }
        }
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
            .file_lifecycle
            .file_deletions_disabled
            .fetch_sub(1, Ordering::AcqRel)
            == 1
            && !self.db.is_shutting_down()
        {
            self.db
                .file_lifecycle
                .try_gc(&self.db.version_set, &self.db.cf_registry);
            let min_log = self.db.version_set.lock().min_log_number();
            self.db.purge_obsolete_wals_if_enabled(min_log);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, HashMap};

    use tempfile::TempDir;

    use super::*;
    use crate::common::{ColumnFamilyOptions, PosixFs};
    use crate::manifest::{DEFAULT_CF_ID, DEFAULT_CF_NAME, ManifestConfig};

    #[test]
    fn try_gc_evicts_caches_and_respects_busy_set() {
        let dir = TempDir::new().expect("tempdir");
        let fs: Arc<dyn FileSystem> = Arc::new(PosixFs);
        let p_free = sst_path(dir.path(), 10);
        let p_busy = sst_path(dir.path(), 11);
        fs.create_writable(&p_free)
            .expect("w1")
            .sync_all()
            .expect("s1");
        fs.create_writable(&p_busy)
            .expect("w2")
            .sync_all()
            .expect("s2");

        let tc = Arc::new(TableCache::new(16));
        let fl = FileLifecycle::new(
            dir.path().to_path_buf(),
            Arc::clone(&fs),
            Arc::new(SstReaderCache::new(16)),
            Some(Arc::clone(&tc)),
            1,
        );
        let vs = Mutex::new(
            VersionSet::create_new(fs.clone(), dir.path(), ManifestConfig::default()).expect("vs"),
        );
        let cf = Arc::new(ColumnFamilyData::new(
            DEFAULT_CF_ID,
            DEFAULT_CF_NAME.to_string(),
            ColumnFamilyOptions::default(),
            Arc::new(Version::new(7)),
            0,
            false,
        ));
        let mut map = BTreeMap::new();
        map.insert(DEFAULT_CF_ID, cf);
        let mut names = HashMap::new();
        names.insert(DEFAULT_CF_NAME.to_string(), DEFAULT_CF_ID);
        let reg = ColumnFamilyRegistry::new(map, names).expect("reg");

        fl.lock_compacting().files.insert(11);
        fl.mark_obsolete([10, 11]);
        fl.try_gc(&vs, &reg);

        assert!(!fs.exists(&p_free));
        assert!(fs.exists(&p_busy));
        fl.release_compacting(&[11], None);
        fl.try_gc(&vs, &reg);
        assert!(!fs.exists(&p_busy));
    }

    #[test]
    fn compacting_state_blocks_overlapping_output_ranges_on_same_level() {
        use crate::common::{ValueType, encode_internal_key};
        use crate::compaction::CompactionReason;
        use crate::manifest::FileMetaData;
        use bytes::Bytes;

        let make_task = |fnum: u64, min_k: &[u8], max_k: &[u8]| CompactionTask {
            cf_id: 0,
            input_level: 0,
            output_level: 1,
            input_files: vec![Arc::new(FileMetaData {
                file_number: fnum,
                file_size: 100,
                smallest_key: Bytes::from(encode_internal_key(min_k, 10, ValueType::Put)),
                largest_key: Bytes::from(encode_internal_key(max_k, 10, ValueType::Put)),
                num_entries: 1,
                num_deletions: 0,
                num_range_deletions: 0,
                num_merge_operands: 0,
                creation_time_secs: 0,
                global_seqno: 0,
                has_range_tombstones: false,
            })],
            output_level_files: Vec::new(),
            reason: CompactionReason::LevelSize,
            score: 1.0,
            is_trivial_move: false,
            subcompactions: Vec::new(),
        };

        let mut state = CompactingState::default();
        let t1 = make_task(1, b"a", b"m");
        let t_overlap = make_task(2, b"k", b"z");
        let t_disjoint = make_task(3, b"n", b"z");

        let r1 = state.try_acquire(&t1).expect("acquire t1");
        assert!(state.try_acquire(&t_overlap).is_none());
        let r3 = state.try_acquire(&t_disjoint).expect("acquire disjoint t3");

        state.release(&[1], r1.as_ref());
        assert!(state.try_acquire(&t_overlap).is_none());
        state.release(&[3], r3.as_ref());
        let r_after = state
            .try_acquire(&t_overlap)
            .expect("acquire after release");
        state.release(&[2], r_after.as_ref());
    }
}

//! 多信号 Leveled Compaction 挑选器, `TrivialMove` 判定与 `Subcompaction` 切分.

use std::collections::HashSet;
use std::sync::Arc;

use bytes::Bytes;

use crate::common::{ColumnFamilyOptions, CompressionType};
use crate::compaction::output_writer::{plan_subcompactions, single_full_range};
use crate::manifest::{FileMetaData, Version};

/// 触发 Compaction 的原因分类.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompactionReason {
    Level0FileCount,
    Level0Bytes,
    LevelSize,
    TombstoneDensity,
    PeriodicCompaction,
    Manual,
}

/// 并行 `Subcompaction` 负责的半开用户键区间 `[start, end)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubcompactionRange {
    pub start: Option<Bytes>,
    pub end: Option<Bytes>,
}

/// 一次待执行的 Compaction 任务描述.
#[derive(Debug, Clone)]
pub struct CompactionTask {
    pub cf_id: u32,
    pub input_level: usize,
    pub output_level: usize,
    pub input_files: Vec<Arc<FileMetaData>>,
    pub output_level_files: Vec<Arc<FileMetaData>>,
    pub reason: CompactionReason,
    pub score: f64,
    pub is_trivial_move: bool,
    pub subcompactions: Vec<SubcompactionRange>,
}

/// 无状态多信号 Leveled Compaction 挑选器.
pub struct CompactionPicker;

impl CompactionPicker {
    /// 计算各层目标字节数与 `base_level` (L0 压实目标层).
    pub fn compute_level_targets(
        version: &Version,
        opts: &ColumnFamilyOptions,
    ) -> (usize, Vec<u64>) {
        let max_levels = version.max_levels();
        let mut targets = vec![0u64; max_levels];
        if max_levels <= 1 {
            return (0, targets);
        }

        if !opts.level_compaction_dynamic_level_bytes {
            targets[1] = opts.max_bytes_for_level_base;
            for lvl in 2..max_levels {
                targets[lvl] = targets[lvl - 1].saturating_mul(opts.max_bytes_for_level_multiplier);
            }
            return (1, targets);
        }

        let mut first_non_empty: Option<usize> = None;
        let mut last_non_empty = max_levels - 1;
        for lvl in 1..max_levels {
            if !version.level(lvl).is_empty() {
                if first_non_empty.is_none() {
                    first_non_empty = Some(lvl);
                }
                last_non_empty = lvl;
            }
        }
        let Some(first_ne) = first_non_empty else {
            targets[max_levels - 1] = opts.max_bytes_for_level_base;
            return (max_levels - 1, targets);
        };
        let last_bytes = level_bytes(version.level(last_non_empty));

        targets[last_non_empty] = last_bytes.max(opts.max_bytes_for_level_base);
        let mut base_level = last_non_empty;
        for lvl in (1..last_non_empty).rev() {
            let prev_target = targets[lvl + 1];
            let cand = prev_target / opts.max_bytes_for_level_multiplier;
            if cand >= opts.max_bytes_for_level_base {
                targets[lvl] = cand;
                base_level = lvl;
            } else {
                targets[lvl] = 0;
            }
        }
        if base_level > first_ne {
            base_level = first_ne;
            for target in &mut targets[first_ne..last_non_empty] {
                if *target == 0 {
                    *target = opts.max_bytes_for_level_base;
                }
            }
        }
        if base_level > 1 && level_bytes(version.level(base_level - 1)) > 0 {
            base_level -= 1;
            targets[base_level] = opts.max_bytes_for_level_base;
        }
        (base_level, targets)
    }

    /// 估算当前待压实字节数, 供 `WriteStall` 监控使用.
    pub fn estimate_pending_compaction_bytes(version: &Version, opts: &ColumnFamilyOptions) -> u64 {
        let (base_level, targets) = Self::compute_level_targets(version, opts);
        let mut pending = 0u64;
        let l0_files = version.level(0);
        let l0_bytes = level_bytes(l0_files);
        if l0_files.len() >= opts.level0_compaction_trigger
            || l0_bytes > opts.max_bytes_for_level_base
        {
            pending = pending.saturating_add(l0_bytes.saturating_mul(2));
        }

        for (lvl, &target) in targets.iter().enumerate().skip(base_level.max(1)) {
            if target == 0 {
                continue;
            }
            let cur = level_bytes(version.level(lvl));
            if cur > target {
                let excess = cur - target;
                pending = pending
                    .saturating_add(excess.saturating_mul(opts.max_bytes_for_level_multiplier));
            }
        }
        pending
    }

    /// 按优先级顺序挑选最优 Compaction 任务.
    pub fn pick_compaction(
        cf_id: u32,
        version: &Version,
        opts: &ColumnFamilyOptions,
        compacting_files: &HashSet<u64>,
        now_secs: u64,
    ) -> Option<CompactionTask> {
        let (base_level, targets) = Self::compute_level_targets(version, opts);
        let l0_files = version.level(0);
        let l0_bytes = level_bytes(l0_files);

        let l0_count_score = l0_files.len() as f64 / opts.level0_compaction_trigger as f64;
        let l0_byte_score = l0_bytes as f64 / opts.max_bytes_for_level_base as f64;
        let (l0_score, l0_reason) = if l0_count_score >= l0_byte_score {
            (l0_count_score, CompactionReason::Level0FileCount)
        } else {
            (l0_byte_score, CompactionReason::Level0Bytes)
        };

        let mut best_lvl: Option<(usize, f64)> = None;
        for (lvl, &target) in targets
            .iter()
            .enumerate()
            .take(version.max_levels().saturating_sub(1))
            .skip(1)
        {
            if target == 0 {
                continue;
            }
            let score = level_bytes(version.level(lvl)) as f64 / target as f64;
            if score >= 1.0 && best_lvl.is_none_or(|(_, s)| score > s) {
                best_lvl = Some((lvl, score));
            }
        }

        if l0_score >= 1.0
            && best_lvl.is_none_or(|(_, s)| l0_score >= s)
            && let Some(task) = Self::pick_l0_compaction(
                cf_id,
                version,
                opts,
                base_level,
                l0_reason,
                l0_score,
                compacting_files,
            )
        {
            return Some(task);
        }

        if let Some((lvl, score)) = best_lvl
            && let Some(task) = Self::pick_level_n_compaction(
                cf_id,
                version,
                opts,
                lvl,
                lvl + 1,
                CompactionReason::LevelSize,
                score,
                compacting_files,
            )
        {
            return Some(task);
        }

        Self::pick_compensation_compaction(cf_id, version, opts, compacting_files, now_secs)
    }

    /// 手动挑选指定层与用户键范围 `[start, end)` 的压实任务.
    #[allow(clippy::too_many_arguments)]
    pub fn pick_manual_compaction(
        cf_id: u32,
        version: &Version,
        opts: &ColumnFamilyOptions,
        input_level: usize,
        output_level: usize,
        start: Option<&[u8]>,
        end: Option<&[u8]>,
        compacting_files: &HashSet<u64>,
    ) -> Option<CompactionTask> {
        if input_level >= version.max_levels() || output_level >= version.max_levels() {
            return None;
        }
        let mut inputs: Vec<Arc<FileMetaData>> = version
            .level(input_level)
            .iter()
            .filter(|f| file_overlaps_optional_range(f, start, end))
            .cloned()
            .collect();
        if inputs.is_empty() {
            return None;
        }
        if input_level == 0 {
            inputs = expand_l0_overlap_closure(version.level(0), &inputs);
        }
        let (min_k, max_k) = files_user_key_bounds(&inputs)?;
        let out_files = if output_level == input_level {
            Vec::new()
        } else {
            overlapping_files(version.level(output_level), &min_k, &max_k)
        };
        if has_conflict(&inputs, &out_files, compacting_files) {
            return None;
        }
        let subcompactions = plan_subcompactions(&inputs, &out_files, opts);
        Some(CompactionTask {
            cf_id,
            input_level,
            output_level,
            input_files: inputs,
            output_level_files: out_files,
            reason: CompactionReason::Manual,
            score: 1.0,
            is_trivial_move: false,
            subcompactions,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn try_build_task(
        cf_id: u32,
        version: &Version,
        opts: &ColumnFamilyOptions,
        input_level: usize,
        output_level: usize,
        inputs: Vec<Arc<FileMetaData>>,
        reason: CompactionReason,
        score: f64,
        compacting_files: &HashSet<u64>,
    ) -> Option<CompactionTask> {
        let (min_k, max_k) = files_user_key_bounds(&inputs)?;
        let out_files = if output_level == input_level {
            Vec::new()
        } else {
            overlapping_files(version.level(output_level), &min_k, &max_k)
        };
        if has_conflict(&inputs, &out_files, compacting_files) {
            return None;
        }
        let trivial = is_trivial_move(
            input_level,
            output_level,
            &inputs,
            &out_files,
            version.level(0),
            reason,
            opts,
        );
        let subcompactions = if trivial {
            single_full_range()
        } else {
            plan_subcompactions(&inputs, &out_files, opts)
        };
        Some(CompactionTask {
            cf_id,
            input_level,
            output_level,
            input_files: inputs,
            output_level_files: out_files,
            reason,
            score,
            is_trivial_move: trivial,
            subcompactions,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn pick_l0_compaction(
        cf_id: u32,
        version: &Version,
        opts: &ColumnFamilyOptions,
        output_level: usize,
        reason: CompactionReason,
        score: f64,
        compacting_files: &HashSet<u64>,
    ) -> Option<CompactionTask> {
        let l0 = version.level(0);
        for seed in l0.iter().rev() {
            if compacting_files.contains(&seed.file_number) {
                continue;
            }
            let inputs = expand_l0_overlap_closure(l0, std::slice::from_ref(seed));
            if let Some(task) = Self::try_build_task(
                cf_id,
                version,
                opts,
                0,
                output_level,
                inputs,
                reason,
                score,
                compacting_files,
            ) {
                return Some(task);
            }
        }
        None
    }

    #[allow(clippy::too_many_arguments)]
    fn pick_level_n_compaction(
        cf_id: u32,
        version: &Version,
        opts: &ColumnFamilyOptions,
        input_level: usize,
        output_level: usize,
        reason: CompactionReason,
        score: f64,
        compacting_files: &HashSet<u64>,
    ) -> Option<CompactionTask> {
        let mut candidates: Vec<Arc<FileMetaData>> = version.level(input_level).to_vec();
        // 优先淘汰高墓碑率 SST (零额外写放大), 同档按文件大小降序.
        let threshold = opts.tombstone_compaction_ratio;
        candidates.sort_by(|a, b| {
            let ah = a.num_entries > 0 && a.tombstone_ratio() >= threshold;
            let bh = b.num_entries > 0 && b.tombstone_ratio() >= threshold;
            bh.cmp(&ah).then_with(|| b.file_size.cmp(&a.file_size))
        });

        for seed in candidates {
            if compacting_files.contains(&seed.file_number) {
                continue;
            }
            if let Some(task) = Self::try_build_task(
                cf_id,
                version,
                opts,
                input_level,
                output_level,
                vec![seed],
                reason,
                score,
                compacting_files,
            ) {
                return Some(task);
            }
        }
        None
    }

    fn pick_compensation_compaction(
        cf_id: u32,
        version: &Version,
        opts: &ColumnFamilyOptions,
        compacting_files: &HashSet<u64>,
        now_secs: u64,
    ) -> Option<CompactionTask> {
        let last_level = version.max_levels().saturating_sub(1);
        let mut best_tomb: Option<(usize, Arc<FileMetaData>, f64)> = None;
        let mut best_periodic: Option<(usize, Arc<FileMetaData>)> = None;
        for lvl in 0..version.max_levels() {
            for file in version.level(lvl) {
                if compacting_files.contains(&file.file_number) {
                    continue;
                }
                if file.num_entries > 0 {
                    let ratio = file.tombstone_ratio();
                    if ratio >= opts.tombstone_compaction_ratio
                        && best_tomb.as_ref().is_none_or(|(_, _, r)| ratio > *r)
                    {
                        best_tomb = Some((lvl, Arc::clone(file), ratio));
                        continue;
                    }
                }
                if best_periodic.is_none()
                    && opts.periodic_compaction_secs > 0
                    && now_secs.saturating_sub(file.creation_time_secs)
                        >= opts.periodic_compaction_secs
                {
                    best_periodic = Some((lvl, Arc::clone(file)));
                }
            }
        }
        let ordered = [
            best_tomb.map(|(l, f, r)| (l, f, CompactionReason::TombstoneDensity, r.max(0.5))),
            best_periodic.map(|(l, f)| (l, f, CompactionReason::PeriodicCompaction, 0.5)),
        ];
        for (lvl, file, reason, score) in ordered.into_iter().flatten() {
            let out_lvl = if lvl == last_level {
                last_level
            } else {
                lvl + 1
            };
            let inputs = if lvl == 0 {
                expand_l0_overlap_closure(version.level(0), std::slice::from_ref(&file))
            } else {
                vec![file]
            };
            let Some((min_k, max_k)) = files_user_key_bounds(&inputs) else {
                continue;
            };
            let out_files = if out_lvl == lvl {
                Vec::new()
            } else {
                overlapping_files(version.level(out_lvl), &min_k, &max_k)
            };
            if has_conflict(&inputs, &out_files, compacting_files) {
                continue;
            }
            let subcompactions = plan_subcompactions(&inputs, &out_files, opts);
            return Some(CompactionTask {
                cf_id,
                input_level: lvl,
                output_level: out_lvl,
                input_files: inputs,
                output_level_files: out_files,
                reason,
                score,
                is_trivial_move: false,
                subcompactions,
            });
        }
        None
    }
}

fn level_bytes(files: &[Arc<FileMetaData>]) -> u64 {
    files.iter().map(|f| f.file_size).sum()
}

fn files_user_key_bounds(files: &[Arc<FileMetaData>]) -> Option<(Vec<u8>, Vec<u8>)> {
    let first = files.first()?;
    let mut min_k = first.smallest_user_key().to_vec();
    let mut max_k = first.largest_user_key().to_vec();
    for f in files.iter().skip(1) {
        if f.smallest_user_key() < min_k.as_slice() {
            min_k = f.smallest_user_key().to_vec();
        }
        if f.largest_user_key() > max_k.as_slice() {
            max_k = f.largest_user_key().to_vec();
        }
    }
    Some((min_k, max_k))
}

fn expand_l0_overlap_closure(
    l0_files: &[Arc<FileMetaData>],
    seeds: &[Arc<FileMetaData>],
) -> Vec<Arc<FileMetaData>> {
    let mut selected: Vec<Arc<FileMetaData>> = seeds.to_vec();
    let mut selected_nums: HashSet<u64> = seeds.iter().map(|f| f.file_number).collect();
    let Some((mut min_k, mut max_k)) = files_user_key_bounds(&selected) else {
        return selected;
    };

    loop {
        let mut expanded = false;
        for f in l0_files {
            if selected_nums.contains(&f.file_number) {
                continue;
            }
            if f.largest_user_key() >= min_k.as_slice() && f.smallest_user_key() <= max_k.as_slice()
            {
                if f.smallest_user_key() < min_k.as_slice() {
                    min_k = f.smallest_user_key().to_vec();
                }
                if f.largest_user_key() > max_k.as_slice() {
                    max_k = f.largest_user_key().to_vec();
                }
                selected_nums.insert(f.file_number);
                selected.push(Arc::clone(f));
                expanded = true;
            }
        }
        if !expanded {
            break;
        }
    }
    selected.sort_by_key(|f| std::cmp::Reverse(f.file_number));
    selected
}

fn overlapping_files(
    level_files: &[Arc<FileMetaData>],
    min_k: &[u8],
    max_k: &[u8],
) -> Vec<Arc<FileMetaData>> {
    level_files
        .iter()
        .filter(|f| f.largest_user_key() >= min_k && f.smallest_user_key() <= max_k)
        .cloned()
        .collect()
}

fn file_overlaps_optional_range(
    file: &FileMetaData,
    start: Option<&[u8]>,
    end: Option<&[u8]>,
) -> bool {
    let left_ok = start.is_none_or(|s| file.largest_user_key() >= s);
    let right_ok = end.is_none_or(|e| file.smallest_user_key() < e);
    left_ok && right_ok
}

fn has_conflict(
    inputs: &[Arc<FileMetaData>],
    out_files: &[Arc<FileMetaData>],
    compacting_files: &HashSet<u64>,
) -> bool {
    inputs
        .iter()
        .chain(out_files.iter())
        .any(|f| compacting_files.contains(&f.file_number))
}

fn compression_for_level(opts: &ColumnFamilyOptions, level: usize) -> CompressionType {
    opts.compression_per_level
        .get(level)
        .copied()
        .unwrap_or(opts.compression)
}

fn is_trivial_move(
    input_level: usize,
    output_level: usize,
    inputs: &[Arc<FileMetaData>],
    out_files: &[Arc<FileMetaData>],
    l0_files: &[Arc<FileMetaData>],
    reason: CompactionReason,
    opts: &ColumnFamilyOptions,
) -> bool {
    if matches!(
        reason,
        CompactionReason::TombstoneDensity
            | CompactionReason::PeriodicCompaction
            | CompactionReason::Manual
    ) {
        return false;
    }
    if input_level == output_level || inputs.len() != 1 || !out_files.is_empty() {
        return false;
    }
    let file = &inputs[0];
    if file.has_range_tombstones {
        return false;
    }
    if opts.merge_operator.is_some() || opts.compaction_filter.is_some() {
        return false;
    }
    if compression_for_level(opts, input_level) != compression_for_level(opts, output_level) {
        return false;
    }
    if input_level == 0 {
        let overlap_l0 = l0_files.iter().any(|other| {
            other.file_number != file.file_number
                && other.largest_user_key() >= file.smallest_user_key()
                && other.smallest_user_key() <= file.largest_user_key()
        });
        if overlap_l0 {
            return false;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::{CompactionFilter, FilterDecision, ValueType, encode_internal_key};

    fn make_file(num: u64, min_k: &[u8], max_k: &[u8], size: u64) -> Arc<FileMetaData> {
        Arc::new(FileMetaData {
            file_number: num,
            file_size: size,
            smallest_key: Bytes::from(encode_internal_key(min_k, 10, ValueType::Put)),
            largest_key: Bytes::from(encode_internal_key(max_k, 10, ValueType::Put)),
            num_entries: 100,
            num_deletions: 0,
            num_range_deletions: 0,
            num_merge_operands: 0,
            creation_time_secs: 1000,
            global_seqno: 0,
            has_range_tombstones: false,
        })
    }

    fn ver(levels: usize, adds: &[(usize, Arc<FileMetaData>)]) -> Version {
        Version::new(levels).apply_edits(adds, &[]).expect("apply")
    }

    #[test]
    fn picker_l0_dual_signal_file_count_and_bytes() {
        let mut opts = ColumnFamilyOptions::for_testing();
        opts.level0_compaction_trigger = 3;
        opts.max_bytes_for_level_base = 10_000;
        opts.max_levels = 4;

        let v_count = ver(
            4,
            &[
                (0, make_file(1, b"a", b"b", 100)),
                (0, make_file(2, b"c", b"d", 100)),
                (0, make_file(3, b"e", b"f", 100)),
            ],
        );
        let task_c = CompactionPicker::pick_compaction(0, &v_count, &opts, &HashSet::new(), 1000)
            .expect("pick count");
        assert_eq!(task_c.reason, CompactionReason::Level0FileCount);

        let v_bytes = ver(4, &[(0, make_file(1, b"a", b"z", 12_000))]);
        let task_b = CompactionPicker::pick_compaction(0, &v_bytes, &opts, &HashSet::new(), 1000)
            .expect("pick bytes");
        assert_eq!(task_b.reason, CompactionReason::Level0Bytes);
    }

    #[test]
    fn picker_l0_overlap_closure_and_conflict_skip() {
        let mut opts = ColumnFamilyOptions::for_testing();
        opts.level0_compaction_trigger = 2;
        opts.max_levels = 4;

        let v = ver(
            4,
            &[
                (0, make_file(1, b"a", b"c", 500)),
                (0, make_file(2, b"b", b"e", 500)),
                (0, make_file(3, b"d", b"f", 500)),
                (0, make_file(4, b"x", b"z", 500)),
            ],
        );
        let task =
            CompactionPicker::pick_compaction(0, &v, &opts, &HashSet::new(), 1000).expect("pick");
        let nums: Vec<u64> = task.input_files.iter().map(|f| f.file_number).collect();
        assert_eq!(nums, vec![3, 2, 1]);

        let mut locked = HashSet::new();
        locked.insert(2);
        let task2 = CompactionPicker::pick_compaction(0, &v, &opts, &locked, 1000).expect("skip");
        let nums2: Vec<u64> = task2.input_files.iter().map(|f| f.file_number).collect();
        assert_eq!(nums2, vec![4]);
    }

    #[test]
    fn picker_dynamic_level_bytes_skips_empty_levels() {
        let mut opts = ColumnFamilyOptions::for_testing();
        opts.level_compaction_dynamic_level_bytes = true;
        opts.max_bytes_for_level_base = 1000;
        opts.max_bytes_for_level_multiplier = 10;
        opts.max_levels = 5;

        let v = ver(
            5,
            &[
                (0, make_file(1, b"a", b"b", 500)),
                (0, make_file(2, b"c", b"d", 500)),
                (4, make_file(10, b"a", b"z", 5000)),
            ],
        );
        let (base, targets) = CompactionPicker::compute_level_targets(&v, &opts);
        assert_eq!(base, 4);
        assert_eq!(targets[4], 5000);
        let task =
            CompactionPicker::pick_compaction(0, &v, &opts, &HashSet::new(), 1000).expect("pick");
        assert_eq!(task.output_level, 4);

        let v_l1 = ver(
            5,
            &[
                (0, make_file(1, b"a", b"b", 500)),
                (0, make_file(2, b"c", b"d", 500)),
                (1, make_file(8, b"a", b"d", 300)),
                (4, make_file(10, b"a", b"z", 500)),
            ],
        );
        let (base_l1, targets_l1) = CompactionPicker::compute_level_targets(&v_l1, &opts);
        assert_eq!(base_l1, 1);
        assert!(targets_l1[1] >= opts.max_bytes_for_level_base);
        let task_l1 = CompactionPicker::pick_compaction(0, &v_l1, &opts, &HashSet::new(), 1000)
            .expect("pick l1");
        assert_eq!(task_l1.output_level, 1);
    }

    #[test]
    fn picker_estimate_pending_compaction_bytes_grows() {
        let mut opts = ColumnFamilyOptions::for_testing();
        opts.level0_compaction_trigger = 2;
        opts.max_bytes_for_level_base = 1000;
        opts.level_compaction_dynamic_level_bytes = false;

        let v = ver(
            4,
            &[
                (0, make_file(1, b"a", b"b", 600)),
                (0, make_file(2, b"c", b"d", 600)),
                (1, make_file(3, b"a", b"z", 2000)),
            ],
        );
        assert!(CompactionPicker::estimate_pending_compaction_bytes(&v, &opts) > 0);
    }

    #[test]
    fn picker_tombstone_ratio_and_periodic_compaction() {
        let mut opts = ColumnFamilyOptions::for_testing();
        opts.level0_compaction_trigger = 10;
        opts.tombstone_compaction_ratio = 0.25;
        opts.periodic_compaction_secs = 3600;
        opts.max_levels = 4;

        let mut tomb_file = (*make_file(10, b"a", b"z", 500)).clone();
        tomb_file.num_entries = 100;
        tomb_file.num_deletions = 30;
        let v_tomb = ver(4, &[(3, Arc::new(tomb_file))]);
        let task_t = CompactionPicker::pick_compaction(0, &v_tomb, &opts, &HashSet::new(), 1000)
            .expect("tomb");
        assert_eq!(task_t.reason, CompactionReason::TombstoneDensity);
        assert_eq!(task_t.input_level, 3);
        assert_eq!(task_t.output_level, 3);

        let v_old = ver(4, &[(2, make_file(11, b"a", b"z", 500))]);
        let task_p = CompactionPicker::pick_compaction(0, &v_old, &opts, &HashSet::new(), 5000)
            .expect("periodic");
        assert_eq!(task_p.reason, CompactionReason::PeriodicCompaction);
        assert_eq!(task_p.input_level, 2);
        assert_eq!(task_p.output_level, 3);
    }

    struct DummyFilter;
    impl CompactionFilter for DummyFilter {
        fn filter(&self, _level: usize, _user_key: &[u8], _value: &[u8]) -> FilterDecision {
            FilterDecision::Keep
        }
    }

    #[test]
    fn picker_trivial_move_conditions_and_subcompactions() {
        let mut opts = ColumnFamilyOptions::for_testing();
        opts.level0_compaction_trigger = 1;
        opts.level_compaction_dynamic_level_bytes = false;
        opts.subcompaction_min_size = 100;
        opts.max_subcompactions = 3;

        let v = Version::new(4)
            .apply_edits(&[(0, make_file(1, b"a", b"z", 500))], &[])
            .expect("apply");
        let t = CompactionPicker::pick_compaction(0, &v, &opts, &HashSet::new(), 1000).expect("t");
        assert!(t.is_trivial_move);

        let mut opts_filter = opts.clone();
        opts_filter.compaction_filter = Some(Arc::new(DummyFilter));
        let t_no = CompactionPicker::pick_compaction(0, &v, &opts_filter, &HashSet::new(), 1000)
            .expect("t_no");
        assert!(!t_no.is_trivial_move);

        let v_multi = Version::new(4)
            .apply_edits(
                &[
                    (0, make_file(1, b"a", b"d", 500)),
                    (0, make_file(2, b"b", b"m", 500)),
                    (0, make_file(3, b"k", b"z", 500)),
                ],
                &[],
            )
            .expect("apply");
        let t_sub = CompactionPicker::pick_compaction(0, &v_multi, &opts, &HashSet::new(), 1000)
            .expect("t_sub");
        assert!(t_sub.subcompactions.len() >= 2);
        for w in t_sub.subcompactions.windows(2) {
            assert_eq!(w[0].end, w[1].start);
        }
        assert!(t_sub.subcompactions[0].start.is_none());
        assert!(t_sub.subcompactions.last().expect("last").end.is_none());
    }
}

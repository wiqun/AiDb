//! 多键批量点查游标: 记忆时保存 SST 候选与已定位计划, 缺块读回后原地续查.

use bytes::Bytes;

use crate::common::{MergeOperator, Result, SequenceNumber};
use crate::db::super_version::{
    SstReadEnv, StepOutcome, SuperVersion, apply_point_lookup, fold_merge_operands,
};
use crate::manifest::FileMetaData;
use crate::sstable::batch_read::DataBlockReadBatch;
use crate::sstable::reader::{BatchedSstGet, SstPreparedPoint};

/// 多键批量点查单键续算游标, 缺块读回后从原 SST 候选直接续查.
pub(crate) struct BatchedLookupCursor {
    operands_newest_first: Vec<Bytes>,
    phase: CursorPhase,
    l0_idx: usize,
    lvl: usize,
    lvl_idx: usize,
    level_started: bool,
    prepared: Option<SstPreparedPoint>,
}

#[derive(Clone, Copy)]
enum CursorPhase {
    Memory,
    L0,
    Levels,
    Done,
}

impl BatchedLookupCursor {
    pub(crate) fn new() -> Self {
        Self {
            operands_newest_first: Vec::new(),
            phase: CursorPhase::Memory,
            l0_idx: 0,
            lvl: 1,
            lvl_idx: 0,
            level_started: false,
            prepared: None,
        }
    }

    #[inline]
    pub(crate) fn has_prepared(&self) -> bool {
        self.prepared.is_some()
    }

    #[inline]
    fn clear_prepared(&mut self) {
        self.prepared = None;
    }
}

pub(crate) enum SuperVersionLookup {
    Ready(Option<Bytes>),
    NeedsRead,
}

/// 推进单键批量点查; 缺块时保存候选位置与计划, 批量读回后原地续查.
pub(crate) fn lookup_in_super_version_batched(
    sv: &SuperVersion,
    env: &SstReadEnv<'_>,
    user_key: &[u8],
    read_seq: SequenceNumber,
    cursor: &mut BatchedLookupCursor,
    batch: &mut DataBlockReadBatch,
) -> Result<SuperVersionLookup> {
    let merge_op = sv.cf_options.merge_operator.as_deref();
    loop {
        match cursor.phase {
            CursorPhase::Memory => {
                if !sv.active_mem.is_empty()
                    && let StepOutcome::Value(res) = apply_point_lookup(
                        sv.active_mem.get(user_key, read_seq),
                        user_key,
                        merge_op,
                        &mut cursor.operands_newest_first,
                    )?
                {
                    return Ok(SuperVersionLookup::Ready(res));
                }
                for imm in &sv.imm_mems {
                    if let StepOutcome::Value(res) = apply_point_lookup(
                        imm.get(user_key, read_seq),
                        user_key,
                        merge_op,
                        &mut cursor.operands_newest_first,
                    )? {
                        return Ok(SuperVersionLookup::Ready(res));
                    }
                }
                cursor.phase = CursorPhase::L0;
            }
            CursorPhase::L0 => {
                let l0 = sv.version.level(0);
                while cursor.l0_idx < l0.len() {
                    let f = &l0[cursor.l0_idx];
                    if user_key < f.smallest_user_key() || user_key > f.largest_user_key() {
                        cursor.l0_idx += 1;
                        cursor.clear_prepared();
                        continue;
                    }
                    match lookup_cursor_sst(
                        sv,
                        env,
                        user_key,
                        read_seq,
                        merge_op,
                        0,
                        cursor.l0_idx,
                        f,
                        cursor,
                        batch,
                    )? {
                        SstStep::Value(res) => return Ok(SuperVersionLookup::Ready(res)),
                        SstStep::Deferred => return Ok(SuperVersionLookup::NeedsRead),
                        SstStep::Continue => {
                            cursor.l0_idx += 1;
                            cursor.clear_prepared();
                        }
                    }
                }
                cursor.phase = CursorPhase::Levels;
                cursor.lvl = 1;
                cursor.lvl_idx = 0;
                cursor.level_started = false;
            }
            CursorPhase::Levels => {
                while cursor.lvl < sv.version.max_levels() {
                    let files = sv.version.level(cursor.lvl);
                    if files.is_empty() {
                        cursor.lvl += 1;
                        cursor.lvl_idx = 0;
                        cursor.level_started = false;
                        continue;
                    }
                    if !cursor.level_started {
                        cursor.lvl_idx = files.partition_point(|f| f.largest_user_key() < user_key);
                        cursor.level_started = true;
                    }
                    while cursor.lvl_idx < files.len()
                        && files[cursor.lvl_idx].smallest_user_key() <= user_key
                    {
                        match lookup_cursor_sst(
                            sv,
                            env,
                            user_key,
                            read_seq,
                            merge_op,
                            cursor.lvl,
                            cursor.lvl_idx,
                            &files[cursor.lvl_idx],
                            cursor,
                            batch,
                        )? {
                            SstStep::Value(res) => return Ok(SuperVersionLookup::Ready(res)),
                            SstStep::Deferred => return Ok(SuperVersionLookup::NeedsRead),
                            SstStep::Continue => {
                                cursor.lvl_idx += 1;
                                cursor.clear_prepared();
                            }
                        }
                    }
                    cursor.lvl += 1;
                    cursor.lvl_idx = 0;
                    cursor.level_started = false;
                }
                cursor.phase = CursorPhase::Done;
            }
            CursorPhase::Done => {
                let res = if cursor.operands_newest_first.is_empty() {
                    None
                } else {
                    fold_merge_operands(
                        user_key,
                        None,
                        merge_op,
                        &mut cursor.operands_newest_first,
                    )?
                };
                return Ok(SuperVersionLookup::Ready(res));
            }
        }
    }
}

/// 批量读回后从游标已保存的 SST 计划原地续算, 避免重入完整遍历路径.
#[inline(always)]
pub(crate) fn resume_batched_lookup(
    sv: &SuperVersion,
    env: &SstReadEnv<'_>,
    user_key: &[u8],
    read_seq: SequenceNumber,
    cursor: &mut BatchedLookupCursor,
    batch: &mut DataBlockReadBatch,
) -> Result<SuperVersionLookup> {
    let Some(plan) = cursor.prepared else {
        return lookup_in_super_version_batched(sv, env, user_key, read_seq, cursor, batch);
    };
    let candidate = match cursor.phase {
        CursorPhase::L0 => Some((0, cursor.l0_idx)),
        CursorPhase::Levels if cursor.lvl < sv.version.max_levels() => {
            Some((cursor.lvl, cursor.lvl_idx))
        }
        _ => None,
    };
    let Some((lvl, idx)) = candidate else {
        return lookup_in_super_version_batched(sv, env, user_key, read_seq, cursor, batch);
    };
    let Some(reader) = sv
        .level_readers
        .get(lvl)
        .and_then(|level| level.get(idx))
        .and_then(|slot| slot.get())
    else {
        return lookup_in_super_version_batched(sv, env, user_key, read_seq, cursor, batch);
    };
    match reader.get_batched_prepared(user_key, read_seq, plan, batch)? {
        BatchedSstGet::NeedsRead(new_plan) => {
            cursor.prepared = Some(new_plan);
            Ok(SuperVersionLookup::NeedsRead)
        }
        BatchedSstGet::Ready(lookup) => {
            let merge_op = sv.cf_options.merge_operator.as_deref();
            match apply_point_step(
                lookup,
                user_key,
                merge_op,
                &mut cursor.operands_newest_first,
            )? {
                SstStep::Value(res) => Ok(SuperVersionLookup::Ready(res)),
                SstStep::Deferred => Ok(SuperVersionLookup::NeedsRead),
                SstStep::Continue => {
                    cursor.clear_prepared();
                    match cursor.phase {
                        CursorPhase::L0 => cursor.l0_idx += 1,
                        CursorPhase::Levels => cursor.lvl_idx += 1,
                        _ => {}
                    }
                    lookup_in_super_version_batched(sv, env, user_key, read_seq, cursor, batch)
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
#[inline(always)]
fn lookup_cursor_sst(
    sv: &SuperVersion,
    env: &SstReadEnv<'_>,
    user_key: &[u8],
    read_seq: SequenceNumber,
    merge_op: Option<&dyn MergeOperator>,
    lvl: usize,
    idx: usize,
    meta: &FileMetaData,
    cursor: &mut BatchedLookupCursor,
    batch: &mut DataBlockReadBatch,
) -> Result<SstStep> {
    if let Some(plan) = cursor.prepared {
        let out = if let Some(reader) = sv.get_or_load_reader(lvl, idx, meta, env)? {
            reader.get_batched_prepared(user_key, read_seq, plan, batch)?
        } else {
            env.with_sst_reader(
                meta.file_number,
                meta.global_seqno,
                &sv.cf_options,
                |reader| reader.get_batched_prepared(user_key, read_seq, plan, batch),
            )?
        };
        return finish_cursor_lookup(out, user_key, merge_op, cursor);
    }
    let out = if let Some(reader) = sv.get_or_load_reader(lvl, idx, meta, env)? {
        reader.get_batched(user_key, read_seq, batch)?
    } else {
        env.with_sst_reader(
            meta.file_number,
            meta.global_seqno,
            &sv.cf_options,
            |reader| reader.get_batched(user_key, read_seq, batch),
        )?
    };
    match out {
        BatchedSstGet::Ready(lookup) => apply_point_step(
            lookup,
            user_key,
            merge_op,
            &mut cursor.operands_newest_first,
        ),
        BatchedSstGet::NeedsRead(plan) => {
            cursor.prepared = Some(plan);
            Ok(SstStep::Deferred)
        }
    }
}

#[inline(always)]
fn finish_cursor_lookup(
    out: BatchedSstGet,
    user_key: &[u8],
    merge_op: Option<&dyn MergeOperator>,
    cursor: &mut BatchedLookupCursor,
) -> Result<SstStep> {
    let lookup = match out {
        BatchedSstGet::Ready(lookup) => lookup,
        BatchedSstGet::NeedsRead(plan) => {
            cursor.prepared = Some(plan);
            return Ok(SstStep::Deferred);
        }
    };
    cursor.clear_prepared();
    apply_point_step(
        lookup,
        user_key,
        merge_op,
        &mut cursor.operands_newest_first,
    )
}

enum SstStep {
    Value(Option<Bytes>),
    Continue,
    Deferred,
}

#[inline(always)]
fn apply_point_step(
    lookup: crate::common::PointLookup,
    user_key: &[u8],
    merge_op: Option<&dyn MergeOperator>,
    operands_newest_first: &mut Vec<Bytes>,
) -> Result<SstStep> {
    Ok(
        match apply_point_lookup(lookup, user_key, merge_op, operands_newest_first)? {
            StepOutcome::Value(res) => SstStep::Value(res),
            StepOutcome::Continue => SstStep::Continue,
        },
    )
}

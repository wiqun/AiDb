//! 写组预处理与多 `ColumnFamily` `MemTable` 批量应用辅助.

#[cfg(test)]
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::common::{Error, Result, SequenceNumber};
use crate::db::inner::DbInner;
use crate::db::super_version::ColumnFamilyData;
use crate::db::write_batch::WritePayload;
use crate::db::write_thread::{GroupStage1, Stage1Context, WriteSlot};
use crate::memtable::{MemBatchOp, MemTable};

pub(super) const PARALLEL_MEMTABLE_MIN_OPS: usize = 16;

pub(super) enum ParallelTargets {
    Single(Arc<MemTable>),
    Multi(Vec<(u32, Arc<ColumnFamilyData>, Arc<MemTable>)>),
}

pub(crate) struct ParallelMemGroup {
    pub(super) targets: ParallelTargets,
    pub(super) last_seq: SequenceNumber,
    pub(super) total_delta: AtomicUsize,
    pub(super) logical_bytes: u64,
}

pub(super) enum SerialGroupPlan {
    DefaultCf {
        active_mem: Arc<MemTable>,
        first_seq: SequenceNumber,
        last_seq: SequenceNumber,
        total_ops: usize,
        logical_bytes: u64,
        any_sync: bool,
    },
    MultiCf {
        cf_mems: Vec<(u32, Arc<ColumnFamilyData>, Arc<MemTable>)>,
        results: Vec<Result<()>>,
        valid_slots: Vec<bool>,
        first_seq: SequenceNumber,
        last_seq: SequenceNumber,
        total_ops: usize,
        logical_bytes: u64,
        any_sync: bool,
    },
}

#[derive(Clone, Copy)]
struct CfStatsAcc {
    points: u64,
    rts: u64,
    delta: usize,
    min_seq: SequenceNumber,
    max_seq: SequenceNumber,
}

impl CfStatsAcc {
    fn new() -> Self {
        Self {
            points: 0,
            rts: 0,
            delta: 0,
            min_seq: u64::MAX,
            max_seq: 0,
        }
    }

    fn record(&mut self, seq: SequenceNumber, p: u64, r: u64, d: usize) {
        self.points += p;
        self.rts += r;
        self.delta += d;
        self.min_seq = self.min_seq.min(seq);
        self.max_seq = self.max_seq.max(seq);
    }
}

pub(super) fn prepare_default_cf_group(
    inner: &DbInner,
    slots: &[Arc<WriteSlot<WritePayload, ParallelMemGroup>>],
    ctx: &Stage1Context<'_, WritePayload, ParallelMemGroup>,
) -> GroupStage1<SerialGroupPlan, ParallelMemGroup> {
    let mut total_ops = 0u64;
    let mut wal_count = 0usize;
    let mut logical_bytes = 0u64;
    let mut any_sync = false;
    for s in slots {
        any_sync |= s.sync();
        if let Some(p) = s.payload() {
            total_ops += p.len() as u64;
            logical_bytes += p.logical_bytes();
            if !s.disable_wal() {
                wal_count += p.len();
            }
        }
    }
    if total_ops == 0 {
        return GroupStage1::DoneAll(Ok(()));
    }
    let first_seq = inner.next_seq.fetch_add(total_ops, Ordering::Relaxed);
    let last_seq = first_seq + total_ops - 1;
    let default_cf = inner.cf_registry.default_cf();
    if let Err(e) = ensure_mem_ready_for_wal(inner, default_cf, any_sync, Some(ctx)) {
        return GroupStage1::DoneAll(Err(e));
    }
    if inner.db_options.use_wal && wal_count > 0 {
        let wal_payloads = slots
            .iter()
            .filter(|s| !s.disable_wal())
            .filter_map(|s| s.payload());
        if let Err(e) = inner.write_wal_payloads(first_seq, wal_count, wal_payloads, any_sync) {
            return GroupStage1::DoneAll(Err(e));
        }
    }
    // WAL 追加可能触发总量超限冻结, 必须重读最新活跃表, 否则会写入已冻结旧表
    let active_mem = Arc::clone(&default_cf.super_version.load().active_mem);
    if slots.len() >= 2 && total_ops >= PARALLEL_MEMTABLE_MIN_OPS as u64 {
        return GroupStage1::Parallel(build_parallel_group(
            slots,
            ParallelTargets::Single(active_mem),
            first_seq,
            last_seq,
            logical_bytes,
        ));
    }
    GroupStage1::Serial(SerialGroupPlan::DefaultCf {
        active_mem,
        first_seq,
        last_seq,
        total_ops: total_ops as usize,
        logical_bytes,
        any_sync,
    })
}

pub(super) fn prepare_multi_cf_group(
    inner: &DbInner,
    slots: &[Arc<WriteSlot<WritePayload, ParallelMemGroup>>],
    ctx: &Stage1Context<'_, WritePayload, ParallelMemGroup>,
) -> GroupStage1<SerialGroupPlan, ParallelMemGroup> {
    let mut cf_mems: Vec<(u32, Arc<ColumnFamilyData>, Arc<MemTable>)> = Vec::with_capacity(4);
    let mut results = Vec::with_capacity(slots.len());
    let mut valid_slots = Vec::with_capacity(slots.len());
    let (mut total_ops, mut wal_count, mut logical_bytes, mut any_sync, mut has_partial_err) =
        (0u64, 0usize, 0u64, false, false);
    {
        let cfs_guard = inner.cf_registry.read_cfs();
        for s in slots {
            any_sync |= s.sync();
            let Some(payload) = s.payload() else {
                results.push(Ok(()));
                valid_slots.push(false);
                continue;
            };
            let mut bad: Option<Error> = None;
            for (cid, _) in payload.iter_mem_ops() {
                if let Some(cf) = cfs_guard.get(&cid).filter(|c| !c.is_dropped()) {
                    if !cf_mems.iter().any(|(id, _, _)| *id == cid) {
                        let mem = Arc::clone(&cf.super_version.load().active_mem);
                        cf_mems.push((cid, Arc::clone(cf), mem));
                    }
                } else {
                    bad = Some(Error::ColumnFamilyDropped(cid));
                    break;
                }
            }
            if let Some(err) = bad {
                has_partial_err = true;
                results.push(Err(err));
                valid_slots.push(false);
            } else {
                total_ops += payload.len() as u64;
                logical_bytes += payload.logical_bytes();
                if !s.disable_wal() {
                    wal_count += payload.len();
                }
                results.push(Ok(()));
                valid_slots.push(true);
            }
        }
    }
    if total_ops == 0 {
        return GroupStage1::DoneEach(Ok(results));
    }
    for (_, cf, mem) in &mut cf_mems {
        *mem = match ensure_mem_ready_for_wal(inner, cf, any_sync, Some(ctx)) {
            Ok(m) => m,
            Err(e) => return GroupStage1::DoneEach(Err(e)),
        };
    }
    let first_seq = inner.next_seq.fetch_add(total_ops, Ordering::Relaxed);
    let last_seq = first_seq + total_ops - 1;
    if inner.db_options.use_wal && wal_count > 0 {
        let wal_payloads = slots
            .iter()
            .enumerate()
            .filter(|&(i, s)| valid_slots[i] && !s.disable_wal())
            .filter_map(|(_, s)| s.payload());
        if let Err(e) = inner.write_wal_payloads(first_seq, wal_count, wal_payloads, any_sync) {
            return GroupStage1::DoneEach(Err(e));
        }
    }
    // WAL 追加可能触发总量超限冻结, 必须重读最新活跃表
    for (_, cf, mem) in &mut cf_mems {
        *mem = Arc::clone(&cf.super_version.load().active_mem);
    }
    if !has_partial_err && slots.len() >= 2 && total_ops >= PARALLEL_MEMTABLE_MIN_OPS as u64 {
        return GroupStage1::Parallel(build_parallel_group(
            slots,
            ParallelTargets::Multi(cf_mems),
            first_seq,
            last_seq,
            logical_bytes,
        ));
    }
    GroupStage1::Serial(SerialGroupPlan::MultiCf {
        cf_mems,
        results,
        valid_slots,
        first_seq,
        last_seq,
        total_ops: total_ops as usize,
        logical_bytes,
        any_sync,
    })
}

pub(super) fn execute_multi_cf_single(
    inner: &DbInner,
    payload: WritePayload,
    sync: bool,
    disable_wal: bool,
) -> Result<()> {
    let total_ops = payload.len();
    if total_ops == 0 {
        return Ok(());
    }
    let mut cf_mems: Vec<(u32, Arc<ColumnFamilyData>, Arc<MemTable>)> = Vec::with_capacity(4);
    {
        let cfs_guard = inner.cf_registry.read_cfs();
        for (cid, _) in payload.iter_mem_ops() {
            if cf_mems.iter().any(|(id, _, _)| *id == cid) {
                continue;
            }
            let Some(cf) = cfs_guard.get(&cid).filter(|c| !c.is_dropped()) else {
                return Err(Error::ColumnFamilyDropped(cid));
            };
            let mem = Arc::clone(&cf.super_version.load().active_mem);
            cf_mems.push((cid, Arc::clone(cf), mem));
        }
    }
    for (_, cf, mem) in &mut cf_mems {
        *mem = ensure_mem_ready_for_wal(inner, cf, sync, None)?;
    }
    let logical_bytes = payload.logical_bytes();
    let ops_u64 = total_ops as u64;
    let first_seq = inner.next_seq.fetch_add(ops_u64, Ordering::Relaxed);
    let last_seq = first_seq + ops_u64 - 1;
    if inner.db_options.use_wal && !disable_wal {
        inner.write_wal_payloads(first_seq, total_ops, std::iter::once(&payload), sync)?;
    }
    // WAL 追加可能触发总量超限冻结, 必须重读最新活跃表
    for (_, cf, mem) in &mut cf_mems {
        *mem = Arc::clone(&cf.super_version.load().active_mem);
    }
    let total_delta = apply_ops_to_resolved_cf_mems(
        first_seq,
        last_seq,
        total_ops,
        payload.iter_mem_ops(),
        &cf_mems,
    )?;
    inner.record_logical_write_bytes(logical_bytes);
    if cf_mems.len() == 1 {
        return inner.finish_single_cf_commit(
            last_seq,
            total_delta,
            &cf_mems[0].1,
            &cf_mems[0].2,
            sync,
        );
    }
    inner.finish_mem_commit(last_seq, total_delta, &cf_mems, sync)
}

pub(super) fn ensure_mem_ready_for_wal(
    inner: &DbInner,
    cf: &ColumnFamilyData,
    sync_wal: bool,
    stage1: Option<&Stage1Context<'_, WritePayload, ParallelMemGroup>>,
) -> Result<Arc<MemTable>> {
    let cur = Arc::clone(&cf.super_version.load().active_mem);
    if !inner.should_freeze_mem(cf, &cur) {
        return Ok(cur);
    }
    if let Some(ctx) = stage1 {
        ctx.drain_mem_stage();
    }
    let latest = Arc::clone(&cf.super_version.load().active_mem);
    if inner.should_freeze_mem(cf, &latest) {
        inner.freeze_cf_data(cf, true, sync_wal)?;
        return Ok(Arc::clone(&cf.super_version.load().active_mem));
    }
    Ok(latest)
}

fn build_parallel_group(
    slots: &[Arc<WriteSlot<WritePayload, ParallelMemGroup>>],
    targets: ParallelTargets,
    first_seq: SequenceNumber,
    last_seq: SequenceNumber,
    logical_bytes: u64,
) -> ParallelMemGroup {
    let mut cur_seq = first_seq;
    for s in slots {
        let len = s.payload().map_or(0, WritePayload::len) as u64;
        s.set_parallel_seq(cur_seq);
        cur_seq += len;
    }
    ParallelMemGroup {
        targets,
        last_seq,
        total_delta: AtomicUsize::new(0),
        logical_bytes,
    }
}

fn commit_cf_accs(
    cf_mems: &[(u32, Arc<ColumnFamilyData>, Arc<MemTable>)],
    accs: &[CfStatsAcc],
) -> usize {
    let mut total_delta = 0usize;
    for (idx, (_, _, mem)) in cf_mems.iter().enumerate() {
        let acc = &accs[idx];
        if acc.points > 0 || acc.rts > 0 {
            mem.commit_batch_stats(acc.points, acc.rts, acc.delta, acc.min_seq, acc.max_seq);
            total_delta += acc.delta;
        }
    }
    total_delta
}

#[cfg(test)]
pub(super) fn apply_ops_to_cf_mems<'a, I>(
    first_seq: SequenceNumber,
    last_seq: SequenceNumber,
    ops: I,
    cfs_guard: &BTreeMap<u32, Arc<ColumnFamilyData>>,
    cf_mems: &mut Vec<(u32, Arc<ColumnFamilyData>, Arc<MemTable>)>,
) -> Result<usize>
where
    I: IntoIterator<Item = (u32, MemBatchOp<'a>)>,
{
    let ops: Vec<(u32, MemBatchOp<'a>)> = ops.into_iter().collect();
    for &(cid, _) in &ops {
        if cf_mems.iter().any(|(id, _, _)| *id == cid) {
            continue;
        }
        if let Some(cf) = cfs_guard.get(&cid) {
            let mem = Arc::clone(&cf.super_version.load().active_mem);
            mem.ensure_writable_range(first_seq, last_seq)?;
            cf_mems.push((cid, Arc::clone(cf), mem));
        }
    }
    let mut accs = vec![CfStatsAcc::new(); cf_mems.len()];
    for (cur_seq, (cid, mem_op)) in (first_seq..).zip(ops) {
        let Some(pos) = cf_mems.iter().position(|(id, _, _)| *id == cid) else {
            continue;
        };
        let (p, r, d) = cf_mems[pos].2.insert_unchecked_op(cur_seq, mem_op);
        accs[pos].record(cur_seq, p, r, d);
    }
    Ok(commit_cf_accs(cf_mems, &accs))
}

/// 复用 WAL 前已解析且刷新的活跃 `MemTable` 句柄集合直接流式应用多 CF 操作, 零二次 `read_cfs()` 锁与 `Vec` 收集.
pub(super) fn apply_ops_to_resolved_cf_mems<'a, I>(
    first_seq: SequenceNumber,
    last_seq: SequenceNumber,
    total_ops: usize,
    ops: I,
    cf_mems: &[(u32, Arc<ColumnFamilyData>, Arc<MemTable>)],
) -> Result<usize>
where
    I: IntoIterator<Item = (u32, MemBatchOp<'a>)>,
{
    if cf_mems.len() == 1 {
        return cf_mems[0]
            .2
            .apply_batch(first_seq, total_ops, ops.into_iter().map(|(_, op)| op));
    }
    for (_, _, mem) in cf_mems {
        mem.ensure_writable_range(first_seq, last_seq)?;
    }
    if cf_mems.len() <= 8 {
        let mut accs = [CfStatsAcc::new(); 8];
        let accs_slice = &mut accs[..cf_mems.len()];
        for (cur_seq, (cid, mem_op)) in (first_seq..).zip(ops) {
            let Some(pos) = cf_mems.iter().position(|(id, _, _)| *id == cid) else {
                continue;
            };
            let (p, r, d) = cf_mems[pos].2.insert_unchecked_op(cur_seq, mem_op);
            accs_slice[pos].record(cur_seq, p, r, d);
        }
        return Ok(commit_cf_accs(cf_mems, accs_slice));
    }
    let mut accs = vec![CfStatsAcc::new(); cf_mems.len()];
    for (cur_seq, (cid, mem_op)) in (first_seq..).zip(ops) {
        let Some(pos) = cf_mems.iter().position(|(id, _, _)| *id == cid) else {
            continue;
        };
        let (p, r, d) = cf_mems[pos].2.insert_unchecked_op(cur_seq, mem_op);
        accs[pos].record(cur_seq, p, r, d);
    }
    Ok(commit_cf_accs(cf_mems, &accs))
}

pub(super) fn apply_slot_multi_cf(
    cf_mems: &[(u32, Arc<ColumnFamilyData>, Arc<MemTable>)],
    start_seq: SequenceNumber,
    payload: &WritePayload,
) -> Result<usize> {
    if payload.is_empty() {
        return Ok(0);
    }
    let last_seq = start_seq + payload.len() as u64 - 1;
    for (_, _, mem) in cf_mems {
        mem.ensure_writable_range(start_seq, last_seq)?;
    }
    let mut accs = vec![CfStatsAcc::new(); cf_mems.len()];
    for (idx, (cid, mem_op)) in payload.iter_mem_ops().enumerate() {
        let cur_seq = start_seq + idx as u64;
        let Some(pos) = cf_mems.iter().position(|(id, _, _)| *id == cid) else {
            continue;
        };
        let (p, r, d) = cf_mems[pos].2.insert_unchecked_op(cur_seq, mem_op);
        accs[pos].record(cur_seq, p, r, d);
    }
    Ok(commit_cf_accs(cf_mems, &accs))
}

#[inline]
pub(super) fn slot_payload_iter_mem(
    slot: &Arc<WriteSlot<WritePayload, ParallelMemGroup>>,
) -> impl Iterator<Item = (u32, MemBatchOp<'_>)> {
    slot.payload()
        .into_iter()
        .flat_map(WritePayload::iter_mem_ops)
}

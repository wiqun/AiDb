//! `DbInner` 写组批量提交与多列族并行 `MemTable` 写入管线.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::common::{Error, Result, SequenceNumber};
use crate::db::inner::{DbInner, PARALLEL_MEMTABLE_MIN_OPS, ParallelMemGroup, ParallelTargets};
use crate::db::super_version::ColumnFamilyData;
use crate::db::write_batch::WritePayload;
use crate::db::write_thread::{GroupPlan, WriteSlot};
use crate::memtable::{MemBatchOp, MemTable};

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

impl DbInner {
    pub(super) fn apply_ops_to_cf_mems<'a, I>(
        &self,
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

    pub fn execute_write_group_adaptive(
        &self,
        slots: &[Arc<WriteSlot<WritePayload, ParallelMemGroup>>],
    ) -> GroupPlan<ParallelMemGroup> {
        if let Some(err) = self.get_bg_error() {
            return GroupPlan::SerialAll(Err(err));
        }
        let all_default = slots
            .iter()
            .all(|s| s.payload.as_ref().is_none_or(WritePayload::all_default_cf));
        if all_default {
            return self.execute_default_cf_group_adaptive(slots);
        }
        self.execute_multi_cf_group_adaptive(slots)
    }

    fn execute_multi_cf_write_group(
        &self,
        slots: &[Arc<WriteSlot<WritePayload, ParallelMemGroup>>],
    ) -> Result<Vec<Result<()>>> {
        let mut target_cfs: Vec<Arc<ColumnFamilyData>> = Vec::with_capacity(4);
        let mut total_ops = 0u64;
        let mut wal_count = 0usize;
        let mut logical_bytes = 0u64;
        let mut any_sync = false;
        let mut results = Vec::with_capacity(slots.len());
        let mut valid_slots = Vec::with_capacity(slots.len());

        {
            let cfs_guard = self.cf_registry.read_cfs();
            for s in slots {
                any_sync |= s.sync;
                let Some(payload) = s.payload.as_ref() else {
                    results.push(Ok(()));
                    valid_slots.push(false);
                    continue;
                };
                let mut bad: Option<Error> = None;
                for (cid, _) in payload.iter_mem_ops() {
                    if let Some(cf) = cfs_guard.get(&cid).filter(|c| !c.is_dropped()) {
                        if !target_cfs.iter().any(|c| c.id == cid) {
                            target_cfs.push(Arc::clone(cf));
                        }
                    } else {
                        bad = Some(Error::ColumnFamilyDropped(cid));
                        break;
                    }
                }
                if let Some(err) = bad {
                    results.push(Err(err));
                    valid_slots.push(false);
                } else {
                    total_ops += payload.len() as u64;
                    logical_bytes += payload.logical_bytes();
                    if !s.disable_wal {
                        wal_count += payload.len();
                    }
                    results.push(Ok(()));
                    valid_slots.push(true);
                }
            }
        }

        if total_ops == 0 {
            return Ok(results);
        }

        for cf in &target_cfs {
            let _ = self.ensure_active_mem_ready_for_wal(cf, any_sync)?;
        }

        let first_seq = self.next_seq.fetch_add(total_ops, Ordering::Relaxed);
        let last_seq = first_seq + total_ops - 1;
        if self.db_options.use_wal && wal_count > 0 {
            self.write_wal_slots(first_seq, wal_count, slots, Some(&valid_slots), any_sync)?;
        }

        self.write_thread.wait_mem_stage_idle();
        let cfs_guard = self.cf_registry.read_cfs();
        let mut cf_mems = Vec::new();
        let ops = slots
            .iter()
            .enumerate()
            .filter(|&(i, _)| valid_slots[i])
            .flat_map(|(_, s)| slot_payload_iter_mem(s));
        let total_delta =
            self.apply_ops_to_cf_mems(first_seq, last_seq, ops, &cfs_guard, &mut cf_mems)?;
        self.record_logical_write_bytes(logical_bytes);
        self.finish_mem_commit(last_seq, total_delta, &cf_mems, any_sync)?;
        Ok(results)
    }

    fn execute_default_cf_group_adaptive(
        &self,
        slots: &[Arc<WriteSlot<WritePayload, ParallelMemGroup>>],
    ) -> GroupPlan<ParallelMemGroup> {
        let mut total_ops = 0u64;
        let mut wal_count = 0usize;
        let mut logical_bytes = 0u64;
        let mut any_sync = false;
        for s in slots {
            any_sync |= s.sync;
            if let Some(p) = s.payload.as_ref() {
                total_ops += p.len() as u64;
                logical_bytes += p.logical_bytes();
                if !s.disable_wal {
                    wal_count += p.len();
                }
            }
        }
        if total_ops == 0 {
            return GroupPlan::SerialAll(Ok(()));
        }

        let first_seq = self.next_seq.fetch_add(total_ops, Ordering::Relaxed);
        let last_seq = first_seq + total_ops - 1;
        let default_cf = self.cf_registry.default_cf();
        let active_mem = match self.ensure_active_mem_ready_for_wal(default_cf, any_sync) {
            Ok(m) => m,
            Err(e) => return GroupPlan::SerialAll(Err(e)),
        };
        if self.db_options.use_wal
            && wal_count > 0
            && let Err(e) = self.write_wal_slots(first_seq, wal_count, slots, None, any_sync)
        {
            return GroupPlan::SerialAll(Err(e));
        }

        if slots.len() >= 2 && total_ops >= PARALLEL_MEMTABLE_MIN_OPS as u64 {
            let targets = ParallelTargets::Single(active_mem);
            return build_parallel_plan(slots, targets, first_seq, last_seq, logical_bytes);
        }

        self.write_thread.wait_mem_stage_idle();
        let ops_iter = slots
            .iter()
            .flat_map(slot_payload_iter_mem)
            .map(|(_, op)| op);
        let total_delta = match active_mem.apply_batch(first_seq, total_ops as usize, ops_iter) {
            Ok(d) => d,
            Err(e) => return GroupPlan::SerialAll(Err(e)),
        };
        self.record_logical_write_bytes(logical_bytes);
        if let Err(e) =
            self.finish_single_cf_commit(last_seq, total_delta, default_cf, &active_mem, any_sync)
        {
            return GroupPlan::SerialAll(Err(e));
        }
        GroupPlan::SerialAll(Ok(()))
    }

    fn execute_multi_cf_group_adaptive(
        &self,
        slots: &[Arc<WriteSlot<WritePayload, ParallelMemGroup>>],
    ) -> GroupPlan<ParallelMemGroup> {
        let mut total_ops = 0u64;
        let mut wal_count = 0usize;
        let mut logical_bytes = 0u64;
        let mut any_sync = false;
        let mut cf_mems: Vec<(u32, Arc<ColumnFamilyData>, Arc<MemTable>)> = Vec::with_capacity(4);
        let cfs_guard = self.cf_registry.read_cfs();
        for s in slots {
            any_sync |= s.sync;
            let Some(payload) = s.payload.as_ref() else {
                continue;
            };
            for (cid, _) in payload.iter_mem_ops() {
                if !cf_mems.iter().any(|(id, _, _)| *id == cid) {
                    let Some(cf) = cfs_guard.get(&cid).filter(|c| !c.is_dropped()) else {
                        drop(cfs_guard);
                        return GroupPlan::Serial(self.execute_multi_cf_write_group(slots));
                    };
                    let mem = Arc::clone(&cf.super_version.load().active_mem);
                    cf_mems.push((cid, Arc::clone(cf), mem));
                }
            }
            total_ops += payload.len() as u64;
            logical_bytes += payload.logical_bytes();
            if !s.disable_wal {
                wal_count += payload.len();
            }
        }
        if total_ops == 0 {
            return GroupPlan::Serial(Ok((0..slots.len()).map(|_| Ok(())).collect()));
        }
        if slots.len() < 2 || total_ops < PARALLEL_MEMTABLE_MIN_OPS as u64 {
            drop(cfs_guard);
            return GroupPlan::Serial(self.execute_multi_cf_write_group(slots));
        }
        let first_seq = self.next_seq.fetch_add(total_ops, Ordering::Relaxed);
        let last_seq = first_seq + total_ops - 1;
        for (_, cf, mem) in &mut cf_mems {
            *mem = match self.ensure_active_mem_ready_for_wal(cf, any_sync) {
                Ok(m) => m,
                Err(e) => return GroupPlan::Serial(Err(e)),
            };
        }
        if self.db_options.use_wal
            && wal_count > 0
            && let Err(e) = self.write_wal_slots(first_seq, wal_count, slots, None, any_sync)
        {
            return GroupPlan::Serial(Err(e));
        }
        drop(cfs_guard);
        build_parallel_plan(
            slots,
            ParallelTargets::Multi(cf_mems),
            first_seq,
            last_seq,
            logical_bytes,
        )
    }

    pub fn run_parallel_mem_task(
        &self,
        slot: &WriteSlot<WritePayload, ParallelMemGroup>,
        group: &ParallelMemGroup,
    ) -> Result<()> {
        let Some(p) = slot.payload.as_ref() else {
            return Ok(());
        };
        let start_seq = slot.parallel_seq.load(Ordering::Relaxed);
        let delta = match &group.targets {
            ParallelTargets::Single(mem) => {
                mem.apply_batch(start_seq, p.len(), p.iter_mem_ops().map(|(_, op)| op))?
            }
            ParallelTargets::Multi(cf_mems) if cf_mems.len() == 1 => {
                cf_mems[0]
                    .2
                    .apply_batch(start_seq, p.len(), p.iter_mem_ops().map(|(_, op)| op))?
            }
            ParallelTargets::Multi(cf_mems) => apply_slot_multi_cf(cf_mems, start_seq, p)?,
        };
        if delta > 0 {
            group.total_delta.fetch_add(delta, Ordering::Relaxed);
        }
        Ok(())
    }

    pub fn finalize_parallel_mem_task(&self, group: &ParallelMemGroup) -> Result<()> {
        let total_delta = group.total_delta.load(Ordering::Relaxed);
        self.reserve_mem_delta(total_delta);
        self.record_logical_write_bytes(group.logical_bytes);
        self.committed_seq.store(group.last_seq, Ordering::Release);
        let needs_freeze = match &group.targets {
            ParallelTargets::Single(mem) => {
                self.should_freeze_mem(self.cf_registry.default_cf(), mem)
            }
            ParallelTargets::Multi(cf_mems) => cf_mems
                .iter()
                .any(|(_, cf, mem)| self.should_freeze_mem(cf, mem)),
        };
        if needs_freeze {
            self.freeze_needed.store(true, Ordering::Release);
        }
        Ok(())
    }
}

fn build_parallel_plan(
    slots: &[Arc<WriteSlot<WritePayload, ParallelMemGroup>>],
    targets: ParallelTargets,
    first_seq: SequenceNumber,
    last_seq: SequenceNumber,
    logical_bytes: u64,
) -> GroupPlan<ParallelMemGroup> {
    let mut cur_seq = first_seq;
    for s in slots {
        let len = s.payload.as_ref().map_or(0, WritePayload::len) as u64;
        s.parallel_seq.store(cur_seq, Ordering::Relaxed);
        cur_seq += len;
    }
    GroupPlan::Parallel {
        shared: ParallelMemGroup {
            targets,
            last_seq,
            total_delta: AtomicUsize::new(0),
            logical_bytes,
        },
    }
}

fn apply_slot_multi_cf(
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
fn slot_payload_iter_mem(
    slot: &Arc<WriteSlot<WritePayload, ParallelMemGroup>>,
) -> impl Iterator<Item = (u32, MemBatchOp<'_>)> {
    slot.payload.iter().flat_map(WritePayload::iter_mem_ops)
}

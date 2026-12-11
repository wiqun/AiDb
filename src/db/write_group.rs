//! `DbInner` 写组批量提交与多列族并行 `MemTable` 写入管线.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::common::{Error, Result, SequenceNumber};
use crate::db::inner::{
    DbInner, PARALLEL_MEMTABLE_MIN_OPS, ParallelMemGroup, ParallelMemTask, ParallelTargets,
};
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
        ops: I,
        cfs_guard: &BTreeMap<u32, Arc<ColumnFamilyData>>,
        cf_mems: &mut Vec<(u32, Arc<ColumnFamilyData>, Arc<MemTable>)>,
    ) -> Result<usize>
    where
        I: IntoIterator<Item = (u32, MemBatchOp<'a>)>,
    {
        let mut accs: Vec<CfStatsAcc> = Vec::with_capacity(4);
        for (cur_seq, (cid, mem_op)) in (first_seq..).zip(ops) {
            let pos = if let Some(p) = cf_mems.iter().position(|(id, _, _)| *id == cid) {
                p
            } else if let Some(cf) = cfs_guard.get(&cid) {
                let mem = Arc::clone(&cf.super_version.load().active_mem);
                cf_mems.push((cid, Arc::clone(cf), mem));
                accs.push(CfStatsAcc::new());
                cf_mems.len() - 1
            } else {
                continue;
            };
            while accs.len() <= pos {
                accs.push(CfStatsAcc::new());
            }
            cf_mems[pos].2.ensure_writable_range(cur_seq, cur_seq)?;
            let (p, r, d) = cf_mems[pos].2.insert_unchecked_op(cur_seq, mem_op);
            accs[pos].record(cur_seq, p, r, d);
        }
        Ok(commit_cf_accs(cf_mems, &accs))
    }

    pub fn execute_write_group_adaptive(
        &self,
        slots: &[Arc<WriteSlot<WritePayload, ParallelMemTask>>],
    ) -> GroupPlan<ParallelMemTask> {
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
        slots: &[Arc<WriteSlot<WritePayload, ParallelMemTask>>],
    ) -> Result<Vec<Result<()>>> {
        let cfs_guard = self.cf_registry.read_cfs();
        let mut total_ops = 0u64;
        let mut wal_count = 0usize;
        let mut any_sync = false;
        let mut results = Vec::with_capacity(slots.len());
        let mut valid_slots = Vec::with_capacity(slots.len());

        for s in slots {
            any_sync |= s.sync;
            let Some(payload) = s.payload.as_ref() else {
                results.push(Ok(()));
                valid_slots.push(false);
                continue;
            };
            let mut bad: Option<Error> = None;
            for (cid, _) in payload.iter_mem_ops() {
                if !cfs_guard.get(&cid).is_some_and(|c| !c.is_dropped()) {
                    bad = Some(Error::ColumnFamilyDropped(cid));
                    break;
                }
            }
            if let Some(err) = bad {
                results.push(Err(err));
                valid_slots.push(false);
            } else {
                total_ops += payload.len() as u64;
                if !s.disable_wal {
                    wal_count += payload.len();
                }
                results.push(Ok(()));
                valid_slots.push(true);
            }
        }

        if total_ops == 0 {
            return Ok(results);
        }

        let first_seq = self.next_seq.fetch_add(total_ops, Ordering::Relaxed);
        let last_seq = first_seq + total_ops - 1;
        if self.db_options.use_wal && wal_count > 0 {
            let iter = slots
                .iter()
                .enumerate()
                .filter(|&(i, s)| valid_slots[i] && !s.disable_wal)
                .flat_map(|(_, s)| slot_payload_iter_wal(s));
            self.write_wal_iter(first_seq, wal_count, iter, any_sync)?;
        }

        let mut cf_mems = Vec::new();
        let ops = slots
            .iter()
            .enumerate()
            .filter(|&(i, _)| valid_slots[i])
            .flat_map(|(_, s)| slot_payload_iter_mem(s));
        let total_delta = self.apply_ops_to_cf_mems(first_seq, ops, &cfs_guard, &mut cf_mems)?;
        self.finish_mem_commit(last_seq, total_delta, &cf_mems, any_sync)?;
        Ok(results)
    }

    fn execute_default_cf_group_adaptive(
        &self,
        slots: &[Arc<WriteSlot<WritePayload, ParallelMemTask>>],
    ) -> GroupPlan<ParallelMemTask> {
        let mut total_ops = 0u64;
        let mut wal_count = 0usize;
        let mut any_sync = false;
        for s in slots {
            any_sync |= s.sync;
            if let Some(p) = s.payload.as_ref() {
                total_ops += p.len() as u64;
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
        if self.db_options.use_wal && wal_count > 0 {
            let iter = slots
                .iter()
                .filter(|s| !s.disable_wal)
                .flat_map(slot_payload_iter_wal);
            if let Err(e) = self.write_wal_iter(first_seq, wal_count, iter, any_sync) {
                return GroupPlan::SerialAll(Err(e));
            }
        }

        let default_cf = self.cf_registry.default_cf();
        let sv = default_cf.super_version.load();
        if slots.len() >= 2 && total_ops >= PARALLEL_MEMTABLE_MIN_OPS as u64 {
            let targets = ParallelTargets::Single {
                cf: Arc::clone(default_cf),
                mem: Arc::clone(&sv.active_mem),
            };
            return build_parallel_plan(slots, targets, first_seq, last_seq, any_sync);
        }

        let active_mem = &sv.active_mem;
        let ops_iter = slots
            .iter()
            .flat_map(slot_payload_iter_mem)
            .map(|(_, op)| op);
        let total_delta = match active_mem.apply_batch(first_seq, total_ops as usize, ops_iter) {
            Ok(d) => d,
            Err(e) => return GroupPlan::SerialAll(Err(e)),
        };
        if let Err(e) =
            self.finish_single_cf_commit(last_seq, total_delta, default_cf, active_mem, any_sync)
        {
            return GroupPlan::SerialAll(Err(e));
        }
        GroupPlan::SerialAll(Ok(()))
    }

    fn execute_multi_cf_group_adaptive(
        &self,
        slots: &[Arc<WriteSlot<WritePayload, ParallelMemTask>>],
    ) -> GroupPlan<ParallelMemTask> {
        let mut total_ops = 0u64;
        let mut wal_count = 0usize;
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
        if self.db_options.use_wal && wal_count > 0 {
            let iter = slots
                .iter()
                .filter(|s| !s.disable_wal)
                .flat_map(slot_payload_iter_wal);
            if let Err(e) = self.write_wal_iter(first_seq, wal_count, iter, any_sync) {
                return GroupPlan::Serial(Err(e));
            }
        }
        drop(cfs_guard);
        build_parallel_plan(
            slots,
            ParallelTargets::Multi(cf_mems),
            first_seq,
            last_seq,
            any_sync,
        )
    }

    pub fn run_parallel_mem_task(
        &self,
        slot: &WriteSlot<WritePayload, ParallelMemTask>,
        task: &ParallelMemTask,
    ) -> Result<()> {
        let Some(p) = slot.payload.as_ref() else {
            return Ok(());
        };
        let delta = match &task.group.targets {
            ParallelTargets::Single { mem, .. } => {
                mem.apply_batch(task.start_seq, p.len(), p.iter_mem_ops().map(|(_, op)| op))?
            }
            ParallelTargets::Multi(cf_mems) if cf_mems.len() == 1 => cf_mems[0].2.apply_batch(
                task.start_seq,
                p.len(),
                p.iter_mem_ops().map(|(_, op)| op),
            )?,
            ParallelTargets::Multi(cf_mems) => apply_slot_multi_cf(cf_mems, task.start_seq, p)?,
        };
        if delta > 0 {
            task.group.total_delta.fetch_add(delta, Ordering::Relaxed);
        }
        Ok(())
    }

    pub fn finalize_parallel_mem_task(&self, task: &ParallelMemTask) -> Result<()> {
        let total_delta = task.group.total_delta.load(Ordering::Relaxed);
        match &task.group.targets {
            ParallelTargets::Single { cf, mem } => self.finish_single_cf_commit(
                task.group.last_seq,
                total_delta,
                cf,
                mem,
                task.group.any_sync,
            ),
            ParallelTargets::Multi(cf_mems) => self.finish_mem_commit(
                task.group.last_seq,
                total_delta,
                cf_mems,
                task.group.any_sync,
            ),
        }
    }
}

fn build_parallel_plan(
    slots: &[Arc<WriteSlot<WritePayload, ParallelMemTask>>],
    targets: ParallelTargets,
    first_seq: SequenceNumber,
    last_seq: SequenceNumber,
    any_sync: bool,
) -> GroupPlan<ParallelMemTask> {
    let group = Arc::new(ParallelMemGroup {
        targets,
        last_seq,
        any_sync,
        total_delta: AtomicUsize::new(0),
    });
    let mut tasks = Vec::with_capacity(slots.len());
    let mut cur_seq = first_seq;
    for s in slots {
        let len = s.payload.as_ref().map_or(0, WritePayload::len) as u64;
        tasks.push(ParallelMemTask {
            group: Arc::clone(&group),
            start_seq: cur_seq,
        });
        cur_seq += len;
    }
    GroupPlan::Parallel { tasks }
}

fn apply_slot_multi_cf(
    cf_mems: &[(u32, Arc<ColumnFamilyData>, Arc<MemTable>)],
    start_seq: SequenceNumber,
    payload: &WritePayload,
) -> Result<usize> {
    let mut accs = vec![CfStatsAcc::new(); cf_mems.len()];
    for (idx, (cid, mem_op)) in payload.iter_mem_ops().enumerate() {
        let cur_seq = start_seq + idx as u64;
        let Some(pos) = cf_mems.iter().position(|(id, _, _)| *id == cid) else {
            continue;
        };
        cf_mems[pos].2.ensure_writable_range(cur_seq, cur_seq)?;
        let (p, r, d) = cf_mems[pos].2.insert_unchecked_op(cur_seq, mem_op);
        accs[pos].record(cur_seq, p, r, d);
    }
    Ok(commit_cf_accs(cf_mems, &accs))
}

#[inline]
fn slot_payload_iter_wal(
    slot: &Arc<WriteSlot<WritePayload, ParallelMemTask>>,
) -> impl Iterator<Item = crate::wal::BatchOpRef<'_>> {
    slot.payload.iter().flat_map(WritePayload::iter_wal_refs)
}

#[inline]
fn slot_payload_iter_mem(
    slot: &Arc<WriteSlot<WritePayload, ParallelMemTask>>,
) -> impl Iterator<Item = (u32, MemBatchOp<'_>)> {
    slot.payload.iter().flat_map(WritePayload::iter_mem_ops)
}

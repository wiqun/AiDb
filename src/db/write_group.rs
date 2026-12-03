//! `DbInner` 写组批量提交与多列族并行 `MemTable` 写入管线.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::common::{Error, Result, SequenceNumber};
use crate::db::inner::{DbInner, PARALLEL_MEMTABLE_MIN_OPS, ParallelMemGroup, ParallelMemTask};
use crate::db::open::op_cf_id;
use crate::db::super_version::ColumnFamilyData;
use crate::db::write_batch::WritePayload;
use crate::db::write_thread::{GroupPlan, WriteSlot};
use crate::manifest::DEFAULT_CF_ID;
use crate::memtable::{MemBatchOp, MemTable};
use crate::wal::BatchOp;

#[derive(Clone, Copy)]
struct CfStatsAcc {
    points: u64,
    rts: u64,
    delta: usize,
    min_seq: SequenceNumber,
    max_seq: SequenceNumber,
}

impl CfStatsAcc {
    fn new(seq: SequenceNumber) -> Self {
        Self {
            points: 0,
            rts: 0,
            delta: 0,
            min_seq: seq,
            max_seq: seq,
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
        I: IntoIterator<Item = &'a BatchOp>,
    {
        let mut accs: Vec<CfStatsAcc> = Vec::with_capacity(4);
        for (cur_seq, op) in (first_seq..).zip(ops) {
            let cid = op_cf_id(op);
            let pos = if let Some(p) = cf_mems.iter().position(|(id, _, _)| *id == cid) {
                p
            } else if let Some(cf) = cfs_guard.get(&cid) {
                let mem = Arc::clone(&cf.super_version.load().active_mem);
                cf_mems.push((cid, Arc::clone(cf), mem));
                accs.push(CfStatsAcc::new(cur_seq));
                cf_mems.len() - 1
            } else {
                continue;
            };
            while accs.len() <= pos {
                accs.push(CfStatsAcc::new(cur_seq));
            }
            cf_mems[pos].2.ensure_writable_range(cur_seq, cur_seq)?;
            let (p, r, d) = cf_mems[pos].2.insert_unchecked_op(cur_seq, as_mem_op(op));
            accs[pos].record(cur_seq, p, r, d);
        }
        Ok(commit_cf_accs(cf_mems, &accs))
    }

    pub fn execute_write_group_adaptive(
        &self,
        slots: &[Arc<WriteSlot<WritePayload, ParallelMemTask>>],
    ) -> GroupPlan<ParallelMemTask> {
        if let Some(err) = self.get_bg_error() {
            return GroupPlan::Serial(Err(err));
        }
        let all_default = slots.iter().all(|s| {
            s.payload
                .as_ref()
                .is_none_or(|p| p.as_slice().iter().all(|op| op_cf_id(op) == DEFAULT_CF_ID))
        });
        if all_default {
            return self.execute_default_cf_group_adaptive(slots);
        }
        self.execute_multi_cf_group_adaptive(slots)
    }

    fn execute_multi_cf_write_group(
        &self,
        slots: &[Arc<WriteSlot<WritePayload, ParallelMemTask>>],
    ) -> Result<Vec<Result<()>>> {
        let cfs_guard = self.cfs.read();
        let mut total_ops = 0u64;
        let mut wal_count = 0usize;
        let mut any_sync = false;
        let mut results = Vec::with_capacity(slots.len());
        let mut valid_slots = Vec::with_capacity(slots.len());

        for s in slots {
            any_sync |= s.sync;
            let Some(ops) = s.payload.as_ref().map(WritePayload::as_slice) else {
                results.push(Ok(()));
                valid_slots.push(false);
                continue;
            };
            let mut bad: Option<Error> = None;
            for op in ops {
                let cid = op_cf_id(op);
                if !cfs_guard.get(&cid).is_some_and(|c| !c.is_dropped()) {
                    bad = Some(Error::ColumnFamilyDropped(cid));
                    break;
                }
            }
            if let Some(err) = bad {
                results.push(Err(err));
                valid_slots.push(false);
            } else {
                total_ops += ops.len() as u64;
                if !s.disable_wal {
                    wal_count += ops.len();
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
                .flat_map(|(_, s)| slot_ops(s).iter().map(BatchOp::as_ref));
            self.write_wal_iter(first_seq, wal_count, iter, any_sync)?;
        }

        let mut cf_mems = Vec::new();
        let ops = slots
            .iter()
            .enumerate()
            .filter(|&(i, _)| valid_slots[i])
            .flat_map(|(_, s)| slot_ops(s).iter());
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
            return GroupPlan::Serial(Ok((0..slots.len()).map(|_| Ok(())).collect()));
        }

        let first_seq = self.next_seq.fetch_add(total_ops, Ordering::Relaxed);
        let last_seq = first_seq + total_ops - 1;
        if self.db_options.use_wal && wal_count > 0 {
            let iter = slots
                .iter()
                .filter(|s| !s.disable_wal)
                .flat_map(|s| slot_ops(s).iter().map(BatchOp::as_ref));
            if let Err(e) = self.write_wal_iter(first_seq, wal_count, iter, any_sync) {
                return GroupPlan::Serial(Err(e));
            }
        }

        let active_mem = Arc::clone(&self.default_cf.super_version.load().active_mem);
        if slots.len() >= 2 && total_ops >= PARALLEL_MEMTABLE_MIN_OPS as u64 {
            let cf_mems = vec![(DEFAULT_CF_ID, Arc::clone(&self.default_cf), active_mem)];
            return build_parallel_plan(slots, cf_mems, first_seq, last_seq, any_sync);
        }

        let ops_iter = slots.iter().flat_map(|s| slot_ops(s).iter().map(as_mem_op));
        let total_delta = match active_mem.apply_batch(first_seq, total_ops as usize, ops_iter) {
            Ok(d) => d,
            Err(e) => return GroupPlan::Serial(Err(e)),
        };
        if let Err(e) = self.finish_single_cf_commit(
            last_seq,
            total_delta,
            &self.default_cf,
            &active_mem,
            any_sync,
        ) {
            return GroupPlan::Serial(Err(e));
        }
        GroupPlan::Serial(Ok((0..slots.len()).map(|_| Ok(())).collect()))
    }

    fn execute_multi_cf_group_adaptive(
        &self,
        slots: &[Arc<WriteSlot<WritePayload, ParallelMemTask>>],
    ) -> GroupPlan<ParallelMemTask> {
        let mut total_ops = 0u64;
        let mut wal_count = 0usize;
        let mut any_sync = false;
        let mut cf_mems: Vec<(u32, Arc<ColumnFamilyData>, Arc<MemTable>)> = Vec::with_capacity(4);
        let cfs_guard = self.cfs.read();
        for s in slots {
            any_sync |= s.sync;
            let Some(ops) = s.payload.as_ref().map(WritePayload::as_slice) else {
                continue;
            };
            for op in ops {
                let cid = op_cf_id(op);
                if !cf_mems.iter().any(|(id, _, _)| *id == cid) {
                    let Some(cf) = cfs_guard.get(&cid).filter(|c| !c.is_dropped()) else {
                        drop(cfs_guard);
                        return GroupPlan::Serial(self.execute_multi_cf_write_group(slots));
                    };
                    let mem = Arc::clone(&cf.super_version.load().active_mem);
                    cf_mems.push((cid, Arc::clone(cf), mem));
                }
            }
            total_ops += ops.len() as u64;
            if !s.disable_wal {
                wal_count += ops.len();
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
                .flat_map(|s| slot_ops(s).iter().map(BatchOp::as_ref));
            if let Err(e) = self.write_wal_iter(first_seq, wal_count, iter, any_sync) {
                return GroupPlan::Serial(Err(e));
            }
        }
        drop(cfs_guard);
        build_parallel_plan(slots, cf_mems, first_seq, last_seq, any_sync)
    }

    pub fn run_parallel_mem_task(
        &self,
        slot: &WriteSlot<WritePayload, ParallelMemTask>,
        task: &ParallelMemTask,
    ) -> Result<()> {
        let Some(p) = slot.payload.as_ref() else {
            return Ok(());
        };
        let ops = p.as_slice();
        let delta = if task.group.cf_mems.len() == 1 {
            task.group.cf_mems[0].2.apply_batch(
                task.start_seq,
                ops.len(),
                ops.iter().map(as_mem_op),
            )?
        } else {
            apply_slot_multi_cf(&task.group.cf_mems, task.start_seq, ops)?
        };
        if delta > 0 {
            task.group.total_delta.fetch_add(delta, Ordering::Relaxed);
        }
        Ok(())
    }

    pub fn finalize_parallel_mem_task(&self, task: &ParallelMemTask) -> Result<()> {
        let total_delta = task.group.total_delta.load(Ordering::Relaxed);
        self.finish_mem_commit(
            task.group.last_seq,
            total_delta,
            &task.group.cf_mems,
            task.group.any_sync,
        )
    }
}

fn build_parallel_plan(
    slots: &[Arc<WriteSlot<WritePayload, ParallelMemTask>>],
    cf_mems: Vec<(u32, Arc<ColumnFamilyData>, Arc<MemTable>)>,
    first_seq: SequenceNumber,
    last_seq: SequenceNumber,
    any_sync: bool,
) -> GroupPlan<ParallelMemTask> {
    let group = Arc::new(ParallelMemGroup {
        cf_mems,
        last_seq,
        any_sync,
        total_delta: AtomicUsize::new(0),
    });
    let mut tasks = Vec::with_capacity(slots.len());
    let mut cur_seq = first_seq;
    for s in slots {
        let len = slot_ops(s).len() as u64;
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
    ops: &[BatchOp],
) -> Result<usize> {
    let mut accs = vec![CfStatsAcc::new(u64::MAX); cf_mems.len()];
    for (idx, op) in ops.iter().enumerate() {
        let cur_seq = start_seq + idx as u64;
        let cid = op_cf_id(op);
        let Some(pos) = cf_mems.iter().position(|(id, _, _)| *id == cid) else {
            continue;
        };
        cf_mems[pos].2.ensure_writable_range(cur_seq, cur_seq)?;
        let (p, r, d) = cf_mems[pos].2.insert_unchecked_op(cur_seq, as_mem_op(op));
        accs[pos].record(cur_seq, p, r, d);
    }
    Ok(commit_cf_accs(cf_mems, &accs))
}

pub(super) fn as_mem_op(op: &BatchOp) -> MemBatchOp<'_> {
    match op {
        BatchOp::Put { key, value, .. } => MemBatchOp::Put(key, value.clone()),
        BatchOp::Delete { key, .. } => MemBatchOp::Delete(key),
        BatchOp::Merge { key, operand, .. } => MemBatchOp::Merge(key, operand.clone()),
        BatchOp::DeleteRange { start, end, .. } => MemBatchOp::DeleteRange(start, end),
    }
}

#[inline]
fn slot_ops(slot: &WriteSlot<WritePayload, ParallelMemTask>) -> &[BatchOp] {
    slot.payload.as_ref().map_or(&[], WritePayload::as_slice)
}

//! `DbInner` 写组批量提交与多列族并行 `MemTable` 写入管线.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use parking_lot::Mutex;

use crate::common::{Error, Result, SequenceNumber};
use crate::db::inner::{DbInner, PARALLEL_MEMTABLE_MIN_OPS, ParallelMemGroup, ParallelMemTask};
use crate::db::open::op_cf_id;
use crate::db::super_version::ColumnFamilyData;
use crate::db::write_batch::WritePayload;
use crate::db::write_thread::{GroupOutcome, LeaderGuard, WriteSlot, WriteThread, clone_error};
use crate::manifest::DEFAULT_CF_ID;
use crate::memtable::{MemBatchOp, MemTable};
use crate::wal::BatchOp;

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
        struct CfAcc {
            points: u64,
            rts: u64,
            delta: usize,
            min_seq: SequenceNumber,
            max_seq: SequenceNumber,
        }
        let mut accs: Vec<CfAcc> = Vec::with_capacity(4);
        for (cur_seq, op) in (first_seq..).zip(ops) {
            let cid = op_cf_id(op);
            let pos = if let Some(p) = cf_mems.iter().position(|(id, _, _)| *id == cid) {
                p
            } else if let Some(cf) = cfs_guard.get(&cid) {
                let mem = Arc::clone(&cf.super_version.load().active_mem);
                cf_mems.push((cid, Arc::clone(cf), mem));
                accs.push(CfAcc {
                    points: 0,
                    rts: 0,
                    delta: 0,
                    min_seq: cur_seq,
                    max_seq: cur_seq,
                });
                cf_mems.len() - 1
            } else {
                continue;
            };
            while accs.len() <= pos {
                accs.push(CfAcc {
                    points: 0,
                    rts: 0,
                    delta: 0,
                    min_seq: cur_seq,
                    max_seq: cur_seq,
                });
            }
            cf_mems[pos].2.ensure_writable_range(cur_seq, cur_seq)?;
            let (p, r, d) = cf_mems[pos].2.insert_unchecked_op(cur_seq, as_mem_op(op));
            let acc = &mut accs[pos];
            acc.points += p;
            acc.rts += r;
            acc.delta += d;
            acc.max_seq = cur_seq;
        }
        let mut total_delta = 0usize;
        for (idx, (_, _, mem)) in cf_mems.iter().enumerate() {
            let acc = &accs[idx];
            if acc.points > 0 || acc.rts > 0 {
                mem.commit_batch_stats(acc.points, acc.rts, acc.delta, acc.min_seq, acc.max_seq);
                total_delta += acc.delta;
            }
        }
        Ok(total_delta)
    }

    pub fn execute_write_group_adaptive(
        &self,
        slots: &[Arc<WriteSlot<WritePayload, ParallelMemTask>>],
        lg: &mut LeaderGuard<'_, WritePayload, ParallelMemTask>,
    ) -> GroupOutcome {
        if let Some(err) = self.get_bg_error() {
            return GroupOutcome::Serial(Err(err));
        }
        let all_default = slots.iter().all(|s| {
            s.payload
                .as_ref()
                .is_none_or(|p| p.as_slice().iter().all(|op| op_cf_id(op) == DEFAULT_CF_ID))
        });
        if all_default {
            return self.execute_default_cf_group_adaptive(slots, lg);
        }
        self.execute_multi_cf_group_adaptive(slots, lg)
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
        self.reserve_mem_delta(total_delta);

        self.committed_seq.store(last_seq, Ordering::Release);
        for (_, cf, active_mem) in cf_mems {
            self.maybe_freeze_cf(&cf, &active_mem, any_sync)?;
        }
        Ok(results)
    }

    fn execute_default_cf_group_adaptive(
        &self,
        slots: &[Arc<WriteSlot<WritePayload, ParallelMemTask>>],
        lg: &mut LeaderGuard<'_, WritePayload, ParallelMemTask>,
    ) -> GroupOutcome {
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
            return GroupOutcome::Serial(Ok((0..slots.len()).map(|_| Ok(())).collect()));
        }

        let first_seq = self.next_seq.fetch_add(total_ops, Ordering::Relaxed);
        let last_seq = first_seq + total_ops - 1;
        if self.db_options.use_wal && wal_count > 0 {
            let iter = slots
                .iter()
                .filter(|s| !s.disable_wal)
                .flat_map(|s| slot_ops(s).iter().map(BatchOp::as_ref));
            if let Err(e) = self.write_wal_iter(first_seq, wal_count, iter, any_sync) {
                return GroupOutcome::Serial(Err(e));
            }
        }

        let active_mem = Arc::clone(&self.default_cf.super_version.load().active_mem);
        if slots.len() >= 2 && total_ops >= PARALLEL_MEMTABLE_MIN_OPS as u64 {
            let cf_mems = vec![(DEFAULT_CF_ID, Arc::clone(&self.default_cf), active_mem)];
            return self.dispatch_parallel_group(slots, cf_mems, first_seq, last_seq, any_sync, lg);
        }

        let ops_iter = slots.iter().flat_map(|s| slot_ops(s).iter().map(as_mem_op));
        let total_delta = match active_mem.apply_batch(first_seq, total_ops as usize, ops_iter) {
            Ok(d) => d,
            Err(e) => return GroupOutcome::Serial(Err(e)),
        };
        self.reserve_mem_delta(total_delta);
        self.committed_seq.store(last_seq, Ordering::Release);
        if let Err(e) = self.maybe_freeze_cf(&self.default_cf, &active_mem, any_sync) {
            return GroupOutcome::Serial(Err(e));
        }
        GroupOutcome::Serial(Ok((0..slots.len()).map(|_| Ok(())).collect()))
    }

    fn execute_multi_cf_group_adaptive(
        &self,
        slots: &[Arc<WriteSlot<WritePayload, ParallelMemTask>>],
        lg: &mut LeaderGuard<'_, WritePayload, ParallelMemTask>,
    ) -> GroupOutcome {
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
                        return GroupOutcome::Serial(self.execute_multi_cf_write_group(slots));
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
            return GroupOutcome::Serial(Ok((0..slots.len()).map(|_| Ok(())).collect()));
        }
        if slots.len() < 2 || total_ops < PARALLEL_MEMTABLE_MIN_OPS as u64 {
            drop(cfs_guard);
            return GroupOutcome::Serial(self.execute_multi_cf_write_group(slots));
        }
        let first_seq = self.next_seq.fetch_add(total_ops, Ordering::Relaxed);
        let last_seq = first_seq + total_ops - 1;
        if self.db_options.use_wal && wal_count > 0 {
            let iter = slots
                .iter()
                .filter(|s| !s.disable_wal)
                .flat_map(|s| slot_ops(s).iter().map(BatchOp::as_ref));
            if let Err(e) = self.write_wal_iter(first_seq, wal_count, iter, any_sync) {
                return GroupOutcome::Serial(Err(e));
            }
        }
        drop(cfs_guard);
        self.dispatch_parallel_group(slots, cf_mems, first_seq, last_seq, any_sync, lg)
    }

    fn dispatch_parallel_group(
        &self,
        slots: &[Arc<WriteSlot<WritePayload, ParallelMemTask>>],
        cf_mems: Vec<(u32, Arc<ColumnFamilyData>, Arc<MemTable>)>,
        first_seq: SequenceNumber,
        last_seq: SequenceNumber,
        any_sync: bool,
        lg: &mut LeaderGuard<'_, WritePayload, ParallelMemTask>,
    ) -> GroupOutcome {
        let group = Arc::new(ParallelMemGroup {
            slots: slots.to_vec(),
            cf_mems,
            last_seq,
            any_sync,
            remaining: AtomicUsize::new(slots.len()),
            total_delta: AtomicUsize::new(0),
            first_err: Mutex::new(None),
        });
        lg.disarm();
        let mut cur_seq = first_seq + slot_ops(&slots[0]).len() as u64;
        for (idx, s) in slots.iter().enumerate().skip(1) {
            let len = slot_ops(s).len() as u64;
            WriteThread::dispatch_parallel(
                s,
                ParallelMemTask {
                    group: Arc::clone(&group),
                    start_seq: cur_seq,
                    slot_idx: idx,
                },
            );
            cur_seq += len;
        }
        let res = self.run_parallel_mem_task(
            &slots[0],
            &ParallelMemTask {
                group,
                start_seq: first_seq,
                slot_idx: 0,
            },
        );
        GroupOutcome::ParallelDone(res)
    }

    pub fn run_parallel_mem_task(
        &self,
        slot: &Arc<WriteSlot<WritePayload, ParallelMemTask>>,
        task: &ParallelMemTask,
    ) -> Result<()> {
        if let Some(p) = slot.payload.as_ref() {
            let ops = p.as_slice();
            let apply_res = if task.group.cf_mems.len() == 1 {
                task.group.cf_mems[0].2.apply_batch(
                    task.start_seq,
                    ops.len(),
                    ops.iter().map(as_mem_op),
                )
            } else {
                apply_slot_multi_cf(&task.group.cf_mems, task.start_seq, ops)
            };
            match apply_res {
                Ok(delta) => {
                    if delta > 0 {
                        task.group.total_delta.fetch_add(delta, Ordering::Relaxed);
                    }
                }
                Err(e) => {
                    let mut g = task.group.first_err.lock();
                    if g.is_none() {
                        *g = Some(e);
                    }
                }
            }
        }
        slot.reset_for_commit();

        if task.group.remaining.fetch_sub(1, Ordering::AcqRel) == 1 {
            let group_err = task.group.first_err.lock().take();
            let final_res = match group_err {
                Some(e) => Err(e),
                None => {
                    let total_delta = task.group.total_delta.load(Ordering::Relaxed);
                    self.reserve_mem_delta(total_delta);
                    self.committed_seq
                        .store(task.group.last_seq, Ordering::Release);
                    let mut freeze_res = Ok(());
                    for (_, cf, mem) in &task.group.cf_mems {
                        if let Err(e) = self.maybe_freeze_cf(cf, mem, task.group.any_sync) {
                            freeze_res = Err(e);
                            break;
                        }
                    }
                    freeze_res
                }
            };
            self.write_thread.release_leadership();
            match &final_res {
                Ok(()) => {
                    for (idx, s) in task.group.slots.iter().enumerate() {
                        if idx != task.slot_idx {
                            WriteThread::complete_slot_ok(s);
                        }
                    }
                }
                Err(e) => {
                    for (idx, s) in task.group.slots.iter().enumerate() {
                        if idx != task.slot_idx {
                            WriteThread::complete_slot_err(s, clone_error(e));
                        }
                    }
                }
            }
            return final_res;
        }

        self.write_thread.await_done(slot, !slot.sync)
    }
}

fn apply_slot_multi_cf(
    cf_mems: &[(u32, Arc<ColumnFamilyData>, Arc<MemTable>)],
    start_seq: SequenceNumber,
    ops: &[BatchOp],
) -> Result<usize> {
    let mut points = vec![0u64; cf_mems.len()];
    let mut rts = vec![0u64; cf_mems.len()];
    let mut deltas = vec![0usize; cf_mems.len()];
    let mut min_seqs = vec![u64::MAX; cf_mems.len()];
    let mut max_seqs = vec![0u64; cf_mems.len()];
    for (idx, op) in ops.iter().enumerate() {
        let cur_seq = start_seq + idx as u64;
        let cid = op_cf_id(op);
        let Some(pos) = cf_mems.iter().position(|(id, _, _)| *id == cid) else {
            continue;
        };
        cf_mems[pos].2.ensure_writable_range(cur_seq, cur_seq)?;
        let (p, r, d) = cf_mems[pos].2.insert_unchecked_op(cur_seq, as_mem_op(op));
        points[pos] += p;
        rts[pos] += r;
        deltas[pos] += d;
        min_seqs[pos] = min_seqs[pos].min(cur_seq);
        max_seqs[pos] = max_seqs[pos].max(cur_seq);
    }
    let mut total = 0usize;
    for (pos, (_, _, mem)) in cf_mems.iter().enumerate() {
        if points[pos] > 0 || rts[pos] > 0 {
            mem.commit_batch_stats(
                points[pos],
                rts[pos],
                deltas[pos],
                min_seqs[pos],
                max_seqs[pos],
            );
            total += deltas[pos];
        }
    }
    Ok(total)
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

//! `DB` 写入管线深模块 (`WritePipeline`): 统一收拢 `WriteStall`, `WriteThread`, TLS 槽位池与空闲冻结.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::common::{Error, Result, Statistics, WriteOptions};
use crate::db::inner::DbInner;
use crate::db::super_version::ColumnFamilyData;
use crate::db::write_batch::WritePayload;
use crate::db::write_batch_apply::{
    ParallelMemGroup, ParallelTargets, SerialGroupPlan, apply_ops_to_resolved_cf_mems,
    apply_slot_multi_cf, ensure_mem_ready_for_wal, execute_multi_cf_single,
    prepare_default_cf_group, prepare_multi_cf_group, slot_payload_iter_mem,
};
use crate::db::write_stall::{StallDecision, StallPressure, WriteStallController};
use crate::db::write_thread::{
    GroupStage1, SerialOutcome, Stage1Context, WriteGroupHandler, WriteSlot, WriteThread,
};

/// `DB` 写入协调门面 (私有持有 `WriteThread`, `WriteStallController`, 快路径与冻结标志).
pub(crate) struct WritePipeline {
    write_thread: WriteThread<WritePayload, ParallelMemGroup>,
    write_stall: WriteStallController,
    stall_fast_ok: AtomicBool,
    freeze_needed: AtomicBool,
}

impl WritePipeline {
    pub(crate) fn new(
        group_commit_batch_us: u64,
        delayed_write_rate_bytes_per_sec: u64,
        statistics: Option<Arc<Statistics>>,
    ) -> Self {
        Self {
            write_thread: WriteThread::new(group_commit_batch_us),
            write_stall: WriteStallController::new(delayed_write_rate_bytes_per_sec, statistics),
            stall_fast_ok: AtomicBool::new(true),
            freeze_needed: AtomicBool::new(false),
        }
    }

    pub(crate) fn submit(
        &self,
        inner: &DbInner,
        opts: &WriteOptions,
        payload: WritePayload,
        approx_bytes: usize,
    ) -> Result<()> {
        if payload.is_empty() {
            return Ok(());
        }
        if !self.can_bypass_write_stall(inner) {
            self.write_stall.acquire_permission_with_decision(
                approx_bytes,
                opts.no_slowdown,
                || Self::sample_stall_decision(inner),
                || inner.get_bg_error(),
            )?;
        }

        thread_local! {
            static WRITE_SLOT_CACHE: std::cell::RefCell<
                Option<Arc<WriteSlot<WritePayload, ParallelMemGroup>>>,
            > = const { std::cell::RefCell::new(None) };
        }

        let handler = DbWriteHandler(inner);
        let res = WRITE_SLOT_CACHE.try_with(|cell| {
            if let Ok(mut cached) = cell.try_borrow_mut() {
                return self.write_thread.submit_with_slot(
                    &handler,
                    &mut cached,
                    payload,
                    opts.sync,
                    opts.disable_wal,
                );
            }
            let mut no_cache = None;
            self.write_thread.submit_with_slot(
                &handler,
                &mut no_cache,
                payload,
                opts.sync,
                opts.disable_wal,
            )
        });
        match res {
            Ok(Ok(())) => {
                self.maybe_freeze_when_idle(inner, opts.sync)?;
                Ok(())
            }
            Ok(Err(err)) => Err(err),
            Err(_) => Err(Error::InvalidState(
                "thread-local write slot cache access error".into(),
            )),
        }
    }

    #[inline]
    pub(crate) fn run_exclusive<R, F>(&self, f: F) -> Result<R>
    where
        F: FnOnce() -> Result<R>,
    {
        self.write_thread.run_exclusive(f)
    }

    #[inline]
    pub(crate) fn notify_progress(&self) {
        self.write_stall.notify_progress();
    }

    pub(crate) fn refresh_stall_fast_flag(&self, inner: &DbInner) {
        let ok = matches!(Self::sample_stall_decision(inner), StallDecision::None);
        self.stall_fast_ok.store(ok, Ordering::Release);
    }

    #[inline]
    pub(crate) fn on_cf_frozen(&self, inner: &DbInner) {
        self.refresh_stall_fast_flag(inner);
        if !inner.cf_registry.has_extra_cfs() {
            self.freeze_needed.store(false, Ordering::Release);
        }
    }

    #[inline]
    fn can_bypass_write_stall(&self, inner: &DbInner) -> bool {
        self.stall_fast_ok.load(Ordering::Acquire)
            && !inner.has_bg_error()
            && inner
                .write_buffer_manager
                .as_ref()
                .is_none_or(|w| !w.should_stall())
    }

    fn cf_stall_pressure(cf: &ColumnFamilyData, write_buffer_full: bool) -> StallPressure {
        let sv = cf.super_version.load();
        StallPressure {
            imm_mem_full: sv.imm_mems.len() >= cf.options.max_write_buffer_number.saturating_sub(1),
            write_buffer_full,
            l0_count: sv.version.level(0).len(),
            l0_slowdown_trigger: cf.options.level0_slowdown_writes_trigger,
            l0_stop_trigger: cf.options.level0_stop_writes_trigger,
            pending_compaction_bytes: sv.pending_compaction_bytes,
            soft_pending_limit: cf.options.soft_pending_compaction_bytes_limit,
            hard_pending_limit: cf.options.hard_pending_compaction_bytes_limit,
        }
    }

    fn sample_stall_decision(inner: &DbInner) -> StallDecision {
        let write_buffer_full = inner
            .write_buffer_manager
            .as_ref()
            .is_some_and(|w| w.should_stall());
        if !inner.cf_registry.has_extra_cfs() {
            return WriteStallController::evaluate(&Self::cf_stall_pressure(
                inner.cf_registry.default_cf(),
                write_buffer_full,
            ));
        }
        let mut decision = StallDecision::None;
        inner.cf_registry.for_each_live(|cf| {
            let d = WriteStallController::evaluate(&Self::cf_stall_pressure(cf, write_buffer_full));
            decision = decision.max_severity(d);
        });
        decision
    }

    fn maybe_freeze_when_idle(&self, inner: &DbInner, sync_wal: bool) -> Result<()> {
        if !self.freeze_needed.load(Ordering::Acquire) {
            return Ok(());
        }
        let wal_pending = inner.wal_limit_freeze_pending.load(Ordering::Acquire);
        if !inner.cf_registry.has_extra_cfs() {
            let default_cf = inner.cf_registry.default_cf();
            let needs = {
                let sv = default_cf.super_version.load();
                inner.should_freeze_mem(default_cf, &sv.active_mem)
            };
            if needs || wal_pending {
                let _ = self.write_thread.try_run_when_idle(|| {
                    if needs {
                        let active_mem = Arc::clone(&default_cf.super_version.load().active_mem);
                        inner.maybe_freeze_cf(default_cf, &active_mem, sync_wal)?;
                    }
                    inner.maybe_freeze_for_wal_limit(sync_wal);
                    self.freeze_needed.store(false, Ordering::Release);
                    Ok(())
                })?;
            } else {
                self.freeze_needed.store(false, Ordering::Release);
            }
            return Ok(());
        }
        let mut any_full = false;
        inner.cf_registry.for_each_live(|cf| {
            if !any_full {
                let sv = cf.super_version.load();
                if inner.should_freeze_mem(cf, &sv.active_mem) {
                    any_full = true;
                }
            }
        });
        if any_full || wal_pending {
            let _ = self.write_thread.try_run_when_idle(|| {
                let mut res = Ok(());
                if any_full {
                    inner.cf_registry.for_each_live(|cf| {
                        if res.is_ok() {
                            let active_mem = Arc::clone(&cf.super_version.load().active_mem);
                            res = inner.maybe_freeze_cf(cf, &active_mem, sync_wal);
                        }
                    });
                }
                if res.is_ok() {
                    inner.maybe_freeze_for_wal_limit(sync_wal);
                    self.freeze_needed.store(false, Ordering::Release);
                }
                res
            })?;
        } else {
            self.freeze_needed.store(false, Ordering::Release);
        }
        Ok(())
    }
}

struct DbWriteHandler<'a>(&'a DbInner);

impl WriteGroupHandler for DbWriteHandler<'_> {
    type Payload = WritePayload;
    type SerialState = SerialGroupPlan;
    type ParallelState = ParallelMemGroup;

    fn execute_single(&self, payload: WritePayload, sync: bool, disable_wal: bool) -> Result<()> {
        let inner = self.0;
        if let Some(err) = inner.get_bg_error() {
            return Err(err);
        }
        if payload.all_default_cf() {
            let total_ops = payload.len() as u64;
            if total_ops == 0 {
                return Ok(());
            }
            let logical_bytes = payload.logical_bytes();
            let default_cf = inner.cf_registry.default_cf();
            let _ = ensure_mem_ready_for_wal(inner, default_cf, sync, None)?;
            let first_seq = inner.next_seq.fetch_add(total_ops, Ordering::Relaxed);
            let last_seq = first_seq + total_ops - 1;
            if inner.db_options.use_wal && !disable_wal {
                inner.write_wal_payloads(
                    first_seq,
                    payload.len(),
                    std::iter::once(&payload),
                    sync,
                )?;
            }
            let sv = default_cf.super_version.load();
            let delta = sv.active_mem.apply_batch(
                first_seq,
                payload.len(),
                payload.iter_mem_ops().map(|(_, op)| op),
            )?;
            inner.record_logical_write_bytes(logical_bytes);
            return inner.finish_single_cf_commit(
                last_seq,
                delta,
                default_cf,
                &sv.active_mem,
                sync,
            );
        }
        execute_multi_cf_single(inner, payload, sync, disable_wal)
    }

    fn prepare_group(
        &self,
        slots: &[Arc<WriteSlot<WritePayload, ParallelMemGroup>>],
        ctx: &Stage1Context<'_, WritePayload, ParallelMemGroup>,
    ) -> GroupStage1<SerialGroupPlan, ParallelMemGroup> {
        let inner = self.0;
        if let Some(err) = inner.get_bg_error() {
            return GroupStage1::DoneAll(Err(err));
        }
        let all_default = slots
            .iter()
            .all(|s| s.payload().is_none_or(WritePayload::all_default_cf));
        if all_default {
            prepare_default_cf_group(inner, slots, ctx)
        } else {
            prepare_multi_cf_group(inner, slots, ctx)
        }
    }

    fn apply_serial(
        &self,
        slots: &[Arc<WriteSlot<WritePayload, ParallelMemGroup>>],
        state: SerialGroupPlan,
    ) -> SerialOutcome {
        let inner = self.0;
        match state {
            SerialGroupPlan::DefaultCf {
                active_mem,
                first_seq,
                last_seq,
                total_ops,
                logical_bytes,
                any_sync,
            } => {
                let ops_iter = slots
                    .iter()
                    .flat_map(slot_payload_iter_mem)
                    .map(|(_, op)| op);
                let total_delta = match active_mem.apply_batch(first_seq, total_ops, ops_iter) {
                    Ok(d) => d,
                    Err(e) => return SerialOutcome::All(Err(e)),
                };
                inner.record_logical_write_bytes(logical_bytes);
                let default_cf = inner.cf_registry.default_cf();
                SerialOutcome::All(inner.finish_single_cf_commit(
                    last_seq,
                    total_delta,
                    default_cf,
                    &active_mem,
                    any_sync,
                ))
            }
            SerialGroupPlan::MultiCf {
                cf_mems,
                results,
                valid_slots,
                first_seq,
                last_seq,
                total_ops,
                logical_bytes,
                any_sync,
            } => {
                let ops = slots
                    .iter()
                    .enumerate()
                    .filter(|&(i, _)| valid_slots[i])
                    .flat_map(|(_, s)| slot_payload_iter_mem(s));
                let total_delta = match apply_ops_to_resolved_cf_mems(
                    first_seq, last_seq, total_ops, ops, &cf_mems,
                ) {
                    Ok(d) => d,
                    Err(e) => return SerialOutcome::Each(Err(e)),
                };
                inner.record_logical_write_bytes(logical_bytes);
                match inner.finish_mem_commit(last_seq, total_delta, &cf_mems, any_sync) {
                    Ok(()) => SerialOutcome::Each(Ok(results)),
                    Err(e) => SerialOutcome::Each(Err(e)),
                }
            }
        }
    }

    fn apply_parallel_slot(
        &self,
        slot: &WriteSlot<WritePayload, ParallelMemGroup>,
        group: &ParallelMemGroup,
    ) -> Result<()> {
        let Some(p) = slot.payload() else {
            return Ok(());
        };
        let start_seq = slot.parallel_seq();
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

    fn finalize_parallel(&self, group: &ParallelMemGroup) -> Result<()> {
        let inner = self.0;
        let total_delta = group.total_delta.load(Ordering::Relaxed);
        inner.reserve_mem_delta(total_delta);
        inner.record_logical_write_bytes(group.logical_bytes);
        inner.committed_seq.store(group.last_seq, Ordering::Release);
        let needs_freeze = match &group.targets {
            ParallelTargets::Single(mem) => {
                inner.should_freeze_mem(inner.cf_registry.default_cf(), mem)
            }
            ParallelTargets::Multi(cf_mems) => cf_mems
                .iter()
                .any(|(_, cf, mem)| inner.should_freeze_mem(cf, mem)),
        };
        if needs_freeze || inner.wal_limit_freeze_pending.load(Ordering::Acquire) {
            inner
                .write_pipeline
                .freeze_needed
                .store(true, Ordering::Release);
        }
        Ok(())
    }
}

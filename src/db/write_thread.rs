//! 纯 Safe Rust 两级流水线 `WriteThread` 协调器 (Stage 1 WAL 队列 + Stage 2 并行 MemTable 队列).

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use parking_lot::{Condvar, Mutex};

use crate::common::{Error, Result};
use crate::db::write_waiter::{
    MASK_LEADER, MASK_WORK_OR_DONE, ParallelDispatch, ParallelJoin, STATE_DONE_ERR, STATE_DONE_OK,
    STATE_ELECTED_LEADER, STATE_PARALLEL_WORK, SlotWaiter, release_cached_slot_payload,
    wake_serial_batch,
};
pub(crate) use crate::db::write_waiter::{SerialOutcome, WriteSlot};

/// Stage 1 组提交决策: 早退, 串行 MemTable (自动排空 Stage 2), 或派发 Stage 2 并行.
pub(crate) enum GroupStage1<S, P> {
    DoneAll(Result<()>),
    DoneEach(Result<Vec<Result<()>>>),
    Serial(S),
    Parallel(P),
}

/// 提供给 `prepare_group` 的受控 Stage 1 上下文 (仅在写前预冻结时按需排空 Stage 2).
pub(crate) struct Stage1Context<'a, T, P> {
    wt: &'a WriteThread<T, P>,
}

impl<T, P> Stage1Context<'_, T, P> {
    #[inline]
    pub(crate) fn drain_mem_stage(&self) {
        self.wt.wait_mem_stage_idle();
    }
}

/// 静态分发写入组处理器窄 Trait (零 `dyn` 开销).
pub(crate) trait WriteGroupHandler {
    type Payload;
    type SerialState;
    type ParallelState;

    fn execute_single(&self, payload: Self::Payload, sync: bool, disable_wal: bool) -> Result<()>;

    fn prepare_group(
        &self,
        slots: &[Arc<WriteSlot<Self::Payload, Self::ParallelState>>],
        ctx: &Stage1Context<'_, Self::Payload, Self::ParallelState>,
    ) -> GroupStage1<Self::SerialState, Self::ParallelState>;

    fn apply_serial(
        &self,
        slots: &[Arc<WriteSlot<Self::Payload, Self::ParallelState>>],
        state: Self::SerialState,
    ) -> SerialOutcome;

    fn apply_parallel_slot(
        &self,
        slot: &WriteSlot<Self::Payload, Self::ParallelState>,
        state: &Self::ParallelState,
    ) -> Result<()>;

    fn finalize_parallel(&self, state: &Self::ParallelState) -> Result<()>;
}

struct LeaderGuard<'a, T, P> {
    wt: &'a WriteThread<T, P>,
    active: bool,
}

impl<'a, T, P> LeaderGuard<'a, T, P> {
    #[inline]
    fn new(wt: &'a WriteThread<T, P>) -> Self {
        Self { wt, active: true }
    }
    #[inline]
    fn disarm(&mut self) {
        self.active = false;
    }
}
impl<T, P> Drop for LeaderGuard<'_, T, P> {
    fn drop(&mut self) {
        if self.active {
            self.wt.release_leadership();
        }
    }
}

struct QueueState<T, P> {
    leader_active: bool,
    queue: VecDeque<Arc<WriteSlot<T, P>>>,
    batch_buf: Vec<Arc<WriteSlot<T, P>>>,
}

struct MemStageState<T, P> {
    active: bool,
    pending: VecDeque<Arc<ParallelJoin<T, P>>>,
}

/// 纯 Safe Rust 批合并写线程协调器.
pub(crate) struct WriteThread<T, P = ()> {
    group_commit_batch_us: u64,
    inner: Mutex<QueueState<T, P>>,
    batch_cv: Condvar,
    leader_active_hint: AtomicBool,
    mem_stage: Mutex<MemStageState<T, P>>,
    mem_idle_cv: Condvar,
    mem_active_hint: AtomicBool,
    waiter: SlotWaiter,
}

impl<T, P> WriteThread<T, P> {
    pub(crate) fn new(group_commit_batch_us: u64) -> Self {
        Self {
            group_commit_batch_us,
            inner: Mutex::new(QueueState {
                leader_active: false,
                queue: VecDeque::new(),
                batch_buf: Vec::with_capacity(16),
            }),
            batch_cv: Condvar::new(),
            leader_active_hint: AtomicBool::new(false),
            mem_stage: Mutex::new(MemStageState {
                active: false,
                pending: VecDeque::new(),
            }),
            mem_idle_cv: Condvar::new(),
            mem_active_hint: AtomicBool::new(false),
            waiter: SlotWaiter::new(),
        }
    }

    fn wait_mem_stage_idle(&self) {
        if !self.mem_active_hint.load(Ordering::Acquire) {
            return;
        }
        let mut ms = self.mem_stage.lock();
        while ms.active || !ms.pending.is_empty() {
            self.mem_idle_cv.wait(&mut ms);
        }
    }

    /// 仅当 Stage 1 与 Stage 2 均无在途任务时独占执行闭包 (用于无竞态即时冻结).
    pub(crate) fn try_run_when_idle<F>(&self, f: F) -> Result<bool>
    where
        F: FnOnce() -> Result<()>,
    {
        if self.mem_active_hint.load(Ordering::Acquire)
            || self.leader_active_hint.load(Ordering::Relaxed)
        {
            return Ok(false);
        }
        {
            let ms = self.mem_stage.lock();
            if ms.active || !ms.pending.is_empty() {
                return Ok(false);
            }
            let Some(mut g) = self.inner.try_lock() else {
                return Ok(false);
            };
            if g.leader_active || !g.queue.is_empty() {
                return Ok(false);
            }
            g.leader_active = true;
            self.leader_active_hint.store(true, Ordering::Relaxed);
        }
        let _lg = LeaderGuard::new(self);
        f()?;
        Ok(true)
    }

    fn release_leadership(&self) {
        let next_leader = {
            let mut guard = self.inner.lock();
            if let Some(front) = guard.queue.front().cloned() {
                Some(front)
            } else {
                guard.leader_active = false;
                self.leader_active_hint.store(false, Ordering::Relaxed);
                None
            }
        };
        if let Some(next) = next_leader {
            next.set_state(STATE_ELECTED_LEADER);
        }
    }

    /// 带线程局部槽位缓存的自适应提交通道.
    pub(crate) fn submit_with_slot<H>(
        &self,
        handler: &H,
        cached_slot: &mut Option<Arc<WriteSlot<T, P>>>,
        payload: T,
        sync: bool,
        disable_wal: bool,
    ) -> Result<()>
    where
        H: WriteGroupHandler<Payload = T, ParallelState = P>,
    {
        if self.group_commit_batch_us == 0
            && !self.leader_active_hint.load(Ordering::Relaxed)
            && !self.mem_active_hint.load(Ordering::Acquire)
        {
            let mut guard = self.inner.lock();
            if !guard.leader_active && guard.queue.is_empty() {
                guard.leader_active = true;
                self.leader_active_hint.store(true, Ordering::Relaxed);
                drop(guard);
                let _lg = LeaderGuard::new(self);
                self.wait_mem_stage_idle();
                return handler.execute_single(payload, sync, disable_wal);
            }
        }

        let slot = WriteSlot::acquire_reusable(cached_slot, payload, sync, disable_wal);
        let res = self.submit_queued_slot(handler, &slot, sync);
        release_cached_slot_payload(slot, cached_slot);
        res
    }

    fn submit_queued_slot<H>(
        &self,
        handler: &H,
        slot: &Arc<WriteSlot<T, P>>,
        sync: bool,
    ) -> Result<()>
    where
        H: WriteGroupHandler<Payload = T, ParallelState = P>,
    {
        let mut is_leader = false;
        {
            let mut guard = self.inner.lock();
            guard.queue.push_back(Arc::clone(slot));
            if !guard.leader_active && guard.queue.len() == 1 {
                guard.leader_active = true;
                self.leader_active_hint.store(true, Ordering::Relaxed);
                is_leader = true;
            } else if self.group_commit_batch_us > 0 && guard.queue.len() == 2 {
                self.batch_cv.notify_one();
            }
        }

        if !is_leader {
            let st = self.waiter.await_state(
                slot,
                crate::db::write_waiter::MASK_LEADER_OR_WORK_OR_DONE,
                !sync,
            );
            match st {
                STATE_DONE_OK => return Ok(()),
                STATE_DONE_ERR => return slot.take_result(st),
                STATE_PARALLEL_WORK => {
                    return if let Some(dispatch) = slot.take_parallel_dispatch() {
                        self.run_parallel_slot(handler, slot, dispatch)
                    } else {
                        Err(Error::InvalidState("missing parallel task arg".into()))
                    };
                }
                STATE_ELECTED_LEADER => is_leader = true,
                _ => {}
            }
        }

        if is_leader {
            return self.execute_as_leader(handler);
        }
        self.waiter.await_done(slot, !sync)
    }

    fn execute_as_leader<H>(&self, handler: &H) -> Result<()>
    where
        H: WriteGroupHandler<Payload = T, ParallelState = P>,
    {
        let batch = self.drain_leader_batch();
        let lg = LeaderGuard::new(self);
        let ctx = Stage1Context { wt: self };
        match handler.prepare_group(&batch, &ctx) {
            GroupStage1::Parallel(shared) => self.launch_parallel_stage(handler, batch, shared, lg),
            GroupStage1::Serial(serial_state) => {
                self.wait_mem_stage_idle();
                let outcome = handler.apply_serial(&batch, serial_state);
                drop(lg);
                self.finish_serial_outcome(batch, outcome)
            }
            GroupStage1::DoneAll(outcome) => {
                drop(lg);
                self.finish_serial_outcome(batch, SerialOutcome::All(outcome))
            }
            GroupStage1::DoneEach(outcome) => {
                drop(lg);
                self.finish_serial_outcome(batch, SerialOutcome::Each(outcome))
            }
        }
    }

    fn launch_parallel_stage<H>(
        &self,
        handler: &H,
        batch: Vec<Arc<WriteSlot<T, P>>>,
        shared: P,
        mut lg: LeaderGuard<'_, T, P>,
    ) -> Result<()>
    where
        H: WriteGroupHandler<Payload = T, ParallelState = P>,
    {
        let n = batch.len();
        if n == 0 {
            drop(lg);
            return Ok(());
        }
        let leader_slot = Arc::clone(&batch[0]);
        let join = Arc::new(ParallelJoin {
            slots: batch,
            shared,
            remaining: AtomicUsize::new(n),
            first_err: Mutex::new(None),
        });
        let start_now = {
            let mut ms = self.mem_stage.lock();
            if !ms.active {
                ms.active = true;
                self.mem_active_hint.store(true, Ordering::Release);
                true
            } else {
                ms.pending.push_back(Arc::clone(&join));
                false
            }
        };
        lg.disarm();
        self.release_leadership();

        if start_now {
            join.dispatch_slots(1);
            return self.run_parallel_slot(
                handler,
                &leader_slot,
                ParallelDispatch { join, slot_idx: 0 },
            );
        }

        drop(join);
        let st = self
            .waiter
            .await_state(&leader_slot, MASK_WORK_OR_DONE, !leader_slot.sync());
        match st {
            STATE_DONE_OK => Ok(()),
            STATE_DONE_ERR => leader_slot.take_result(st),
            STATE_PARALLEL_WORK => {
                if let Some(dispatch) = leader_slot.take_parallel_dispatch() {
                    self.run_parallel_slot(handler, &leader_slot, dispatch)
                } else {
                    Err(Error::InvalidState("missing parallel task arg".into()))
                }
            }
            _ => self.waiter.await_done(&leader_slot, !leader_slot.sync()),
        }
    }

    fn finish_serial_outcome(
        &self,
        mut batch: Vec<Arc<WriteSlot<T, P>>>,
        outcome: SerialOutcome,
    ) -> Result<()> {
        let leader_res = wake_serial_batch(&batch, outcome);
        batch.clear();
        if let Some(mut g) = self.inner.try_lock()
            && g.batch_buf.capacity() < batch.capacity()
        {
            g.batch_buf = batch;
        }
        leader_res
    }

    fn run_parallel_slot<H>(
        &self,
        handler: &H,
        slot: &WriteSlot<T, P>,
        dispatch: ParallelDispatch<T, P>,
    ) -> Result<()>
    where
        H: WriteGroupHandler<Payload = T, ParallelState = P>,
    {
        if let Err(e) = handler.apply_parallel_slot(slot, &dispatch.join.shared) {
            let mut g = dispatch.join.first_err.lock();
            if g.is_none() {
                *g = Some(e);
            }
        }
        slot.reset_to_queued();

        if dispatch.join.remaining.fetch_sub(1, Ordering::AcqRel) == 1 {
            let group_err = dispatch.join.first_err.lock().take();
            let final_res = match group_err {
                Some(e) => Err(e),
                None => handler.finalize_parallel(&dispatch.join.shared),
            };
            // 先更新 Stage 2 活跃标记或激活下一波并行组, 再唤醒当前组其他槽位 (防止被唤醒线程误判 Stage 2 仍在忙)
            let next_join = {
                let mut ms = self.mem_stage.lock();
                if let Some(next) = ms.pending.pop_front() {
                    Some(next)
                } else {
                    ms.active = false;
                    self.mem_active_hint.store(false, Ordering::Release);
                    self.mem_idle_cv.notify_all();
                    None
                }
            };
            if let Some(next) = next_join {
                next.dispatch_slots(0);
            }
            dispatch
                .join
                .wake_other_slots(dispatch.slot_idx, &final_res);
            drop(dispatch);
            return final_res;
        }

        self.waiter.await_done(slot, !slot.sync())
    }

    /// 独占屏障执行: 排空前序写组与 Stage 2 后独占成为 Leader 执行闭包.
    pub(crate) fn run_exclusive<R, F>(&self, f: F) -> Result<R>
    where
        F: FnOnce() -> Result<R>,
    {
        let slot = WriteSlot::new(None, false, true, true);
        let became_leader_immediately = {
            let mut g = self.inner.lock();
            g.queue.push_back(Arc::clone(&slot));
            let immediate = !g.leader_active && g.queue.len() == 1;
            if immediate {
                g.leader_active = true;
                self.leader_active_hint.store(true, Ordering::Relaxed);
                g.queue.pop_front();
            }
            immediate
        };
        if !became_leader_immediately {
            let _ = self.waiter.await_state(&slot, MASK_LEADER, true);
            let mut g = self.inner.lock();
            if g.queue.front().is_some_and(|f| Arc::ptr_eq(f, &slot)) {
                g.queue.pop_front();
            }
        }

        let _leader_guard = LeaderGuard::new(self);
        self.wait_mem_stage_idle();
        f()
    }

    fn drain_leader_batch(&self) -> Vec<Arc<WriteSlot<T, P>>> {
        let mut guard = self.inner.lock();
        if self.group_commit_batch_us > 0
            && guard.queue.len() == 1
            && guard
                .queue
                .front()
                .is_some_and(|front| !front.is_exclusive())
        {
            let _ = self.batch_cv.wait_for(
                &mut guard,
                Duration::from_micros(self.group_commit_batch_us),
            );
        }
        let mut batch = std::mem::take(&mut guard.batch_buf);
        batch.clear();
        while let Some(front) = guard.queue.front() {
            if front.is_exclusive() {
                break;
            }
            if let Some(slot) = guard.queue.pop_front() {
                batch.push(slot);
            }
        }
        batch
    }
}

#[cfg(test)]
#[path = "write_thread_tests.rs"]
mod tests;

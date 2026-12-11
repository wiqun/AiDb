//! 纯 Safe Rust `WriteThread` Group Commit 写入管线 (原子状态机, 自适应自旋/让出与并行派发).

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{
    AtomicBool, AtomicI32, AtomicU8, AtomicU32, AtomicU64, AtomicUsize, Ordering,
};
use std::time::{Duration, Instant};

use parking_lot::{Condvar, Mutex};

use crate::common::{Error, Result};

const STATE_QUEUED: u8 = 0;
const STATE_LOCKED_WAITING: u8 = 1;
const STATE_ELECTED_LEADER: u8 = 2;
const STATE_PARALLEL_WORK: u8 = 3;
const STATE_DONE_OK: u8 = 4;
const STATE_DONE_ERR: u8 = 5;

const MASK_LEADER: u8 = 1 << STATE_ELECTED_LEADER;
const MASK_WORK_OR_DONE: u8 = (1 << STATE_PARALLEL_WORK) | MASK_DONE;
const MASK_DONE: u8 = (1 << STATE_DONE_OK) | (1 << STATE_DONE_ERR);
const MASK_LEADER_OR_WORK_OR_DONE: u8 = MASK_LEADER | MASK_WORK_OR_DONE;

const MAX_SPIN_ITERS_FAST: u32 = 256;
const MAX_SPIN_ITERS_SYNC: u32 = 64;
const MAX_YIELD_US: u64 = 40;
const SLOW_YIELD_US: u64 = 20;
const MAX_SLOW_YIELDS: usize = 4;
const YIELD_SAMPLING_MASK: u32 = 63;

struct ParallelJoin<T, P> {
    slots: Vec<Arc<WriteSlot<T, P>>>,
    shared: P,
    remaining: AtomicUsize,
    first_err: Mutex<Option<Error>>,
}

struct ParallelDispatch<T, P> {
    join: Arc<ParallelJoin<T, P>>,
    slot_idx: usize,
}

/// 单个等待提交的写入槽位.
pub struct WriteSlot<T, P = ()> {
    pub payload: Option<T>,
    pub sync: bool,
    pub disable_wal: bool,
    pub parallel_seq: AtomicU64,
    exclusive: bool,
    state: AtomicU8,
    parallel_dispatch: Mutex<Option<ParallelDispatch<T, P>>>,
    err: Mutex<Option<Error>>,
    wait_mu: Mutex<()>,
    wait_cv: Condvar,
}

impl<T, P> WriteSlot<T, P> {
    fn new(payload: Option<T>, sync: bool, disable_wal: bool, exclusive: bool) -> Arc<Self> {
        Arc::new(Self {
            payload,
            sync,
            disable_wal,
            parallel_seq: AtomicU64::new(0),
            exclusive,
            state: AtomicU8::new(STATE_QUEUED),
            parallel_dispatch: Mutex::new(None),
            err: Mutex::new(None),
            wait_mu: Mutex::new(()),
            wait_cv: Condvar::new(),
        })
    }

    pub(crate) fn acquire_reusable(
        cache: &mut Option<Arc<Self>>,
        payload: T,
        sync: bool,
        disable_wal: bool,
    ) -> Arc<Self> {
        if let Some(slot_arc) = cache.as_mut()
            && let Some(slot) = Arc::get_mut(slot_arc)
        {
            slot.payload = Some(payload);
            slot.sync = sync;
            slot.disable_wal = disable_wal;
            *slot.parallel_seq.get_mut() = 0;
            slot.exclusive = false;
            *slot.state.get_mut() = STATE_QUEUED;
            *slot.parallel_dispatch.get_mut() = None;
            *slot.err.get_mut() = None;
            return Arc::clone(slot_arc);
        }
        let fresh = Self::new(Some(payload), sync, disable_wal, false);
        *cache = Some(Arc::clone(&fresh));
        fresh
    }
}

/// 组提交执行计划: 全组共享结果, 逐槽串行结果, 或由 `WriteThread` 内部扇出并聚合的共享并行上下文.
pub enum GroupPlan<P> {
    SerialAll(Result<()>),
    Serial(Result<Vec<Result<()>>>),
    Parallel { shared: P },
}

struct LeaderGuard<'a, T, P> {
    wt: &'a WriteThread<T, P>,
    active: bool,
}

impl<'a, T, P> LeaderGuard<'a, T, P> {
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

/// 纯 Safe Rust 批合并写线程协调器 (两级流水线: Stage 1 WAL 队列 + Stage 2 MemTable 队列).
pub struct WriteThread<T, P = ()> {
    group_commit_batch_us: u64,
    inner: Mutex<QueueState<T, P>>,
    batch_cv: Condvar,
    leader_active_hint: AtomicBool,
    mem_stage: Mutex<MemStageState<T, P>>,
    mem_idle_cv: Condvar,
    mem_active_hint: AtomicBool,
    yield_credit: AtomicI32,
    wait_counter: AtomicU32,
}

#[cfg(test)]
impl<T> WriteThread<T, ()> {
    /// 兼容旧接口: 提交单批写请求并由 Leader 串行合并执行.
    pub fn submit<F>(&self, payload: T, sync: bool, disable_wal: bool, leader_fn: F) -> Result<()>
    where
        F: Fn(&[Arc<WriteSlot<T, ()>>]) -> Result<Vec<Result<()>>>,
    {
        self.submit_adaptive(
            payload,
            sync,
            disable_wal,
            |p, s, d| {
                let slot = WriteSlot::new(Some(p), s, d, false);
                let res = leader_fn(std::slice::from_ref(&slot))?;
                res.into_iter().next().unwrap_or(Ok(()))
            },
            |slots| GroupPlan::Serial(leader_fn(slots)),
            |_slot, _| Ok(()),
            |_| Ok(()),
        )
    }
}

impl<T, P> WriteThread<T, P> {
    pub fn new(group_commit_batch_us: u64) -> Self {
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
            yield_credit: AtomicI32::new(0),
            wait_counter: AtomicU32::new(0),
        }
    }

    /// 等待 Stage 2 (`MemTable` 并行写阶段) 全部排空.
    pub fn wait_mem_stage_idle(&self) {
        if !self.mem_active_hint.load(Ordering::Acquire) {
            return;
        }
        let mut ms = self.mem_stage.lock();
        while ms.active || !ms.pending.is_empty() {
            self.mem_idle_cv.wait(&mut ms);
        }
    }

    /// 仅当 Stage 1 与 Stage 2 均无在途任务时独占执行闭包 (用于无竞态即时冻结).
    pub fn try_run_when_idle<F>(&self, f: F) -> Result<bool>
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

    #[inline]
    fn complete_slot_ok(slot: &WriteSlot<T, P>) {
        set_slot_state(slot, STATE_DONE_OK);
    }

    fn complete_slot_err(slot: &WriteSlot<T, P>, err: Error) {
        *slot.err.lock() = Some(err);
        set_slot_state(slot, STATE_DONE_ERR);
    }

    fn await_done(&self, slot: &WriteSlot<T, P>, allow_yield: bool) -> Result<()> {
        let st = self.await_state(slot, MASK_DONE, allow_yield);
        take_slot_result(slot, st)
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
            set_slot_state(&next, STATE_ELECTED_LEADER);
        }
    }

    /// 自适应提交通道: 支持无竞争零分配直通, 短时自旋/让出与内部封装的并行扇出/汇合.
    #[allow(clippy::too_many_arguments)]
    pub fn submit_adaptive<FS, FG, FP, FF>(
        &self,
        payload: T,
        sync: bool,
        disable_wal: bool,
        single_fn: FS,
        group_fn: FG,
        parallel_fn: FP,
        finalize_fn: FF,
    ) -> Result<()>
    where
        FS: FnOnce(T, bool, bool) -> Result<()>,
        FG: FnOnce(&[Arc<WriteSlot<T, P>>]) -> GroupPlan<P>,
        FP: FnOnce(&WriteSlot<T, P>, &P) -> Result<()>,
        FF: FnOnce(&P) -> Result<()>,
    {
        let mut no_cache = None;
        self.submit_adaptive_with_slot(
            &mut no_cache,
            payload,
            sync,
            disable_wal,
            single_fn,
            group_fn,
            parallel_fn,
            finalize_fn,
        )
    }

    /// 带线程本地复用槽位缓存的自适应提交通道.
    #[allow(clippy::too_many_arguments)]
    pub fn submit_adaptive_with_slot<FS, FG, FP, FF>(
        &self,
        cached_slot: &mut Option<Arc<WriteSlot<T, P>>>,
        payload: T,
        sync: bool,
        disable_wal: bool,
        single_fn: FS,
        group_fn: FG,
        parallel_fn: FP,
        finalize_fn: FF,
    ) -> Result<()>
    where
        FS: FnOnce(T, bool, bool) -> Result<()>,
        FG: FnOnce(&[Arc<WriteSlot<T, P>>]) -> GroupPlan<P>,
        FP: FnOnce(&WriteSlot<T, P>, &P) -> Result<()>,
        FF: FnOnce(&P) -> Result<()>,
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
                return single_fn(payload, sync, disable_wal);
            }
        }

        let slot = WriteSlot::acquire_reusable(cached_slot, payload, sync, disable_wal);
        let res = self.submit_queued_slot(&slot, sync, group_fn, parallel_fn, finalize_fn);
        release_cached_slot_payload(slot, cached_slot);
        res
    }

    fn submit_queued_slot<FG, FP, FF>(
        &self,
        slot: &Arc<WriteSlot<T, P>>,
        sync: bool,
        group_fn: FG,
        parallel_fn: FP,
        finalize_fn: FF,
    ) -> Result<()>
    where
        FG: FnOnce(&[Arc<WriteSlot<T, P>>]) -> GroupPlan<P>,
        FP: FnOnce(&WriteSlot<T, P>, &P) -> Result<()>,
        FF: FnOnce(&P) -> Result<()>,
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
            let st = self.await_state(slot, MASK_LEADER_OR_WORK_OR_DONE, !sync);
            match st {
                STATE_DONE_OK => return Ok(()),
                STATE_DONE_ERR => return take_slot_result(slot, st),
                STATE_PARALLEL_WORK => {
                    return if let Some(dispatch) = slot.parallel_dispatch.lock().take() {
                        self.run_parallel_slot(slot, dispatch, parallel_fn, finalize_fn)
                    } else {
                        Err(Error::InvalidState("missing parallel task arg".into()))
                    };
                }
                STATE_ELECTED_LEADER => is_leader = true,
                _ => {}
            }
        }

        if is_leader {
            return self.execute_as_leader(parallel_fn, finalize_fn, group_fn);
        }

        self.await_done(slot, !sync)
    }

    fn execute_as_leader<FG, FP, FF>(
        &self,
        parallel_fn: FP,
        finalize_fn: FF,
        group_fn: FG,
    ) -> Result<()>
    where
        FG: FnOnce(&[Arc<WriteSlot<T, P>>]) -> GroupPlan<P>,
        FP: FnOnce(&WriteSlot<T, P>, &P) -> Result<()>,
        FF: FnOnce(&P) -> Result<()>,
    {
        let mut batch = self.drain_leader_batch();
        let mut lg = LeaderGuard::new(self);
        match group_fn(&batch) {
            GroupPlan::Parallel { shared } => {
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
                    for idx in 1..n {
                        *join.slots[idx].parallel_dispatch.lock() = Some(ParallelDispatch {
                            join: Arc::clone(&join),
                            slot_idx: idx,
                        });
                        set_slot_state(&join.slots[idx], STATE_PARALLEL_WORK);
                    }
                    return self.run_parallel_slot(
                        &leader_slot,
                        ParallelDispatch { join, slot_idx: 0 },
                        parallel_fn,
                        finalize_fn,
                    );
                }

                drop(join);
                let st = self.await_state(&leader_slot, MASK_WORK_OR_DONE, !leader_slot.sync);
                match st {
                    STATE_DONE_OK => Ok(()),
                    STATE_DONE_ERR => take_slot_result(&leader_slot, st),
                    STATE_PARALLEL_WORK => {
                        if let Some(dispatch) = leader_slot.parallel_dispatch.lock().take() {
                            self.run_parallel_slot(&leader_slot, dispatch, parallel_fn, finalize_fn)
                        } else {
                            Err(Error::InvalidState("missing parallel task arg".into()))
                        }
                    }
                    _ => self.await_done(&leader_slot, !leader_slot.sync),
                }
            }
            GroupPlan::SerialAll(outcome) => {
                drop(lg);
                let leader_res = match &outcome {
                    Ok(()) => {
                        for s in batch.iter().skip(1) {
                            Self::complete_slot_ok(s);
                        }
                        Ok(())
                    }
                    Err(e) => {
                        for s in batch.iter().skip(1) {
                            Self::complete_slot_err(s, e.clone_error());
                        }
                        Err(e.clone_error())
                    }
                };
                batch.clear();
                if let Some(mut g) = self.inner.try_lock()
                    && g.batch_buf.capacity() < batch.capacity()
                {
                    g.batch_buf = batch;
                }
                leader_res
            }
            GroupPlan::Serial(outcome) => {
                drop(lg);
                let mut results = normalize_group_outcome(&batch, outcome);
                for (s, res) in batch.iter().zip(results.iter_mut()).skip(1) {
                    let r = std::mem::replace(res, Ok(()));
                    match r {
                        Ok(()) => Self::complete_slot_ok(s),
                        Err(e) => Self::complete_slot_err(s, e),
                    }
                }
                batch.clear();
                if let Some(mut g) = self.inner.try_lock()
                    && g.batch_buf.capacity() < batch.capacity()
                {
                    g.batch_buf = batch;
                }
                results.into_iter().next().unwrap_or(Ok(()))
            }
        }
    }

    fn run_parallel_slot<FP, FF>(
        &self,
        slot: &WriteSlot<T, P>,
        dispatch: ParallelDispatch<T, P>,
        parallel_fn: FP,
        finalize_fn: FF,
    ) -> Result<()>
    where
        FP: FnOnce(&WriteSlot<T, P>, &P) -> Result<()>,
        FF: FnOnce(&P) -> Result<()>,
    {
        if let Err(e) = parallel_fn(slot, &dispatch.join.shared) {
            let mut g = dispatch.join.first_err.lock();
            if g.is_none() {
                *g = Some(e);
            }
        }
        slot.state.store(STATE_QUEUED, Ordering::Release);

        if dispatch.join.remaining.fetch_sub(1, Ordering::AcqRel) == 1 {
            let group_err = dispatch.join.first_err.lock().take();
            let final_res = match group_err {
                Some(e) => Err(e),
                None => finalize_fn(&dispatch.join.shared),
            };
            match &final_res {
                Ok(()) => {
                    for (idx, s) in dispatch.join.slots.iter().enumerate() {
                        if idx != dispatch.slot_idx {
                            Self::complete_slot_ok(s);
                        }
                    }
                }
                Err(e) => {
                    for (idx, s) in dispatch.join.slots.iter().enumerate() {
                        if idx != dispatch.slot_idx {
                            Self::complete_slot_err(s, e.clone_error());
                        }
                    }
                }
            }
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
                for idx in 0..next.slots.len() {
                    *next.slots[idx].parallel_dispatch.lock() = Some(ParallelDispatch {
                        join: Arc::clone(&next),
                        slot_idx: idx,
                    });
                    set_slot_state(&next.slots[idx], STATE_PARALLEL_WORK);
                }
            }
            drop(dispatch);
            return final_res;
        }

        self.await_done(slot, !slot.sync)
    }

    /// 独占屏障执行: 排空前序写组后独占成为 Leader 执行闭包.
    pub fn run_exclusive<R, F>(&self, f: F) -> Result<R>
    where
        F: FnOnce() -> Result<R>,
    {
        let slot = WriteSlot::new(None, false, true, true);

        let became_leader_immediately = {
            let mut guard = self.inner.lock();
            guard.queue.push_back(Arc::clone(&slot));
            if !guard.leader_active && guard.queue.len() == 1 {
                guard.leader_active = true;
                self.leader_active_hint.store(true, Ordering::Relaxed);
                guard.queue.pop_front();
                true
            } else {
                false
            }
        };

        if !became_leader_immediately {
            let _ = self.await_state(&slot, MASK_LEADER, true);
            let mut guard = self.inner.lock();
            if guard
                .queue
                .front()
                .is_some_and(|front| Arc::ptr_eq(front, &slot))
            {
                guard.queue.pop_front();
            }
        }

        let _leader_guard = LeaderGuard::new(self);
        self.wait_mem_stage_idle();
        f()
    }

    fn await_state(&self, slot: &WriteSlot<T, P>, goal_mask: u8, allow_yield: bool) -> u8 {
        let spin_iters = if allow_yield {
            MAX_SPIN_ITERS_FAST
        } else {
            MAX_SPIN_ITERS_SYNC
        };
        for _ in 0..spin_iters {
            let st = slot.state.load(Ordering::Acquire);
            if state_in_mask(st, goal_mask) {
                return st;
            }
            std::hint::spin_loop();
        }

        let mut st = slot.state.load(Ordering::Acquire);
        if state_in_mask(st, goal_mask) {
            return st;
        }

        let mut update_ctx = false;
        let mut would_spin_again = false;
        if allow_yield {
            let cnt = self.wait_counter.fetch_add(1, Ordering::Relaxed);
            update_ctx = (cnt & YIELD_SAMPLING_MASK) == 0;
            if update_ctx || self.yield_credit.load(Ordering::Relaxed) >= 0 {
                let spin_begin = Instant::now();
                let mut iter_begin = spin_begin;
                let mut slow_yields = 0usize;
                let mut yields = 0u32;
                loop {
                    std::thread::yield_now();
                    st = slot.state.load(Ordering::Acquire);
                    if state_in_mask(st, goal_mask) {
                        would_spin_again = true;
                        break;
                    }
                    yields = yields.wrapping_add(1);
                    if (yields & 3) == 0 {
                        let now = Instant::now();
                        if now.duration_since(spin_begin).as_micros() > u128::from(MAX_YIELD_US) {
                            break;
                        }
                        if now.duration_since(iter_begin).as_micros() >= u128::from(SLOW_YIELD_US) {
                            slow_yields += 1;
                            if slow_yields >= MAX_SLOW_YIELDS {
                                update_ctx = true;
                                break;
                            }
                        }
                        iter_begin = now;
                    }
                }
            }
        }

        if !state_in_mask(st, goal_mask) {
            st = blocking_await_state(slot, goal_mask);
        }

        if update_ctx {
            let v = self.yield_credit.load(Ordering::Relaxed);
            let delta = if would_spin_again { 131_072 } else { -131_072 };
            self.yield_credit
                .store(v - (v / 1024) + delta, Ordering::Relaxed);
        }
        st
    }

    fn drain_leader_batch(&self) -> Vec<Arc<WriteSlot<T, P>>> {
        let mut guard = self.inner.lock();
        if self.group_commit_batch_us > 0
            && guard.queue.len() == 1
            && guard.queue.front().is_some_and(|front| !front.exclusive)
        {
            let _ = self.batch_cv.wait_for(
                &mut guard,
                Duration::from_micros(self.group_commit_batch_us),
            );
        }
        let mut batch = std::mem::take(&mut guard.batch_buf);
        batch.clear();
        while let Some(front) = guard.queue.front() {
            if front.exclusive {
                break;
            }
            if let Some(slot) = guard.queue.pop_front() {
                batch.push(slot);
            }
        }
        batch
    }
}

#[inline]
fn state_in_mask(state: u8, mask: u8) -> bool {
    ((1u8 << state) & mask) != 0
}

#[inline]
fn set_slot_state<T, P>(slot: &WriteSlot<T, P>, new_state: u8) {
    let cur = slot.state.load(Ordering::Acquire);
    if cur != STATE_LOCKED_WAITING
        && slot
            .state
            .compare_exchange(cur, new_state, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    {
        return;
    }
    let _g = slot.wait_mu.lock();
    slot.state.store(new_state, Ordering::Release);
    slot.wait_cv.notify_one();
}

fn blocking_await_state<T, P>(slot: &WriteSlot<T, P>, goal_mask: u8) -> u8 {
    let mut g = slot.wait_mu.lock();
    loop {
        let cur = slot.state.load(Ordering::Acquire);
        if state_in_mask(cur, goal_mask) {
            return cur;
        }
        if cur != STATE_LOCKED_WAITING
            && let Err(actual) = slot.state.compare_exchange(
                cur,
                STATE_LOCKED_WAITING,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            && state_in_mask(actual, goal_mask)
        {
            return actual;
        }
        slot.wait_cv.wait(&mut g);
    }
}

fn release_cached_slot_payload<T, P>(
    slot: Arc<WriteSlot<T, P>>,
    cached_slot: &mut Option<Arc<WriteSlot<T, P>>>,
) {
    drop(slot);
    if let Some(slot_arc) = cached_slot.as_mut() {
        if let Some(s) = Arc::get_mut(slot_arc) {
            s.payload = None;
        } else {
            *cached_slot = None;
        }
    }
}

fn take_slot_result<T, P>(slot: &WriteSlot<T, P>, state: u8) -> Result<()> {
    match state {
        STATE_DONE_OK => Ok(()),
        STATE_DONE_ERR => Err(slot
            .err
            .lock()
            .take()
            .unwrap_or_else(|| Error::InvalidState("missing slot error".into()))),
        _ => Err(Error::InvalidState(
            "leader finished without slot result".into(),
        )),
    }
}

fn normalize_group_outcome<T, P>(
    batch: &[Arc<WriteSlot<T, P>>],
    outcome: Result<Vec<Result<()>>>,
) -> Vec<Result<()>> {
    match outcome {
        Ok(results) if results.len() == batch.len() => results,
        Ok(_) => batch
            .iter()
            .map(|_| Err(Error::InvalidState("mismatched batch result count".into())))
            .collect(),
        Err(e) => batch.iter().map(|_| Err(e.clone_error())).collect(),
    }
}

#[cfg(test)]
#[path = "write_thread_tests.rs"]
mod tests;

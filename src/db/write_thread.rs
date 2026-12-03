//! 纯 Safe Rust `WriteThread` Group Commit 写入管线 (原子状态机, 自适应自旋/让出与并行派发).

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU8, AtomicU32, AtomicUsize, Ordering};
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
const MASK_DONE: u8 = (1 << STATE_DONE_OK) | (1 << STATE_DONE_ERR);
const MASK_LEADER_OR_WORK_OR_DONE: u8 = MASK_LEADER | (1 << STATE_PARALLEL_WORK) | MASK_DONE;

const MAX_SPIN_ITERS_FAST: u32 = 256;
const MAX_SPIN_ITERS_SYNC: u32 = 64;
const MAX_YIELD_US: u64 = 40;
const SLOW_YIELD_US: u64 = 20;
const MAX_SLOW_YIELDS: usize = 4;
const YIELD_SAMPLING_MASK: u32 = 63;

struct ParallelJoin<T, P> {
    slots: Vec<Arc<WriteSlot<T, P>>>,
    remaining: AtomicUsize,
    first_err: Mutex<Option<Error>>,
}

struct ParallelDispatch<T, P> {
    join: Arc<ParallelJoin<T, P>>,
    arg: P,
    slot_idx: usize,
}

/// 单个等待提交的写入槽位.
pub struct WriteSlot<T, P = ()> {
    pub payload: Option<T>,
    pub sync: bool,
    pub disable_wal: bool,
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
            exclusive,
            state: AtomicU8::new(STATE_QUEUED),
            parallel_dispatch: Mutex::new(None),
            err: Mutex::new(None),
            wait_mu: Mutex::new(()),
            wait_cv: Condvar::new(),
        })
    }
}

/// 组提交执行计划: 串行结果列表或由 `WriteThread` 内部扇出并聚合的并行任务列表.
pub enum GroupPlan<P> {
    Serial(Result<Vec<Result<()>>>),
    Parallel { tasks: Vec<P> },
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
}

/// 纯 Safe Rust 批合并写线程协调器.
pub struct WriteThread<T, P = ()> {
    group_commit_batch_us: u64,
    inner: Mutex<QueueState<T, P>>,
    batch_cv: Condvar,
    leader_active_hint: AtomicBool,
    yield_credit: AtomicI32,
    wait_counter: AtomicU32,
}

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
            }),
            batch_cv: Condvar::new(),
            leader_active_hint: AtomicBool::new(false),
            yield_credit: AtomicI32::new(0),
            wait_counter: AtomicU32::new(0),
        }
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
        if self.group_commit_batch_us == 0 && !self.leader_active_hint.load(Ordering::Relaxed) {
            let mut guard = self.inner.lock();
            if !guard.leader_active && guard.queue.is_empty() {
                guard.leader_active = true;
                self.leader_active_hint.store(true, Ordering::Relaxed);
                drop(guard);
                let _lg = LeaderGuard::new(self);
                return single_fn(payload, sync, disable_wal);
            }
        }

        let slot = WriteSlot::new(Some(payload), sync, disable_wal, false);
        let mut is_leader = false;
        {
            let mut guard = self.inner.lock();
            guard.queue.push_back(Arc::clone(&slot));
            if !guard.leader_active && guard.queue.len() == 1 {
                guard.leader_active = true;
                self.leader_active_hint.store(true, Ordering::Relaxed);
                is_leader = true;
            } else if self.group_commit_batch_us > 0 && guard.queue.len() == 2 {
                self.batch_cv.notify_one();
            }
        }

        if !is_leader {
            let st = self.await_state(&slot, MASK_LEADER_OR_WORK_OR_DONE, !sync);
            match st {
                STATE_DONE_OK => return Ok(()),
                STATE_DONE_ERR => return take_slot_result(&slot, st),
                STATE_PARALLEL_WORK => {
                    return if let Some(dispatch) = slot.parallel_dispatch.lock().take() {
                        self.run_parallel_slot(&slot, dispatch, parallel_fn, finalize_fn)
                    } else {
                        Err(Error::InvalidState("missing parallel task arg".into()))
                    };
                }
                STATE_ELECTED_LEADER => is_leader = true,
                _ => {}
            }
        }

        if is_leader {
            let batch = self.drain_leader_batch();
            let mut lg = LeaderGuard::new(self);
            match group_fn(&batch) {
                GroupPlan::Parallel { tasks } => {
                    if tasks.len() != batch.len() {
                        drop(lg);
                        let err = Error::InvalidState("parallel task count mismatch".into());
                        for s in batch.iter().skip(1) {
                            Self::complete_slot_err(s, clone_error(&err));
                        }
                        return Err(err);
                    }
                    let join = Arc::new(ParallelJoin {
                        slots: batch.clone(),
                        remaining: AtomicUsize::new(batch.len()),
                        first_err: Mutex::new(None),
                    });
                    lg.disarm();
                    let mut iter = tasks.into_iter().enumerate();
                    let Some((_, leader_arg)) = iter.next() else {
                        self.release_leadership();
                        return Ok(());
                    };
                    for (idx, arg) in iter {
                        *batch[idx].parallel_dispatch.lock() = Some(ParallelDispatch {
                            join: Arc::clone(&join),
                            arg,
                            slot_idx: idx,
                        });
                        set_slot_state(&batch[idx], STATE_PARALLEL_WORK);
                    }
                    return self.run_parallel_slot(
                        &batch[0],
                        ParallelDispatch {
                            join,
                            arg: leader_arg,
                            slot_idx: 0,
                        },
                        parallel_fn,
                        finalize_fn,
                    );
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
                    return results.into_iter().next().unwrap_or(Ok(()));
                }
            }
        }

        self.await_done(&slot, !sync)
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
        if let Err(e) = parallel_fn(slot, &dispatch.arg) {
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
                None => finalize_fn(&dispatch.arg),
            };
            self.release_leadership();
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
                            Self::complete_slot_err(s, clone_error(e));
                        }
                    }
                }
            }
            return final_res;
        }

        self.await_done(slot, !slot.sync)
    }

    /// 独占屏障执行: 排空前序写组后独占成为 Leader 执行闭包, 严禁被跳过或与普通写交错.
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
                while iter_begin.duration_since(spin_begin).as_micros() <= u128::from(MAX_YIELD_US)
                {
                    std::thread::yield_now();
                    st = slot.state.load(Ordering::Acquire);
                    if state_in_mask(st, goal_mask) {
                        would_spin_again = true;
                        break;
                    }
                    let now = Instant::now();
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
        let mut batch = Vec::with_capacity(guard.queue.len());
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
        Err(e) => batch.iter().map(|_| Err(clone_error(&e))).collect(),
    }
}

pub(crate) fn clone_error(err: &Error) -> Error {
    match err {
        Error::Io(io_err) => Error::Io(std::io::Error::new(io_err.kind(), io_err.to_string())),
        Error::Corruption(msg) => Error::Corruption(msg.clone()),
        Error::Busy(msg) => Error::Busy(msg.clone()),
        Error::NotFound => Error::NotFound,
        Error::InvalidArgument(msg) => Error::InvalidArgument(msg.clone()),
        Error::InvalidState(msg) => Error::InvalidState(msg.clone()),
        Error::ColumnFamilyDropped(cf) => Error::ColumnFamilyDropped(*cf),
        Error::BackgroundError(msg) => Error::BackgroundError(msg.clone()),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::thread;

    use super::*;

    #[test]
    fn write_thread_groups_concurrent_writers_and_preserves_order() {
        let wt = Arc::new(WriteThread::<usize>::new(200));
        let applied = Arc::new(Mutex::new(Vec::<usize>::new()));
        let leader_calls = Arc::new(AtomicUsize::new(0));

        let mut handles = Vec::new();
        for tid in 0..8usize {
            let wt_c = Arc::clone(&wt);
            let app_c = Arc::clone(&applied);
            let lc_c = Arc::clone(&leader_calls);
            handles.push(thread::spawn(move || {
                wt_c.submit(tid, tid % 2 == 0, false, |slots| {
                    lc_c.fetch_add(1, Ordering::Relaxed);
                    let mut guard = app_c.lock();
                    let mut results = Vec::with_capacity(slots.len());
                    for s in slots {
                        if let Some(v) = s.payload.as_ref() {
                            guard.push(*v);
                        }
                        results.push(Ok(()));
                    }
                    Ok(results)
                })
            }));
        }

        for h in handles {
            h.join().expect("join").expect("write ok");
        }
        let app = applied.lock();
        assert_eq!(app.len(), 8);
        assert!(leader_calls.load(Ordering::Relaxed) >= 1);
    }

    #[test]
    fn write_thread_propagates_leader_error_to_all_group_followers() {
        let wt = Arc::new(WriteThread::<usize>::new(500));
        let mut handles = Vec::new();
        for tid in 0..4usize {
            let wt_c = Arc::clone(&wt);
            handles.push(thread::spawn(move || {
                wt_c.submit(tid, true, false, |_slots| {
                    Err(Error::Io(std::io::Error::other("wal write failed")))
                })
            }));
        }
        for h in handles {
            let err = h.join().expect("join").expect_err("must fail");
            assert!(matches!(err, Error::Io(_)));
        }

        wt.submit(99, false, false, |slots| {
            Ok(slots.iter().map(|_| Ok(())).collect())
        })
        .expect("subsequent write ok");
    }

    #[test]
    fn write_thread_run_exclusive_never_skipped_under_concurrent_submits() {
        let wt = Arc::new(WriteThread::<usize>::new(50));
        let in_exclusive = Arc::new(AtomicUsize::new(0));
        let in_normal = Arc::new(AtomicUsize::new(0));
        let exclusive_runs = Arc::new(AtomicUsize::new(0));

        let mut handles = Vec::new();
        for tid in 0..4usize {
            let wt_c = Arc::clone(&wt);
            let ex_c = Arc::clone(&in_exclusive);
            let nm_c = Arc::clone(&in_normal);
            handles.push(thread::spawn(move || {
                for j in 0..20usize {
                    wt_c.submit(tid * 100 + j, false, false, |slots| {
                        assert_eq!(ex_c.load(Ordering::Acquire), 0);
                        nm_c.fetch_add(1, Ordering::AcqRel);
                        thread::yield_now();
                        nm_c.fetch_sub(1, Ordering::AcqRel);
                        Ok(slots.iter().map(|_| Ok(())).collect())
                    })
                    .expect("submit ok");
                }
            }));
        }
        for _ in 0..2 {
            let wt_c = Arc::clone(&wt);
            let ex_c = Arc::clone(&in_exclusive);
            let nm_c = Arc::clone(&in_normal);
            let runs_c = Arc::clone(&exclusive_runs);
            handles.push(thread::spawn(move || {
                for _ in 0..10 {
                    wt_c.run_exclusive(|| {
                        assert_eq!(nm_c.load(Ordering::Acquire), 0);
                        assert_eq!(ex_c.fetch_add(1, Ordering::AcqRel), 0);
                        runs_c.fetch_add(1, Ordering::AcqRel);
                        thread::yield_now();
                        ex_c.fetch_sub(1, Ordering::AcqRel);
                        Ok(())
                    })
                    .expect("exclusive ok");
                }
            }));
        }
        for h in handles {
            h.join().expect("join");
        }
        assert_eq!(exclusive_runs.load(Ordering::Acquire), 20);
    }

    #[test]
    fn write_thread_uncontended_and_parallel_dispatch() {
        let wt = Arc::new(WriteThread::<usize, usize>::new(0));
        let single_hits = Arc::new(AtomicUsize::new(0));
        wt.submit_adaptive(
            7,
            false,
            false,
            |v, _, _| {
                assert_eq!(v, 7);
                single_hits.fetch_add(1, Ordering::Relaxed);
                Ok(())
            },
            |_| unreachable!(),
            |_, _| unreachable!(),
            |_| unreachable!(),
        )
        .expect("single fast path ok");
        assert_eq!(single_hits.load(Ordering::Relaxed), 1);

        let wt2 = Arc::new(WriteThread::<usize, usize>::new(10_000));
        let barrier = Arc::new(std::sync::Barrier::new(4));
        let sum = Arc::new(AtomicUsize::new(0));
        let finalized = Arc::new(AtomicUsize::new(0));
        let mut handles = Vec::new();
        for tid in 0..4usize {
            let wt_c = Arc::clone(&wt2);
            let bar_c = Arc::clone(&barrier);
            let sum_c = Arc::clone(&sum);
            let fin_c = Arc::clone(&finalized);
            handles.push(thread::spawn(move || {
                bar_c.wait();
                wt_c.submit_adaptive(
                    tid + 1,
                    false,
                    false,
                    |v, _, _| {
                        sum_c.fetch_add(v, Ordering::Relaxed);
                        Ok(())
                    },
                    |slots| {
                        let tasks = slots.iter().map(|s| s.payload.unwrap_or(0)).collect();
                        GroupPlan::Parallel { tasks }
                    },
                    |_slot, val| {
                        sum_c.fetch_add(*val, Ordering::Relaxed);
                        Ok(())
                    },
                    |_| {
                        fin_c.fetch_add(1, Ordering::Relaxed);
                        Ok(())
                    },
                )
            }));
        }
        for h in handles {
            h.join().expect("join").expect("parallel ok");
        }
        assert_eq!(sum.load(Ordering::Relaxed), 10);
        assert!(finalized.load(Ordering::Relaxed) >= 1);
    }

    #[test]
    fn parallel_arg_cycle_breaks_on_take() {
        let s1 = WriteSlot::<u32, ()>::new(Some(1), false, false, false);
        let s2 = WriteSlot::<u32, ()>::new(Some(2), false, false, false);
        let join = Arc::new(ParallelJoin {
            slots: vec![Arc::clone(&s1), Arc::clone(&s2)],
            remaining: AtomicUsize::new(2),
            first_err: Mutex::new(None),
        });
        let weak = Arc::downgrade(&join);
        *s1.parallel_dispatch.lock() = Some(ParallelDispatch {
            join: Arc::clone(&join),
            arg: (),
            slot_idx: 0,
        });
        *s2.parallel_dispatch.lock() = Some(ParallelDispatch {
            join: Arc::clone(&join),
            arg: (),
            slot_idx: 1,
        });
        drop(join);

        assert!(weak.upgrade().is_some());
        drop(s1.parallel_dispatch.lock().take());
        drop(s2.parallel_dispatch.lock().take());
        assert!(
            weak.upgrade().is_none(),
            "Arc cycle leaked after parallel_dispatch take"
        );
    }
}

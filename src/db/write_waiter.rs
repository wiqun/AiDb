//! 写入槽位状态机 (`WriteSlot`), 自适应等待器 (`SlotWaiter`) 与并行扇出汇合 (`ParallelJoin`).

use std::sync::Arc;
use std::sync::atomic::{AtomicI32, AtomicU8, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::time::Instant;

use parking_lot::{Condvar, Mutex};

use crate::common::{Error, Result};

pub(super) const STATE_QUEUED: u8 = 0;
pub(super) const STATE_LOCKED_WAITING: u8 = 1;
pub(super) const STATE_ELECTED_LEADER: u8 = 2;
pub(super) const STATE_PARALLEL_WORK: u8 = 3;
pub(super) const STATE_DONE_OK: u8 = 4;
pub(super) const STATE_DONE_ERR: u8 = 5;

pub(super) const MASK_LEADER: u8 = 1 << STATE_ELECTED_LEADER;
pub(super) const MASK_DONE: u8 = (1 << STATE_DONE_OK) | (1 << STATE_DONE_ERR);
pub(super) const MASK_WORK_OR_DONE: u8 = (1 << STATE_PARALLEL_WORK) | MASK_DONE;
pub(super) const MASK_LEADER_OR_WORK_OR_DONE: u8 = MASK_LEADER | MASK_WORK_OR_DONE;

const MAX_SPIN_ITERS_FAST: u32 = 256;
const MAX_SPIN_ITERS_SYNC: u32 = 64;
const MAX_YIELD_US: u64 = 40;
const SLOW_YIELD_US: u64 = 20;
const MAX_SLOW_YIELDS: usize = 4;
const YIELD_SAMPLING_MASK: u32 = 63;

pub(super) struct ParallelJoin<T, P> {
    pub slots: Vec<Arc<WriteSlot<T, P>>>,
    pub shared: P,
    pub remaining: AtomicUsize,
    pub first_err: Mutex<Option<Error>>,
}

impl<T, P> ParallelJoin<T, P> {
    pub(super) fn dispatch_slots(self: &Arc<Self>, start_idx: usize) {
        for idx in start_idx..self.slots.len() {
            self.slots[idx].set_parallel_dispatch(ParallelDispatch {
                join: Arc::clone(self),
                slot_idx: idx,
            });
            self.slots[idx].set_state(STATE_PARALLEL_WORK);
        }
    }

    pub(super) fn wake_other_slots(&self, my_slot_idx: usize, res: &Result<()>) {
        match res {
            Ok(()) => {
                for (idx, s) in self.slots.iter().enumerate() {
                    if idx != my_slot_idx {
                        s.complete_ok();
                    }
                }
            }
            Err(e) => {
                for (idx, s) in self.slots.iter().enumerate() {
                    if idx != my_slot_idx {
                        s.complete_err(e.clone_error());
                    }
                }
            }
        }
    }
}

pub(super) struct ParallelDispatch<T, P> {
    pub join: Arc<ParallelJoin<T, P>>,
    pub slot_idx: usize,
}

/// 单个等待提交的写入槽位 (协调状态字段私有, 仅暴露窄访问器).
pub(crate) struct WriteSlot<T, P = ()> {
    payload: Option<T>,
    sync: bool,
    disable_wal: bool,
    parallel_seq: AtomicU64,
    exclusive: bool,
    state: AtomicU8,
    parallel_dispatch: Mutex<Option<ParallelDispatch<T, P>>>,
    err: Mutex<Option<Error>>,
    wait_mu: Mutex<()>,
    wait_cv: Condvar,
}

impl<T, P> WriteSlot<T, P> {
    #[inline]
    pub(crate) fn payload(&self) -> Option<&T> {
        self.payload.as_ref()
    }

    #[inline]
    pub(crate) fn sync(&self) -> bool {
        self.sync
    }

    #[inline]
    pub(crate) fn disable_wal(&self) -> bool {
        self.disable_wal
    }

    #[inline]
    pub(crate) fn parallel_seq(&self) -> u64 {
        self.parallel_seq.load(Ordering::Relaxed)
    }

    #[inline]
    pub(crate) fn set_parallel_seq(&self, seq: u64) {
        self.parallel_seq.store(seq, Ordering::Relaxed);
    }

    #[inline]
    pub(super) fn is_exclusive(&self) -> bool {
        self.exclusive
    }

    pub(super) fn new(
        payload: Option<T>,
        sync: bool,
        disable_wal: bool,
        exclusive: bool,
    ) -> Arc<Self> {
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

    pub(super) fn acquire_reusable(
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

    #[inline]
    pub(super) fn reset_to_queued(&self) {
        self.state.store(STATE_QUEUED, Ordering::Release);
    }

    #[inline]
    pub(super) fn complete_ok(&self) {
        self.set_state(STATE_DONE_OK);
    }

    pub(super) fn complete_err(&self, err: Error) {
        *self.err.lock() = Some(err);
        self.set_state(STATE_DONE_ERR);
    }

    #[inline]
    pub(super) fn set_parallel_dispatch(&self, dispatch: ParallelDispatch<T, P>) {
        *self.parallel_dispatch.lock() = Some(dispatch);
    }

    #[inline]
    pub(super) fn take_parallel_dispatch(&self) -> Option<ParallelDispatch<T, P>> {
        self.parallel_dispatch.lock().take()
    }

    #[inline]
    pub(super) fn set_state(&self, new_state: u8) {
        let cur = self.state.load(Ordering::Acquire);
        if cur != STATE_LOCKED_WAITING
            && self
                .state
                .compare_exchange(cur, new_state, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
        {
            return;
        }
        let _g = self.wait_mu.lock();
        self.state.store(new_state, Ordering::Release);
        self.wait_cv.notify_one();
    }

    pub(super) fn take_result(&self, state: u8) -> Result<()> {
        match state {
            STATE_DONE_OK => Ok(()),
            STATE_DONE_ERR => Err(self
                .err
                .lock()
                .take()
                .unwrap_or_else(|| Error::InvalidState("missing slot error".into()))),
            _ => Err(Error::InvalidState(
                "leader finished without slot result".into(),
            )),
        }
    }
}

/// 三阶段自适应等待器 (用户态自旋 -> 采样让出 -> 条件变量阻塞).
pub(super) struct SlotWaiter {
    yield_credit: AtomicI32,
    wait_counter: AtomicU32,
}

impl SlotWaiter {
    pub(super) fn new() -> Self {
        Self {
            yield_credit: AtomicI32::new(0),
            wait_counter: AtomicU32::new(0),
        }
    }

    #[inline]
    pub(super) fn await_done<T, P>(&self, slot: &WriteSlot<T, P>, allow_yield: bool) -> Result<()> {
        let st = self.await_state(slot, MASK_DONE, allow_yield);
        slot.take_result(st)
    }

    pub(super) fn await_state<T, P>(
        &self,
        slot: &WriteSlot<T, P>,
        goal_mask: u8,
        allow_yield: bool,
    ) -> u8 {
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
}

#[inline]
fn state_in_mask(state: u8, mask: u8) -> bool {
    ((1u8 << state) & mask) != 0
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

pub(super) fn release_cached_slot_payload<T, P>(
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

/// 串行 Stage 2 应用结果.
pub(crate) enum SerialOutcome {
    All(Result<()>),
    Each(Result<Vec<Result<()>>>),
}

pub(super) fn wake_serial_batch<T, P>(
    batch: &[Arc<WriteSlot<T, P>>],
    outcome: SerialOutcome,
) -> Result<()> {
    match outcome {
        SerialOutcome::All(Ok(())) => {
            for s in batch.iter().skip(1) {
                s.complete_ok();
            }
            Ok(())
        }
        SerialOutcome::All(Err(e)) => {
            for s in batch.iter().skip(1) {
                s.complete_err(e.clone_error());
            }
            Err(e)
        }
        SerialOutcome::Each(res) => {
            let mut results = match res {
                Ok(r) if r.len() == batch.len() => r,
                Ok(_) => batch
                    .iter()
                    .map(|_| Err(Error::InvalidState("mismatched batch result count".into())))
                    .collect(),
                Err(e) => batch.iter().map(|_| Err(e.clone_error())).collect(),
            };
            for (s, r) in batch.iter().zip(results.iter_mut()).skip(1) {
                match std::mem::replace(r, Ok(())) {
                    Ok(()) => s.complete_ok(),
                    Err(e) => s.complete_err(e),
                }
            }
            results.into_iter().next().unwrap_or(Ok(()))
        }
    }
}

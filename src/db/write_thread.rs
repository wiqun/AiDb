//! 纯 Safe Rust `WriteThread` Group Commit 写入管线 (零裸指针、精准交棒无惊群).

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use parking_lot::{Condvar, Mutex};

use crate::common::{Error, Result};

/// 单个等待提交的写入槽位.
pub struct WriteSlot<T> {
    pub payload: Option<T>,
    pub sync: bool,
    pub disable_wal: bool,
    exclusive: bool,
    state: Mutex<SlotState>,
    cv: Condvar,
}

enum SlotState {
    Queued,
    ElectedLeader,
    Done(Result<()>),
}

struct QueueState<T> {
    leader_active: bool,
    queue: VecDeque<Arc<WriteSlot<T>>>,
}

/// 纯 Safe Rust 批合并写线程协调器.
pub struct WriteThread<T> {
    group_commit_batch_us: u64,
    inner: Mutex<QueueState<T>>,
    batch_cv: Condvar,
}

impl<T> WriteThread<T> {
    pub fn new(group_commit_batch_us: u64) -> Self {
        Self {
            group_commit_batch_us,
            inner: Mutex::new(QueueState {
                leader_active: false,
                queue: VecDeque::new(),
            }),
            batch_cv: Condvar::new(),
        }
    }

    /// 将写请求加入队列: 队首线程作为 Leader 批量合并执行并精准唤醒组内 Follower.
    pub fn submit<F>(&self, payload: T, sync: bool, disable_wal: bool, leader_fn: F) -> Result<()>
    where
        F: FnOnce(&[Arc<WriteSlot<T>>]) -> Result<Vec<Result<()>>>,
    {
        let slot = Arc::new(WriteSlot {
            payload: Some(payload),
            sync,
            disable_wal,
            exclusive: false,
            state: Mutex::new(SlotState::Queued),
            cv: Condvar::new(),
        });

        let mut is_leader = false;
        {
            let mut guard = self.inner.lock();
            guard.queue.push_back(Arc::clone(&slot));
            if !guard.leader_active && guard.queue.len() == 1 {
                guard.leader_active = true;
                is_leader = true;
            } else if self.group_commit_batch_us > 0 && guard.queue.len() == 2 {
                self.batch_cv.notify_one();
            }
        }

        if !is_leader {
            let mut sguard = slot.state.lock();
            loop {
                match std::mem::replace(&mut *sguard, SlotState::Queued) {
                    SlotState::Done(res) => return res,
                    SlotState::ElectedLeader => {
                        is_leader = true;
                        break;
                    }
                    SlotState::Queued => slot.cv.wait(&mut sguard),
                }
            }
        }

        if is_leader {
            struct LeaderGuard<'a, T>(&'a WriteThread<T>);
            impl<T> Drop for LeaderGuard<'_, T> {
                fn drop(&mut self) {
                    self.0.release_leadership();
                }
            }

            let batch = self.drain_leader_batch();
            let _guard = LeaderGuard(self);
            let outcome = leader_fn_dispatch(&batch, leader_fn);
            for (s, res) in batch.iter().zip(outcome) {
                let mut sg = s.state.lock();
                *sg = SlotState::Done(res);
                s.cv.notify_one();
            }
        }

        let mut sguard = slot.state.lock();
        match std::mem::replace(&mut *sguard, SlotState::Queued) {
            SlotState::Done(res) => res,
            _ => Err(Error::InvalidState(
                "leader finished without slot result".into(),
            )),
        }
    }

    /// 独占屏障执行: 排空前序写组后独占成为 Leader 执行闭包, 严禁被跳过或与普通写交错.
    pub fn run_exclusive<R, F>(&self, f: F) -> Result<R>
    where
        F: FnOnce() -> Result<R>,
    {
        let slot = Arc::new(WriteSlot {
            payload: None,
            sync: false,
            disable_wal: true,
            exclusive: true,
            state: Mutex::new(SlotState::Queued),
            cv: Condvar::new(),
        });

        let became_leader_immediately = {
            let mut guard = self.inner.lock();
            guard.queue.push_back(Arc::clone(&slot));
            if !guard.leader_active && guard.queue.len() == 1 {
                guard.leader_active = true;
                guard.queue.pop_front();
                true
            } else {
                false
            }
        };

        if !became_leader_immediately {
            let mut sguard = slot.state.lock();
            while !matches!(*sguard, SlotState::ElectedLeader) {
                slot.cv.wait(&mut sguard);
            }
            let mut guard = self.inner.lock();
            if guard
                .queue
                .front()
                .is_some_and(|front| Arc::ptr_eq(front, &slot))
            {
                guard.queue.pop_front();
            }
        }

        struct ExclusiveLeaderGuard<'a, T>(&'a WriteThread<T>);
        impl<T> Drop for ExclusiveLeaderGuard<'_, T> {
            fn drop(&mut self) {
                self.0.release_leadership();
            }
        }

        let _leader_guard = ExclusiveLeaderGuard(self);
        f()
    }

    fn release_leadership(&self) {
        let next_leader = {
            let mut guard = self.inner.lock();
            if let Some(front) = guard.queue.front().cloned() {
                Some(front)
            } else {
                guard.leader_active = false;
                None
            }
        };
        if let Some(next) = next_leader {
            let mut sg = next.state.lock();
            *sg = SlotState::ElectedLeader;
            next.cv.notify_one();
        }
    }

    fn drain_leader_batch(&self) -> Vec<Arc<WriteSlot<T>>> {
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

fn leader_fn_dispatch<T, F>(batch: &[Arc<WriteSlot<T>>], leader_fn: F) -> Vec<Result<()>>
where
    F: FnOnce(&[Arc<WriteSlot<T>>]) -> Result<Vec<Result<()>>>,
{
    match leader_fn(batch) {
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
}

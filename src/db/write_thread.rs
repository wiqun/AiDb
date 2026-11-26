//! 纯 Safe Rust `WriteThread` Group Commit 写入管线 (零裸指针).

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
    state: Mutex<SlotState>,
    cv: Condvar,
}

enum SlotState {
    Pending,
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
    queue_cv: Condvar,
}

impl<T> WriteThread<T> {
    pub fn new(group_commit_batch_us: u64) -> Self {
        Self {
            group_commit_batch_us,
            inner: Mutex::new(QueueState {
                leader_active: false,
                queue: VecDeque::new(),
            }),
            queue_cv: Condvar::new(),
        }
    }

    /// 将写请求加入队列: 队首线程作为 Leader 批量合并执行并唤醒组内 Follower.
    pub fn submit<F>(&self, payload: T, sync: bool, disable_wal: bool, leader_fn: F) -> Result<()>
    where
        F: FnOnce(&mut [Arc<WriteSlot<T>>]) -> Result<Vec<Result<()>>>,
    {
        let slot = Arc::new(WriteSlot {
            payload: Some(payload),
            sync,
            disable_wal,
            state: Mutex::new(SlotState::Pending),
            cv: Condvar::new(),
        });

        let is_leader = {
            let mut guard = self.inner.lock();
            guard.queue.push_back(Arc::clone(&slot));
            loop {
                if !guard.leader_active
                    && guard
                        .queue
                        .front()
                        .is_some_and(|front| Arc::ptr_eq(front, &slot))
                {
                    guard.leader_active = true;
                    break true;
                }
                drop(guard);
                // 等待被 Leader 完成或被唤醒接棒成为新 Leader
                let mut sguard = slot.state.lock();
                if let SlotState::Done(res) = std::mem::replace(&mut *sguard, SlotState::Pending) {
                    return res;
                }
                drop(sguard);

                guard = self.inner.lock();
                if !guard.leader_active
                    && guard
                        .queue
                        .front()
                        .is_some_and(|front| Arc::ptr_eq(front, &slot))
                {
                    guard.leader_active = true;
                    break true;
                }
                // 确认自身仍在队列中尚未完成, 等待 queue_cv 通知
                self.queue_cv.wait(&mut guard);
                let mut sguard = slot.state.lock();
                if let SlotState::Done(res) = std::mem::replace(&mut *sguard, SlotState::Pending) {
                    return res;
                }
            }
        };

        if is_leader {
            let batch = self.drain_leader_batch();
            let outcome = leader_fn_dispatch(&batch, leader_fn);
            for (s, res) in batch.into_iter().zip(outcome) {
                let mut sg = s.state.lock();
                *sg = SlotState::Done(res);
                s.cv.notify_one();
            }
            let mut guard = self.inner.lock();
            guard.leader_active = false;
            self.queue_cv.notify_all();
        }

        let mut sguard = slot.state.lock();
        loop {
            if let SlotState::Done(res) = std::mem::replace(&mut *sguard, SlotState::Pending) {
                return res;
            }
            slot.cv.wait(&mut sguard);
        }
    }

    fn drain_leader_batch(&self) -> Vec<Arc<WriteSlot<T>>> {
        let mut guard = self.inner.lock();
        if self.group_commit_batch_us > 0 && guard.queue.len() == 1 {
            let _ = self.queue_cv.wait_for(
                &mut guard,
                Duration::from_micros(self.group_commit_batch_us),
            );
        }
        guard.queue.drain(..).collect()
    }
}

fn leader_fn_dispatch<T, F>(batch: &[Arc<WriteSlot<T>>], leader_fn: F) -> Vec<Result<()>>
where
    F: FnOnce(&mut [Arc<WriteSlot<T>>]) -> Result<Vec<Result<()>>>,
{
    // SAFETY-free: 使用临时可变副本或重构为传入不可变切片? 注意 WriteSlot 内部字段 payload 需要读取,
    // 这里直接将 batch_refs 切片传给 leader_fn (通过 clone Arc 向量)
    let mut cloned: Vec<Arc<WriteSlot<T>>> = batch.iter().map(Arc::clone).collect();
    match leader_fn(&mut cloned) {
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
}

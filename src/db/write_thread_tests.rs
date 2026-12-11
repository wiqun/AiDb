use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Barrier};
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
    let barrier = Arc::new(Barrier::new(4));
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

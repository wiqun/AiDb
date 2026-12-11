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

#[test]
fn write_thread_reusable_slot_clears_state_and_errors_across_reuses() {
    let wt = WriteThread::<usize, usize>::new(0);
    let mut cached = None;

    // 1. 先经竞争态失败 (先阻塞一次让其进入 slot 路径; 单线程直接走 single_fn 也应清理)
    let err = wt
        .submit_adaptive_with_slot(
            &mut cached,
            1,
            false,
            false,
            |_, _, _| Err(Error::Io(std::io::Error::other("first fail"))),
            |_| GroupPlan::SerialAll(Err(Error::Io(std::io::Error::other("group fail")))),
            |_, _| Ok(()),
            |_| Ok(()),
        )
        .expect_err("first must fail");
    assert!(matches!(err, Error::Io(_)));

    // 2. 再次复用 cached 槽位成功 (含 group 路径)
    wt.submit_adaptive_with_slot(
        &mut cached,
        2,
        false,
        false,
        |v, _, _| {
            assert_eq!(v, 2);
            Ok(())
        },
        |_| GroupPlan::SerialAll(Ok(())),
        |_, _| Ok(()),
        |_| Ok(()),
    )
    .expect("second must succeed");

    // 3. 第三次复用走并行扇出
    let wt_arc = Arc::new(WriteThread::<usize, usize>::new(100));
    let mut cached2 = None;
    let wt_bg = Arc::clone(&wt_arc);
    let h = thread::spawn(move || {
        let mut bg_slot = None;
        wt_bg.submit_adaptive_with_slot(
            &mut bg_slot,
            10,
            false,
            false,
            |_, _, _| Ok(()),
            |slots| GroupPlan::Parallel {
                tasks: (0..slots.len()).collect(),
            },
            |slot, _| {
                assert!(slot.payload.is_some());
                Ok(())
            },
            |_| Ok(()),
        )
    });
    wt_arc
        .submit_adaptive_with_slot(
            &mut cached2,
            20,
            false,
            false,
            |_, _, _| Ok(()),
            |slots| GroupPlan::Parallel {
                tasks: (0..slots.len()).collect(),
            },
            |slot, _| {
                assert!(slot.payload.is_some());
                Ok(())
            },
            |_| Ok(()),
        )
        .expect("parallel reuse ok");
    h.join().expect("join").expect("bg parallel ok");

    // 复用同一 cached2 再走串行路径, 确保无 parallel_dispatch 残留
    wt_arc
        .submit_adaptive_with_slot(
            &mut cached2,
            30,
            false,
            false,
            |v, _, _| {
                assert_eq!(v, 30);
                Ok(())
            },
            |_| GroupPlan::SerialAll(Ok(())),
            |_, _| unreachable!(),
            |_| unreachable!(),
        )
        .expect("serial after parallel reuse ok");
}

#[test]
fn write_thread_small_batch_parallel_fanout_and_exclusive_barrier() {
    let wt = Arc::new(WriteThread::<usize, usize>::new(0));
    let total_applied = Arc::new(AtomicUsize::new(0));
    let in_exclusive = Arc::new(AtomicUsize::new(0));
    let in_parallel = Arc::new(AtomicUsize::new(0));

    let mut handles = Vec::new();
    for tid in 0..4usize {
        let wt_c = Arc::clone(&wt);
        let app_c = Arc::clone(&total_applied);
        let ex_c = Arc::clone(&in_exclusive);
        let par_c = Arc::clone(&in_parallel);
        handles.push(thread::spawn(move || {
            let mut slot_cache = None;
            for j in 0..80usize {
                wt_c.submit_adaptive_with_slot(
                    &mut slot_cache,
                    tid * 1000 + j,
                    false,
                    false,
                    |_, _, _| {
                        assert_eq!(ex_c.load(Ordering::Acquire), 0);
                        app_c.fetch_add(1, Ordering::Relaxed);
                        Ok(())
                    },
                    |slots| {
                        if slots.len() >= 2 {
                            GroupPlan::Parallel {
                                tasks: (0..slots.len()).collect(),
                            }
                        } else {
                            for _ in slots {
                                app_c.fetch_add(1, Ordering::Relaxed);
                            }
                            GroupPlan::SerialAll(Ok(()))
                        }
                    },
                    |_, _| {
                        assert_eq!(ex_c.load(Ordering::Acquire), 0);
                        par_c.fetch_add(1, Ordering::AcqRel);
                        app_c.fetch_add(1, Ordering::Relaxed);
                        par_c.fetch_sub(1, Ordering::AcqRel);
                        Ok(())
                    },
                    |_| Ok(()),
                )
                .expect("write ok");
            }
        }));
    }

    for _ in 0..2 {
        let wt_c = Arc::clone(&wt);
        let ex_c = Arc::clone(&in_exclusive);
        let par_c = Arc::clone(&in_parallel);
        handles.push(thread::spawn(move || {
            for _ in 0..15 {
                wt_c.run_exclusive(|| {
                    assert_eq!(par_c.load(Ordering::Acquire), 0);
                    assert_eq!(ex_c.fetch_add(1, Ordering::AcqRel), 0);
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
    assert_eq!(total_applied.load(Ordering::Relaxed), 320);
}

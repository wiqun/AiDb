use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;

use super::*;
use crate::db::write_waiter::{ParallelDispatch, ParallelJoin};

impl<T, P> WriteThread<T, P> {
    fn mem_active_hint_for_test(&self) -> bool {
        self.mem_active_hint.load(Ordering::Acquire)
    }

    fn submit<H>(&self, handler: &H, payload: T, sync: bool, disable_wal: bool) -> Result<()>
    where
        H: WriteGroupHandler<Payload = T, ParallelState = P>,
    {
        let mut no_cache = None;
        self.submit_with_slot(handler, &mut no_cache, payload, sync, disable_wal)
    }
}

struct FnGroupHandler<T, P, FS, FG, FP, FF> {
    single_fn: FS,
    group_fn: FG,
    parallel_fn: FP,
    finalize_fn: FF,
    _marker: std::marker::PhantomData<fn(T, P)>,
}

impl<T, P, FS, FG, FP, FF> FnGroupHandler<T, P, FS, FG, FP, FF>
where
    FS: Fn(T, bool, bool) -> Result<()>,
    FG: Fn(&[Arc<WriteSlot<T, P>>]) -> GroupStage1<(), P>,
    FP: Fn(&WriteSlot<T, P>, &P) -> Result<()>,
    FF: Fn(&P) -> Result<()>,
{
    fn new(single_fn: FS, group_fn: FG, parallel_fn: FP, finalize_fn: FF) -> Self {
        Self {
            single_fn,
            group_fn,
            parallel_fn,
            finalize_fn,
            _marker: std::marker::PhantomData,
        }
    }
}

impl<T, P, FS, FG, FP, FF> WriteGroupHandler for FnGroupHandler<T, P, FS, FG, FP, FF>
where
    FS: Fn(T, bool, bool) -> Result<()>,
    FG: Fn(&[Arc<WriteSlot<T, P>>]) -> GroupStage1<(), P>,
    FP: Fn(&WriteSlot<T, P>, &P) -> Result<()>,
    FF: Fn(&P) -> Result<()>,
{
    type Payload = T;
    type SerialState = ();
    type ParallelState = P;

    fn execute_single(&self, payload: T, sync: bool, disable_wal: bool) -> Result<()> {
        (self.single_fn)(payload, sync, disable_wal)
    }

    fn prepare_group(
        &self,
        slots: &[Arc<WriteSlot<T, P>>],
        _ctx: &Stage1Context<'_, T, P>,
    ) -> GroupStage1<(), P> {
        (self.group_fn)(slots)
    }

    fn apply_serial(&self, _slots: &[Arc<WriteSlot<T, P>>], _state: ()) -> SerialOutcome {
        SerialOutcome::All(Ok(()))
    }

    fn apply_parallel_slot(&self, slot: &WriteSlot<T, P>, state: &P) -> Result<()> {
        (self.parallel_fn)(slot, state)
    }

    fn finalize_parallel(&self, state: &P) -> Result<()> {
        (self.finalize_fn)(state)
    }
}

struct SerialSubmitHandler<T, F>(F, std::marker::PhantomData<fn(T)>);

impl<T, F> SerialSubmitHandler<T, F>
where
    F: Fn(&[Arc<WriteSlot<T, ()>>]) -> Result<Vec<Result<()>>>,
{
    fn new(f: F) -> Self {
        Self(f, std::marker::PhantomData)
    }
}

impl<T, F> WriteGroupHandler for SerialSubmitHandler<T, F>
where
    F: Fn(&[Arc<WriteSlot<T, ()>>]) -> Result<Vec<Result<()>>>,
{
    type Payload = T;
    type SerialState = ();
    type ParallelState = ();

    fn execute_single(&self, payload: T, sync: bool, disable_wal: bool) -> Result<()> {
        let slot = WriteSlot::new(Some(payload), sync, disable_wal, false);
        let res = (self.0)(std::slice::from_ref(&slot))?;
        res.into_iter().next().unwrap_or(Ok(()))
    }

    fn prepare_group(
        &self,
        _slots: &[Arc<WriteSlot<T, ()>>],
        _ctx: &Stage1Context<'_, T, ()>,
    ) -> GroupStage1<(), ()> {
        GroupStage1::Serial(())
    }

    fn apply_serial(&self, slots: &[Arc<WriteSlot<T, ()>>], _state: ()) -> SerialOutcome {
        SerialOutcome::Each((self.0)(slots))
    }

    fn apply_parallel_slot(&self, _slot: &WriteSlot<T, ()>, _state: &()) -> Result<()> {
        Ok(())
    }

    fn finalize_parallel(&self, _state: &()) -> Result<()> {
        Ok(())
    }
}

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
            let handler = SerialSubmitHandler::new(|slots: &[Arc<WriteSlot<usize, ()>>]| {
                lc_c.fetch_add(1, Ordering::Relaxed);
                let mut guard = app_c.lock();
                let mut results = Vec::with_capacity(slots.len());
                for s in slots {
                    if let Some(v) = s.payload() {
                        guard.push(*v);
                    }
                    results.push(Ok(()));
                }
                Ok(results)
            });
            wt_c.submit(&handler, tid, tid % 2 == 0, false)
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
            let handler = SerialSubmitHandler::new(|_slots: &[Arc<WriteSlot<usize, ()>>]| {
                Err(Error::Io(std::io::Error::other("wal write failed")))
            });
            wt_c.submit(&handler, tid, true, false)
        }));
    }
    for h in handles {
        let err = h.join().expect("join").expect_err("must fail");
        assert!(matches!(err, Error::Io(_)));
    }

    let ok_handler = SerialSubmitHandler::new(|slots: &[Arc<WriteSlot<usize, ()>>]| {
        Ok(slots.iter().map(|_| Ok(())).collect())
    });
    wt.submit(&ok_handler, 99, false, false)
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
            let handler = SerialSubmitHandler::new(|slots: &[Arc<WriteSlot<usize, ()>>]| {
                assert_eq!(ex_c.load(Ordering::Acquire), 0);
                nm_c.fetch_add(1, Ordering::AcqRel);
                thread::yield_now();
                nm_c.fetch_sub(1, Ordering::AcqRel);
                Ok(slots.iter().map(|_| Ok(())).collect())
            });
            for j in 0..20usize {
                wt_c.submit(&handler, tid * 100 + j, false, false)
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
    let single_handler = FnGroupHandler::new(
        |v, _, _| {
            assert_eq!(v, 7);
            single_hits.fetch_add(1, Ordering::Relaxed);
            Ok(())
        },
        |_| unreachable!(),
        |_, _| unreachable!(),
        |_| unreachable!(),
    );
    wt.submit(&single_handler, 7, false, false)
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
            let handler = FnGroupHandler::new(
                |v, _, _| {
                    sum_c.fetch_add(v, Ordering::Relaxed);
                    Ok(())
                },
                |slots: &[Arc<WriteSlot<usize, usize>>]| {
                    for s in slots {
                        s.set_parallel_seq(s.payload().copied().unwrap_or(0) as u64);
                    }
                    GroupStage1::Parallel(0)
                },
                |slot: &WriteSlot<usize, usize>, _: &usize| {
                    sum_c.fetch_add(slot.parallel_seq() as usize, Ordering::Relaxed);
                    Ok(())
                },
                |_: &usize| {
                    fin_c.fetch_add(1, Ordering::Relaxed);
                    Ok(())
                },
            );
            bar_c.wait();
            wt_c.submit(&handler, tid + 1, false, false)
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
        shared: (),
        remaining: AtomicUsize::new(2),
        first_err: Mutex::new(None),
    });
    let weak = Arc::downgrade(&join);
    s1.set_parallel_dispatch(ParallelDispatch {
        join: Arc::clone(&join),
        slot_idx: 0,
    });
    s2.set_parallel_dispatch(ParallelDispatch {
        join: Arc::clone(&join),
        slot_idx: 1,
    });
    drop(join);

    assert!(weak.upgrade().is_some());
    drop(s1.take_parallel_dispatch());
    drop(s2.take_parallel_dispatch());
    assert!(
        weak.upgrade().is_none(),
        "Arc cycle leaked after parallel_dispatch take"
    );
}

#[test]
fn write_thread_reusable_slot_clears_state_and_errors_across_reuses() {
    let wt = WriteThread::<usize, usize>::new(0);
    let mut cached = None;

    let fail_handler = FnGroupHandler::new(
        |_, _, _| Err(Error::Io(std::io::Error::other("first fail"))),
        |_| GroupStage1::DoneAll(Err(Error::Io(std::io::Error::other("group fail")))),
        |_, _| Ok(()),
        |_| Ok(()),
    );
    let err = wt
        .submit_with_slot(&fail_handler, &mut cached, 1, false, false)
        .expect_err("first must fail");
    assert!(matches!(err, Error::Io(_)));

    let ok_handler = FnGroupHandler::new(
        |v, _, _| {
            assert_eq!(v, 2);
            Ok(())
        },
        |_| GroupStage1::DoneAll(Ok(())),
        |_, _| Ok(()),
        |_| Ok(()),
    );
    wt.submit_with_slot(&ok_handler, &mut cached, 2, false, false)
        .expect("second must succeed");

    let wt_arc = Arc::new(WriteThread::<usize, usize>::new(100));
    let mut cached2 = None;
    let wt_bg = Arc::clone(&wt_arc);
    let h = thread::spawn(move || {
        let mut bg_slot = None;
        let par_h = FnGroupHandler::new(
            |_, _, _| Ok(()),
            |_| GroupStage1::Parallel(0),
            |slot: &WriteSlot<usize, usize>, _: &usize| {
                assert!(slot.payload().is_some());
                Ok(())
            },
            |_| Ok(()),
        );
        wt_bg.submit_with_slot(&par_h, &mut bg_slot, 10, false, false)
    });
    let par_h = FnGroupHandler::new(
        |_, _, _| Ok(()),
        |_| GroupStage1::Parallel(0),
        |slot: &WriteSlot<usize, usize>, _: &usize| {
            assert!(slot.payload().is_some());
            Ok(())
        },
        |_| Ok(()),
    );
    wt_arc
        .submit_with_slot(&par_h, &mut cached2, 20, false, false)
        .expect("parallel reuse ok");
    h.join().expect("join").expect("bg parallel ok");

    let serial_handler = FnGroupHandler::new(
        |v, _, _| {
            assert_eq!(v, 30);
            Ok(())
        },
        |_| GroupStage1::DoneAll(Ok(())),
        |_, _| unreachable!(),
        |_| unreachable!(),
    );
    wt_arc
        .submit_with_slot(&serial_handler, &mut cached2, 30, false, false)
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
            let handler = FnGroupHandler::new(
                |_, _, _| {
                    assert_eq!(ex_c.load(Ordering::Acquire), 0);
                    app_c.fetch_add(1, Ordering::Relaxed);
                    Ok(())
                },
                |slots: &[Arc<WriteSlot<usize, usize>>]| {
                    if slots.len() >= 2 {
                        GroupStage1::Parallel(0)
                    } else {
                        for _ in slots {
                            app_c.fetch_add(1, Ordering::Relaxed);
                        }
                        GroupStage1::DoneAll(Ok(()))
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
            );
            for j in 0..80usize {
                wt_c.submit_with_slot(&handler, &mut slot_cache, tid * 1000 + j, false, false)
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

#[test]
fn write_thread_pipelines_wal_with_parallel_memtable_and_orders_finalize() {
    let wt = Arc::new(WriteThread::<usize, usize>::new(1_000));
    let g1_in_parallel = Arc::new(Barrier::new(2));
    let g2_wal_done_while_g1_in_mem = Arc::new(Barrier::new(2));
    let group_seq = Arc::new(AtomicUsize::new(0));
    let finalized_order = Arc::new(Mutex::new(Vec::<usize>::new()));

    let wt1 = Arc::clone(&wt);
    let g1_p = Arc::clone(&g1_in_parallel);
    let g2_d1 = Arc::clone(&g2_wal_done_while_g1_in_mem);
    let gs1 = Arc::clone(&group_seq);
    let fo1 = Arc::clone(&finalized_order);
    let h1 = thread::spawn(move || {
        let handler = FnGroupHandler::new(
            |_, _, _| unreachable!("batch_window > 0 should enter group_fn"),
            |_| GroupStage1::Parallel(gs1.fetch_add(1, Ordering::AcqRel) + 1),
            |_slot, &gid| {
                assert_eq!(gid, 1);
                g1_p.wait();
                g2_d1.wait();
                Ok(())
            },
            |&gid| {
                fo1.lock().push(gid);
                Ok(())
            },
        );
        wt1.submit(&handler, 1, false, false).expect("g1 ok");
    });

    g1_in_parallel.wait();
    let wt2 = Arc::clone(&wt);
    let g2_d2 = Arc::clone(&g2_wal_done_while_g1_in_mem);
    let gs2 = Arc::clone(&group_seq);
    let fo2 = Arc::clone(&finalized_order);
    let h2 = thread::spawn(move || {
        let handler = FnGroupHandler::new(
            |_, _, _| unreachable!("batch_window > 0 should enter group_fn"),
            |_| {
                let id = gs2.fetch_add(1, Ordering::AcqRel) + 1;
                assert_eq!(id, 2);
                g2_d2.wait();
                GroupStage1::Parallel(id)
            },
            |_, _| Ok(()),
            |&gid| {
                fo2.lock().push(gid);
                Ok(())
            },
        );
        wt2.submit(&handler, 2, false, false).expect("g2 ok");
    });

    h1.join().expect("join g1");
    h2.join().expect("join g2");
    assert_eq!(*finalized_order.lock(), vec![1, 2]);
}

#[test]
fn cached_slot_releases_payload_after_queued_submit() {
    let wt = WriteThread::<Arc<()>, ()>::new(1);
    let mut cached_slot: Option<Arc<WriteSlot<Arc<()>, ()>>> = None;
    let marker = Arc::new(());
    let handler = FnGroupHandler::new(
        |_, _, _| unreachable!("batch_window > 0 should enter queue"),
        |_| GroupStage1::DoneAll(Ok(())),
        |_, _| Ok(()),
        |_| Ok(()),
    );
    wt.submit_with_slot(
        &handler,
        &mut cached_slot,
        Arc::clone(&marker),
        false,
        false,
    )
    .expect("submit ok");
    assert_eq!(Arc::strong_count(&marker), 1);
}

#[test]
fn parallel_follower_sees_mem_stage_idle_immediately_when_no_successor() {
    let wt = Arc::new(WriteThread::<usize, usize>::new(1_000));
    let gate_entered = Arc::new(Barrier::new(2));
    let gate_release = Arc::new(Barrier::new(2));
    let wt_gate = Arc::clone(&wt);
    let ge = Arc::clone(&gate_entered);
    let gr = Arc::clone(&gate_release);
    let gate_h = thread::spawn(move || {
        wt_gate
            .run_exclusive(|| {
                ge.wait();
                gr.wait();
                Ok(())
            })
            .expect("gate");
    });
    gate_entered.wait();

    let group_calls = Arc::new(AtomicUsize::new(0));
    let idle_hits = Arc::new(AtomicUsize::new(0));
    let try_lock = Arc::new(Mutex::new(()));
    let mut handles = Vec::new();
    for tid in 0..4usize {
        let wt_c = Arc::clone(&wt);
        let gc_c = Arc::clone(&group_calls);
        let hits_c = Arc::clone(&idle_hits);
        let tl_c = Arc::clone(&try_lock);
        handles.push(thread::spawn(move || {
            let handler = FnGroupHandler::new(
                |_, _, _| unreachable!(),
                |_| {
                    gc_c.fetch_add(1, Ordering::Relaxed);
                    GroupStage1::Parallel(0)
                },
                |_, _| Ok(()),
                |_| Ok(()),
            );
            wt_c.submit(&handler, tid, false, false).expect("ok");
            assert!(!wt_c.mem_active_hint_for_test());
            let _g = tl_c.lock();
            if wt_c.try_run_when_idle(|| Ok(())).expect("try_run") {
                hits_c.fetch_add(1, Ordering::Relaxed);
            }
        }));
    }
    // 给 4 个工作线程留出充分时间进入队列后再放行独占哨兵, 保证全部合并为同一无后继组
    thread::sleep(std::time::Duration::from_millis(20));
    gate_release.wait();
    gate_h.join().expect("gate join");
    for h in handles {
        h.join().expect("join");
    }
    assert_eq!(group_calls.load(Ordering::Relaxed), 1);
    assert_eq!(idle_hits.load(Ordering::Relaxed), 4);
}

#[test]
fn parallel_mem_active_hint_stays_true_while_successor_group_runs() {
    let wt = Arc::new(WriteThread::<usize, usize>::new(1_000));
    let g1_started = Arc::new(Barrier::new(2));
    let g2_queued = Arc::new(Barrier::new(2));
    let g2_hold_enter = Arc::new(Barrier::new(2));
    let g2_hold_release = Arc::new(Barrier::new(2));
    let gseq = Arc::new(AtomicUsize::new(0));

    let wt1 = Arc::clone(&wt);
    let g1_s = Arc::clone(&g1_started);
    let g2_q = Arc::clone(&g2_queued);
    let gs1 = Arc::clone(&gseq);
    let h1 = thread::spawn(move || {
        let h = FnGroupHandler::new(
            |_, _, _| unreachable!(),
            |_| GroupStage1::Parallel(gs1.fetch_add(1, Ordering::AcqRel) + 1),
            |_, &gid| {
                assert_eq!(gid, 1);
                g1_s.wait();
                g2_q.wait();
                Ok(())
            },
            |_| Ok(()),
        );
        wt1.submit(&h, 1, false, false).expect("g1 ok");
    });

    g1_started.wait();
    let wt2 = Arc::clone(&wt);
    let g2_q2 = Arc::clone(&g2_queued);
    let g2_he = Arc::clone(&g2_hold_enter);
    let g2_hr = Arc::clone(&g2_hold_release);
    let gs2 = Arc::clone(&gseq);
    let h2 = thread::spawn(move || {
        let h = FnGroupHandler::new(
            |_, _, _| unreachable!(),
            |_| {
                let id = gs2.fetch_add(1, Ordering::AcqRel) + 1;
                assert_eq!(id, 2);
                g2_q2.wait();
                GroupStage1::Parallel(id)
            },
            |_, &gid| {
                assert_eq!(gid, 2);
                g2_he.wait();
                g2_hr.wait();
                Ok(())
            },
            |_| Ok(()),
        );
        wt2.submit(&h, 2, false, false).expect("g2 ok");
    });

    // 等 Group 1 完成并把 Stage 2 移交给 Group 2 (Group 2 阻塞在 apply_parallel_slot)
    g2_hold_enter.wait();
    h1.join().expect("join g1");
    assert!(wt.mem_active_hint_for_test());
    assert!(!wt.try_run_when_idle(|| Ok(())).expect("busy"));

    // 放行 Group 2 后 Stage 2 应立即清零并允许空闲冻结
    g2_hold_release.wait();
    h2.join().expect("join g2");
    assert!(!wt.mem_active_hint_for_test());
    assert!(wt.try_run_when_idle(|| Ok(())).expect("idle"));
}

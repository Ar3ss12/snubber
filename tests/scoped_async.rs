//! The honest-`Err` path: the compensation runs IN PLACE, with the slot
//! still held, and the reaper hears NOTHING.
//!
//! The lease event is the FALLBACK for a dead stack (a `select!` kill, a
//! panic unwind). A live stack that returned `Err` compensates where it
//! stands: two owners for one failure would mean two refunds for one dead
//! transaction.

use snubber::{AsyncResource, FaultKind, LeaseChannel, ResourceChannel, SnubberError, SnubberNode};
use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll, RawWaker, RawWakerVTable, Waker};

/// Minimal executor: poll until the future is ready.
///
/// The waker is a no-op, so the future can only become ready when the work
/// itself finishes -- every future under test here resolves on its own.
fn block_on<F: Future>(mut fut: F) -> F::Output {
    fn clone(_: *const ()) -> RawWaker {
        RawWaker::new(std::ptr::null(), &VT)
    }
    fn wake(_: *const ()) {}
    fn wake_by_ref(_: *const ()) {}
    fn drop(_: *const ()) {}
    static VT: RawWakerVTable = RawWakerVTable::new(clone, wake, wake_by_ref, drop);
    let waker: Waker = unsafe { Waker::from_raw(RawWaker::new(std::ptr::null(), &VT)) };
    let mut cx = Context::from_waker(&waker);
    let mut fut = unsafe { std::pin::Pin::new_unchecked(&mut fut) };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let mut polls = 0u64;
    loop {
        match fut.as_mut().poll(&mut cx) {
            Poll::Ready(v) => return v,
            Poll::Pending => {
                polls += 1;
                assert!(
                    polls < 1_000_000,
                    "the future never became ready: {polls} polls without progress"
                );
                assert!(
                    std::time::Instant::now() < deadline,
                    "the future never became ready inside the poll deadline"
                );
                std::thread::yield_now();
            }
        }
    }
}

/// A waker that does nothing: the futures under test are driven by hand.
fn noop_waker() -> Waker {
    fn clone(_: *const ()) -> RawWaker {
        RawWaker::new(std::ptr::null(), &VT)
    }
    fn wake(_: *const ()) {}
    fn wake_by_ref(_: *const ()) {}
    fn drop(_: *const ()) {}
    static VT: RawWakerVTable = RawWakerVTable::new(clone, wake, wake_by_ref, drop);
    unsafe { Waker::from_raw(RawWaker::new(std::ptr::null(), &VT)) }
}

#[test]
fn the_resource_is_handed_over_before_the_inline_compensation() {
    let (rtx, rrx) = ResourceChannel::pair::<u32>(8);
    let rrx = Arc::new(rrx);
    let node = SnubberNode::builder("scoped_async/order").build();
    let handed_over = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&handed_over);
    let seen = Arc::clone(&rrx);
    let compensate = move || {
        let flag = Arc::clone(&flag);
        let seen = Arc::clone(&seen);
        async move {
            // The compensation runs IN PLACE: the resource must still be
            // owned by the work's frame. The background reaper and the
            // in-place compensation must never own the same resource at
            // the same time -- two owners for one failure is the one
            // thing the crate refuses.
            if !seen.is_empty() {
                flag.store(true, Ordering::SeqCst);
            }
            Ok(())
        }
    };

    let work = async {
        let _armed = AsyncResource::new(7u32, rtx);
        Err::<u32, &'static str>("boom")
    };

    let res: Result<u32, SnubberError<&'static str>> =
        block_on(node.scoped_async(compensate, work));
    assert!(res.is_err(), "the honest Err is propagated");
    assert!(
        handed_over.load(Ordering::SeqCst),
        "DOCUMENTED ORDER: the work's frame dies when the work completes, so the \
         hand-off happens BEFORE the inline compensation runs"
    );
    assert_eq!(
        rrx.len(),
        1,
        "the resource is in the background channel: the compensation must NOT \
         own it too -- take it back on the error path if it must"
    );
}

#[test]
fn a_resource_taken_back_on_the_error_path_never_reaches_the_reaper() {
    let (rtx, rrx) = ResourceChannel::pair::<u32>(8);
    let node = SnubberNode::builder("scoped_async/taken_back").build();
    let compensate = || async { Ok::<(), &'static str>(()) };

    let work = async {
        // The compensation owns the resource: take it back BEFORE the
        // error travels. It never reaches the background reaper, so two
        // owners can never touch it.
        let armed = AsyncResource::new(7u32, rtx);
        let _taken = armed.into_inner();
        Err::<u32, &'static str>("boom")
    };

    let res: Result<u32, SnubberError<&'static str>> =
        block_on(node.scoped_async(compensate, work));
    assert!(res.is_err(), "the honest Err is propagated");
    assert_eq!(
        rrx.len(),
        0,
        "the resource never reached the background channel"
    );
}

#[test]
fn ok_commits_and_the_reaper_hears_nothing() {
    let (tx, rx) = LeaseChannel::pair(16);
    let node = SnubberNode::builder("scoped_async/ok")
        .lease_sink(tx)
        .build();
    let compensated = AtomicBool::new(false);

    let res: Result<u32, SnubberError<&'static str>> = block_on(node.scoped_async(
        || async {
            compensated.store(true, Ordering::SeqCst);
            Ok::<(), &'static str>(())
        },
        async { Ok::<u32, &'static str>(7) },
    ));

    assert_eq!(res.unwrap(), 7);
    assert!(
        !compensated.load(Ordering::SeqCst),
        "a committed transaction never compensates"
    );
    let stats = node.stats();
    assert_eq!(stats.committed, 1);
    assert_eq!(stats.explicit_aborts, 0);
    assert_eq!(stats.implicit_drops, 0);
    assert_eq!(stats.poison_recoveries, 0);
    assert!(
        rx.try_recv().is_none(),
        "a successful transaction flies nothing to the reaper"
    );
    assert_eq!(node.in_flight(), 0, "the slot came home");
}

#[test]
fn err_compensates_in_place_and_the_reaper_hears_nothing() {
    let (tx, rx) = LeaseChannel::pair(16);
    let node = SnubberNode::builder("scoped_async/err")
        .lease_sink(tx)
        .build();
    let compensated = AtomicBool::new(false);

    let res: Result<u32, SnubberError<&'static str>> = block_on(node.scoped_async(
        || async {
            compensated.store(true, Ordering::SeqCst);
            Ok::<(), &'static str>(())
        },
        async { Err::<u32, &'static str>("work failed") },
    ));

    assert!(
        compensated.load(Ordering::SeqCst),
        "the compensation ran IN PLACE, before the error reached the caller"
    );
    match res {
        Err(SnubberError::Work(err)) => assert_eq!(err, "work failed"),
        other => panic!("expected Work, got {other:?}"),
    }
    let stats = node.stats();
    assert_eq!(stats.explicit_aborts, 1);
    assert_eq!(stats.committed, 0);
    assert_eq!(stats.implicit_drops, 0);
    assert!(
        rx.try_recv().is_none(),
        "the compensation happened HERE: the reaper has nothing left to do"
    );
    assert_eq!(node.in_flight(), 0, "the slot came home");
}

#[test]
fn the_slot_is_held_until_the_compensation_finishes() {
    let node = SnubberNode::builder("scoped_async/slot")
        .max_in_flight(1)
        .build();
    // The compensation closure must OWN its captures: a future may not
    // borrow from the closure that produced it.
    let probe = node.clone();
    let seen_in_flight = std::sync::Arc::new(AtomicU64::new(0));
    let refused = std::sync::Arc::new(AtomicBool::new(false));

    let seen_slot = std::sync::Arc::clone(&seen_in_flight);
    let saw_refusal = std::sync::Arc::clone(&refused);
    let res: Result<u32, SnubberError<&'static str>> = block_on(node.scoped_async(
        move || async move {
            seen_slot.store(probe.in_flight() as u64, Ordering::SeqCst);
            saw_refusal.store(probe.enter_auto(|| {}).is_err(), Ordering::SeqCst);
            Ok::<(), &'static str>(())
        },
        async { Err::<u32, &'static str>("boom") },
    ));

    assert!(res.is_err());
    assert_eq!(
        seen_in_flight.load(Ordering::SeqCst),
        1,
        "the slot is STILL held while the compensation runs"
    );
    assert!(
        refused.load(Ordering::SeqCst),
        "the bulkhead refuses a second holder: the backpressure is real"
    );
    assert_eq!(
        node.in_flight(),
        0,
        "the slot came home after the compensation"
    );
}

#[test]
fn a_failed_compensation_carries_both_errors() {
    let node = SnubberNode::builder("scoped_async/failed").build();

    let res: Result<u32, SnubberError<&'static str>> = block_on(node.scoped_async(
        || async { Err::<(), &'static str>("compensation failed") },
        async { Err::<u32, &'static str>("work failed") },
    ));

    match res {
        Err(SnubberError::CompensationFailed { work, error }) => {
            assert_eq!(work, "work failed");
            assert_eq!(error, "compensation failed");
        }
        other => panic!("expected CompensationFailed, got {other:?}"),
    }
    let stats = node.stats();
    assert_eq!(stats.explicit_aborts, 1);
    assert_eq!(stats.poison_recoveries, 0);
    assert_eq!(
        node.in_flight(),
        0,
        "the slot came home even though the compensation failed"
    );
}

#[test]
fn a_cancelled_scope_is_the_only_path_that_fires_the_reaper() {
    let (tx, rx) = LeaseChannel::pair(16);
    let node = SnubberNode::builder("scoped_async/cancel")
        .lease_sink(tx)
        .build();
    let compensated = AtomicBool::new(false);

    let mut fut = Box::pin(node.scoped_async(
        || async {
            compensated.store(true, Ordering::SeqCst);
            Ok::<(), &'static str>(())
        },
        async { core::future::pending::<Result<u32, &'static str>>().await },
    ));

    let waker = noop_waker();
    let mut cx = Context::from_waker(&waker);
    assert!(
        fut.as_mut().poll(&mut cx).is_pending(),
        "the work parks forever"
    );

    // Cancel: the stack dies with the future -- there is no `.await` left
    // to compensate on.
    drop(fut);

    assert!(
        !compensated.load(Ordering::SeqCst),
        "a dead stack cannot await the compensation"
    );
    let delivery = rx.try_recv().expect("the reaper was told");
    assert_eq!(delivery.event.kind, Some(FaultKind::ImplicitDrop));
    let stats = node.stats();
    assert_eq!(stats.implicit_drops, 1);
    assert_eq!(stats.explicit_aborts, 0);
    assert_eq!(
        node.in_flight(),
        1,
        "the slot stays with the dead transaction: its effect is still live"
    );
    // The reaper is done: the delivery drops, and the slot comes home.
    drop(delivery);
    assert_eq!(
        node.in_flight(),
        0,
        "the slot came home with the compensation"
    );
}

#[test]
fn settle_compensated_disarms_the_body_and_silences_the_reaper() {
    let (tx, rx) = LeaseChannel::pair(16);
    let node = SnubberNode::builder("scoped_async/disarm")
        .lease_sink(tx)
        .build();
    let ran = AtomicBool::new(false);

    let guard = node
        .enter_auto(|| {
            ran.store(true, Ordering::SeqCst);
        })
        .expect("slot");
    guard.settle_compensated();

    assert!(
        !ran.load(Ordering::SeqCst),
        "the body is DISARMED, never run: two owners would mean two refunds"
    );
    assert!(
        rx.try_recv().is_none(),
        "the compensation happened elsewhere: the reaper hears nothing"
    );
    let stats = node.stats();
    assert_eq!(stats.explicit_aborts, 1);
    assert_eq!(stats.implicit_drops, 0);
    assert_eq!(node.in_flight(), 0);
}

/// The MANUAL compensation path: the caller owns the work, the crate
/// owns the ORDER. The compensation is awaited in place and the guard is
/// disarmed AFTER it -- so "disarm before the compensation" has no door.
#[test]
fn a_manual_compensation_disarms_the_body_and_silences_the_reaper() {
    let (tx, rx) = LeaseChannel::pair(16);
    let node = SnubberNode::builder("scoped_async/manual")
        .lease_sink(tx)
        .build();
    let ran = AtomicBool::new(false);

    let guard = node
        .enter_auto(|| {
            ran.store(true, Ordering::SeqCst);
        })
        .expect("slot");

    let out: Result<(), &'static str> = block_on(guard.compensate(async { Ok(()) }));
    assert!(out.is_ok());
    assert!(
        !ran.load(Ordering::SeqCst),
        "the body is DISARMED, never run: two owners would mean two refunds"
    );
    assert!(
        rx.try_recv().is_none(),
        "the compensation happened HERE: the reaper hears nothing"
    );
    let stats = node.stats();
    assert_eq!(stats.explicit_aborts, 1);
    assert_eq!(stats.implicit_drops, 0);
    assert_eq!(
        node.in_flight(),
        0,
        "the slot came home with the compensation"
    );
}

/// The same manual path, cancelled WHILE the compensation is in flight:
/// the guard dies ARMED, the emergency body runs (the stack is dead and
/// nobody is left to run it), and the reaper is told that the previous
/// attempt may have landed HALFWAY.
#[test]
fn a_cancelled_manual_compensation_reaches_the_reaper() {
    let (tx, rx) = LeaseChannel::pair(16);
    let node = SnubberNode::builder("scoped_async/manual-cancel")
        .lease_sink(tx)
        .build();
    let ran = AtomicBool::new(false);

    let guard = node
        .enter_auto(|| {
            ran.store(true, Ordering::SeqCst);
        })
        .expect("slot");

    let mut fut = Box::pin(
        guard.compensate(async { core::future::pending::<Result<(), &'static str>>().await }),
    );
    let waker = noop_waker();
    let mut cx = Context::from_waker(&waker);
    assert!(
        fut.as_mut().poll(&mut cx).is_pending(),
        "the compensation parks"
    );
    drop(fut);

    assert!(
        ran.load(Ordering::SeqCst),
        "the EMERGENCY body ran: the stack is dead and nobody is left"
    );
    let delivery = rx.try_recv().expect("the reaper was told");
    assert_eq!(delivery.event.kind, Some(FaultKind::ImplicitDrop));
    assert!(
        delivery.event.compensation_interrupted,
        "the previous attempt may have landed HALFWAY"
    );
    assert!(
        delivery.permit.is_some(),
        "the slot rides the delivery: the effect is still live"
    );
    assert_eq!(node.in_flight(), 1, "the slot is still counted");
    assert_eq!(node.compensation_interruptions(), 1);
}

#[test]
fn a_planned_abort_still_runs_the_body_and_fires_the_reaper() {
    let (tx, rx) = LeaseChannel::pair(16);
    let node = SnubberNode::builder("scoped_async/abort")
        .lease_sink(tx)
        .build();
    let ran = AtomicBool::new(false);

    let guard = node
        .enter_auto(|| {
            ran.store(true, Ordering::SeqCst);
        })
        .expect("slot");
    guard.abort("planned");

    assert!(
        ran.load(Ordering::SeqCst),
        "a planned abort runs the body: there was no live stack to await on"
    );
    let delivery = rx.try_recv().expect("the reaper was told");
    assert_eq!(
        delivery.event.kind, None,
        "a planned abort books no fault kind"
    );
    let stats = node.stats();
    assert_eq!(stats.explicit_aborts, 1);
}

#[test]
fn an_admission_refusal_never_compensates() {
    let node = SnubberNode::builder("scoped_async/admission").build();
    // Open the breaker: the next admission is refused at the perimeter.
    node.report(FaultKind::Panic, 1, 1);
    let compensated = AtomicBool::new(false);

    let res: Result<u32, SnubberError<&'static str>> = block_on(node.scoped_async(
        || async {
            compensated.store(true, Ordering::SeqCst);
            Ok::<(), &'static str>(())
        },
        async { Ok::<u32, &'static str>(1) },
    ));

    match res {
        Err(SnubberError::Admission(err)) => {
            assert_eq!(err, snubber::EnterError::BreakerOpen);
        }
        other => panic!("expected Admission, got {other:?}"),
    }
    assert!(
        !compensated.load(Ordering::SeqCst),
        "a refused admission never touches the work"
    );
    assert_eq!(node.in_flight(), 0);
}

#[test]
fn the_books_conserve_across_a_mixed_run() {
    let (tx, rx) = LeaseChannel::pair(16);
    let node = SnubberNode::builder("scoped_async/mixed")
        .lease_sink(tx)
        .build();

    // 1. a success
    let ok: Result<u32, SnubberError<&'static str>> = block_on(
        node.scoped_async(|| async { Ok::<(), &'static str>(()) }, async {
            Ok::<u32, &'static str>(1)
        }),
    );
    assert!(ok.is_ok());

    // 2. an honest error, compensated in place
    let err: Result<u32, SnubberError<&'static str>> = block_on(
        node.scoped_async(|| async { Ok::<(), &'static str>(()) }, async {
            Err::<u32, &'static str>("x")
        }),
    );
    assert!(err.is_err());

    // 3. a cancelled scope: the stack dies, the reaper is told
    let mut fut = Box::pin(
        node.scoped_async(|| async { Ok::<(), &'static str>(()) }, async {
            core::future::pending::<Result<u32, &'static str>>().await
        }),
    );
    let waker = noop_waker();
    let mut cx = Context::from_waker(&waker);
    assert!(fut.as_mut().poll(&mut cx).is_pending());
    drop(fut);

    let stats = node.stats();
    assert_eq!(stats.total_started, 3, "every armed guard is counted");
    assert_eq!(stats.committed, 1);
    assert_eq!(stats.explicit_aborts, 1);
    assert_eq!(stats.implicit_drops, 1);
    assert_eq!(stats.poison_recoveries, 0);
    let events = rx.try_recv().expect("only the dead stack told the reaper");
    assert_eq!(events.event.kind, Some(FaultKind::ImplicitDrop));
    assert!(rx.try_recv().is_none(), "the other two paths flew nothing");
    assert_eq!(
        node.in_flight(),
        1,
        "the dead transaction still holds its slot: its compensation is pending"
    );
    drop(events);
    assert_eq!(node.in_flight(), 0, "every slot came home exactly once");
}

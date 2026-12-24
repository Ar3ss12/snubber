//! The SLOW QUEUE: what a queue that outlived its TTL does to the books.
//!
//! `task_ttl` is the one admission knob that fires on the ASYNC path: a
//! waiter that outlived the lease is refused with
//! `EnterError::QueueTtlExpired`, and the request is DISCARDED (the
//! refusal classifies as `Refusal::Ignore` -- retrying it is pointless,
//! the lease is spent).
//!
//! The dangerous part is not the refusal, it is the BOOKING. The expiry is
//! recorded as `FaultKind::Timeout`, so it lands in the CATASTROPHIC
//! contour of the snapshot: the triage card reads `CRIT` and the CI gate
//! reads a `Catastrophic` anomaly for a node whose queue was merely slow.
//!
//! But a refusal is NOT a settled failure. The streak is fed by a guard
//! that ended badly (`note_outcome` runs on a SETTLE, and a refused
//! admission never settles), so an expired wait:
//!
//! * never feeds the failure streak, and
//! * never trips the breaker.
//!
//! THAT is the property worth pinning: the opposite -- a backpressure
//! event escalating into a tripped breaker -- would take the whole node
//! down with it. The default `trip_after_failures` is 3, so three expired
//! waits are enough to trip a breaker that WAS fed by them.
//!
//! The recipe keeps ONE holder for the whole test: a holder that is
//! DROPPED would book an implicit drop (a real catastrophic fault) and
//! feed the streak by itself -- the test would then prove the wrong
//! thing. The holder is COMMITTED at the end: one clean settle.

use snubber::{classify, BreakerState, EnterError, FaultKind, Refusal, SnubberNode};
use std::future::Future;
use std::sync::Arc;
use std::task::{Context, Poll, Wake};

/// A waker with no executor behind it: the test drives the future by hand.
fn fake_waker() -> std::task::Waker {
    struct FakeWake;
    impl Wake for FakeWake {
        fn wake(self: Arc<Self>) {}
        fn wake_by_ref(self: &Arc<Self>) {}
    }
    std::task::Waker::from(Arc::new(FakeWake))
}

/// Park ONE async waiter behind the held slot and let its lease expire.
///
/// The caller keeps the only slot for the whole wait, so the waiter really
/// queues. The lease runs on the wall clock: a stalled host only makes the
/// wait LONGER, which is the direction this test needs.
fn expire_one_waiter(node: &SnubberNode, epoch: u64, ttl_ms: u64) -> EnterError {
    let mut fut = std::pin::pin!(node.enter_async(epoch, epoch, || {}));
    let waker = fake_waker();
    let mut cx = Context::from_waker(&waker);
    assert!(
        matches!(fut.as_mut().poll(&mut cx), Poll::Pending),
        "the waiter must park: the only slot is held"
    );
    std::thread::sleep(std::time::Duration::from_millis(ttl_ms + 30));
    match fut.as_mut().poll(&mut cx) {
        Poll::Ready(Err(err)) => err,
        Poll::Ready(Ok(_)) => panic!("the expired waiter must not be admitted"),
        Poll::Pending => panic!("the expired waiter must be refused, not re-parked"),
    }
}

#[test]
#[cfg_attr(miri, ignore = "wall-clock TTL margins; run natively")]
fn a_slow_queue_never_isolates_the_node() {
    let node = SnubberNode::builder("slow/queue")
        .max_in_flight(1)
        .queue_capacity(4)
        .task_ttl_ms(40)
        .build();

    // ONE holder for the whole test: it keeps the only slot busy, so every
    // waiter really queues. It is COMMITTED at the end -- a dropped holder
    // would book an implicit drop and feed the streak by itself.
    let held = node.enter(10, 10, || {}).expect("the only slot");

    // FOUR expired waits: more than the default `trip_after_failures` (3).
    for round in 1..=4u64 {
        let err = expire_one_waiter(&node, round * 10 + 1, 40);
        assert_eq!(
            err,
            EnterError::QueueTtlExpired,
            "a waiter that outlived its lease is refused"
        );
    }

    let stats = node.stats();
    assert_eq!(
        stats.breaker_trips, 0,
        "a slow queue must never trip the breaker: the refusal is not a settled failure"
    );
    assert_eq!(
        stats.breaker_state,
        BreakerState::Closed,
        "the breaker stays CLOSED after four expired waits"
    );
    assert_eq!(
        stats.reported[FaultKind::Timeout.index()],
        4,
        "each expiry is visible as a Timeout record (the watchdog metric)"
    );
    assert_eq!(
        stats.implicit_drops, 0,
        "the only settle in this test is the holder's clean commit"
    );

    // The node still admits: the refusal shed the caller, it did not close
    // the door.
    held.commit();
    let guard = node
        .enter_auto(|| {})
        .expect("the node still admits after four expired waits");
    guard.commit();
}

#[test]
#[cfg_attr(miri, ignore = "wall-clock TTL margins; run natively")]
fn an_expired_wait_is_discarded_not_retried() {
    let node = SnubberNode::builder("slow/queue/verdict")
        .max_in_flight(1)
        .queue_capacity(4)
        .task_ttl_ms(40)
        .build();

    let held = node.enter(10, 10, || {}).expect("the only slot");
    let err = expire_one_waiter(&node, 11, 40);
    assert_eq!(
        classify(&err),
        Refusal::Ignore,
        "the lease is spent: retrying the same request cannot make it fresh"
    );
    assert_eq!(
        node.stats().breaker_trips,
        0,
        "the expiry sheds the caller; it never isolates the node"
    );
    held.commit();
}

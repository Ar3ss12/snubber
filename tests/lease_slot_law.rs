//! The slot outlives the death: the bulkhead bounds the LIVE EFFECT.
//!
//! Before 0.9.0 the guard released its slot at the settle, so a cancelled
//! task let the next arrival into the perimeter while the reaper had not
//! even picked the death notice up -- the compensation was already
//! running behind an open door. The slot now travels INTO the lease
//! delivery and comes home when the reaper is done with it:
//!
//! * the bulkhead bounds the effect that is still live, not the guard's
//!   lifetime;
//! * `in_flight() == 0` is a SHUTDOWN BARRIER: "no live transaction and
//!   no pending compensation" -- an executor may shut down only now;
//! * a `BufferOverflow` NAMES the transaction it lost, instead of
//!   reporting that "something" was lost.
//!
//! Every ordering here is an EVENT (a channel handshake, a drop), never a
//! duration: the suite is Miri-safe.

use snubber::{EnterError, FaultKind, LeaseChannel, LeaseEvent, SnubberError, SnubberNode};
use std::future::Future;
use std::task::{Context, Poll, RawWaker, RawWakerVTable, Waker};

/// A waker that does nothing: the futures under test are driven by hand.
fn noop_waker() -> Waker {
    fn clone(_: *const ()) -> RawWaker {
        RawWaker::new(std::ptr::null(), &VT)
    }
    unsafe fn wake(_: *const ()) {}
    unsafe fn wake_by_ref(_: *const ()) {}
    unsafe fn drop(_: *const ()) {}
    static VT: RawWakerVTable = RawWakerVTable::new(clone, wake, wake_by_ref, drop);
    unsafe { Waker::from_raw(RawWaker::new(std::ptr::null(), &VT)) }
}

/// The core law: the slot is released when the COMPENSATION is done,
/// not when the guard died.
#[test]
fn the_slot_stays_with_the_dead_transaction_until_the_compensation_is_done() {
    let (tx, rx) = LeaseChannel::pair(4);
    let node = SnubberNode::builder("lease/slot-law")
        .max_in_flight(1)
        .lease_sink(tx)
        .build();

    {
        let mut guard = node.enter_auto(|| {}).expect("admit");
        guard.set_context(4242);
        // The task dies here (a `select!` kill, a panic unwind): the
        // guard settles and the death notice flies -- the SLOT STAYS.
    }

    assert_eq!(
        node.in_flight(),
        1,
        "the effect is still live: the compensation has not run yet"
    );
    assert_eq!(
        node.enter_auto(|| {}).err(),
        Some(EnterError::BulkheadFull),
        "a fresh arrival must not walk into the perimeter while the \
         compensation is pending"
    );

    // The reaper picks the notice up: the DELIVERY holds the slot now.
    let delivery = rx.try_recv().expect("the reaper was told");
    assert_eq!(delivery.event.context, 4242, "the business key rides along");
    assert_eq!(
        node.in_flight(),
        1,
        "the delivery still holds the slot: the compensation is pending"
    );

    // The compensation is done: the delivery drops, the slot comes home.
    drop(delivery);
    assert_eq!(node.in_flight(), 0, "the slot came home exactly once");
    let guard = node.enter_auto(|| {}).expect("the node is usable again");
    guard.commit();
    assert_eq!(node.in_flight(), 0);
}

/// The shutdown barrier: the node must NOT look idle while the reaper
/// still has a tail. An executor that reads `in_flight() == 0` may stop
/// the world -- and every pending compensation would die with it.
#[test]
fn the_node_looks_busy_until_the_reaper_drains_its_tail() {
    let (tx, rx) = LeaseChannel::pair(4);
    let node = SnubberNode::builder("lease/shutdown-barrier")
        .max_in_flight(4)
        .lease_sink(tx)
        .build();

    for i in 0..3u64 {
        let mut guard = node.enter_auto(|| {}).expect("admit");
        guard.set_context(100 + i);
        // Three deaths, three pending compensations.
    }

    assert_eq!(
        node.in_flight(),
        3,
        "the tail is still counted: the node is NOT idle"
    );

    let mut deliveries = Vec::new();
    for i in 0..3u64 {
        let delivery = rx.try_recv().expect("the reaper was told");
        assert_eq!(delivery.event.context, 100 + i);
        deliveries.push(delivery);
    }
    assert_eq!(
        node.in_flight(),
        3,
        "taking the deliveries out of the mailbox does not compensate them"
    );

    for (i, delivery) in deliveries.into_iter().enumerate() {
        drop(delivery);
        assert_eq!(
            node.in_flight(),
            3 - i - 1,
            "one slot comes home per finished compensation"
        );
    }
    assert_eq!(
        node.in_flight(),
        0,
        "the barrier opens only when the tail is drained"
    );
}

/// The overflow must NAME the transaction it lost: "something" is not
/// actionable, "order 222" is.
#[test]
fn the_overflow_names_the_transaction_it_lost() {
    let (tx, _rx) = LeaseChannel::pair(1);
    let node = SnubberNode::builder("lease/overflow-names")
        .max_in_flight(1)
        .lease_sink(tx.clone())
        .build();

    // The mailbox is full BEFORE the node's first death: a slot-less
    // event took the only slot (it holds no slot, so nothing bounds it
    // -- a node-bound sink cannot overflow on its own, the builder
    // refuses a mailbox that is too small).
    assert!(LeaseChannel::fire(
        &tx,
        LeaseEvent::new(9, 0, Some(FaultKind::ImplicitDrop), 0)
    ));

    {
        let mut guard = node.enter_auto(|| {}).expect("admit");
        guard.set_context(222);
        // The death notice does not fit: it is LOST.
    }

    assert_eq!(
        node.reported()[FaultKind::BufferOverflow.index()],
        1,
        "the loss is booked in the node, not silently dropped"
    );
    let fault = node.stats().last_fault.expect("the loss is booked");
    assert_eq!(fault.kind, FaultKind::BufferOverflow);
    assert_eq!(
        fault.context, 222,
        "the record NAMES the transaction that was lost"
    );
    assert_eq!(
        node.in_flight(),
        0,
        "the undelivered delivery dropped its permit: the LOST transaction \
         holds no slot -- and nobody will ever compensate it"
    );
}

/// The re-entrancy law: a compensation that re-enters ITS OWN node would
/// wait for a slot the reaper itself holds. The sync arm is honest about
/// it (an immediate refusal); the async arm would park forever, so the
/// reaper must use another node (or none).
#[test]
fn the_reaper_must_not_re_enter_its_own_node() {
    let (tx, rx) = LeaseChannel::pair(4);
    let node = SnubberNode::builder("lease/reentrancy")
        .max_in_flight(1)
        .lease_sink(tx)
        .build();

    {
        let mut guard = node.enter_auto(|| {}).expect("admit");
        guard.set_context(7);
    }

    let delivery = rx.try_recv().expect("the reaper was told");
    assert_eq!(
        node.enter_auto(|| {}).err(),
        Some(EnterError::BulkheadFull),
        "a re-entrant compensation is refused, not queued behind itself"
    );
    drop(delivery);
    assert_eq!(node.in_flight(), 0);
}

/// A success never waits for a reaper: the commit releases the slot at
/// once, and it flies nothing.
#[test]
fn a_committed_transaction_releases_its_slot_at_once() {
    let (tx, rx) = LeaseChannel::pair(4);
    let node = SnubberNode::builder("lease/commit-slot")
        .max_in_flight(1)
        .lease_sink(tx)
        .build();

    let guard = node.enter_auto(|| {}).expect("admit");
    guard.commit();
    assert_eq!(node.in_flight(), 0, "a success never waits for a reaper");
    assert!(rx.try_recv().is_none(), "and it flies nothing");
}

/// A node WITHOUT a reaper keeps the old shape: nobody will compensate,
/// so the slot comes home at the settle.
/// The reaper must learn that the previous compensation attempt may
/// have landed HALFWAY.
///
/// The scope is cancelled WHILE the in-place compensation is in flight:
/// the compensation future is dropped mid-flight, whatever it had already
/// applied stays applied, and the reaper has to compensate AGAIN. The
/// event says so -- the difference between "compensate" and "compensate,
/// and the last attempt may have landed halfway" must not be silent.
#[test]
fn a_cancelled_compensation_tells_the_reaper_it_may_be_half_applied() {
    let (tx, rx) = LeaseChannel::pair(4);
    let node = SnubberNode::builder("lease/interrupted")
        .max_in_flight(1)
        .lease_sink(tx)
        .build();

    let mut fut = Box::pin(node.scoped_async(
        || async {
            // The compensation parks forever: the scope is cancelled
            // WHILE it is in flight.
            core::future::pending::<Result<(), &'static str>>().await
        },
        async { Err::<u32, &'static str>("work failed") },
    ));
    let waker = noop_waker();
    let mut cx = Context::from_waker(&waker);
    assert!(
        fut.as_mut().poll(&mut cx).is_pending(),
        "the work fails and the compensation parks"
    );

    // Cancel the scope mid-compensation.
    drop(fut);

    let delivery = rx.try_recv().expect("the reaper was told");
    assert_eq!(delivery.event.kind, Some(FaultKind::ImplicitDrop));
    assert!(
        delivery.event.compensation_interrupted,
        "the reaper must know the previous attempt may have landed HALFWAY"
    );
    assert!(
        delivery.permit.is_some(),
        "the slot rides the delivery: the effect is still live"
    );
    assert_eq!(node.in_flight(), 1, "the slot is still counted");
    assert_eq!(
        node.compensation_interruptions(),
        1,
        "the node counts the interruption"
    );
    assert_eq!(
        node.rollback_phase().interrupted,
        1,
        "the live phase view shows it too"
    );

    // The reaper is done with the compensation: the slot comes home.
    drop(delivery);
    assert_eq!(node.in_flight(), 0);
}

/// A compensation that RAN TO THE END is not an interruption: the guard
/// is disarmed, nothing flies, and the counter stays at zero.
#[test]
fn a_finished_compensation_is_not_an_interruption() {
    let (tx, rx) = LeaseChannel::pair(16);
    let node = SnubberNode::builder("lease/finished")
        .lease_sink(tx)
        .build();

    let mut fut = std::pin::pin!(node
        .scoped_async(|| async { Ok::<(), &'static str>(()) }, async {
            Err::<u32, &'static str>("work failed")
        }),);
    let waker = noop_waker();
    let mut cx = Context::from_waker(&waker);
    match fut.as_mut().poll(&mut cx) {
        Poll::Ready(Err(SnubberError::Work(_))) => {}
        other => panic!("expected the work error, got {other:?}"),
    }
    assert!(
        rx.try_recv().is_none(),
        "a compensated transaction flies nothing: the reaper has no work"
    );
    assert_eq!(node.compensation_interruptions(), 0);
    assert_eq!(
        node.in_flight(),
        0,
        "the slot came home with the compensation"
    );
}

/// A death with NO in-place compensation is not an interruption either:
/// the flag says "the compensation was cut short", not "there was one".
#[test]
fn a_plain_death_is_not_an_interruption() {
    let (tx, rx) = LeaseChannel::pair(16);
    let node = SnubberNode::builder("lease/plain-death")
        .lease_sink(tx)
        .build();

    {
        let _guard = node.enter_auto(|| {}).expect("admit");
    }

    let delivery = rx.try_recv().expect("the reaper was told");
    assert_eq!(delivery.event.kind, Some(FaultKind::ImplicitDrop));
    assert!(
        !delivery.event.compensation_interrupted,
        "no compensation ran, so nothing was interrupted"
    );
    assert_eq!(node.compensation_interruptions(), 0);
}

#[test]
fn a_node_without_a_reaper_releases_the_slot_at_the_settle() {
    let node = SnubberNode::builder("lease/no-sink")
        .max_in_flight(1)
        .build();

    {
        let _guard = node.enter_auto(|| {}).expect("admit");
    }

    assert_eq!(
        node.in_flight(),
        0,
        "nobody will compensate: the slot comes home now"
    );
    assert_eq!(node.stats().implicit_drops, 1, "the death is still booked");
}

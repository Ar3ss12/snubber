//! The slot outlives the death: the bulkhead bounds the LIVE EFFECT.
//!
//! Before 0.8.5 the guard released its slot at the settle, so a cancelled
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

use snubber::{EnterError, FaultKind, LeaseChannel, SnubberNode};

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
        .max_in_flight(4)
        .lease_sink(tx)
        .build();

    {
        let mut guard = node.enter_auto(|| {}).expect("admit");
        guard.set_context(111);
        // The first death fills the mailbox.
    }
    {
        let mut guard = node.enter_auto(|| {}).expect("admit");
        guard.set_context(222);
        // The second death overflows it.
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
        1,
        "the undelivered delivery dropped its permit: only the DELIVERED \
         death still holds a slot"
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

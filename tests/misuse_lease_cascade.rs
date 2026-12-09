//! The CASCADE: a slow reaper holds the slots, and the bulkhead becomes a
//! wall of dead transactions.
//!
//! The slot law (0.9.0) says the slot travels INTO the delivery and comes
//! home when the delivery dies -- because the EFFECT of the transaction is
//! still live until the compensation is done. That is mathematically honest
//! and it has a production price: if the reaper is slower than the traffic
//! (a compensation gateway that stalls), the slots stay held, `in_flight()`
//! never falls, and NEWCOMING work is refused with `BulkheadFull`.
//!
//! The crate does not hide the price -- the occupancy is visible
//! (`in_flight()`), the backlog is visible (`LeaseSender::pending()`), and
//! the refusal is the SAME bulkhead that bounds the live work. These tests
//! pin the shape, so the guide cannot drift into a promise the code does
//! not keep.

use snubber::{EnterError, LeaseChannel, SnubberNode};

#[test]
fn a_slow_reaper_holds_the_bulkhead_full() {
    let (tx, rx) = LeaseChannel::pair(16);
    let node = SnubberNode::builder("cascade")
        .max_in_flight(4)
        .lease_sink(tx.clone())
        .build();

    // Four transactions die and NOBODY takes their notices: the reaper is
    // busy (or dead) and the compensation has not run yet.
    for order in 0..4u64 {
        let mut guard = node.enter_auto(|| {}).expect("admitted");
        guard.set_context(order);
        guard.abort("planned_cancel");
    }

    assert_eq!(
        node.in_flight(),
        4,
        "the dead transactions still hold their slots: the effect is live until \
         the compensation is done"
    );
    assert_eq!(
        tx.pending(),
        4,
        "the notices are queued -- the backlog is visible from the sender side"
    );

    // A newcomer is refused: the bulkhead is FULL of dead work.
    let err = match node.enter_auto(|| {}) {
        Ok(_) => panic!("the bulkhead is full: the newcomer must be refused"),
        Err(err) => err,
    };
    assert!(
        matches!(err, EnterError::BulkheadFull),
        "the refusal must name the bulkhead, got {err:?}"
    );
    assert_eq!(
        node.stats().bulkhead_rejections,
        1,
        "the refusal is counted like any other"
    );
    drop(rx);
}

#[test]
fn the_cascade_ends_when_the_reaper_acknowledges() {
    let (tx, rx) = LeaseChannel::pair(16);
    let node = SnubberNode::builder("cascade_recovery")
        .max_in_flight(4)
        .lease_sink(tx.clone())
        .build();

    {
        let guard = node.enter_auto(|| {}).expect("admitted");
        guard.abort("planned_cancel");
    }
    assert_eq!(node.in_flight(), 1, "the slot travels with the delivery");

    // The reaper takes the notice and PROVES the compensation ran.
    let delivery = rx.recv().expect("one death notice");
    assert_eq!(
        node.in_flight(),
        1,
        "the notice alone does not free the slot -- the delivery still carries it"
    );
    let _ = delivery.settle_compensated();

    assert_eq!(
        node.in_flight(),
        0,
        "the acknowledged delivery comes home: the slot is released"
    );
    assert_eq!(
        node.compensated_deliveries(),
        1,
        "the compensation is PROVEN, not assumed"
    );
    assert_eq!(node.uncompensated_deliveries(), 0);

    // The bulkhead breathes again.
    assert!(
        node.enter_auto(|| {}).is_ok(),
        "the bulkhead is not a wall once the compensation is done"
    );
}

#[test]
fn the_cascade_is_a_refusal_point_not_a_deadlock() {
    // The crate does not HANG: the newcomer is refused promptly, and the
    // node keeps its books. A cascade that deadlocked the caller would be
    // a different (worse) failure mode than a refusal.
    let (tx, rx) = LeaseChannel::pair(16);
    let node = SnubberNode::builder("cascade_prompt")
        .max_in_flight(1)
        .lease_sink(tx.clone())
        .build();

    let guard = node.enter_auto(|| {}).expect("admitted");
    guard.abort("planned_cancel");

    let started = std::time::Instant::now();
    let err = match node.enter_auto(|| {}) {
        Ok(_) => panic!("the bulkhead is full: the newcomer must be refused"),
        Err(err) => err,
    };
    assert!(matches!(err, EnterError::BulkheadFull));
    assert!(
        started.elapsed() < std::time::Duration::from_millis(500),
        "the refusal must be PROMPT: the caller is shed, not parked"
    );
    drop(rx);
}

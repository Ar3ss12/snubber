//! Layer 2 (alloc): the law of the erased slot.
//!
//! `enter_*` means ONE thing: you took a bulkhead slot and you HOLD it
//! until `commit()` / `abort()` / `Drop`. The probe admission is not
//! an `enter_*` at all — it is `arm_probe*` — and its guard owns
//! the ROLLBACK only, never the slot. The guard TYPE says which one you
//! hold (`ErasedGuard<HoldingSlot>` vs `ErasedGuard<ProbeSlot>`), and
//! `holds_slot()` answers the question out loud.

#![cfg(feature = "alloc")]

use snubber::{EnterError, SnubberError, SnubberNode};

/// The probe guard owns the rollback, never the slot.
#[test]
fn a_probe_guard_does_not_hold_the_slot() {
    let node = SnubberNode::builder("slots/probe").max_in_flight(1).build();
    let probe = node.arm_probe_auto(|| {}).expect("admitted");
    assert!(
        !probe.holds_slot(),
        "a probe guard owns the ROLLBACK, never the bulkhead slot"
    );
    assert_eq!(
        node.lane_in_flight(),
        [0, 0, 0],
        "the probe released the slot at admission"
    );
    probe.commit();
}

/// The holding guard holds the slot until it settles, and `max_in_flight`
/// is a real ceiling over live erased transactions.
#[test]
fn a_holding_guard_holds_the_slot() {
    let node = SnubberNode::builder("slots/holding")
        .max_in_flight(1)
        .build();

    let hold = node.enter_erased_auto(|| {}).expect("admitted");
    assert!(hold.holds_slot(), "an enter_* guard holds the slot");
    assert_eq!(node.lane_in_flight(), [0, 1, 0], "the slot is booked");

    let second = node.enter_erased_auto(|| {});
    assert!(
        matches!(second, Err(EnterError::BulkheadFull)),
        "a second live transaction past the ceiling is refused, got {second:?}"
    );

    hold.commit();
    assert_eq!(node.lane_in_flight(), [0, 0, 0], "commit returned the slot");
    node.enter_erased_auto(|| {})
        .expect("admitted after the release")
        .commit();
}

/// Live probe guards do not consume ceiling seats: the ceiling bounds
/// ADMISSIONS on the probe path.
#[test]
fn live_probe_guards_do_not_consume_a_ceiling_seat() {
    let node = SnubberNode::builder("slots/probe/ceiling")
        .max_in_flight(1)
        .build();

    let a = node.arm_probe_auto(|| {}).expect("probe a");
    let b = node
        .arm_probe_auto(|| {})
        .expect("a live probe guard must not occupy the ceiling");
    assert_eq!(node.lane_in_flight(), [0, 0, 0], "both probes released");

    a.commit();
    b.commit();
}

/// `spawn_guarded` follows the HOLDING law: the worker holds the slot for
/// its whole life, so `max_in_flight(1)` really bounds ONE live worker.
/// The old shape armed a probe and released the slot at entry, so two
/// workers ran at once on a node configured for one.
#[test]
fn spawn_guarded_bounds_live_workers() {
    let node = SnubberNode::builder("slots/spawn").max_in_flight(1).build();

    let (started_tx, started_rx) = std::sync::mpsc::channel::<()>();
    let (stop_tx, stop_rx) = std::sync::mpsc::channel::<()>();
    let (join, _handle) = node.spawn_guarded(
        || {},
        0u64,
        move |_conduit: snubber::TaskConduit<u64, ()>| {
            let _ = started_tx.send(());
            let _ = stop_rx.recv();
        },
    );

    started_rx
        .recv()
        .expect("the first worker is inside its work and holds the slot");
    assert_eq!(
        node.lane_in_flight(),
        [0, 1, 0],
        "the live worker holds the slot"
    );

    let (join2, _handle2) = node.spawn_guarded(
        || {},
        0u64,
        |_conduit: snubber::TaskConduit<u64, ()>| panic!("must never run"),
    );
    match join2.join().expect("the second worker thread") {
        Err(SnubberError::Admission(EnterError::BulkheadFull)) => {}
        other => panic!("the second worker must be refused, got {other:?}"),
    }

    let _ = stop_tx.send(());
    join.join()
        .expect("the first worker thread")
        .expect("admitted");
    assert_eq!(node.lane_in_flight(), [0, 0, 0], "the slot came home");
}

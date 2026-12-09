//! The slot ticket: the HTTP perimeter's primitive -- and its misuse family.
//!
//! The ticket is a DIFFERENT primitive from the guard: one slot, one
//! request, FOUR exits (commit / fail / cancel / the bare Drop). The bare
//! Drop is the dangerous one -- it is the exit where NO code runs (the
//! client hung up), and its MEANING is the node's policy.
//!
//! This family pins the contract from both sides:
//!
//! * the happy path: admit -> commit -> the slot comes home;
//! * the refusals: a full bulkhead and an open breaker, each booked
//!   EXACTLY once;
//! * the fail-closed DEFAULT: a bare drop on a strict node IS a fault;
//! * the declared benign class: three consecutive bare drops on a benign
//!   node leave the breaker Closed;
//! * the forgotten ticket: the slot comes home at the Drop (no leak);
//! * the `let _ = ...` permit: it dies immediately (no ghost slot);
//! * the node handle may die first: the `Arc` keeps the ledger alive and
//!   the settle still works;
//! * the ticket's own equation under a mixed script;
//! * the guard's books are untouched by the ticket's traffic.

use snubber::{BenignExits, BreakerState, EnterError, FaultKind, SnubberNode};

/// A perimeter node with room for `max` concurrent tickets.
fn node(max: usize) -> SnubberNode {
    SnubberNode::builder("perimeter").max_in_flight(max).build()
}

/// The same node, with the benign exit class DECLARED.
fn benign_node(max: usize) -> SnubberNode {
    SnubberNode::builder("perimeter")
        .max_in_flight(max)
        .benign_exits(BenignExits::ClientSide)
        .build()
}

#[test]
fn the_ticket_admits_commits_and_gives_the_slot_back() {
    let node = node(4);
    let permit = node.admit_slot().expect("admit");
    assert_eq!(node.in_flight(), 1, "the ticket holds the slot");
    assert_eq!(node.slot_started(), 1);
    assert_eq!(node.slot_live(), 1);
    permit.commit();
    assert_eq!(node.in_flight(), 0, "the slot came home");
    assert_eq!(node.slot_committed(), 1);
    assert_eq!(node.slot_failed(), 0);
    assert_eq!(node.slot_benign_releases(), 0);
    assert_eq!(node.slot_live(), 0);
}

#[test]
fn the_ticket_mints_its_own_coordinates() {
    let node = node(4);
    let first = node.admit_slot().expect("admit");
    let second = node.admit_slot().expect("admit");
    assert!(
        first.header().epoch < second.header().epoch,
        "the sequence is monotonic"
    );
    assert_eq!(first.header().epoch, first.header().task_id);
    first.commit();
    second.commit();
}

#[test]
fn the_ticket_refuses_a_full_bulkhead_and_books_it_once() {
    let node = node(1);
    let held = node.admit_slot().expect("first");
    let err = node.admit_slot().expect_err("the bulkhead is full");
    assert!(matches!(err, EnterError::BulkheadFull), "got {err:?}");
    assert_eq!(
        node.stats().bulkhead_rejections,
        1,
        "the refusal is booked exactly once"
    );
    assert_eq!(node.slot_started(), 1, "a refusal is NOT an admission");
    assert_eq!(node.in_flight(), 1, "the first ticket still holds the slot");
    held.commit();
    assert_eq!(node.in_flight(), 0);
}

#[test]
fn the_ticket_refuses_an_open_breaker_and_books_it_once() {
    let node = SnubberNode::builder("perimeter")
        .max_in_flight(4)
        .trip_after_failures(1)
        .build();
    // One failure trips the streak: Closed -> HalfOpen.
    node.admit_slot().expect("admit").fail(FaultKind::Timeout);
    assert_eq!(node.stats().breaker_state, BreakerState::HalfOpen);
    // The probe is admitted, and ITS failure re-opens the breaker.
    node.admit_slot().expect("probe").fail(FaultKind::Timeout);
    assert_eq!(node.stats().breaker_state, BreakerState::Open);
    let err = node.admit_slot().expect_err("the breaker is open");
    assert!(matches!(err, EnterError::BreakerOpen), "got {err:?}");
    assert_eq!(node.stats().breaker_rejections, 1, "booked once");
    assert_eq!(node.in_flight(), 0, "a refusal holds no slot");
    assert_eq!(node.slot_started(), 2, "the refusals are not admissions");
}

#[test]
fn a_bare_drop_on_a_strict_node_is_a_fault() {
    let node = node(4);
    {
        let _permit = node.admit_slot().expect("admit");
        // The permit dies here: nobody declared the exit.
    }
    let stats = node.stats();
    assert_eq!(stats.implicit_drops, 1, "the fail-closed default");
    assert_eq!(
        stats.reported[FaultKind::ImplicitDrop.index()],
        1,
        "the fault is booked as a kind"
    );
    assert_eq!(node.slot_failed(), 1);
    assert_eq!(node.slot_benign_releases(), 0);
    assert_eq!(node.in_flight(), 0, "the slot still came home");
}

#[test]
fn three_bare_drops_on_a_benign_node_leave_the_breaker_closed() {
    let node = SnubberNode::builder("perimeter")
        .max_in_flight(4)
        .trip_after_failures(1)
        .benign_exits(BenignExits::ClientSide)
        .build();
    for _ in 0..3 {
        let _permit = node.admit_slot().expect("admit");
    }
    assert_eq!(
        node.stats().breaker_state,
        BreakerState::Closed,
        "a client disconnect is not a failure"
    );
    assert_eq!(node.slot_benign_releases(), 3);
    assert_eq!(node.slot_failed(), 0);
    assert_eq!(node.stats().implicit_drops, 0, "no fault was written");
    assert_eq!(node.stats().reported[FaultKind::ImplicitDrop.index()], 0);
    assert_eq!(node.in_flight(), 0);
}

#[test]
fn a_cancel_does_not_feed_the_streak() {
    let node = SnubberNode::builder("perimeter")
        .max_in_flight(4)
        .trip_after_failures(1)
        .build();
    for _ in 0..3 {
        node.admit_slot().expect("admit").cancel();
    }
    assert_eq!(
        node.stats().breaker_state,
        BreakerState::Closed,
        "a cancel is not a failure"
    );
    assert_eq!(node.slot_benign_releases(), 3);
    assert_eq!(node.slot_failed(), 0);
}

#[test]
fn a_forgotten_ticket_does_not_leak_the_slot() {
    let node = benign_node(2);
    for _ in 0..50 {
        let _permit = node.admit_slot().expect("admit");
    }
    assert_eq!(
        node.in_flight(),
        0,
        "every forgotten ticket gave its slot back"
    );
    assert_eq!(node.slot_started(), 50);
    assert_eq!(node.slot_benign_releases(), 50);
    assert_eq!(node.slot_live(), 0);
}

#[test]
fn the_underscore_drop_kills_the_permit_immediately() {
    let node = benign_node(4);
    let _ = node.admit_slot().expect("admit");
    assert_eq!(
        node.in_flight(),
        0,
        "the underscore drops the permit at once"
    );
    assert_eq!(node.slot_benign_releases(), 1);
}

#[test]
fn the_ticket_outlives_the_node_handle() {
    let node = node(4);
    let permit = node.admit_slot().expect("admit");
    drop(node);
    // The node handle is gone: the permit's `Arc` keeps the ledger
    // alive, so the settle still works and does not panic.
    permit.commit();
}

#[test]
fn the_ticket_equation_holds_under_a_mixed_script() {
    let node = benign_node(8);
    node.admit_slot().expect("admit").commit();
    node.admit_slot().expect("admit").cancel();
    node.admit_slot().expect("admit").fail(FaultKind::Timeout);
    let _live_a = node.admit_slot().expect("admit");
    let _live_b = node.admit_slot().expect("admit");
    assert_eq!(node.slot_started(), 5);
    assert_eq!(node.slot_committed(), 1);
    assert_eq!(node.slot_failed(), 1);
    assert_eq!(node.slot_benign_releases(), 1);
    assert_eq!(node.slot_live(), 2);
    assert_eq!(
        node.slot_started(),
        node.slot_committed() + node.slot_failed() + node.slot_benign_releases() + node.slot_live(),
        "the ticket's equation"
    );
    assert_eq!(node.in_flight(), 2, "the live tickets hold the slots");
}

#[test]
fn the_ticket_does_not_touch_the_guard_books() {
    let node = node(4);
    node.admit_slot().expect("admit").commit();
    let stats = node.stats();
    assert_eq!(
        stats.total_started, 0,
        "the guard's admission column is untouched"
    );
    assert_eq!(
        stats.committed, 0,
        "the guard's committed column is untouched"
    );
    assert_eq!(
        stats.depth_at(4),
        0,
        "the cold frame's derived depth does not grow"
    );
}

#[test]
fn the_guard_and_the_ticket_share_one_occupancy() {
    let node = node(4);
    let guard = node.enter_auto(|| {}).expect("guard");
    let ticket = node.admit_slot().expect("ticket");
    assert_eq!(node.in_flight(), 2, "one book, two primitives");
    ticket.commit();
    assert_eq!(node.in_flight(), 1);
    guard.commit();
    assert_eq!(node.in_flight(), 0);
}

#[test]
fn a_benign_storm_poisons_nothing() {
    let node = benign_node(4);
    for _ in 0..200 {
        let _permit = node.admit_slot().expect("admit");
    }
    assert_eq!(
        node.stats().poison_recoveries,
        0,
        "the benign path takes no mutex"
    );
    assert_eq!(node.in_flight(), 0);
    assert_eq!(node.slot_benign_releases(), 200);
}

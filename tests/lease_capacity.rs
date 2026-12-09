//! The LEASE CAPACITY CONTRACT: the reaper mailbox must be able to hold
//! EVERY death notice the node can produce.
//!
//! A notice that does not fit is LOST FOREVER: the compensation never
//! runs, the node books `uncompensated_deliveries` and stays CRIT. The
//! crate therefore REFUSES a mailbox that is too small -- at build time,
//! with the numbers in the panic message.
//!
//! The law:
//!
//! | overflow policy | required capacity |
//! |---|---|
//! | `OverflowPolicy::RejectNew` (the default) | `max_in_flight` |
//! | `OverflowPolicy::EvictOldest` | `max_in_flight + 1` |
//!
//! and the promises are COUNTED: two nodes on one channel cannot
//! overcommit it, and a promise goes back when the node's LEDGER dies --
//! the queued notices hold that ledger, so the promise outlives the
//! node's handle.
//!
//! The structural fact behind the law: every queued delivery RIDES a
//! `LeasePermit`, so the pending notices never outnumber the occupied
//! slots -- `pending <= in_flight <= required`. A mailbox sized to the
//! requirement cannot overflow, whatever the reaper does.

use snubber::{FaultKind, LeaseChannel, LeaseEvent, OverflowPolicy, SnubberNode};

/// Build a node and swallow the panic it may raise.
///
/// The refusal is the CONTRACT: a misconfiguration is caught at build
/// time, so the test drives it deliberately and reads the message.
fn refused<F: FnOnce()>(f: F) -> String {
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
    let payload = match outcome {
        Ok(()) => panic!("the build refused"),
        Err(payload) => payload,
    };
    payload
        .downcast_ref::<String>()
        .cloned()
        .or_else(|| payload.downcast_ref::<&str>().map(|s| (*s).to_string()))
        .unwrap_or_default()
}

/// MISUSE: a mailbox one slot too small is REFUSED at build time.
#[test]
fn a_mailbox_too_small_for_the_node_is_refused_at_build_time() {
    let (tx, _rx) = LeaseChannel::pair(7);
    let message = refused(|| {
        let _ = SnubberNode::builder("lease/cap-small")
            .max_in_flight(8)
            .lease_sink(tx)
            .build();
    });
    assert!(
        message.contains("capacity 7") && message.contains("required 8"),
        "the refusal NAMES the numbers, so the reader can fix it: {message}"
    );
}

/// HAPPY PATH: a mailbox at the required capacity NEVER overflows.
///
/// The burst is the worst case: every slot dies at once and NO reaper
/// is draining the queue. The mailbox still holds every notice.
#[test]
fn a_mailbox_at_the_required_capacity_never_overflows() {
    const SLOTS: usize = 8;
    let (tx, rx) = LeaseChannel::pair(SLOTS);
    let node = SnubberNode::builder("lease/cap-ok")
        .max_in_flight(SLOTS)
        .lease_sink(tx.clone())
        .build();

    let mut guards = Vec::with_capacity(SLOTS);
    for i in 0..SLOTS {
        let mut guard = node.enter_auto(|| {}).expect("admit");
        guard.set_context(i as u64);
        guards.push(guard);
    }
    drop(guards); // SLOTS deaths at once, and nobody is draining

    assert_eq!(tx.dropped_full(), 0, "the mailbox held every notice");
    assert_eq!(rx.len(), SLOTS, "every death notice is queued");
    assert_eq!(
        node.uncompensated_deliveries(),
        0,
        "no transaction lost its compensation"
    );
}

/// The overbooking policy needs ONE more slot.
///
/// `EvictOldest` lets a newcomer in at `max_in_flight + 1`, so the
/// mailbox must hold that many notices too -- and it does.
#[test]
fn the_overbooking_policy_needs_one_more_slot() {
    const SLOTS: usize = 8;
    let (tx, rx) = LeaseChannel::pair(SLOTS + 1);
    let node = SnubberNode::builder("lease/cap-evict")
        .max_in_flight(SLOTS)
        .overflow(OverflowPolicy::EvictOldest)
        .lease_sink(tx.clone())
        .build();

    let mut guards = Vec::new();
    for i in 0..=SLOTS {
        let mut guard = node.enter_auto(|| {}).expect("admit");
        guard.set_context(i as u64);
        guards.push(guard);
    }
    assert_eq!(
        node.in_flight(),
        SLOTS + 1,
        "the policy really overbooked one slot: the mailbox must hold it"
    );
    drop(guards); // SLOTS + 1 deaths at once

    assert_eq!(tx.dropped_full(), 0, "the mailbox held every notice");
    assert_eq!(rx.len(), SLOTS + 1, "every death notice is queued");
}

/// MISUSE: under `EvictOldest` the requirement is `max_in_flight + 1`,
/// so a mailbox sized for `RejectNew` is one slot short -- and refused.
#[test]
fn the_overbooking_policy_refuses_a_mailbox_that_is_one_slot_short() {
    let (tx, _rx) = LeaseChannel::pair(8);
    let message = refused(|| {
        let _ = SnubberNode::builder("lease/cap-evict-small")
            .max_in_flight(8)
            .overflow(OverflowPolicy::EvictOldest)
            .lease_sink(tx)
            .build();
    });
    assert!(
        message.contains("required 9"),
        "the refusal names the requirement of the policy in force: {message}"
    );
}

/// MISUSE: two nodes on ONE channel cannot overcommit it.
#[test]
fn two_nodes_cannot_overcommit_one_mailbox() {
    let (tx, _rx) = LeaseChannel::pair(8);
    let _first = SnubberNode::builder("lease/shared-1")
        .max_in_flight(8)
        .lease_sink(tx.clone())
        .build();

    let message = refused(|| {
        let _ = SnubberNode::builder("lease/shared-2")
            .max_in_flight(8)
            .lease_sink(tx)
            .build();
    });
    assert!(
        message.contains("already promised 8"),
        "the refusal names the promise that is already taken: {message}"
    );
}

/// A mailbox that covers the SUM of the requirements takes both nodes.
#[test]
fn a_mailbox_that_covers_the_sum_takes_both_nodes() {
    let (tx, _rx) = LeaseChannel::pair(16);
    let first = SnubberNode::builder("lease/shared-ok-1")
        .max_in_flight(8)
        .lease_sink(tx.clone())
        .build();
    let second = SnubberNode::builder("lease/shared-ok-2")
        .max_in_flight(8)
        .lease_sink(tx)
        .build();
    drop((first, second));
}

/// The promise goes home with the node's LEDGER: a channel that is free
/// again can be promised to another node (a restart on the same channel).
#[test]
fn the_promise_goes_home_when_the_node_dies() {
    let (tx, _rx) = LeaseChannel::pair(8);
    {
        let _first = SnubberNode::builder("lease/restart-1")
            .max_in_flight(8)
            .lease_sink(tx.clone())
            .build();
    } // the node dies: its slots come back
    let _second = SnubberNode::builder("lease/restart-2")
        .max_in_flight(8)
        .lease_sink(tx)
        .build();
}

/// A node WITHOUT a reaper promises nothing: no mailbox, no refusal.
#[test]
fn a_node_without_a_reaper_promises_nothing() {
    let node = SnubberNode::builder("lease/no-sink")
        .max_in_flight(8)
        .build();
    assert!(node.lease_sink().is_none(), "no sink, no promise, no law");
}

/// THE PROMISE OUTLIVES THE NODE THAT TOOK IT.
///
/// The boundary the guide promises: "a promise goes back when the node's
/// LEDGER dies -- so a channel can be reused by the next node". The catch
/// is the QUEUE: the node dies, its death notices sit in the mailbox untouched,
/// and every notice carries a `LeasePermit` -- which holds the ledger, not
/// just the atomic book. So the ledger is still alive, the promise is
/// still held, and a second node on the same channel is refused: it would
/// otherwise put eight more notices into a queue that already holds eight.
#[test]
fn the_promise_outlives_the_node_that_took_it() {
    const SLOTS: usize = 8;
    let (tx, rx) = LeaseChannel::pair(SLOTS);
    {
        let node = SnubberNode::builder("lease/dead-node")
            .max_in_flight(SLOTS)
            // The breaker OFF: an implicit drop is a FAULT kind, and three
            // of them would trip the breaker and refuse the fourth
            // admission -- a different law, not the one under test here.
            .trip_after_failures(0)
            .lease_sink(tx.clone())
            .build();
        for i in 0..SLOTS {
            let mut guard = node.enter_auto(|| {}).expect("admit");
            guard.set_context(i as u64);
        } // SLOTS deaths; SLOTS notices are queued
    } // the node handle is gone -- the notices still hold the ledger

    assert_eq!(rx.len(), SLOTS, "the notices are still queued");

    let message = refused(|| {
        let _ = SnubberNode::builder("lease/second-node")
            .max_in_flight(SLOTS)
            .lease_sink(tx.clone())
            .build();
    });
    assert!(
        message.contains("already promised 8"),
        "the promise is still held by the queued notices: {message}"
    );

    // The reaper takes the notices: the last permit goes, the ledger dies
    // with it, and only THEN does the promise come home.
    while rx.try_recv().is_some() {}
    let _second = SnubberNode::builder("lease/second-node")
        .max_in_flight(SLOTS)
        .lease_sink(tx.clone())
        .build();
}

/// The ONE way left to overflow a node-bound mailbox: a slot-less
/// event. It holds no slot, so nothing bounds it -- and the loss is
/// BOOKED, never silent.
#[test]
fn a_slotless_event_is_the_only_way_to_overflow_a_node_bound_mailbox() {
    let (tx, _rx) = LeaseChannel::pair(1);
    let node = SnubberNode::builder("lease/slotless")
        .max_in_flight(1)
        .lease_sink(tx.clone())
        .build();
    assert!(LeaseChannel::fire(
        &tx,
        LeaseEvent::new(9, 0, Some(FaultKind::ImplicitDrop), 0)
    ));
    {
        let guard = node.enter_auto(|| {}).expect("admit");
        drop(guard);
    }
    assert_eq!(tx.dropped_full(), 1, "the sender counts the loss");
    assert_eq!(
        node.reported()[FaultKind::BufferOverflow.index()],
        1,
        "the node books the loss in its own books"
    );
    assert_eq!(
        node.uncompensated_deliveries(),
        1,
        "nobody will ever compensate that transaction"
    );
}

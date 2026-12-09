//! The guard -> lease binding: the node reports every NON-COMMIT settle of a
//! typed guard as a `LeaseEvent` (stage + business context + fault kind),
//! and a full mailbox is booked in the node instead of vanishing.

use snubber::{FaultKind, LeaseChannel, LeaseEvent, SnubberNode, TimeoutCheck};

#[test]
fn an_implicit_drop_fires_the_lease_with_stage_and_context() {
    let (tx, rx) = LeaseChannel::pair(16);
    let node = SnubberNode::builder("lease").lease_sink(tx).build();

    {
        let mut guard = node.enter_auto(|| {}).expect("admit");
        guard.checkpoint(2, "gateway_charged");
        guard.set_context(4242);
        // Dropped without commit: the node books ImplicitDrop and flies
        // exactly ONE lease event.
    }

    let ev = rx.try_recv().expect("reaper sees the death").event;
    assert_eq!(ev.stage, 2, "the reaper knows HOW FAR the transaction got");
    assert_eq!(ev.kind, Some(FaultKind::ImplicitDrop));
    assert_eq!(ev.context, 4242, "the reaper knows WHAT to compensate");
    assert!(rx.try_recv().is_none(), "exactly one event, no duplicates");
}

#[test]
fn a_commit_is_silent() {
    let (tx, rx) = LeaseChannel::pair(16);
    let node = SnubberNode::builder("lease").lease_sink(tx).build();

    let mut guard = node.enter_auto(|| {}).expect("admit");
    guard.checkpoint(1, "started");
    guard.commit();

    assert!(
        rx.try_recv().is_none(),
        "a committed transaction needs no compensation"
    );
}

#[test]
fn a_planned_abort_fires_the_lease_without_a_fault_kind() {
    let (tx, rx) = LeaseChannel::pair(16);
    let node = SnubberNode::builder("lease").lease_sink(tx).build();

    let mut guard = node.enter_auto(|| {}).expect("admit");
    guard.checkpoint(2, "gateway_charged");
    guard.abort("db_error");

    let ev = rx.try_recv().expect("the reaper MUST hear the abort").event;
    assert_eq!(ev.stage, 2);
    assert_eq!(
        ev.kind, None,
        "a planned abort books no fault kind (only explicit_aborts)"
    );
}

#[test]
fn a_watchdog_timeout_fires_the_lease_with_the_timeout_kind() {
    let (tx, rx) = LeaseChannel::pair(16);
    let node = SnubberNode::builder("lease")
        .lease_sink(tx)
        .timeout_ms(1)
        .build();

    let mut guard = node.enter_auto(|| {}).expect("admit");
    guard.checkpoint(2, "gateway_charged");
    // MIRI-SLEEP: a WALL-CLOCK BUDGET, not an ordering barrier -- the
    // deadline has to PASS before the watchdog may fire; no thread is
    // ordered by this sleep.
    std::thread::sleep(std::time::Duration::from_millis(20));
    let verdict = match guard.check_timeout() {
        Err(v) => v,
        Ok(_) => panic!("the deadline must fire"),
    };
    assert_eq!(verdict, TimeoutCheck::TimedOut);

    let ev = rx.try_recv().expect("the reaper sees the timeout").event;
    assert_eq!(ev.kind, Some(FaultKind::Timeout));
    assert_eq!(ev.stage, 2);
}

#[test]
fn a_panicking_body_still_reaches_the_reaper() {
    let (tx, rx) = LeaseChannel::pair(16);
    let node = SnubberNode::builder("lease").lease_sink(tx).build();

    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut guard = node.enter_auto(|| {}).expect("admit");
        guard.checkpoint(2, "gateway_charged");
        panic!("boom");
    }));
    assert!(outcome.is_err(), "the body panicked");

    let ev = rx
        .try_recv()
        .expect("the reaper learns about the panic too")
        .event;
    assert_eq!(ev.stage, 2);
    assert_eq!(
        ev.kind,
        Some(FaultKind::ImplicitDrop),
        "the guard cannot tell a panic from an early return at Drop time"
    );
}

/// A FULL mailbox is a lost compensation -- and the loss is BOOKED.
///
/// A node-bound sink cannot overflow on its own: the builder refuses a
/// mailbox that is too small, and every notice the node produces rides a
/// slot it occupies. The ONE way left is a slot-less event (a bare
/// `LeaseEvent` fired into the same channel): it holds no slot, so
/// nothing bounds it.
#[test]
fn a_full_mailbox_is_booked_in_the_node() {
    let (tx, rx) = LeaseChannel::pair(1);
    let node = SnubberNode::builder("lease")
        .max_in_flight(1)
        .lease_sink(tx.clone())
        .build();

    // The slot-less event takes the only slot: it holds no slot, so the
    // capacity contract cannot bound it.
    assert!(
        LeaseChannel::fire(&tx, LeaseEvent::new(9, 0, Some(FaultKind::ImplicitDrop), 0)),
        "the slot-less event took the only slot"
    );

    {
        let mut guard = node.enter_auto(|| {}).expect("admit");
        guard.checkpoint(1, "first");
        // The death notice does not fit: it is LOST.
    }

    let reported = node.reported();
    assert_eq!(
        reported[FaultKind::BufferOverflow.index()],
        1,
        "the lost lease event is VISIBLE in the node, not silently dropped"
    );
    assert_eq!(tx.dropped_full(), 1, "the sender counts the overflow too");

    let ev = rx.try_recv().expect("the slot-less event survived").event;
    assert_eq!(ev.stage, 0, "the survivor is the slot-less event");
}

#[test]
fn a_context_may_be_set_after_the_admission() {
    let (tx, rx) = LeaseChannel::pair(16);
    let node = SnubberNode::builder("lease").lease_sink(tx).build();

    {
        let mut guard = node.enter_auto(|| {}).expect("admit");
        // The order id only exists AFTER step 1 of the business flow.
        guard.set_context(777);
        guard.checkpoint(2, "gateway_charged");
        assert_eq!(guard.context(), 777);
    }

    let ev = rx.try_recv().expect("event").event;
    assert_eq!((ev.stage, ev.context), (2, 777));
}

#[test]
fn a_checkpoint_carries_the_stage_the_label_and_the_context() {
    let (tx, rx) = LeaseChannel::pair(16);
    let node = SnubberNode::builder("lease").lease_sink(tx).build();

    {
        let mut guard = node.enter_auto(|| {}).expect("admit");
        guard.checkpoint_ctx(3, "ledger_committed", 88);
        assert_eq!(guard.stage(), 3);
        assert_eq!(guard.stage_label(), Some("ledger_committed"));
        assert_eq!(guard.context(), 88);
    }

    let ev = rx.try_recv().expect("event").event;
    assert_eq!((ev.stage, ev.context), (3, 88));
}

#[test]
fn a_node_without_a_sink_still_settles_normally() {
    let node = SnubberNode::builder("no-lease").build();

    {
        let mut guard = node.enter_auto(|| {}).expect("admit");
        guard.checkpoint(1, "x");
    }

    assert_eq!(
        node.reported()[FaultKind::ImplicitDrop.index()],
        1,
        "the node books the implicit drop exactly as before"
    );
    assert!(node.lease_sink().is_none());
}

#[test]
fn a_lease_event_is_built_through_its_constructor() {
    let ev = LeaseEvent::new(11, 2, Some(FaultKind::Timeout), 99);
    assert_eq!(ev.task_id, 11);
    assert_eq!(ev.stage, 2);
    assert_eq!(ev.kind, Some(FaultKind::Timeout));
    assert_eq!(ev.context, 99);
}

//! The guard settles EXACTLY ONCE -- and every mistake in that direction
//! leaves a MARK.
//!
//! A guard is a transaction, not a value: it holds a bulkhead slot, it
//! owns the rollback, and it settles ONCE. A careless caller breaks that
//! in three ways, and each of them must leave a mark the operator can
//! read:
//!
//! * **forget the guard** (`mem::forget`, a `Box` that leaks, a
//!   `std::mem::forget` in a panic path): the slot is held FOREVER. The
//!   crate cannot stop it -- but it must not HIDE it: the slot stays
//!   counted, the next arrival is refused, and `in_flight()` names the
//!   stuck state;
//! * **forget to settle** (the guard simply goes out of scope): the
//!   rollback runs ONCE and the death is booked as `ImplicitDrop` --
//!   the flight recorder names the epoch, the task and the kind;
//! * **keep working after the deadline**: `check_timeout()` consumes the
//!   guard, runs the rollback and books the `Timeout` -- once. The
//!   caller must stop, and the books show it stopped.
//!
//! The law at the bottom: every STARTED transaction is accounted for
//! exactly once (committed + aborted + dropped + timed out). A guard
//! that settled twice, or a start that vanished, breaks the identity --
//! and the identity is what makes the telemetry trustworthy.

use snubber::{FaultKind, FlightTape, SnubberNode, TimeoutCheck};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

/// A rollback body that counts its own runs.
///
/// The library SWALLOWS a panic inside a rollback body (under `std`), so
/// no assertion may live in the body: the body publishes a counter and
/// the test thread reads it.
fn counting_body(hits: &Arc<AtomicU64>) -> impl FnOnce() {
    let counter = Arc::clone(hits);
    move || {
        counter.fetch_add(1, Ordering::SeqCst);
    }
}

#[test]
fn a_forgotten_guard_holds_its_slot_and_the_node_says_so() {
    let node = SnubberNode::builder("guard/forgotten")
        .max_in_flight(1)
        .build();
    let hits = Arc::new(AtomicU64::new(0));

    // The carelessness: the guard is leaked. The crate cannot stop it
    // (no unsafe, no kill), so the slot must stay COUNTED -- a leaked
    // guard is a VISIBLE stuck state, never a silent free slot.
    {
        let guard = node.enter_auto(counting_body(&hits)).expect("admitted");
        std::mem::forget(guard);
    }
    assert_eq!(
        node.in_flight(),
        1,
        "a forgotten guard still holds its slot: the bulkhead must not pretend it is free"
    );

    // The next arrival is refused -- the ceiling is honest.
    let body_hits = Arc::new(AtomicU64::new(0));
    let err = match node.enter_auto(counting_body(&body_hits)) {
        Ok(_) => panic!("the slot is held: the admission must be refused"),
        Err(err) => err,
    };
    assert_eq!(err, snubber::EnterError::BulkheadFull);
    assert_eq!(
        body_hits.load(Ordering::SeqCst),
        0,
        "a refused admission never arms the hardware"
    );
    assert_eq!(node.stats().bulkhead_rejections, 1);
    assert_eq!(
        node.stats().total_started,
        1,
        "the forgotten guard is one started transaction: it is not lost, it is stuck"
    );
    assert_eq!(
        hits.load(Ordering::SeqCst),
        0,
        "a forgotten guard never ran its rollback -- the crate cannot invent one"
    );
}

#[test]
fn the_underscore_drops_the_guard_immediately() {
    // The footgun the compiler cannot fully prevent: `let _ = ...` binds
    // NOTHING, so the guard is dropped AT THE END OF THE STATEMENT -- the
    // rollback runs right there, the slot is gone, and the transaction the
    // caller believes it armed is already dead.
    //
    // The compiler's `unused_must_use` lint sees the Result, not the
    // guard; the `let_underscore_drop` lint (allow-by-default) sees the
    // guard. That is why the guard carries its own `#[must_use]` message
    // naming this shape, and why this test pins the CONSEQUENCE: a
    // careless reader must be able to SEE what the underscore costs.
    let node = SnubberNode::builder("guard/underscore")
        .max_in_flight(1)
        .build();
    let hits = Arc::new(AtomicU64::new(0));

    let _ = node.enter_auto(counting_body(&hits)).expect("admitted");

    assert_eq!(
        hits.load(Ordering::SeqCst),
        1,
        "the underscore dropped the guard at the end of the statement: the rollback \
         already ran, before any work could happen"
    );
    assert_eq!(
        node.in_flight(),
        0,
        "the slot is gone: the transaction is NOT live"
    );
    assert_eq!(
        node.stats().implicit_drops,
        1,
        "the node books it as an implicit drop: the death is visible"
    );

    // The CORRECT shape: a named binding keeps the transaction alive.
    let hits2 = Arc::new(AtomicU64::new(0));
    let guard = node.enter_auto(counting_body(&hits2)).expect("admitted");
    assert_eq!(node.in_flight(), 1, "a named guard holds its slot");
    assert_eq!(
        hits2.load(Ordering::SeqCst),
        0,
        "the rollback has not run: the transaction is alive"
    );
    guard.commit();
    assert_eq!(hits2.load(Ordering::SeqCst), 0);
}

#[test]
fn a_committed_transaction_never_runs_the_rollback_body() {
    let node = SnubberNode::builder("guard/commit").build();
    let hits = Arc::new(AtomicU64::new(0));
    {
        let guard = node.enter_auto(counting_body(&hits)).expect("admitted");
        guard.commit();
    }
    assert_eq!(hits.load(Ordering::SeqCst), 0, "a commit needs no rollback");
    assert_eq!(node.stats().committed, 1);
    assert_eq!(node.stats().implicit_drops, 0);
    assert_eq!(node.in_flight(), 0, "the commit gave the slot back");
}

#[test]
fn an_implicit_drop_runs_the_rollback_body_exactly_once() {
    let node = SnubberNode::builder("guard/implicit").build();
    let hits = Arc::new(AtomicU64::new(0));
    {
        let _guard = node.enter(7, 77, counting_body(&hits)).expect("admitted");
        // The scope ends without a commit: the early return, the `?`, the
        // unwinding panic -- the crate cannot tell those three apart.
    }
    assert_eq!(
        hits.load(Ordering::SeqCst),
        1,
        "the rollback runs ONCE: a second run would undo twice"
    );
    let stats = node.stats();
    assert_eq!(stats.implicit_drops, 1);
    assert_eq!(stats.committed, 0);
    assert_eq!(node.in_flight(), 0, "the slot came back with the rollback");

    // The death is NAMED: the last fault carries the coordinates.
    let last = stats
        .last_fault
        .expect("an implicit drop is recorded in the node's books");
    assert_eq!(last.kind, FaultKind::ImplicitDrop);
    assert_eq!(last.header.epoch, 7);
    assert_eq!(last.header.task_id, 77);
}

#[test]
fn the_flight_recorder_keeps_the_newest_events_and_never_panics() {
    // The recorder is a FIXED array: it must hold the LAST N events in
    // order (the newest ones are the ones worth keeping), and a tape
    // sized from a config value must survive a zero.
    let mut tape: FlightTape<4> = FlightTape::new();
    for task in 0..10u64 {
        tape.record_code(3, task, task as u32);
    }
    assert_eq!(tape.len(), 4, "a full tape holds exactly N cells");
    assert_eq!(tape.capacity(), 4);
    assert!(tape.is_full());
    assert!(!tape.is_empty(), "a full tape is never empty");
    assert_eq!(
        tape.oldest().map(|entry| entry.task_id),
        Some(6),
        "the oldest events are overwritten: the tape keeps the LAST N"
    );
    assert_eq!(tape.newest().map(|entry| entry.task_id), Some(9));
    assert_eq!(
        tape.last_with_code(9).map(|entry| entry.task_id),
        Some(9),
        "last_with_code walks NEWEST first: that is the question an error handler asks"
    );
    assert_eq!(
        tape.last_with_code(42),
        None,
        "a code nobody wrote has no entry"
    );

    // A zero-sized tape records nothing instead of panicking.
    let mut empty: FlightTape<0> = FlightTape::new();
    empty.record_code(1, 1, 1);
    assert_eq!(empty.len(), 0);
    assert!(empty.is_empty());
    assert!(!empty.is_full(), "N = 0 is never full");
    assert_eq!(empty.newest(), None);
}

#[test]
fn a_timeout_settles_the_guard_exactly_once() {
    let node = SnubberNode::builder("guard/timeout").timeout_ms(20).build();
    let hits = Arc::new(AtomicU64::new(0));
    let guard = node.enter_auto(counting_body(&hits)).expect("admitted");

    // The deadline is a WALL BUDGET, not an ordering: the test burns it
    // on purpose, then asks.
    std::thread::sleep(std::time::Duration::from_millis(120));
    let verdict = match guard.check_timeout() {
        Ok(_) => panic!("the deadline passed: the guard must report the timeout"),
        Err(verdict) => verdict,
    };
    assert_eq!(
        verdict,
        TimeoutCheck::TimedOut,
        "the deadline passed: the guard must name the cause"
    );
    assert_eq!(
        hits.load(Ordering::SeqCst),
        1,
        "the timeout ran the rollback ONCE"
    );
    let stats = node.stats();
    assert_eq!(stats.timeouts_fired, 1);
    assert_eq!(
        stats.implicit_drops, 0,
        "a timed-out guard was SETTLED, not dropped: it must not be counted twice"
    );
    assert_eq!(node.in_flight(), 0, "the settle gave the slot back");
}

#[test]
fn a_deadline_that_did_not_pass_keeps_the_guard_usable() {
    let node = SnubberNode::builder("guard/within")
        .timeout_ms(60_000)
        .build();
    let hits = Arc::new(AtomicU64::new(0));
    let guard = node.enter_auto(counting_body(&hits)).expect("admitted");
    let guard = match guard.check_timeout() {
        Ok(guard) => guard,
        Err(verdict) => panic!("the deadline is a minute away: {verdict:?}"),
    };
    assert_eq!(
        hits.load(Ordering::SeqCst),
        0,
        "a check inside the budget settles nothing"
    );
    assert_eq!(node.in_flight(), 1, "the guard still holds its slot");
    // The guard came back: it is still the caller's transaction.
    guard.commit();
    assert_eq!(hits.load(Ordering::SeqCst), 0);
    assert_eq!(node.in_flight(), 0);
    assert_eq!(node.stats().timeouts_fired, 0);
}

#[test]
fn every_started_transaction_is_accounted_for_exactly_once() {
    // The identity that makes the telemetry trustworthy:
    //   started == committed + aborted + dropped + timed out
    // A settle that runs twice, or a start that vanishes, breaks it.
    let node = SnubberNode::builder("guard/conservation")
        .timeout_ms(20)
        .max_in_flight(8)
        .build();
    let hits = Arc::new(AtomicU64::new(0));

    // 1. A clean transaction.
    node.enter_auto(counting_body(&hits))
        .expect("admitted")
        .commit();
    // 2. A planned cancellation.
    node.enter_auto(counting_body(&hits))
        .expect("admitted")
        .abort("planned");
    // 3. An early return (the implicit drop).
    {
        let _guard = node.enter_auto(counting_body(&hits)).expect("admitted");
    }
    // 4. A deadline blown.
    let guard = node.enter_auto(counting_body(&hits)).expect("admitted");
    std::thread::sleep(std::time::Duration::from_millis(120));
    let _ = guard.check_timeout();

    let stats = node.stats();
    assert_eq!(stats.total_started, 4, "four transactions started");
    assert_eq!(stats.committed, 1);
    assert_eq!(stats.explicit_aborts, 1);
    assert_eq!(stats.implicit_drops, 1);
    assert_eq!(stats.timeouts_fired, 1);
    assert_eq!(
        stats.total_started,
        stats.committed + stats.explicit_aborts + stats.implicit_drops + stats.timeouts_fired,
        "every started transaction is accounted for EXACTLY once"
    );
    assert_eq!(
        hits.load(Ordering::SeqCst),
        3,
        "the rollback ran for the ABORT, the DROP and the TIMEOUT -- and for nothing else\
         (a commit undoes nothing)"
    );
    assert_eq!(node.in_flight(), 0, "every slot came back");
}

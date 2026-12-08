//! The refusal MAP: every mistake gets its OWN name.
//!
//! A careless caller makes ONE mistake and then reacts to the WRONG
//! signal: it sleeps on a rate limit (the bucket refills in a second, so
//! the sleep is wasted), it retries a replayed packet forever (the packet
//! will NEVER be fresh again), it waits out an oversized payload (the
//! payload will NEVER fit) or it backs off on a dead backend (the
//! backend will not come back by itself).
//!
//! The crate's contract: the refusal NAMES the cause, the cause names
//! the reaction, and the reaction is the ONLY correct one:
//!
//! | mistake | refusal | reaction | why |
//! |---|---|---|---|
//! | too many requests | `RateLimited` | back off | the bucket refills |
//! | no free slot | `BulkheadFull` | back off | a slot frees |
//! | replayed packet | `StaleEpoch` | IGNORE | it will never be fresh |
//! | oversized payload | `PayloadBudgetExceeded` | fix the input | it will never fit |
//! | broken invariant | `InvariantBreach` | fix the input | the predicate will not pass |
//! | dead backend | `BreakerOpen` | FAIL FAST | it will not come back by itself |
//!
//! A wrong name is a wrong reaction, and a wrong reaction is a storm.
//! These tests pin the MAP -- the classification, the counters and the
//! conservation -- so a careless caller cannot mistake one cause for
//! another.

use snubber::{classify, retry_after_ms, EnterError, FaultKind, Refusal, SnubberNode};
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

/// `expect_err` needs `Debug` on the Ok type, and the guard has none
/// (it is a transaction, not a value). Take the error by hand.
fn refusal<T>(result: Result<T, EnterError>, context: &str) -> EnterError {
    match result {
        Ok(_) => panic!("{context}: the admission SUCCEEDED but was expected to be refused"),
        Err(err) => err,
    }
}

#[test]
fn a_rate_limit_is_not_a_bulkhead_full() {
    let node = SnubberNode::builder("admission/rate")
        .max_in_flight(8)
        .rate_per_sec(1)
        .build();

    let hits = Arc::new(AtomicU64::new(0));
    let body = counting_body(&hits);
    let guard = node
        .enter_auto(body)
        .expect("the first request fits the bucket");
    assert_eq!(node.in_flight(), 1);

    // The second request in the same window: the BUCKET is empty. The
    // bulkhead still has seven free slots -- so the cause is the rate,
    // not the capacity.
    let hits2 = Arc::new(AtomicU64::new(0));
    let body2 = counting_body(&hits2);
    let err = refusal(node.enter_auto(body2), "the bucket is empty");
    assert_eq!(
        err,
        EnterError::RateLimited,
        "a token-bucket refusal must never read as a capacity refusal"
    );
    assert_eq!(
        hits2.load(Ordering::SeqCst),
        0,
        "a refused admission runs no body"
    );

    let stats = node.stats();
    assert_eq!(stats.rate_rejected, 1, "the rate has its OWN column");
    assert_eq!(
        stats.bulkhead_rejections, 0,
        "the bulkhead was never full -- the columns must not mirror each other"
    );
    assert_eq!(
        node.in_flight(),
        1,
        "the refused admission burned NO slot: only the first guard holds one"
    );
    assert_eq!(
        hits.load(Ordering::SeqCst),
        0,
        "the admitted body has not run yet"
    );
    guard.commit();
    assert_eq!(node.in_flight(), 0, "the commit gives the slot back");
}

#[test]
fn a_replayed_packet_is_ignored_not_retried() {
    let node = SnubberNode::builder("admission/stale").build();

    // Epoch 1 is fresh.
    {
        let guard = node.enter(1, 10, || {}).expect("epoch 1 is fresh");
        guard.commit();
    }
    // The SAME epoch again: a replay (or a reorder) from the wire.
    let hits = Arc::new(AtomicU64::new(0));
    let body = counting_body(&hits);
    let err = refusal(node.enter(1, 11, body), "epoch 1 is not fresh twice");
    assert_eq!(err, EnterError::StaleEpoch);
    assert_eq!(
        hits.load(Ordering::SeqCst),
        0,
        "a refused admission runs no body"
    );
    assert_eq!(
        classify(&err),
        Refusal::Ignore,
        "a replayed packet must be IGNORED: retrying it is a storm that never ends"
    );
    assert_eq!(
        retry_after_ms(&err),
        0,
        "there is nothing to wait for: the packet will never be fresh again"
    );
    assert_eq!(node.stats().stale_epochs_rejected, 1);

    // The refusal did NOT advance the gate: epoch 2 is still fresh.
    let guard = node
        .enter(2, 12, || {})
        .expect("the stale refusal must not consume the epoch");
    guard.commit();
}

#[test]
fn an_oversized_payload_never_reaches_the_hardware() {
    let node = SnubberNode::builder("admission/payload")
        .payload_budget(64)
        .build();

    let hits = Arc::new(AtomicU64::new(0));
    let body = counting_body(&hits);
    let err = refusal(
        node.enter_with_payload_budget(1, 20, 128, body),
        "128 bytes do not fit a 64-byte budget",
    );
    assert_eq!(err, EnterError::PayloadBudgetExceeded(128));
    assert_eq!(
        hits.load(Ordering::SeqCst),
        0,
        "the body is the HARDWARE: an oversized payload must never touch it"
    );
    assert_eq!(
        node.stats().total_started,
        0,
        "the refusal happened before the admission: no slot burned, no flight entry"
    );
    assert_eq!(node.in_flight(), 0);
    assert_eq!(
        classify(&err),
        Refusal::BadRequest,
        "an oversized payload is a bad request, not a capacity problem"
    );
    assert_eq!(
        retry_after_ms(&err),
        0,
        "waiting does not make a payload smaller"
    );

    // The budget is a PER-admission check, not a one-shot latch.
    let guard = node
        .enter_with_payload_budget(2, 21, 32, || {})
        .expect("32 bytes fit a 64-byte budget");
    guard.commit();
    assert_eq!(node.stats().total_started, 1);
}

#[test]
fn a_dead_backend_fails_fast_and_never_sleeps() {
    let node = SnubberNode::builder("admission/breaker").build();
    // The default Panic policy trips the breaker on the FIRST report --
    // the streak is never consulted.
    node.report(FaultKind::Panic, 1, 1);

    let hits = Arc::new(AtomicU64::new(0));
    let body = counting_body(&hits);
    let err = refusal(node.enter_auto(body), "the breaker is open");
    assert_eq!(err, EnterError::BreakerOpen);
    assert_eq!(
        hits.load(Ordering::SeqCst),
        0,
        "a refused admission runs no body"
    );
    assert_eq!(
        classify(&err),
        Refusal::FailFast,
        "a dead backend must NOT be answered with a sleep: it will not come back by itself"
    );
    assert_eq!(node.stats().breaker_rejections, 1);
}

#[test]
fn every_refusal_maps_to_exactly_one_reaction() {
    // The taxonomy, pinned. A refusal that maps to the wrong reaction is
    // a storm; a refusal with no reaction is a dropped error.
    let cases: &[(EnterError, Refusal, bool)] = &[
        (EnterError::BreakerOpen, Refusal::FailFast, true),
        (EnterError::BulkheadFull, Refusal::Backoff, true),
        (EnterError::RateLimited, Refusal::Backoff, true),
        (EnterError::QueueFull, Refusal::Backoff, true),
        (EnterError::MemoryPressure, Refusal::Backoff, true),
        (EnterError::StaleEpoch, Refusal::Ignore, false),
        (EnterError::QueueTtlExpired, Refusal::Ignore, false),
        (
            EnterError::InvariantBreach("bad"),
            Refusal::BadRequest,
            false,
        ),
        (
            EnterError::PayloadBudgetExceeded(1),
            Refusal::BadRequest,
            false,
        ),
        (EnterError::RollbackReentrant, Refusal::BadRequest, false),
    ];
    for (err, expected, paceable) in cases {
        assert_eq!(
            classify(err),
            *expected,
            "{err:?} maps to the wrong reaction"
        );
        let wait = retry_after_ms(err);
        assert_eq!(
            wait > 0,
            *paceable,
            "{err:?}: a paceable refusal must advise a wait, an unpaceable one must not"
        );
    }
}

#[test]
fn a_refusal_never_runs_the_body_and_never_burns_a_slot() {
    let node = SnubberNode::builder("admission/refusal")
        .max_in_flight(1)
        .build();

    // Fill the single slot, then pile refusals on top of it.
    let held = node.enter_auto(|| {}).expect("the only slot");
    let hits = Arc::new(AtomicU64::new(0));
    for _ in 0..5 {
        let body = counting_body(&hits);
        let err = refusal(node.enter_auto(body), "no slot left");
        assert_eq!(err, EnterError::BulkheadFull);
    }
    assert_eq!(
        hits.load(Ordering::SeqCst),
        0,
        "a refused admission runs no body: the hardware is never armed"
    );
    assert_eq!(
        node.in_flight(),
        1,
        "the five refusals burned no slot: only the live guard holds one"
    );
    assert_eq!(node.stats().bulkhead_rejections, 5);

    held.commit();
    assert_eq!(node.in_flight(), 0);
    // The slot came back: the next caller is admitted.
    let guard = node.enter_auto(|| {}).expect("the slot is free again");
    guard.commit();
}

#[test]
fn the_refusal_books_conserve() {
    // One node, every refusal kind, one conservation identity:
    // attempts == started + shed. Nothing vanishes, nothing is counted
    // twice (the rate column must NOT mirror into the bulkhead column).
    let node = SnubberNode::builder("admission/conservation")
        .max_in_flight(1)
        .build();

    // 1. One admitted transaction (the only slot is held).
    let held = node.enter_auto(|| {}).expect("admitted");
    // 2. One capacity refusal: the slot is taken.
    let _ = node.enter_auto(|| {});
    // 3. The slot comes back.
    held.commit();
    // 4. One fresh transaction, then one STALE refusal on the same epoch.
    {
        let guard = node.enter(1, 1, || {}).expect("fresh");
        guard.commit();
    }
    let _ = node.enter(1, 2, || {});

    let stats = node.stats();
    assert_eq!(
        stats.admission_total(),
        stats.total_started + stats.shed_total(),
        "the books must conserve: every attempt is a start or a shed"
    );
    assert_eq!(stats.total_started, 2, "the two admitted transactions");
    assert_eq!(stats.bulkhead_rejections, 1);
    assert_eq!(stats.stale_epochs_rejected, 1);
    assert_eq!(
        stats.shed_total(),
        2,
        "two refusals, two shed events -- none of them lost"
    );
    assert_eq!(stats.admission_total(), 4, "two starts + two sheds");

    // The rate column is a column of its OWN: a token-bucket refusal must
    // never be counted as a capacity refusal, or the telemetry lies about
    // the cause.
    let limited = SnubberNode::builder("admission/conservation/rate")
        .max_in_flight(8)
        .rate_per_sec(1)
        .build();
    let guard = limited.enter_auto(|| {}).expect("the first request fits");
    let _ = limited.enter_auto(|| {});
    guard.commit();
    let stats = limited.stats();
    assert_eq!(stats.rate_rejected, 1);
    assert_eq!(
        stats.bulkhead_rejections, 0,
        "the rate column must not mirror into the bulkhead column"
    );
    assert_eq!(
        stats.admission_total(),
        stats.total_started + stats.shed_total(),
        "the rate refusal is a shed, not a lost attempt"
    );
    assert_eq!(stats.admission_total(), 2, "one start + one shed");
}

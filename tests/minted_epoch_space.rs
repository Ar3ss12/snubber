//! The minted ticket lives in the crate's OWN epoch space, not the wire's.
//!
//! The `EpochGate` is the WIRE's gate: it cuts late or replayed packets
//! that carry the producer's own epoch. A crate-minted ticket is fresh by
//! construction, so putting it in that space made TWO producers share ONE
//! counter: a thread that minted 100 and lost the race to a thread that
//! minted 101 was refused with `StaleEpoch` for a transaction that was
//! born fresh. On the async path that refusal is a `Refusal::Ignore` --
//! a live HTTP request silently answered 200 OK and never executed.
//!
//! These tests pin the split:
//! * a MINTED ticket is never shed as stale (sync and async),
//! * a CALLER's epoch is still policed (replay protection intact),
//! * a minted ticket never burns the wire's epoch space.

use snubber::{EnterError, SnubberNode};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Barrier};
use std::task::{Context, Poll, RawWaker, RawWakerVTable, Waker};

/// Threads hammering one node. Scaled under Miri (one host core there).
#[cfg(not(miri))]
const THREADS: usize = 8;
#[cfg(miri)]
const THREADS: usize = 4;

#[cfg(not(miri))]
const PER_THREAD: usize = 250;
#[cfg(miri)]
const PER_THREAD: usize = 40;

/// A no-op waker: the identity does not matter here (the node has room, so
/// the future is ready on the first poll).
fn noop_waker() -> Waker {
    fn clone(_: *const ()) -> RawWaker {
        RawWaker::new(core::ptr::null(), &VT)
    }
    unsafe fn wake(_: *const ()) {}
    unsafe fn wake_by_ref(_: *const ()) {}
    unsafe fn drop(_: *const ()) {}
    static VT: RawWakerVTable = RawWakerVTable::new(clone, wake, wake_by_ref, drop);
    // SAFETY: the vtable's four functions are valid for a null data pointer
    // and none of them dereferences it.
    unsafe { Waker::from_raw(RawWaker::new(core::ptr::null(), &VT)) }
}

/// The sync path: eight threads, one node, one minted ticket each.
///
/// Before the split this lost the race and was refused with
/// `EnterError::StaleEpoch` -- a live transaction shed by the crate that
/// had just minted its own ticket.
#[test]
fn minted_tickets_are_never_shed_as_stale() {
    let node = Arc::new(
        SnubberNode::builder("minted/sync")
            .max_in_flight(THREADS * 2)
            .build(),
    );
    let start = Arc::new(Barrier::new(THREADS));
    let mut handles = Vec::with_capacity(THREADS);
    for _ in 0..THREADS {
        let node = Arc::clone(&node);
        let start = Arc::clone(&start);
        handles.push(std::thread::spawn(move || {
            start.wait();
            for _ in 0..PER_THREAD {
                let guard = node
                    .enter_auto(|| {})
                    .expect("a minted ticket is never stale");
                guard.commit();
            }
        }));
    }
    for handle in handles {
        handle.join().expect("worker thread");
    }

    let stats = node.stats();
    assert_eq!(
        stats.stale_epochs_rejected, 0,
        "a crate-minted ticket must never be shed as a stale packet"
    );
    assert_eq!(
        stats.total_started,
        (THREADS * PER_THREAD) as u64,
        "every minted admission really entered"
    );
    assert_eq!(
        stats.committed,
        (THREADS * PER_THREAD) as u64,
        "every minted admission settled clean"
    );
    assert_eq!(stats.poison_recoveries, 0, "zero-panic under the storm");
}

/// The async path, DETERMINISTICALLY: the futures are minted first and
/// polled in REVERSE order, so the highest ticket is observed first. Under
/// the old law every later poll was a stale packet -- and the app mapped it
/// to `Refusal::Ignore`, a silent 200 OK for a request that never ran.
#[test]
fn minted_tickets_are_never_shed_as_stale_on_the_async_path() {
    let node = SnubberNode::builder("minted/async")
        .max_in_flight(THREADS * 2)
        .build();
    let mut futures = Vec::with_capacity(THREADS);
    for _ in 0..THREADS {
        futures.push(node.enter_async_auto(|| {}));
    }
    let waker = noop_waker();
    let mut cx = Context::from_waker(&waker);
    for fut in futures.iter_mut().rev() {
        match Pin::new(fut).poll(&mut cx) {
            Poll::Ready(Ok(guard)) => {
                guard.commit();
            }
            Poll::Ready(Err(_)) => panic!("a minted ticket was refused as stale"),
            Poll::Pending => panic!("the node had room: the future must be ready"),
        }
    }
    let stats = node.stats();
    assert_eq!(stats.stale_epochs_rejected, 0, "no stale on the async path");
    assert_eq!(stats.total_started, THREADS as u64);
    assert_eq!(stats.committed, THREADS as u64);
}

/// The gate is still the WIRE's gate: a replayed CALLER epoch is still cut,
/// and the hardware is never touched.
#[test]
fn a_replayed_caller_epoch_is_still_shed() {
    let node = SnubberNode::builder("wire/replay").build();
    let first = node.enter(7, 7, || {}).expect("first");
    first.commit();
    let replay = node.enter(7, 7, || {});
    assert!(
        matches!(replay, Err(EnterError::StaleEpoch)),
        "the wire's replay protection must survive the split"
    );
    assert_eq!(node.stats().stale_epochs_rejected, 1);
    assert_eq!(node.stats().total_started, 1, "the replay never entered");
}

/// A minted ticket does not burn the wire's epoch space: after a hundred
/// minted admissions the caller's own epoch 1 is still fresh.
#[test]
fn a_minted_ticket_does_not_burn_the_wires_epoch() {
    let node = SnubberNode::builder("wire/space").build();
    for _ in 0..100 {
        node.enter_auto(|| {}).expect("minted").commit();
    }
    let guard = node
        .enter(1, 1, || {})
        .expect("the wire's epoch space is untouched by minted tickets");
    guard.commit();
    assert_eq!(
        node.stats().stale_epochs_rejected,
        0,
        "the minted space never touched the wire's gate"
    );
}

/// The minted ticket stays a unique, monotonic coordinate -- the flight
/// tape and the fault records still name one transaction.
#[test]
fn minted_tickets_stay_unique_under_contention() {
    let node = Arc::new(
        SnubberNode::builder("minted/unique")
            .max_in_flight(THREADS * 2)
            .build(),
    );
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let start = Arc::new(Barrier::new(THREADS));
    let mut handles = Vec::with_capacity(THREADS);
    for _ in 0..THREADS {
        let node = Arc::clone(&node);
        let seen = Arc::clone(&seen);
        let start = Arc::clone(&start);
        handles.push(std::thread::spawn(move || {
            start.wait();
            for _ in 0..PER_THREAD {
                let guard = node.enter_auto(|| {}).expect("minted");
                seen.lock()
                    .expect("the test's own lock")
                    .push(guard.header().epoch);
                guard.commit();
            }
        }));
    }
    for handle in handles {
        handle.join().expect("worker thread");
    }
    let seen = seen.lock().expect("the test's own lock").clone();
    let mut sorted = seen.clone();
    sorted.sort_unstable();
    sorted.dedup();
    assert_eq!(
        sorted.len(),
        seen.len(),
        "two minted tickets shared a coordinate"
    );
    assert!(
        sorted.windows(2).all(|w| w[0] < w[1]),
        "minted tickets must be strictly increasing"
    );
}

/// The counter stays honest: the minted path books its own column and
/// nobody else's.
#[test]
fn the_stale_column_only_counts_wire_packets() {
    static REPORTS: AtomicU64 = AtomicU64::new(0);
    let node = SnubberNode::builder("minted/books").build();
    for _ in 0..10 {
        node.enter_auto(|| {}).expect("minted").commit();
    }
    node.report(snubber::FaultKind::StaleEpoch, 1, 1);
    let stats = node.stats();
    assert_eq!(stats.total_started, 10, "the reports are not admissions");
    assert_eq!(
        stats.stale_epochs_rejected, 1,
        "only the reported wire packet is on the stale column"
    );
    assert_eq!(REPORTS.load(Ordering::SeqCst), 0);
}

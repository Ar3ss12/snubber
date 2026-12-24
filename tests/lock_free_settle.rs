//! The lock-free SETTLE (F39).
//!
//! LAW: a SUCCESSFUL settle takes NO node mutex. The slot, the committed
//! column and the failure streak live in the ONE atomic book, so the
//! settle is three atomic RMWs. The mutex is reached only when a parked
//! waiter has to be handed the freed slot -- the hand-off is a QUEUE
//! operation, and the queue is mutex-protected.
//!
//! The fault settles (abort, timeout, implicit drop) still book their
//! record under the mutex: a `FaultRecord` owns a `String`, and an
//! allocation under a lock is the poison path this crate refuses.
//!
//! The tripwires are deliberately two-sided:
//! * a SOURCE gate proves the success settle never locks;
//! * the COUNTERS prove the books stay exact under contention.
//!
//! NOT in the Miri lane: the source gate reads the crate's own sources,
//! and Miri interprets every byte it reads.

use snubber::{FaultKind, SnubberNode};

/// The node module's source: `src/node.rs` plus every file under
/// `src/node/`.
///
/// The node is a module TREE now. A gate that reads only the root file
/// reads a surface the code does not have -- and a gate that cannot SEE
/// is not a gate.
fn node_source() -> String {
    let mut out = std::fs::read_to_string("src/node.rs")
        .unwrap_or_else(|_| panic!("missing source: src/node.rs"));
    let mut files: Vec<std::path::PathBuf> = std::fs::read_dir("src/node")
        .unwrap_or_else(|_| panic!("missing source: src/node/"))
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| path.extension().map(|ext| ext == "rs").unwrap_or(false))
        .collect();
    files.sort();
    for path in files {
        out.push('\n');
        out.push_str(
            &std::fs::read_to_string(&path)
                .unwrap_or_else(|_| panic!("missing source: {}", path.display())),
        );
    }
    out
}
use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

const THREADS: usize = 8;
const PER_THREAD: usize = 250;

/// The committed column is exact under contention: every commit books
/// ONE, and the settle books it without the mutex.
#[test]
fn the_committed_column_is_exact_under_contention() {
    let node = SnubberNode::builder("settle/committed")
        .max_in_flight(64)
        .queue_limit(4096)
        .build();
    let attempts = Arc::new(AtomicU64::new(0));
    let mut handles = Vec::new();
    for _ in 0..THREADS {
        let node = node.clone();
        let attempts = Arc::clone(&attempts);
        handles.push(std::thread::spawn(move || {
            for _ in 0..PER_THREAD {
                attempts.fetch_add(1, Ordering::Relaxed);
                let guard = node.enter_auto(|| {}).expect("admitted");
                guard.commit();
            }
        }));
    }
    for handle in handles {
        handle.join().expect("worker");
    }
    let s = node.stats();
    let expected = (THREADS * PER_THREAD) as u64;
    assert_eq!(s.committed, expected, "every commit booked the column");
    assert_eq!(s.total_started, expected, "every guard armed");
    assert_eq!(node.in_flight(), 0, "every slot came home");
    assert_eq!(node.lane_in_flight(), [0, 0, 0], "the histogram came home");
    assert_eq!(
        s.poison_recoveries, 0,
        "the settle never poisons the ledger"
    );
}

/// The failure streak is part of the book now: a SUCCESS resets it
/// without the mutex, so a fail-ok-fail never reaches the trip
/// threshold. The streak is a heuristic; the trip is the verdict.
#[test]
fn a_success_resets_the_failure_streak() {
    let node = SnubberNode::builder("settle/streak")
        .trip_after_failures(2)
        // The Panic POLICY must not trip the breaker here: this test is
        // about the STREAK, and the default Panic policy opens the
        // breaker on the FIRST report (F2).
        .policy(
            FaultKind::Panic,
            snubber::FaultPolicy::arm(
                snubber::FaultAction::DiscardSilently,
                snubber::LogLevel::Warn,
                "panic",
                "panic_total",
            ),
        )
        .build();
    node.report(FaultKind::Panic, 1, 1);
    assert_eq!(
        node.stats().breaker_state,
        snubber::BreakerState::Closed,
        "one failure is not a trip"
    );
    {
        let guard = node.enter_auto(|| {}).expect("admitted");
        guard.commit();
    }
    node.report(FaultKind::Panic, 2, 2);
    assert_eq!(
        node.stats().breaker_state,
        snubber::BreakerState::Closed,
        "the success between the failures reset the streak"
    );
    node.report(FaultKind::Panic, 3, 3);
    assert_eq!(
        node.stats().breaker_state,
        snubber::BreakerState::HalfOpen,
        "two CONSECUTIVE failures trip the breaker"
    );
}

/// An armed window (the windowed-batch breaker) needs to CLOSE a batch,
/// so its settles stay on the locked path -- and the window must still
/// observe the successes.
#[test]
fn an_armed_window_still_observes_the_successes() {
    let node = SnubberNode::builder("settle/window")
        .failure_rate(10, 50)
        .build();
    for i in 0..3u64 {
        let guard = node.enter_auto(|| {}).expect("admitted");
        guard.commit();
        assert_eq!(node.stats().window_outcomes, i + 1, "the window saw it");
    }
    assert_eq!(node.stats().window_failures, 0, "no failures in the window");
}

/// The hand-off: a parked waiter must still receive the freed slot.
/// The settle sees the waiter, takes the mutex for the queue and hands
/// the permit over -- the slot travels WITH the waiter.
#[test]
fn a_parked_waiter_still_receives_the_freed_slot() {
    use core::task::{Context, Poll, Waker};
    use std::task::Wake;

    struct CountingWake(AtomicU64);
    impl Wake for CountingWake {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
        fn wake_by_ref(self: &Arc<Self>) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    let node = SnubberNode::builder("settle/handoff")
        .max_in_flight(1)
        .queue_capacity(4)
        .build();
    let guard = node.enter_auto(|| {}).expect("slot 1");

    let wakes = Arc::new(CountingWake(AtomicU64::new(0)));
    let waker = Waker::from(Arc::clone(&wakes));
    let mut cx = Context::from_waker(&waker);
    let mut parked = std::pin::pin!(node.enter_async(2, 2, || {}));
    assert!(
        parked.as_mut().poll(&mut cx).is_pending(),
        "the waiter parks"
    );
    assert_eq!(node.queue_depth(), 1, "the waiter is in the queue");

    // The lock-free settle: the slot comes home and the queue gets it.
    guard.commit();
    assert_eq!(
        wakes.0.load(Ordering::SeqCst),
        1,
        "the settle handed the slot to the parked waiter"
    );
    assert_eq!(node.queue_depth(), 0, "the waiter left the queue");
    let admitted = match parked.as_mut().poll(&mut cx) {
        Poll::Ready(Ok(guard)) => guard,
        Poll::Ready(Err(err)) => panic!("the waiter must be admitted, got {err:?}"),
        Poll::Pending => panic!("the waiter must be admitted, got Pending"),
    };
    admitted.commit();
    assert_eq!(node.in_flight(), 0, "every slot came home");
}

/// The handshake in BEHAVIOUR: a waiter that parks WHILE a settle frees
/// the slot is always woken. The settle releases the slot outside the
/// lock, so the release and the settle's depth read must not both land
/// outside the waiter's view of the occupancy -- otherwise the waiter
/// parks with a free slot and nobody is left to wake it.
///
/// The race window is narrow (the settle must read the depth inside the
/// waiter's park window), so the test hammers it: many rounds, and a
/// BOUNDED wait, so a lost wakeup FAILS instead of hanging the suite.
#[test]
fn a_waiter_that_parks_during_a_settle_is_always_woken() {
    use core::task::{Context, Poll, Waker};
    use std::task::Wake;

    struct CountingWake(AtomicU64);
    impl Wake for CountingWake {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
        fn wake_by_ref(self: &Arc<Self>) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    const ROUNDS: usize = 400;
    for round in 0..ROUNDS {
        let node = SnubberNode::builder("settle/handshake")
            .max_in_flight(1)
            .queue_capacity(8)
            .build();
        let holder = node.enter_auto(|| {}).expect("slot 1");

        let wakes = Arc::new(CountingWake(AtomicU64::new(0)));
        let waker = Waker::from(Arc::clone(&wakes));
        let mut cx = Context::from_waker(&waker);
        let mut parked = std::pin::pin!(node.enter_async(2, 2, || {}));

        // The settle runs CONCURRENTLY with the park: the release and the
        // depth read race the waiter's own occupancy read. The releaser
        // is already spinning when the signal fires, so its commit lands
        // INSIDE the poll -- the delay sweeps the poll's length, so some
        // round lands in the window between the waiter's occupancy read
        // and its push, which is the only place the race lives.
        let signal = Arc::new(AtomicU64::new(0));
        let releaser_signal = Arc::clone(&signal);
        let delay_us = (round % 12) as u64;
        let releaser = std::thread::spawn(move || {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while releaser_signal.load(Ordering::SeqCst) == 0 {
                assert!(
                    std::time::Instant::now() < deadline,
                    "the releaser never saw the signal"
                );
                std::thread::yield_now();
            }
            if delay_us > 0 {
                std::thread::sleep(std::time::Duration::from_micros(delay_us));
            }
            holder.commit();
        });
        signal.store(1, Ordering::SeqCst);

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut admitted = false;
        while std::time::Instant::now() < deadline {
            match parked.as_mut().poll(&mut cx) {
                Poll::Ready(Ok(guard)) => {
                    guard.commit();
                    admitted = true;
                    break;
                }
                Poll::Ready(Err(err)) => {
                    panic!("round {round}: the waiter was refused, got {err:?}")
                }
                Poll::Pending => {}
            }
            if wakes.0.load(Ordering::SeqCst) == 0 {
                std::thread::yield_now();
            }
        }
        releaser.join().expect("releaser");
        assert!(
            admitted,
            "round {round}: the parked waiter was never woken -- a lost wakeup"
        );
        assert_eq!(node.in_flight(), 0, "round {round}: every slot came home");
    }
}

/// SOURCE GATE: the park handshake (F39).
///
/// The settle releases the slot OUTSIDE the lock, so a waiter that
/// decides to park must ANNOUNCE itself before it re-reads the occupancy.
/// Without the announce the settle can read an empty depth between the
/// waiter's occupancy read and its push: the waiter parks with a free
/// slot, and nobody is left to wake it.
#[test]
fn the_park_handshake_announces_before_the_occupancy_re_read() {
    let source = node_source();

    // 1. The waiter ANNOUNCES before it re-reads the occupancy. The
    //    announce line must exist, and NO occupancy read may sit between
    //    the bulkhead branch and it: a read there would decide to park
    //    before the announce, and the settle could miss the waiter.
    const BRANCH: &str = "if !granted && inner.admission.in_flight() >= inner.max_in_flight {";
    const ARM_LINE: &str = "let armed = ParkAnnounce::arm(Arc::clone(&inner.admission));";
    let branch_at = source.find(BRANCH).expect("the bulkhead branch is gone");
    let arm_at = source.find(ARM_LINE).expect(
        "the park announce is gone -- the waiter no longer announces itself before the re-read",
    );
    assert!(
        branch_at < arm_at,
        "TRIPWIRE FIRED: the announce must sit inside the bulkhead branch"
    );
    let between = &source[branch_at + BRANCH.len()..arm_at];
    assert!(
        !between.contains("in_flight() >= inner.max_in_flight"),
        "TRIPWIRE FIRED: the announce must come BEFORE the occupancy re-read that \
         decides to park -- a read in between re-opens the lost wakeup"
    );

    // 2. The settle releases the slot AND asks "is somebody waiting?" in
    //    ONE compare-exchange (F44). Two steps would leave the window:
    //    the settle could read "no waiters", release the slot, and a
    //    fresh arrival could take it before the queue was handed over --
    //    a barge in front of a task that had already waited.
    let settle = source
        .find("LOCK-FREE SETTLE (F39)")
        .expect("the lock-free settle is gone");
    let tail = &source[settle..];
    assert!(
        tail.contains("book.release_or_transfer(lane)"),
        "TRIPWIRE FIRED: the lock-free settle must release-or-transfer the slot"
    );
    assert!(
        !source.contains("waiters_pending_fenced"),
        "TRIPWIRE FIRED: the settle must not read the waiter depth BESIDE the
         release -- the release and the question \"is somebody waiting?\" are
         ONE compare-exchange (the count rides in the packed word)"
    );
}

/// The waiter depth is a GAUGE, not a second copy of the queue: it must
/// come home exactly. N waiters park on a one-slot node; every settle
/// hands the freed slot to the NEXT waiter (the slot travels with the
/// woken one), so the depth falls by one per hand-off and ends at zero,
/// and every waiter is admitted exactly once.
#[test]
fn the_waiter_depth_returns_to_zero_after_a_hand_off_chain() {
    use core::task::{Context, Poll, Waker};
    use std::task::Wake;

    struct CountingWake(AtomicU64);
    impl Wake for CountingWake {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
        fn wake_by_ref(self: &Arc<Self>) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    const WAITERS: usize = 3;
    let node = SnubberNode::builder("settle/depth")
        .max_in_flight(1)
        .queue_capacity(8)
        .build();
    let holder = node.enter_auto(|| {}).expect("slot 1");

    let wakes: Vec<Arc<CountingWake>> = (0..WAITERS)
        .map(|_| Arc::new(CountingWake(AtomicU64::new(0))))
        .collect();
    let mut wakers: Vec<Waker> = Vec::new();
    let mut futures = Vec::new();
    for (i, counter) in wakes.iter().enumerate() {
        // The waker outlives the context that borrows it: it lives in the
        // Vec next to the future it wakes.
        wakers.push(Waker::from(Arc::clone(counter)));
        let mut future = Box::pin(node.enter_async(2 + i as u64, 2 + i as u64, || {}));
        {
            let mut cx = Context::from_waker(&wakers[i]);
            assert!(
                future.as_mut().poll(&mut cx).is_pending(),
                "waiter {i} parks"
            );
        }
        futures.push(future);
    }
    assert_eq!(node.queue_depth(), WAITERS, "every waiter is queued");
    assert_eq!(node.waiter_len(), WAITERS, "the depth gauge agrees");

    // The slot comes home: it travels to the FIRST waiter.
    holder.commit();
    assert_eq!(
        node.queue_depth(),
        WAITERS - 1,
        "the hand-off popped one waiter"
    );
    assert_eq!(
        node.in_flight(),
        1,
        "the slot is reserved for the woken waiter"
    );

    let mut admitted = 0usize;
    for (i, future) in futures.iter_mut().enumerate() {
        let mut cx = Context::from_waker(&wakers[i]);
        let guard = match future.as_mut().poll(&mut cx) {
            Poll::Ready(Ok(guard)) => guard,
            Poll::Ready(Err(err)) => panic!("waiter {i} was refused, got {err:?}"),
            Poll::Pending => panic!("waiter {i} was not handed the slot"),
        };
        admitted += 1;
        assert_eq!(
            wakes[i].0.load(Ordering::SeqCst),
            1,
            "waiter {i} was woken exactly once"
        );
        // The settle hands the slot to the NEXT waiter.
        guard.commit();
    }
    assert_eq!(admitted, WAITERS, "every waiter was admitted");
    assert_eq!(node.queue_depth(), 0, "the depth gauge came home");
    assert_eq!(node.in_flight(), 0, "every slot came home");
    assert_eq!(
        node.stats().committed,
        (WAITERS + 1) as u64,
        "the holder and the three waiters all booked a commit"
    );
}

/// The other arm of the handshake: the slot is already free when the
/// waiter polls, so it admits ITSELF -- no park, no wake, and the
/// announce it made is withdrawn (the depth gauge stays at zero).
#[test]
fn a_waiter_that_finds_the_slot_free_admits_itself() {
    use core::task::{Context, Poll, Waker};
    use std::task::Wake;

    struct CountingWake(AtomicU64);
    impl Wake for CountingWake {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
        fn wake_by_ref(self: &Arc<Self>) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    let node = SnubberNode::builder("settle/self_admit")
        .max_in_flight(1)
        .queue_capacity(4)
        .build();
    let holder = node.enter_auto(|| {}).expect("slot 1");
    // The slot comes home BEFORE the waiter polls: the waiter must take
    // it on its own, without a wake.
    holder.commit();

    let wakes = Arc::new(CountingWake(AtomicU64::new(0)));
    let waker = Waker::from(Arc::clone(&wakes));
    let mut cx = Context::from_waker(&waker);
    let mut future = std::pin::pin!(node.enter_async(2, 2, || {}));
    let guard = match future.as_mut().poll(&mut cx) {
        Poll::Ready(Ok(guard)) => guard,
        Poll::Ready(Err(err)) => panic!("the waiter was refused, got {err:?}"),
        Poll::Pending => panic!("the waiter parked although the slot was free"),
    };
    assert_eq!(
        wakes.0.load(Ordering::SeqCst),
        0,
        "the waiter admitted itself -- nobody had to wake it"
    );
    assert_eq!(
        node.queue_depth(),
        0,
        "the withdrawn announce left no residue"
    );
    guard.commit();
    assert_eq!(node.in_flight(), 0, "every slot came home");
    assert_eq!(node.stats().committed, 2, "both settles booked the column");
}

/// The stats card is a SNAPSHOT of the book, never a second copy: the
/// breaker position the card publishes is the position the book holds,
/// and `reset_breaker` clears BOTH (the streak included, so the next
/// failure starts from zero).
#[test]
fn the_breaker_position_is_read_from_the_book() {
    let node = SnubberNode::builder("settle/breaker")
        .trip_after_failures(2)
        .policy(
            FaultKind::Panic,
            snubber::FaultPolicy::arm(
                snubber::FaultAction::DiscardSilently,
                snubber::LogLevel::Warn,
                "panic",
                "panic_total",
            ),
        )
        .build();
    node.report(FaultKind::Panic, 1, 1);
    node.report(FaultKind::Panic, 2, 2);
    assert_eq!(
        node.stats().breaker_state,
        snubber::BreakerState::HalfOpen,
        "two consecutive failures tripped the breaker"
    );
    node.reset_breaker();
    assert_eq!(
        node.stats().breaker_state,
        snubber::BreakerState::Closed,
        "the reset reached the book the card reads"
    );
    // The streak was reset too: one failure is not a trip any more.
    node.report(FaultKind::Panic, 3, 3);
    assert_eq!(
        node.stats().breaker_state,
        snubber::BreakerState::Closed,
        "the reset wiped the streak -- one failure is not a trip"
    );
}

/// The FAULT settle still books under the mutex: an abort is a fault,
/// not a commit. The column stays, the fault counter moves, and the
/// slot comes home.
#[test]
fn a_fault_settle_books_the_fault_and_not_a_commit() {
    let node = SnubberNode::builder("settle/fault")
        .max_in_flight(4)
        .build();
    let guard = node.enter_auto(|| {}).expect("admitted");
    guard.abort("the caller changed its mind");
    let s = node.stats();
    assert_eq!(s.committed, 0, "an abort is not a commit");
    assert_eq!(s.explicit_aborts, 1, "the fault was booked");
    assert_eq!(node.in_flight(), 0, "the slot came home");
    assert_eq!(
        node.stats().poison_recoveries,
        0,
        "the ledger never poisoned"
    );
}

/// SOURCE GATE: the success settle books the slot and the outcome in
/// the BOOK, and reaches the mutex only through the waiter check. The
/// gate cannot go vacuous -- it fails if the two lock-free settles
/// disappear (the law would be silently gone).
#[test]
fn the_success_settle_books_before_it_considers_the_mutex() {
    let source = node_source();
    let marker = "LOCK-FREE SETTLE (F39)";
    let mut blocks = 0usize;
    let mut rest = source.as_str();
    while let Some(at) = rest.find(marker) {
        blocks += 1;
        let tail = &rest[at..];
        // The arm BEFORE the first lock: the books are already settled
        // there, and the mutex is only REACHED if a waiter is parked.
        let cut = tail
            .find("lock_ledger")
            .into_iter()
            .chain(tail.find("self.lock()"))
            .min()
            .unwrap_or(tail.len());
        let head = &tail[..cut];
        assert!(
            head.contains("book.release_or_transfer("),
            "TRIPWIRE FIRED: the lock-free settle must release-or-transfer the slot in the book"
        );
        assert!(
            head.contains("book.book_commit()"),
            "TRIPWIRE FIRED: the lock-free settle must book the outcome in the book"
        );
        assert!(
            head.contains("if transferred"),
            "TRIPWIRE FIRED: the mutex may only be reached through the transfer flag
             -- a settle that released the slot and THEN asked would open the barge
             window"
        );
        for forbidden in ["lock_ledger", "self.lock()", ".books.lock()"] {
            assert!(
                !head.contains(forbidden),
                "TRIPWIRE FIRED: the lock-free settle mentions '{forbidden}' -- the \"
                 success settle must not take the ledger lock"
            );
        }
        rest = &rest[at + marker.len()..];
    }
    assert_eq!(
        blocks, 2,
        "the sync and the erased success settle must both exist"
    );
}

/// SOURCE GATE: the success settle resets the failure streak BEFORE it
/// releases the slot (F42).
///
/// A success wipes the streak. If the reset lands AFTER the slot comes
/// back, a failure that slips into the freed slot in that window is
/// erased by the late `store(0)` -- and the breaker never trips. The locked
/// arm has always reset before the release; the lock-free arm must match it.
#[test]
fn the_streak_reset_precedes_the_slot_release() {
    let source = node_source();

    // The reset itself: inside `book_commit` the streak is wiped BEFORE the
    // committed column is booked.
    let fn_at = source
        .find("fn book_commit(&self)")
        .expect("book_commit is gone -- the success settle no longer books the outcome");
    let body = &source[fn_at..(fn_at + 600).min(source.len())];
    let reset = body
        .find("streak.store(0")
        .expect("book_commit no longer resets the failure streak");
    let column = body
        .find("committed.fetch_add")
        .expect("book_commit no longer books the committed column");
    assert!(
        reset < column,
        "TRIPWIRE FIRED: the streak reset must come FIRST in book_commit -- a
         success wipes the streak, and that wipe is what a late failure must
         survive"
    );

    // And the CALL SITE: both lock-free arms must book the outcome BEFORE
    // the slot comes back.
    let marker = "LOCK-FREE SETTLE (F39)";
    let mut blocks = 0usize;
    let mut rest = source.as_str();
    while let Some(at) = rest.find(marker) {
        blocks += 1;
        let tail = &rest[at..];
        let cut = tail
            .find("lock_ledger")
            .into_iter()
            .chain(tail.find("self.lock()"))
            .min()
            .unwrap_or(tail.len());
        let head = &tail[..cut];
        let commit = head
            .find("book.book_commit()")
            .expect("the lock-free settle must book the outcome in the book");
        let release = head
            .find("book.release_or_transfer(lane)")
            .expect("the lock-free settle must release-or-transfer the slot in the book");
        assert!(
            commit < release,
            "TRIPWIRE FIRED: the success settle must reset the failure streak BEFORE
             it releases the slot -- a failure that slips into the freed slot
             would be erased by a late store(0), and the breaker would never
             trip"
        );
        rest = &rest[at + marker.len()..];
    }
    assert_eq!(
        blocks, 2,
        "the sync and the erased success settle must both exist"
    );
}

/// SOURCE GATE: the lock-free success settle clears the cooperative
/// preempt request when the node drains.
///
/// The request is RAISED under the mutex (a Critical admission that found
/// Background victims) and CLEARED by the settle of the victim it names. If
/// the clear only lived under the mutex, a lock-free success settle would
/// leave the request standing for a victim that is already gone, and the
/// next Critical admission would inherit a stale flag.
#[test]
fn the_lock_free_settle_clears_the_preempt_request() {
    let source = node_source();
    let marker = "LOCK-FREE SETTLE (F39)";
    let mut blocks = 0usize;
    let mut rest = source.as_str();
    while let Some(at) = rest.find(marker) {
        blocks += 1;
        let tail = &rest[at..];
        let cut = tail
            .find("lock_ledger")
            .into_iter()
            .chain(tail.find("self.lock()"))
            .min()
            .unwrap_or(tail.len());
        let head = &tail[..cut];
        assert!(
            head.contains("set_preempt_requested(false)"),
            "TRIPWIRE FIRED: the lock-free settle must clear the preempt request
             when the node drains -- a request that outlives its victim is a
             stale flag, and the next Critical admission inherits it"
        );
        assert!(
            head.contains("book.in_flight() == 0"),
            "TRIPWIRE FIRED: the preempt request may only be cleared when the node
             DRAINED -- it lives while the occupancy it was raised for lives"
        );
        rest = &rest[at + marker.len()..];
    }
    assert_eq!(
        blocks, 2,
        "the sync and the erased success settle must both exist"
    );
}

/// SOURCE GATE: the waiter re-reads the occupancy UNDER the mutex before
/// it parks (F39b).
///
/// The settle can reach the mutex FIRST, find the waiter queue empty and
/// leave the slot free. The waiter that then enters the mutex must
/// re-check: a free slot means it admits ITSELF. Without that re-read the
/// waiter would park on an empty node with no commit() ahead to wake it --
/// a lost wakeup.
#[test]
fn the_waiter_re_checks_the_occupancy_under_the_mutex() {
    let source = node_source();
    const ARM_LINE: &str = "let armed = ParkAnnounce::arm(Arc::clone(&inner.admission));";
    let arm_at = source
        .find(ARM_LINE)
        .expect("the park announce is gone -- the waiter no longer announces itself");
    let after = &source[arm_at + ARM_LINE.len()..];
    let reread = after
        .find("inner.admission.in_flight() >= inner.max_in_flight")
        .expect(
            "TRIPWIRE FIRED: the waiter must re-read the occupancy under the mutex
             before it parks -- a waiter that parks without the re-read can
             sleep on a node whose slot is already free",
        );
    let park = after
        .find("announce = Some(armed)")
        .expect("the park decision is gone");
    assert!(
        reread < park,
        "TRIPWIRE FIRED: the occupancy re-read must come BEFORE the park decision
         -- the re-read is what turns a freed slot into a self-admission"
    );
}

/// SOURCE GATE: the waiter count rides in the SAME packed word as the
/// slot count (F44).
///
/// The settle must decide "is somebody waiting?" ATOMICALLY with the
/// release of the slot. Two atomics leave a window: the settle reads
/// "no waiters", releases the slot, and a fresh arrival claims it
/// before the queue is handed over -- a barge in front of a task that
/// had already waited (the FIFO law of the async queue).
#[test]
fn the_waiter_count_rides_in_the_packed_word() {
    let source = node_source();

    // 1. There is NO separate waiter counter beside the word any more.
    assert!(
        !source.contains("waiters_pending: AtomicUsize"),
        "TRIPWIRE FIRED: the waiter count must live INSIDE the packed word, not
         beside it -- two atomics leave the barge window open"
    );

    // 2. The depth gauge reads the count out of that word.
    let at = source
        .find("fn waiters_pending(&self) -> usize")
        .expect("the depth gauge is gone -- the waiter count has no reader");
    let body = &source[at..(at + 400).min(source.len())];
    assert!(
        body.contains("WAITER_MASK"),
        "TRIPWIRE FIRED: the depth gauge must read the waiter count out of the
         packed word (F44)"
    );

    // 3. The release and the question are ONE compare-exchange.
    let at = source
        .find("fn release_or_transfer(&self, lane: usize) -> bool")
        .expect(
            "release_or_transfer is gone -- the settle no longer hands a slot to
             the queue without releasing it first",
        );
    let body = &source[at..(at + 2_500).min(source.len())];
    let waiters = body
        .find("(cur & WAITER_MASK) >> WAITER_SHIFT")
        .expect("the transfer must read the waiter count out of the packed word");
    let exchange = body
        .find("compare_exchange_weak")
        .expect("the transfer must be ONE compare-exchange");
    assert!(
        waiters < exchange,
        "TRIPWIRE FIRED: the waiter count must be read INSIDE the exchange that
         releases the slot -- a separate read leaves the window open"
    );
}

/// SOURCE GATE: the settle TRANSFERS the slot to the queue instead of
/// releasing it into the open (F44).
///
/// The bulkhead must stay FULL while the hand-off runs: a fresh arrival
/// that finds room would take the slot that belongs to the queued
/// waiter. The transfer keeps the count, so the ceiling alone refuses
/// the newcomer -- and the hand-off grants the slot without a second
/// exchange.
#[test]
fn the_settle_transfers_the_slot_instead_of_releasing_it() {
    let source = node_source();
    let marker = "LOCK-FREE SETTLE (F39)";
    let mut blocks = 0usize;
    let mut rest = source.as_str();
    while let Some(at) = rest.find(marker) {
        blocks += 1;
        let tail = &rest[at..];
        let cut = tail
            .find("lock_ledger")
            .into_iter()
            .chain(tail.find("self.lock()"))
            .min()
            .unwrap_or(tail.len());
        let head = &tail[..cut];
        assert!(
            head.contains("release_or_transfer"),
            "TRIPWIRE FIRED: the lock-free settle must release-or-transfer the slot"
        );
        assert!(
            head.contains("if transferred"),
            "TRIPWIRE FIRED: the mutex may only be reached through the transfer flag
             -- a settle that released the slot and THEN asked opens the barge
             window"
        );
        rest = &rest[at + marker.len()..];
    }
    assert_eq!(
        blocks, 2,
        "the sync and the erased success settle must both exist"
    );
}

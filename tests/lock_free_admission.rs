//! The lock-free admission fast path (F38).
//!
//! LAW: an admission on the fast path takes NO node mutex. It claims its
//! slot with ONE compare-exchange on the packed admission word, and the
//! mutex keeps NO second copy of the occupancy — one book, one truth. A
//! second book would be the "1 = 1 + 0 + 0" trap (F1): two counters that
//! must agree and a settle that updates only one of them.
//!
//! The tripwires are deliberately two-sided:
//! * a SOURCE gate proves the fast path never touches the ledger lock;
//! * the COUNTERS prove the books stay exact under contention (a green
//!   test that cannot see the refusals proves nothing).
//!
//! NOT in the Miri lane: the source gate reads the crate's own sources,
//! and Miri interprets every byte it reads.

use snubber::{BreakerState, EnterError, SnubberNode};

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
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

const THREADS: usize = 8;
const PER_THREAD: usize = 250;

/// Every refusal kind that can answer an admission, summed.
fn refusals(s: &snubber::SnubberStats) -> u64 {
    s.bulkhead_rejections
        .saturating_add(s.breaker_rejections)
        .saturating_add(s.stale_epochs_rejected)
        .saturating_add(s.rate_rejected)
}

/// A safe `block_on` for the async fast path: a no-op waker and a spin.
/// The fast path never parks (it either admits or refuses), so the spin
/// is never entered in practice.
fn block_on<F: std::future::Future>(fut: F) -> F::Output {
    use std::sync::Arc as StdArc;
    use std::task::{Context, Poll, Wake, Waker};

    struct NoopWaker;
    impl Wake for NoopWaker {
        fn wake(self: StdArc<Self>) {}
        fn wake_by_ref(self: &StdArc<Self>) {}
    }

    let waker: Waker = Waker::from(StdArc::new(NoopWaker));
    let mut cx = Context::from_waker(&waker);
    let mut fut = std::pin::pin!(fut);
    loop {
        match fut.as_mut().poll(&mut cx) {
            Poll::Ready(value) => return value,
            // F21: this is NOT a wait. The lock-free fast path never
            // parks -- it admits or refuses in the first poll -- so the
            // spin below is never entered. A future that really parked
            // would need a deadline, not a spin.
            Poll::Pending => std::thread::yield_now(),
        }
    }
}

/// The conservation law under contention: every attempt is either
/// admitted or refused, and nothing vanishes into the void.
#[test]
fn the_fast_path_books_every_attempt() {
    let node = SnubberNode::builder("lock-free/admission")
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
    assert_eq!(
        s.total_started,
        (THREADS * PER_THREAD) as u64,
        "every guard armed"
    );
    assert_eq!(
        s.committed,
        (THREADS * PER_THREAD) as u64,
        "every guard settled"
    );
    assert_eq!(refusals(&s), 0, "a roomy bulkhead refuses nobody");
    assert_eq!(
        s.total_started + refusals(&s),
        attempts.load(Ordering::Relaxed),
        "every attempt is either admitted or refused (F1)"
    );
    assert_eq!(
        s.poison_recoveries, 0,
        "the fast path never poisons the ledger"
    );
    assert_eq!(node.lane_in_flight(), [0, 0, 0], "every slot came home");
}

/// The bulkhead ceiling is a REAL ceiling under contention: the fast
/// path claims slots in parallel and the histogram never exceeds the
/// aggregate, which never exceeds the ceiling.
#[test]
fn the_bulkhead_ceiling_holds_under_contention() {
    const SLOTS: usize = 1;
    const WORKERS: usize = 8;
    const ROUNDS: usize = 100;
    let node = SnubberNode::builder("lock-free/ceiling")
        .max_in_flight(SLOTS)
        .queue_limit(4096)
        .build();
    let attempts = Arc::new(AtomicU64::new(0));
    let mut handles = Vec::new();
    for _ in 0..WORKERS {
        let node = node.clone();
        let attempts = Arc::clone(&attempts);
        handles.push(std::thread::spawn(move || {
            for _ in 0..ROUNDS {
                attempts.fetch_add(1, Ordering::Relaxed);
                match node.enter_auto(|| {}) {
                    Ok(guard) => {
                        // The HISTOGRAM first, then the aggregate: a reader
                        // that samples the aggregate first can see a newer
                        // histogram and call a healthy node a violation.
                        let lanes = node.lane_in_flight();
                        let live: usize = lanes.iter().sum();
                        let aggregate = node.in_flight();
                        assert!(
                            aggregate <= SLOTS,
                            "the ceiling held: {aggregate} live guards for {SLOTS} slots"
                        );
                        assert!(
                            live <= aggregate,
                            "the histogram never exceeds the aggregate: {live} in the lanes, {aggregate} live"
                        );
                        guard.commit();
                    }
                    Err(EnterError::BulkheadFull) => {}
                    Err(other) => panic!("unexpected refusal: {other:?}"),
                }
            }
        }));
    }
    for handle in handles {
        handle.join().expect("worker");
    }
    let s = node.stats();
    assert_eq!(
        s.total_started + refusals(&s),
        attempts.load(Ordering::Relaxed),
        "every attempt is either admitted or refused (F1)"
    );
    assert!(s.total_started > 0, "the workload really ran");
    assert_eq!(node.lane_in_flight(), [0, 0, 0], "every slot came home");
    assert_eq!(s.poison_recoveries, 0);
}

/// An open breaker refuses the FAST path too — the breaker position and
/// the slot count share ONE word, so a refusal cannot slip in behind a
/// breaker that opened a moment ago.
#[test]
fn an_open_breaker_refuses_the_fast_path() {
    let node = SnubberNode::builder("lock-free/breaker")
        .trip_after_failures(1)
        .build();
    {
        let _guard = node.enter(1, 1, || {}).expect("enter");
    }
    {
        let _probe = node.enter(2, 2, || {}).expect("probe");
    }
    assert_eq!(node.stats().breaker_state, BreakerState::Open);
    let verdict = match node.enter_auto(|| {}) {
        Ok(_) => panic!("an open breaker must refuse the fast path"),
        Err(err) => err,
    };
    assert!(matches!(verdict, EnterError::BreakerOpen));
    assert_eq!(
        node.stats().breaker_rejections,
        1,
        "the refusal is booked once"
    );
}

/// The same workload through the fast door and through the locked door
/// must book the SAME books. The rate limiter keeps every admission on
/// the locked path (the token bucket lives under the mutex), so the two
/// nodes run identical traffic through different doors.
#[test]
fn the_fast_path_and_the_locked_path_book_the_same_books() {
    let fast = SnubberNode::builder("lock-free/fast")
        .max_in_flight(64)
        .queue_limit(4096)
        .build();
    let locked = SnubberNode::builder("lock-free/locked")
        .max_in_flight(64)
        .queue_limit(4096)
        .rate_per_sec(1_000_000)
        .build();

    fn run(node: SnubberNode) -> u64 {
        let attempts = Arc::new(AtomicU64::new(0));
        let mut handles = Vec::new();
        for _ in 0..4 {
            let node = node.clone();
            let attempts = Arc::clone(&attempts);
            handles.push(std::thread::spawn(move || {
                for _ in 0..100 {
                    attempts.fetch_add(1, Ordering::Relaxed);
                    let guard = node.enter_auto(|| {}).expect("admitted");
                    guard.commit();
                }
            }));
        }
        for handle in handles {
            handle.join().expect("worker");
        }
        attempts.load(Ordering::Relaxed)
    }

    let fast_attempts = run(fast.clone());
    let locked_attempts = run(locked.clone());
    assert_eq!(fast_attempts, locked_attempts, "the same workload ran");

    let fs = fast.stats();
    let ls = locked.stats();
    assert_eq!(fs.total_started, fs.committed);
    assert_eq!(ls.total_started, ls.committed);
    assert_eq!(
        fs.total_started, ls.total_started,
        "both doors armed the same guards"
    );
    assert_eq!(fs.bulkhead_rejections, ls.bulkhead_rejections);
    assert_eq!(fs.poison_recoveries, 0);
    assert_eq!(ls.poison_recoveries, 0);
    assert_eq!(fast.lane_in_flight(), [0, 0, 0]);
    assert_eq!(locked.lane_in_flight(), [0, 0, 0]);
}

/// The async fast path: a fresh arrival (never parked) claims its slot
/// with the same compare-exchange, and the books stay exact.
#[test]
fn the_async_fast_path_admits_and_settles() {
    let node = SnubberNode::builder("lock-free/async")
        .max_in_flight(8)
        .queue_limit(64)
        .build();
    let mut admitted = 0u64;
    for _ in 0..50 {
        let guard = block_on(node.enter_async_auto(|| {})).expect("admitted");
        guard.commit();
        admitted += 1;
    }
    let s = node.stats();
    assert_eq!(s.total_started, admitted, "every guard armed");
    assert_eq!(s.committed, admitted, "every guard settled");
    assert_eq!(refusals(&s), 0, "a roomy bulkhead refuses nobody");
    assert_eq!(node.lane_in_flight(), [0, 0, 0], "every slot came home");
}

/// SOURCE GATE: the fast path must never take the ledger lock. The
/// grep-gate cannot go vacuous — it fails if the two fast-path blocks
/// disappear (the law would be silently gone).
#[test]
fn the_fast_path_never_touches_the_node_mutex() {
    let source = node_source();
    let marker = "LOCK-FREE FAST PATH (F38)";
    let mut blocks = 0usize;
    let mut rest = source.as_str();
    while let Some(at) = rest.find(marker) {
        blocks += 1;
        let tail = &rest[at..];
        let end = tail
            .find("let entered_at_ms")
            .or_else(|| tail.find("let now = now_ms()"))
            .unwrap_or(tail.len());
        let block = &tail[..end];
        for forbidden in ["self.lock()", "lock_ledger", ".books.lock()"] {
            assert!(
                !block.contains(forbidden),
                "TRIPWIRE FIRED: the fast path mentions '{forbidden}' — the \
                 lock-free path must never take the ledger lock"
            );
        }
        rest = &rest[at + marker.len()..];
    }
    assert_eq!(
        blocks, 2,
        "the sync and the async fast path must both exist"
    );
}

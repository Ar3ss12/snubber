//! Layer 2: Bulkhead capacity, saturation, hard slot clamping, and backpressure measurements.
//!
//! Merged test suite covering:
//! - Tight bulkhead capacity ceiling (`max_in_flight = 2`) under heavy thread race
//! - `hard_clamp_slots` ceiling guarantee with `EvictOldest` overbooking policy
//! - Full rejection accounting (`attempts == started + bulkhead + stale`)
//! - Backpressure depth and retry-after hints on `BulkheadFull`

use snubber::{EnterError, OverflowPolicy, SnubberNode};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

#[test]
fn bulkhead_pushes_back_and_counts_every_bounce() {
    static ATTEMPTS: AtomicU64 = AtomicU64::new(0);
    static STARTED: AtomicU64 = AtomicU64::new(0);
    static BULK: AtomicU64 = AtomicU64::new(0);
    static STALE: AtomicU64 = AtomicU64::new(0);
    static SETTLED: AtomicU64 = AtomicU64::new(0);
    ATTEMPTS.store(0, Ordering::SeqCst);
    STARTED.store(0, Ordering::SeqCst);
    BULK.store(0, Ordering::SeqCst);
    STALE.store(0, Ordering::SeqCst);
    SETTLED.store(0, Ordering::SeqCst);
    let node = Arc::new(
        SnubberNode::builder("reflex/wall")
            .max_in_flight(2)
            .queue_limit(65536)
            .trip_after_failures(0)
            .build(),
    );
    let epoch = Arc::new(AtomicU64::new(1));
    let mut handles = Vec::new();
    for _ in 0..8 {
        let n = Arc::clone(&node);
        let e = Arc::clone(&epoch);
        handles.push(std::thread::spawn(move || {
            for _ in 0..500u64 {
                let ep = e.fetch_add(1, Ordering::SeqCst);
                ATTEMPTS.fetch_add(1, Ordering::SeqCst);
                // Hold the guard a breath so the wall actually bites.
                match n.enter(ep, ep, || {}) {
                    Ok(g) => {
                        STARTED.fetch_add(1, Ordering::SeqCst);
                        // MIRI-SLEEP: the hold is what makes the bulkhead bite; the conservation counters, not the duration, prove the outcome.
                        std::thread::sleep(std::time::Duration::from_micros(200));
                        g.commit();
                        SETTLED.fetch_add(1, Ordering::SeqCst);
                    }
                    Err(EnterError::BulkheadFull) => {
                        BULK.fetch_add(1, Ordering::SeqCst);
                    }
                    Err(EnterError::StaleEpoch) => {
                        STALE.fetch_add(1, Ordering::SeqCst);
                        let ep2 = e.fetch_add(1, Ordering::SeqCst);
                        ATTEMPTS.fetch_add(1, Ordering::SeqCst);
                        match n.enter(ep2, ep2, || {}) {
                            Ok(g) => {
                                STARTED.fetch_add(1, Ordering::SeqCst);
                                g.commit();
                                SETTLED.fetch_add(1, Ordering::SeqCst);
                            }
                            Err(EnterError::BulkheadFull) => {
                                BULK.fetch_add(1, Ordering::SeqCst);
                            }
                            Err(EnterError::StaleEpoch) => {
                                STALE.fetch_add(1, Ordering::SeqCst);
                            }
                            // This node config (no TTL, breaker closed, queue
                            // 65536) can produce ONLY BulkheadFull/StaleEpoch;
                            // any other kind must be a loud failure, not a
                            // bulkhead-shaped lie in the conservation formula.
                            Err(other) => panic!("unexpected refusal: {other:?}"),
                        }
                    }
                    Err(other) => panic!("unexpected refusal: {other:?}"),
                }
            }
        }));
    }
    for h in handles {
        h.join().expect("no wedge");
    }
    let s = node.stats();
    let attempts = ATTEMPTS.load(Ordering::SeqCst);
    let started = STARTED.load(Ordering::SeqCst);
    let bulk = BULK.load(Ordering::SeqCst);
    let stale = STALE.load(Ordering::SeqCst);
    let settled = SETTLED.load(Ordering::SeqCst);
    println!(
        "\n[WALL]: attempts={attempts} started={started} settled={settled} bulk={bulk}(node={}) stale={stale}(node={})",
        s.bulkhead_rejections,
        s.stale_epochs_rejected
    );
    // Total capacity pushback: under concurrent contention, rejections

    // (bulkhead capacity + stale epoch races) must push back against excess load.
    assert!(
        bulk + stale > started,
        "tight wall must push back against excess load (rejected: bulk={bulk} + stale={stale} vs started={started})"
    );
    assert!(bulk > 0, "bulkhead must reject at least some calls");
    assert!(
        started > 0,
        "the wall must let a meaningful volume through, otherwise it proves nothing"
    );
    assert_eq!(started, s.total_started, "test count matches node books");
    assert_eq!(bulk, s.bulkhead_rejections, "every bounce counted");
    assert_eq!(stale, s.stale_epochs_rejected, "every race counted");
    assert_eq!(
        s.rate_rejected + s.breaker_rejections + s.memory_rejections + s.poisoned_rejected,
        0,
        "this node shape has no other shed bucket: {s:?}"
    );

    let accounted = s
        .total_started
        .saturating_add(s.bulkhead_rejections)
        .saturating_add(s.stale_epochs_rejected)
        .saturating_add(s.breaker_rejections)
        .saturating_add(s.rate_rejected)
        .saturating_add(s.poisoned_rejected)
        .saturating_add(s.memory_rejections);
    assert_eq!(
        attempts, accounted,
        "every attempt must land in exactly one of the seven admission terms"
    );
    assert_eq!(settled, started, "every admission settled once");
    assert_eq!(
        settled, s.committed,
        "wall test commits everything it admits"
    );
    let err = EnterError::BulkheadFull;
    assert!(err.retry_after_ms() > 0);
    assert!(err.backpressure().map(|b| b.depth).unwrap_or(0) > 0);
}

#[test]
fn hard_clamp_slots_guarantees_ceiling_under_evict_oldest_stress() {
    let node = Arc::new(
        SnubberNode::builder("test_hard_clamp")
            .max_in_flight(2)
            .queue_capacity(8)
            .shed_policy(OverflowPolicy::EvictOldest)
            .trip_after_failures(0)
            .build(),
    );

    let mut handles = Vec::new();
    for thread_id in 0..8usize {
        let n = Arc::clone(&node);
        handles.push(std::thread::spawn(move || {
            let mut bulk = 0u64;
            let mut stale = 0u64;
            for i in 0..200u64 {
                let task_id = thread_id as u64 * 1000 + i;
                match n.enter(task_id, task_id, || {}) {
                    Ok(guard) => {
                        // F21: contention yield, not a wait — the point is to
                        // hold the slot ACROSS a yield so a peer must bounce.
                        std::thread::yield_now();
                        guard.commit();
                    }
                    Err(EnterError::BulkheadFull) => bulk += 1,
                    Err(EnterError::StaleEpoch) => stale += 1,
                    Err(other) => panic!("unexpected refusal: {other:?}"),
                }
            }
            (bulk, stale)
        }));
    }

    let mut bulk = 0u64;
    let mut stale = 0u64;
    for h in handles {
        let (b, s) = h.join().expect("thread join");
        bulk += b;
        stale += s;
    }
    let refused = bulk + stale;

    assert_eq!(
        node.lane_in_flight(),
        [0, 0, 0],
        "all lanes must return to zero after drain"
    );
    assert!(
        node.bulkhead_has_room(),
        "node must report available room after drain"
    );

    let s = node.stats();
    assert_eq!(
        s.total_started,
        s.committed + s.implicit_drops + s.explicit_aborts,
        "every admitted transaction must settle exactly once"
    );
    assert!(s.total_started > 0, "the clamp test must admit some work");
    assert_eq!(bulk, s.bulkhead_rejections, "bulkhead bucket must agree");
    assert_eq!(stale, s.stale_epochs_rejected, "stale bucket must agree");
    assert_eq!(
        1600,
        s.total_started + refused,
        "every attempt is either admitted or shed"
    );
    assert_eq!(s.shed_total(), refused, "node books must match shed count");
    let accounted = s
        .total_started
        .saturating_add(s.bulkhead_rejections)
        .saturating_add(s.stale_epochs_rejected)
        .saturating_add(s.breaker_rejections)
        .saturating_add(s.rate_rejected)
        .saturating_add(s.poisoned_rejected)
        .saturating_add(s.memory_rejections);
    assert_eq!(
        accounted, 1600,
        "every attempt must land in exactly one of the seven admission terms"
    );
}

// Regression (0.6.2, bug 14): a BulkheadFull rejection must not burn the
// caller's epoch — the retry with the SAME header stays fresh. Before the
// fix the sync path adopted the epoch at the gate check, so an honest
// retry after a full bulkhead came back StaleEpoch forever.
#[test]
fn bulkhead_rejection_leaves_the_epoch_free_for_retry() {
    let node = SnubberNode::builder("wall/retry-same-epoch")
        .max_in_flight(1)
        .build();
    let held = node.enter(1, 1, || {}).expect("first slot");

    // Bulkhead full: rejected (AdviseOnly -> immediate, no parking).
    match node.enter(2, 2, || {}) {
        Err(EnterError::BulkheadFull) => {}
        Ok(_) => panic!("bulkhead is full, must reject"),
        Err(e) => panic!("expected BulkheadFull, got {e:?}"),
    }

    // Slot freed: the REJECTED epoch retries cleanly.
    held.commit();
    node.enter(2, 2, || {})
        .expect("same epoch must stay fresh after BulkheadFull")
        .commit();
}

// Regression (0.6.4): the EvictOldest overbooking is capped at exactly ONE
// extra slot (legal ceiling `max + 1`). Before the fix every saturated
// call re-booked, `hard_clamp_slots` erased the surplus from `in_flight`
// while the live guards kept their real slots, and `lane_in_flight`
// diverged from `in_flight` — which silently disabled Critical-over-
// Background preemption forever (its precondition
// `lane_in_flight[0] == in_flight` could never hold again).
#[test]
fn evict_oldest_overbooking_caps_at_max_plus_one() {
    let node = SnubberNode::builder("wall/evict-ceiling")
        .max_in_flight(2)
        .shed_policy(OverflowPolicy::EvictOldest)
        .trip_after_failures(0)
        .build();

    let g1 = node.enter(1, 1, || {}).expect("first admission");
    let g2 = node.enter(2, 2, || {}).expect("second admission");
    let g3 = node
        .enter(3, 3, || {})
        .expect("the single legal overbook fills max + 1");
    assert!(!node.bulkhead_has_room(), "at the legal ceiling");

    // Beyond the ceiling: refused, and the refusal must not erode the books.
    match node.enter(4, 4, || {}) {
        Err(EnterError::BulkheadFull) => {}
        Ok(_) => panic!("third concurrent caller must be refused at max + 1"),
        Err(e) => panic!("expected BulkheadFull, got {e:?}"),
    }
    assert!(matches!(
        node.enter(5, 5, || {}),
        Err(EnterError::BulkheadFull)
    ));

    assert_eq!(
        node.lane_in_flight(),
        [0, 3, 0],
        "lane accounting must still equal live guards (max + 1), not diverge"
    );

    let s = node.stats();
    assert_eq!(
        s.evicted, 1,
        "exactly one overbook, not one per refused caller"
    );
    assert_eq!(
        s.bulkhead_rejections, 2,
        "refusals counted as bulkhead shedding"
    );

    drop(g1);
    drop(g2);
    assert!(node.bulkhead_has_room(), "slots freed below the ceiling");
    let g6 = node.enter(6, 6, || {}).expect("re-admission after drain");
    let g7 = node
        .enter(7, 7, || {})
        .expect("the overbook is available again at saturation");
    assert!(matches!(
        node.enter(8, 8, || {}),
        Err(EnterError::BulkheadFull)
    ));

    drop(g3);
    drop(g6);
    drop(g7);
    let s = node.stats();
    assert_eq!(
        s.total_started,
        s.committed + s.implicit_drops + s.explicit_aborts,
        "every admission settled exactly once"
    );
    assert_eq!(node.lane_in_flight(), [0, 0, 0], "clean drain");
}

// Regression (0.6.6): with a zero-wait pacing policy (`AdaptiveBlock`
// with `max_wait_ms: 0`), a slot freed while the caller was inside
// PHASE B (the friction function runs OUTSIDE the node lock) must be
// admitted, not refused: the old unconditional reject at `wait_ms == 0`
// refused a verified-free slot. A still-full bulkhead keeps refusing.
#[test]
fn zero_wait_caller_admits_a_slot_freed_during_friction() {
    use std::sync::atomic::AtomicBool;

    static IN_FRICTION: AtomicBool = AtomicBool::new(false);
    static RELEASED: AtomicBool = AtomicBool::new(false);

    let node = Arc::new(
        SnubberNode::builder("wall/zero-wait-recheck")
            .max_in_flight(1)
            .trip_after_failures(0)
            .backpressure(snubber::BackpressurePolicy::AdaptiveBlock {
                max_wait_ms: 0,
                shed_deeper_than: None,
            })
            .friction_fn(|_in_flight, _max| {
                IN_FRICTION.store(true, Ordering::SeqCst);
                // Bounded by a WALL-CLOCK deadline: an unbounded poll is a
                // hang, not a wait (F21/F45).
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
                while !RELEASED.load(Ordering::SeqCst) && std::time::Instant::now() < deadline {
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
                0
            })
            .build(),
    );

    let first = node.enter(1, 1, || {}).expect("first admission");
    let n2 = Arc::clone(&node);
    let handle = std::thread::spawn(move || n2.enter(2, 2, || {}));
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !IN_FRICTION.load(Ordering::SeqCst) {
        assert!(
            std::time::Instant::now() < deadline,
            "second caller never reached PHASE B friction"
        );
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    // Slot freed while the second caller is between the bulkhead check
    // and the zero-wait verdict.
    first.commit();
    RELEASED.store(true, Ordering::SeqCst);
    let second = handle
        .join()
        .expect("join")
        .expect("zero-wait caller must admit the slot freed during PHASE B");
    second.commit();
    assert_eq!(node.lane_in_flight(), [0, 0, 0], "clean drain");
}

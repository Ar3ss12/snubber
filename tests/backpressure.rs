//! Backpressure telemetry & pacing: AdviseOnly, AdaptiveBlock, Custom, and friction curves.

use snubber::{BackpressurePolicy, EnterError, FaultKind, SnubberNode};

#[test]
fn pressure_readings_come_with_refusal() {
    let node = SnubberNode::builder("pace/advise").max_in_flight(1).build(); // AdviseOnly default
    let _held = node.enter(1, 1, || {}).expect("first slot");
    match node.enter(2, 2, || {}) {
        Err(e) => {
            let bp = e.backpressure().expect("bulkhead IS pressure");
            assert_eq!(bp.kind, FaultKind::BulkheadFull);
            assert!(bp.depth > 0, "depth measured: {}", bp.depth);
            assert!(bp.retry_after_ms > 0, "wait advised");
            assert_eq!(e.retry_after_ms(), bp.retry_after_ms);
        }
        Ok(_) => panic!("second must be refused"),
    }
}

#[test]
fn stale_and_poison_carry_no_pressure() {
    let node = SnubberNode::builder("pace/none").build();
    node.enter(5, 1, || {}).map(|g| g.commit()).expect("arm");
    match node.enter(3, 1, || {}) {
        Err(e) => {
            assert!(e.backpressure().is_none(), "stale is not pressure");
            assert_eq!(e.retry_after_ms(), 0);
        }
        Ok(_) => panic!("replay must be cut"),
    }
    assert!(EnterError::BreakerOpen.backpressure().is_some());
    assert!(EnterError::RateLimited.backpressure().is_some());
}

// The caller parks on friction (AdaptiveBlock) and is admitted once the
// slot frees. The ORDER of the two events IS the contract, so the test
// synchronizes them with a HANDSHAKE -- never with a sleep.
//
// F45: `sleep(10ms)` + "hope the commit beats the park" is a wall-clock
// GUESS, not a synchronization. The parked caller runs on the friction
// clock (the node parks it for the whole window) while the main thread
// runs on its own: if the main thread wakes late, the parked caller
// re-checks a STILL FULL bulkhead and refuses with `BulkheadFull` --
// the library behaved exactly as documented and the test still failed.
// Under Miri the virtual clock makes that window narrow enough to lose
// (the CI Miri lane failed this test with "admitted after friction
// park: BulkheadFull"), so a sleep here is a FLAKE waiting for a host.
//
// The friction curve runs in PHASE B (outside the node lock) and is the
// exact moment the caller commits to the park, so it is the BARRIER: the
// curve announces, then WAITS for the slot to be free, and only then
// returns the park length. The park therefore runs with the slot already
// free, so the post-park re-check cannot miss it whatever the clock does.
// MEASURED 2026-12-05: the one-phase handshake (announce, then free the
// slot) still failed under Miri with the same BulkheadFull -- the clock
// had already moved on. The two-phase barrier passes 5/5.
#[test]
fn adaptive_block_parks_on_friction_then_admits() {
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    static AT_FRICTION: AtomicBool = AtomicBool::new(false);
    static SLOT_FREED: AtomicBool = AtomicBool::new(false);
    static FRICTION_CALLS: AtomicU64 = AtomicU64::new(0);

    // The curve is the announcement AND the barrier: the caller parks ON
    // the curve, so the curve is where the caller stops. It returns only
    // after the slot is free -- the park that follows therefore happens
    // with a free slot, and the post-park re-check cannot miss it.
    fn announce(_in_flight: u32, _max: u32) -> u64 {
        FRICTION_CALLS.fetch_add(1, Ordering::SeqCst);
        AT_FRICTION.store(true, Ordering::SeqCst);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !SLOT_FREED.load(Ordering::SeqCst) {
            assert!(
                std::time::Instant::now() < deadline,
                "the slot was never freed while the caller waited on the friction curve"
            );
            std::thread::yield_now();
        }
        100
    }

    let node = SnubberNode::builder("pace/adaptive")
        .max_in_flight(1)
        .friction_fn(announce)
        .backpressure(BackpressurePolicy::AdaptiveBlock {
            max_wait_ms: 100,
            shed_deeper_than: None,
        })
        .build();
    let probe = node.enter(1, 1, || {}).expect("first slot");
    let n2 = node.clone();
    let parked = std::thread::spawn(move || {
        let started = std::time::Instant::now();
        let admitted = n2.enter(2, 2, || {});
        (admitted, started.elapsed())
    });
    // HANDSHAKE: the second caller reached the friction curve, so it is
    // committed to the park. Bounded by a WALL-CLOCK deadline -- a wait
    // bounded by a count retires before the other thread ever gets a
    // timeslice (F21).
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !AT_FRICTION.load(Ordering::SeqCst) {
        assert!(
            std::time::Instant::now() < deadline,
            "the second caller never reached the friction curve"
        );
        std::thread::yield_now();
    }
    // The slot frees BEFORE the curve returns, so the caller parks with a
    // free slot: the wake order of the virtual clock cannot decide the
    // outcome any more.
    probe.commit();
    SLOT_FREED.store(true, Ordering::SeqCst);
    let (admitted, parked_for) = parked.join().expect("thread");
    admitted.expect("admitted after friction park").commit();
    assert_eq!(
        FRICTION_CALLS.load(Ordering::SeqCst),
        1,
        "the friction curve ran once: the caller really parked"
    );
    assert!(
        parked_for.as_millis() >= 100,
        "the caller parked for the friction window: {parked_for:?}"
    );
    assert_eq!(node.stats().committed, 2);
}

#[test]
fn shed_cap_rejects_without_parking() {
    // depth at full bulkhead is 255 → cap 128 sheds immediately.
    let node = SnubberNode::builder("pace/shed")
        .max_in_flight(1)
        .backpressure(BackpressurePolicy::AdaptiveBlock {
            max_wait_ms: 500,
            shed_deeper_than: Some(128),
        })
        .build();
    let _held = node.enter(1, 1, || {}).expect("first slot");
    let start = std::time::Instant::now();
    let r = node.enter(2, 2, || {});
    assert!(
        matches!(r, Err(EnterError::BulkheadFull)),
        "shed, not parked"
    );
    assert!(start.elapsed().as_millis() < 1000, "no sleep on shed path");
}

#[test]
fn custom_reaction_fires_with_readings() {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEEN_DEPTH: AtomicU64 = AtomicU64::new(0);
    fn reporter(bp: snubber::Backpressure) {
        SEEN_DEPTH.store(bp.depth as u64, Ordering::SeqCst);
    }
    let node = SnubberNode::builder("pace/custom")
        .max_in_flight(1)
        .backpressure(BackpressurePolicy::Custom(reporter))
        .build();
    let _held = node.enter(1, 1, || {}).expect("first slot");
    let r = node.enter(2, 2, || {});
    assert!(matches!(r, Err(EnterError::BulkheadFull)));
    assert!(SEEN_DEPTH.load(Ordering::SeqCst) > 0, "reporter saw depth");
}

#[test]
fn custom_friction_curve_calculates_backpressure_delay() {
    // Quadratic curve: full bulkhead of 1 → 10 + 500 = 510ms advised.
    fn quad(in_flight: u32, max: u32) -> u64 {
        let r = in_flight as f32 / max.max(1) as f32;
        (10.0 + r * r * 500.0) as u64
    }
    let node = SnubberNode::builder("pace/friction")
        .max_in_flight(1)
        .friction_fn(quad)
        .backpressure(BackpressurePolicy::AdaptiveBlock {
            max_wait_ms: 5, // cap clamps the 510ms curve to 5ms
            shed_deeper_than: None,
        })
        .build();
    let _held = node.enter(1, 1, || {}).expect("first slot");
    let start = std::time::Instant::now();
    let r = node.enter(2, 2, || {});
    assert!(matches!(r, Err(EnterError::BulkheadFull)));
    let ms = start.elapsed().as_millis();
    assert!((4..=60).contains(&ms), "capped friction park: {ms}ms");
}

#[test]
fn friction_curve_saturates_at_the_wait_ceiling() {
    // A full bulkhead has depth 255, so the curve is `1 + 255 * cap / 255`.
    // With `cap = u64::MAX` the intermediate product overflowed u64: a debug
    // panic and a wrapped (tiny) wait in release. The curve must saturate at
    // the configured ceiling instead.
    let node = SnubberNode::builder("pace/overflow")
        .max_in_flight(1)
        .backpressure(BackpressurePolicy::AdaptiveBlock {
            max_wait_ms: u64::MAX,
            shed_deeper_than: None,
        })
        .build();
    let held = node.enter(1, 1, || {}).expect("first slot");
    assert_eq!(node.friction_wait_ms(), u64::MAX);
    held.commit();
}

// Regression (0.6.2, bug 7): an EXPLICIT `FaultAction::BreakerOpen` policy
// on BulkheadFull sheds the caller immediately — no friction park — even
// under a node-level AdaptiveBlock that would otherwise sleep. The DEFAULT
// policy no longer carries BreakerOpen, so AdaptiveBlock keeps parking as
// documented (see `adaptive_block_parks_on_friction_then_admits`).
#[test]
fn explicit_breaker_open_action_sheds_without_parking() {
    use snubber::{FaultAction, FaultKind, FaultPolicy, LogLevel};
    let node = SnubberNode::builder("pace/explicit-breaker-open")
        .max_in_flight(1)
        .backpressure(BackpressurePolicy::AdaptiveBlock {
            max_wait_ms: 5000,
            shed_deeper_than: None,
        })
        .policy(
            FaultKind::BulkheadFull,
            FaultPolicy::arm(
                FaultAction::BreakerOpen,
                LogLevel::Warn,
                "shed now",
                "bulkhead_rejections_total",
            ),
        )
        .build();
    let _held = node.enter(1, 1, || {}).expect("first slot");
    let start = std::time::Instant::now();
    let r = node.enter(2, 2, || {});
    assert!(matches!(r, Err(EnterError::BulkheadFull)));
    assert!(
        start.elapsed().as_millis() < 1000,
        "BreakerOpen must shed, not park 5 s"
    );
}

// Regression (0.6.2, bug 19): the custom-mode pressure advisory is capped
// by the node's own pacing ceiling — a runaway friction curve must not
// advise a retry wait the node itself would never sleep.
#[test]
fn custom_pressure_advisory_is_capped_by_the_node_ceiling() {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEEN: AtomicU64 = AtomicU64::new(0);
    fn reactor(bp: snubber::Backpressure) {
        SEEN.store(bp.retry_after_ms, Ordering::SeqCst);
    }
    fn runaway(_in_flight: u32, _max: u32) -> u64 {
        50_000
    }
    let node = SnubberNode::builder("pace/custom-cap")
        .max_in_flight(1)
        .friction_fn(runaway)
        .backpressure(BackpressurePolicy::Custom(reactor))
        .build();
    let _held = node.enter(1, 1, || {}).expect("first slot");
    assert!(matches!(
        node.enter(2, 2, || {}),
        Err(EnterError::BulkheadFull)
    ));
    assert_eq!(
        SEEN.load(Ordering::SeqCst),
        1000,
        "advisory capped at the node ceiling (1 s), not the 50 s curve"
    );
}

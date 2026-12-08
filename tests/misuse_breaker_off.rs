//! The breaker OFF trap: `0` means OFF only when EVERY trigger is off.
//!
//! A careless caller reads `trip_after_failures(0)` as "the breaker is
//! off" and turns the isolation OFF on a node that must never isolate a
//! live perimeter -- or, worse, keeps the isolation and believes the
//! streak is gone.
//!
//! The crate has THREE trip triggers, and they answer to different
//! switches:
//!
//! | trigger | switch | off when |
//! |---|---|---|
//! | the consecutive-failure STREAK | `trip_after_failures(n)` | `n == 0` |
//! | the windowed-batch PERCENTAGE | `failure_rate(window, percent)` | `window == 0` |
//! | the fault POLICY (`Panic -> TripBreaker`) | BOTH of the above | both are 0 |
//!
//! So `trip_after_failures(0)` ALONE does NOT disable the breaker: arm a
//! window and the POLICY still isolates the node on the FIRST panic
//! report. That is the trap ("1 of 40000"): a node that asked for no
//! isolation isolates itself after one report, and every later request
//! gets `BreakerOpen`.
//!
//! These tests pin the truth on both sides: a fully disabled breaker
//! never trips (and still books its faults -- "off" must not mean
//! "blind"), and a half-disabled one trips exactly where the docs say it
//! does.

use snubber::{
    BreakerState, EnterError, FaultAction, FaultKind, FaultPolicy, LogLevel, SnubberNode,
};

/// The policy table row that must NOT isolate: the implicit drop is a
/// bug, but a bug is not a reason to take the node offline.
fn quiet() -> FaultPolicy {
    FaultPolicy::arm(
        FaultAction::DiscardSilently,
        LogLevel::Debug,
        "ignored on purpose",
        "ignored_on_purpose",
    )
}

#[test]
fn a_fully_disabled_breaker_never_trips() {
    // Both triggers off: the streak is off and no window is armed. The
    // POLICY trip must honor that too -- a node that asked for no
    // isolation must not isolate itself.
    let node = SnubberNode::builder("breaker/off")
        .trip_after_failures(0)
        .build();

    // The "1 of 40000" torture in miniature: the default Panic policy
    // trips the breaker on the FIRST report, so a node that does not
    // honor the OFF switch isolates itself here.
    const REPORTS: u64 = 16;
    for task in 0..REPORTS {
        node.report(FaultKind::Panic, 1, task);
    }

    let stats = node.stats();
    assert_eq!(
        stats.breaker_state,
        BreakerState::Closed,
        "a fully disabled breaker never opens: the policy trip must honor the OFF switch"
    );
    assert_eq!(stats.breaker_trips, 0, "no trip was counted");
    assert_eq!(
        stats.reported[FaultKind::Panic.index()],
        REPORTS,
        "the faults are still booked: 'off' means no isolation, not no telemetry"
    );

    // The node still works.
    let guard = node.enter_auto(|| {}).expect("the node still admits");
    guard.commit();
}

#[test]
fn a_disabled_streak_with_an_armed_window_still_trips_on_the_policy() {
    // THE TRAP: the streak is off, but a window is armed, so the POLICY
    // trip is NOT off -- the first Panic report isolates the node. A
    // caller who read "0 = OFF" without reading the window switch gets
    // a node that refuses every request.
    let node = SnubberNode::builder("breaker/half_off")
        .trip_after_failures(0)
        .failure_rate(10, 50)
        .build();

    node.report(FaultKind::Panic, 1, 1);
    assert_eq!(
        node.stats().breaker_state,
        BreakerState::Open,
        "the policy trip does not consult the streak: an armed window keeps it alive"
    );
    assert_eq!(node.stats().breaker_trips, 1);

    let err = match node.enter_auto(|| {}) {
        Ok(_) => panic!("the breaker is open: the admission must be refused"),
        Err(err) => err,
    };
    assert_eq!(err, EnterError::BreakerOpen);
}

#[test]
fn the_windowed_batch_trips_on_its_own_percentage() {
    // The window is the second trigger: it counts a BATCH of outcomes
    // and trips on the PERCENTAGE, so the intermittent failure
    // (fail-ok-fail-ok) that a consecutive streak never sees is caught.
    let node = SnubberNode::builder("breaker/window")
        .trip_after_failures(0)
        .failure_rate(4, 50)
        .policy(FaultKind::ImplicitDrop, quiet())
        .build();

    // Two clean settles and two failures: 50% of the batch of four.
    node.enter_auto(|| {}).expect("admitted").commit();
    node.enter_auto(|| {}).expect("admitted").commit();
    {
        let _guard = node.enter_auto(|| {}).expect("admitted");
    }
    {
        let _guard = node.enter_auto(|| {}).expect("admitted");
    }

    let stats = node.stats();
    assert_eq!(
        stats.breaker_state,
        BreakerState::HalfOpen,
        "the batch tripped on its percentage: the streak was off, the window was not"
    );
    assert_eq!(stats.breaker_trips, 1, "one trip, counted once");
}

#[test]
fn a_failed_probe_re_opens_the_breaker_and_the_trip_is_counted_once() {
    let node = SnubberNode::builder("breaker/probe")
        .trip_after_failures(0)
        .failure_rate(4, 50)
        .policy(FaultKind::ImplicitDrop, quiet())
        .build();

    node.enter_auto(|| {}).expect("admitted").commit();
    node.enter_auto(|| {}).expect("admitted").commit();
    {
        let _guard = node.enter_auto(|| {}).expect("admitted");
    }
    {
        let _guard = node.enter_auto(|| {}).expect("admitted");
    }
    assert_eq!(node.stats().breaker_trips, 1, "the batch tripped once");

    // The breaker is HalfOpen: the NEXT admission is the single probe.
    {
        let _guard = node
            .enter_auto(|| {})
            .expect("the half-open probe is admitted");
        // The probe fails: the frame dies with the transaction open.
    }
    let stats = node.stats();
    assert_eq!(
        stats.breaker_state,
        BreakerState::Open,
        "a failed probe re-opens the breaker: the node is isolated again"
    );
    assert_eq!(
        stats.breaker_trips, 1,
        "the trip counter counts the TRIP, not the transitions: one trip, one count"
    );
}

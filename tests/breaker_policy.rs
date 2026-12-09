//! The breaker's own switch: `BreakerPolicy::Off` is the ONE way to say
//! "this node never isolates".
//!
//! The breaker has THREE automatic trip triggers, and each one answers to
//! its OWN knob:
//!
//! | trigger | knob | off when |
//! |---|---|---|
//! | the consecutive-failure STREAK | `trip_after_failures(n)` | `n == 0` |
//! | the windowed-batch PERCENTAGE | `failure_rate(window, percent)` | `window == 0` |
//! | the fault POLICY (`Panic -> TripBreaker`) | the policy table | the action says so |
//!
//! A `0` in one knob silences THAT knob and nothing else, so a caller
//! who needs "never isolate" needs ONE switch that no trigger can reach.
//! `BreakerPolicy::Off` is that switch: the admission book REFUSES every
//! opening transition, so the streak, the window and the policy table
//! are physically unable to fire.
//!
//! The tests pin BOTH sides: under `Off` the breaker stays Closed while
//! every trigger is armed at once, and the SAME scenario without the
//! switch trips -- so the switch is the thing that kept the node up, and
//! the test above has teeth. A switch that was silently ignored would
//! fail the second test.

use snubber::{
    BreakerPolicy, BreakerState, EnterError, FaultAction, FaultKind, FaultPolicy, LogLevel,
    SnubberNode,
};

/// The policy row that must NOT isolate: the implicit drop is a bug, but
/// a bug is not a reason to take the node offline.
fn quiet() -> FaultPolicy {
    FaultPolicy::arm(
        FaultAction::DiscardSilently,
        LogLevel::Debug,
        "ignored on purpose",
        "ignored_on_purpose",
    )
}

#[test]
fn the_off_switch_silences_every_trigger() {
    // Every trigger armed at once: the streak, the windowed rate and the
    // fault policy table.
    let node = SnubberNode::builder("breaker/off")
        .breaker(BreakerPolicy::Off)
        .trip_after_failures(1)
        .failure_rate(4, 50)
        .build();

    // The POLICY trigger: the default `Panic -> TripBreaker` action would
    // open the breaker on the FIRST report.
    const REPORTS: u64 = 416;
    for task in 0..REPORTS {
        node.report(FaultKind::Panic, 1, task);
    }

    // The STREAK and the WINDOW: four settled failures in a batch of four
    // is 100 % of the batch, over the 50 % threshold.
    for _ in 0..4 {
        let _guard = node.enter_auto(|| {}).expect("the node still admits");
    }

    let stats = node.stats();
    assert_eq!(
        stats.breaker_state,
        BreakerState::Closed,
        "BreakerPolicy::Off: the breaker cannot open -- no trigger reaches it"
    );
    assert_eq!(stats.breaker_trips, 0, "no trip was made");
    assert_eq!(
        stats.reported[FaultKind::Panic.index()],
        REPORTS,
        "the faults are still booked: 'off' means no isolation, not no telemetry"
    );

    // The node still admits.
    node.enter_auto(|| {})
        .expect("the node still admits")
        .commit();
}

#[test]
fn the_off_switch_is_not_a_no_op() {
    // The SAME scenario without the switch: the report feeds the streak,
    // the streak reaches its threshold and the breaker moves. If this
    // ever stops tripping, the test above has lost its teeth.
    let node = SnubberNode::builder("breaker/armed")
        .trip_after_failures(1)
        .failure_rate(4, 50)
        .build();

    node.report(FaultKind::Panic, 1, 1);
    let stats = node.stats();
    assert_ne!(
        stats.breaker_state,
        BreakerState::Closed,
        "without the switch the first report trips the breaker"
    );
    assert_eq!(stats.breaker_trips, 1, "one trip, counted once");
}

#[test]
fn the_policy_trigger_isolates_a_streakless_node_that_never_asked_for_off() {
    // The knobs keep their OWN meaning: the streak knob at 0 silences the
    // STREAK, and with a window armed the fault POLICY still opens the
    // breaker on the FIRST report. The switch is how a caller says
    // "never isolate" -- this node never said it.
    let node = SnubberNode::builder("breaker/policy")
        .trip_after_failures(0)
        .failure_rate(4, 50)
        .build();

    node.report(FaultKind::Panic, 1, 1);
    assert_eq!(
        node.stats().breaker_state,
        BreakerState::Open,
        "the policy trip does not consult the streak: an armed window keeps it alive"
    );
    assert_eq!(node.stats().breaker_trips, 1, "one trip, counted once");

    match node.enter_auto(|| {}) {
        Ok(_) => panic!("the breaker is open: the admission must be refused"),
        Err(err) => assert_eq!(err, EnterError::BreakerOpen),
    }
}

#[test]
fn the_off_switch_does_not_blind_the_node() {
    // "Off" silences the BREAKER, not the telemetry and not the
    // compensation: a failed transaction still rolls back and is still
    // booked.
    let rolled_back = std::sync::atomic::AtomicBool::new(false);
    let node = SnubberNode::builder("breaker/off_blind")
        .breaker(BreakerPolicy::Off)
        .build();

    {
        let _guard = node
            .enter_auto(|| {
                rolled_back.store(true, std::sync::atomic::Ordering::Relaxed);
            })
            .expect("admitted");
    }

    assert!(
        rolled_back.load(std::sync::atomic::Ordering::Relaxed),
        "the rollback still ran: the switch silences the breaker, not the compensation"
    );
    let stats = node.stats();
    assert_eq!(stats.reported[FaultKind::ImplicitDrop.index()], 1);
    assert_eq!(stats.breaker_trips, 0, "and the breaker never tripped");
}

#[test]
fn the_legacy_both_knobs_off_node_still_never_trips() {
    // The pre-switch behavior stays: a node with the streak off AND no
    // window armed silences the policy trip too. The stress and server
    // nodes rely on it.
    let node = SnubberNode::builder("breaker/legacy_off")
        .trip_after_failures(0)
        .build();

    const REPORTS: u64 = 16;
    for task in 0..REPORTS {
        node.report(FaultKind::Panic, 1, task);
    }

    let stats = node.stats();
    assert_eq!(
        stats.breaker_state,
        BreakerState::Closed,
        "both knobs off: the policy trip honors the switch"
    );
    assert_eq!(stats.breaker_trips, 0, "no trip was counted");
    assert_eq!(
        stats.reported[FaultKind::Panic.index()],
        REPORTS,
        "the faults are still booked: 'off' means no isolation, not no telemetry"
    );

    node.enter_auto(|| {})
        .expect("the node still admits")
        .commit();
}

#[test]
fn the_windowed_batch_still_trips_under_the_automatic_policy() {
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

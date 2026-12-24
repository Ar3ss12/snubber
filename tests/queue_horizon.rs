//! Stage 2 (PLAN_AUDIT2 F-02, decision D1): the sync queue horizon is
//! telemetry-only. The horizon fires on an admission that still SUCCEEDS,
//! so it must never execute `policy.action` — no breaker trip, no alert
//! latch, no custom command. The async `RejectNew` queue-full refusal is a
//! genuine rejection and keeps the full policy. The two ceilings are
//! SEPARATE knobs now: `queue_capacity` is the async waiter-queue ceiling
//! (`0` = the queue is disabled: nobody may park) and `admission_horizon`
//! is the sync gauge (`0` = disabled). One number, one law.

use core::task::{Context, Poll, Waker};
use snubber::{
    BreakerState, EnterError, FaultAction, FaultKind, FaultPolicy, LogLevel, SnubberNode,
};
use std::future::Future;
use std::sync::Arc;
use std::task::Wake;

fn trip_buffer_overflow() -> FaultPolicy {
    FaultPolicy::arm(
        FaultAction::TripBreaker,
        LogLevel::Warn,
        "horizon overflow",
        "buffer_overflow_total",
    )
}

fn rollback_buffer_overflow() -> FaultPolicy {
    FaultPolicy::arm(
        FaultAction::RollbackAndAlert,
        LogLevel::Warn,
        "horizon overflow",
        "buffer_overflow_total",
    )
}

fn fake_waker(id: usize) -> Waker {
    struct FakeWake(usize);
    impl Wake for FakeWake {
        fn wake(self: Arc<Self>) {
            let _id = self.0;
        }
        fn wake_by_ref(self: &Arc<Self>) {
            let _id = self.0;
        }
    }
    Waker::from(Arc::new(FakeWake(id)))
}

/// The gauge is its OWN knob now (`admission_horizon`): at 1 it fires as
/// soon as one admission is live. The gauge still REFUSES nobody — no
/// policy action may run on its behalf.
#[test]
fn a_horizon_hit_never_trips_the_breaker() {
    let node = SnubberNode::builder("horizon/trip")
        .max_in_flight(4)
        .admission_horizon(1)
        .policy(FaultKind::BufferOverflow, trip_buffer_overflow())
        .build();
    let first = node.enter(1, 1, || {}).expect("admitted");
    let second = node
        .enter(2, 2, || {})
        .expect("horizon is a gauge, not a refusal");
    let third = node
        .enter(3, 3, || {})
        .expect("horizon is a gauge, not a refusal");
    first.commit();
    second.commit();
    third.commit();
    let s = node.stats();
    assert_eq!(s.breaker_trips, 0, "a successful admission must not trip");
    assert_eq!(s.breaker_state, BreakerState::Closed);
    assert_eq!(
        s.reported[FaultKind::BufferOverflow.index()],
        2,
        "the gauge exported once per admission above the horizon"
    );
    assert_eq!(s.bulkhead_rejections, 0, "no shed column for telemetry");
    assert_eq!(
        s.admission_total(),
        s.total_started + s.shed_total(),
        "conservation law intact"
    );
}

#[test]
fn horizon_rollback_and_alert_policy_does_not_latch_the_alert() {
    let node = SnubberNode::builder("horizon/alert")
        .max_in_flight(4)
        .admission_horizon(1)
        .policy(FaultKind::BufferOverflow, rollback_buffer_overflow())
        .build();
    let first = node.enter(1, 1, || {}).expect("admitted");
    let second = node.enter(2, 2, || {}).expect("admitted");
    first.commit();
    second.commit();
    assert_eq!(node.stats().reported[FaultKind::BufferOverflow.index()], 1);
    assert!(
        !node.take_alert(),
        "RollbackAndAlert on BufferOverflow must not latch the UI alert for a successful admission"
    );
}

#[test]
fn horizon_still_exports_the_metric_sample() {
    let node = SnubberNode::builder("horizon/metric")
        .max_in_flight(4)
        .admission_horizon(1)
        .build();
    let first = node.enter(1, 1, || {}).expect("admitted");
    let second = node.enter(2, 2, || {}).expect("admitted");
    first.commit();
    second.commit();
    let count: u64 = node
        .metric_samples()
        .iter()
        .filter(|r| r.kind == FaultKind::BufferOverflow.index())
        .map(|r| r.count)
        .sum();
    assert_eq!(count, 1, "buffer_overflow_total visible in metric_samples");
}

/// A DISABLED gauge (the default when the queue capacity is 0) books
/// nothing: the horizon is a signal, not a per-admission alarm.
#[test]
fn a_disabled_horizon_books_nothing() {
    let node = SnubberNode::builder("horizon/off")
        .max_in_flight(4)
        .queue_capacity(0)
        .build();
    assert_eq!(
        node.admission_horizon(),
        0,
        "the gauge follows the queue capacity"
    );
    let first = node.enter(1, 1, || {}).expect("admitted");
    let second = node.enter(2, 2, || {}).expect("admitted");
    first.commit();
    second.commit();
    assert_eq!(
        node.stats().reported[FaultKind::BufferOverflow.index()],
        0,
        "a disabled gauge books nothing"
    );
}

/// Contrast: the async `RejectNew` queue-full refusal IS a rejection, so the
/// same `TripBreaker` policy armed on `BufferOverflow` must trip there.
#[test]
fn async_queue_full_refusal_keeps_full_policy() {
    let node = SnubberNode::builder("horizon/async")
        .max_in_flight(1)
        .queue_capacity(1)
        .policy(FaultKind::BufferOverflow, trip_buffer_overflow())
        .build();
    let _g = node.enter(1, 1, || {}).expect("slot 1");

    let w = fake_waker(1);
    let mut cx = Context::from_waker(&w);
    let mut f1 = std::pin::pin!(node.enter_async(2, 2, || {}));
    assert!(f1.as_mut().poll(&mut cx).is_pending(), "waiter parked");

    let mut f2 = std::pin::pin!(node.enter_async(3, 3, || {}));
    match f2.as_mut().poll(&mut cx) {
        Poll::Ready(Err(EnterError::QueueFull)) => {}
        _ => panic!("expected QueueFull"),
    }

    let s = node.stats();
    assert_eq!(s.breaker_trips, 1, "a genuine refusal keeps the policy");
    assert_eq!(s.breaker_state, BreakerState::Open);
    assert_eq!(s.bulkhead_rejections, 1, "refusal books the shed column");
}

/// `queue_capacity(0)` means the ASYNC WAITER QUEUE IS DISABLED: nobody
/// may park, so the FIRST caller that finds the bulkhead full is refused
/// NOW. The old `max(1)` floor turned a zero-capacity queue into a
/// one-slot buffer — one knob, two laws. The sync gauge has its own knob
/// (`admission_horizon`), so the two ceilings never share a number by
/// accident.
#[test]
fn async_zero_capacity_refuses_immediately() {
    let node = SnubberNode::builder("horizon/async-zero")
        .max_in_flight(1)
        .queue_capacity(0)
        .policy(FaultKind::BufferOverflow, trip_buffer_overflow())
        .build();
    let _g = node.enter(1, 1, || {}).expect("slot 1");

    let w = fake_waker(1);
    let mut cx = Context::from_waker(&w);
    let mut f1 = std::pin::pin!(node.enter_async(2, 2, || {}));
    match f1.as_mut().poll(&mut cx) {
        Poll::Ready(Err(EnterError::QueueFull)) => {}
        _ => panic!("a disabled queue must refuse"),
    }
    assert_eq!(node.queue_depth(), 0, "nobody parked");

    let s = node.stats();
    assert_eq!(s.bulkhead_rejections, 1, "refusal books the shed column");
    assert_eq!(s.breaker_trips, 1, "a genuine refusal keeps the policy");
    assert_eq!(node.queue_capacity(), 0, "config value is not rewritten");
}

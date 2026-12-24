//! THE FAIRNESS LAW: a queued task keeps its place.
//!
//! The async admission queue used to wake ONE waiter on every settle and
//! call that a hint: the freed slot stayed visible to fresh arrivals, so
//! under load a NEW task could take the slot before the woken task was
//! polled. The woken task then re-parked (losing its place in the queue),
//! or — with the queue already full — was refused with `QueueFull` AFTER
//! it had already queued, and its `task_ttl` kept running across the
//! re-parks.
//!
//! The slot is now a RESERVATION: it moves WITH the waiter, the waiter
//! redeems it on its next poll, and a cancelled or refused waiter gives
//! it back. The queue is FIFO and the baton never stops.
//!
//! Every test below drives the futures BY HAND (no executor, no sleeps):
//! the whole law is decided between a `wake()` and the next `poll()`.

use core::task::{Context, Poll, Waker};
use snubber::{EnterError, SnubberNode};
use std::future::Future;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::task::Wake;

/// A waker that COUNTS the wakes: the test can prove that the node
/// actually handed the slot to the waiter it promised.
struct CountingWake(AtomicUsize);

impl CountingWake {
    fn new() -> (Arc<Self>, Waker) {
        let arc = Arc::new(Self(AtomicUsize::new(0)));
        let waker = Waker::from(arc.clone());
        (arc, waker)
    }

    fn count(&self) -> usize {
        self.0.load(Ordering::SeqCst)
    }
}

impl Wake for CountingWake {
    fn wake(self: Arc<Self>) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
    fn wake_by_ref(self: &Arc<Self>) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

/// The core law: the slot a waiter was woken for is ITS slot. A fresh
/// arrival in the window between the wake and the poll may not take it —
/// that window is exactly where the queue used to invert.
#[test]
fn a_granted_waiter_owns_the_slot_a_fresh_arrival_cannot_steal_it() {
    let node = SnubberNode::builder("fair/steal")
        .max_in_flight(1)
        .queue_capacity(4)
        .build();
    let guard = node.enter(1, 1, || {}).expect("slot 1");

    let (b_wakes, b_waker) = CountingWake::new();
    let mut cx_b = Context::from_waker(&b_waker);
    let mut b = std::pin::pin!(node.enter_async(2, 2, || {}));
    assert!(b.as_mut().poll(&mut cx_b).is_pending(), "B parks");
    assert_eq!(node.queue_depth(), 1, "B is in the queue");

    guard.commit();
    assert_eq!(b_wakes.count(), 1, "the settle handed the slot to B");
    assert_eq!(node.queue_depth(), 0, "B left the queue: it holds the slot");

    // The window that used to be stolen: between the wake and B's poll a
    // FRESH task arrives.
    let (c_wakes, c_waker) = CountingWake::new();
    let mut cx_c = Context::from_waker(&c_waker);
    let mut c = std::pin::pin!(node.enter_async(3, 3, || {}));
    assert!(
        c.as_mut().poll(&mut cx_c).is_pending(),
        "C may NOT take the reserved slot"
    );
    assert_eq!(node.queue_depth(), 1, "C parks behind the reservation");

    // B redeems its reservation.
    let admitted = match b.as_mut().poll(&mut cx_b) {
        Poll::Ready(Ok(guard)) => guard,
        Poll::Ready(Err(err)) => panic!("B must be admitted, got {err:?}"),
        Poll::Pending => panic!("B must be admitted, got Pending"),
    };
    assert_eq!(admitted.header().task_id, 2, "B keeps its place");
    admitted.commit();

    // The baton: B's settle hands the slot to C.
    assert_eq!(c_wakes.count(), 1, "C was woken with the slot");
    let admitted_c = match c.as_mut().poll(&mut cx_c) {
        Poll::Ready(Ok(guard)) => guard,
        Poll::Ready(Err(err)) => panic!("C must be admitted, got {err:?}"),
        Poll::Pending => panic!("C must be admitted, got Pending"),
    };
    assert_eq!(admitted_c.header().task_id, 3);
    admitted_c.commit();

    let stats = node.stats();
    assert_eq!(stats.total_started, 3, "every admission was counted once");
    assert_eq!(
        stats.admission_total(),
        stats.total_started + stats.shed_total(),
        "conservation law intact"
    );
}

/// The queue is FIFO and a queued task is NEVER refused with `QueueFull`
/// after it was woken. The old shape: the queue was already full when the
/// woken task re-parked, so it was refused — after it had queued, after it
/// had been woken, and while a FRESH task was holding the slot it was
/// promised.
#[test]
fn a_queued_waiter_is_never_refused_with_queue_full_after_a_wake() {
    let node = SnubberNode::builder("fair/queue-full")
        .max_in_flight(1)
        .queue_capacity(2)
        .build();
    let guard = node.enter(1, 1, || {}).expect("slot 1");

    // B and D fill the queue.
    let (b_wakes, b_waker) = CountingWake::new();
    let mut cx_b = Context::from_waker(&b_waker);
    let mut b = std::pin::pin!(node.enter_async(2, 2, || {}));
    assert!(b.as_mut().poll(&mut cx_b).is_pending(), "B parks");
    let (d_wakes, d_waker) = CountingWake::new();
    let mut cx_d = Context::from_waker(&d_waker);
    let mut d = std::pin::pin!(node.enter_async(3, 3, || {}));
    assert!(d.as_mut().poll(&mut cx_d).is_pending(), "D parks");
    assert_eq!(node.queue_depth(), 2, "the queue is full");

    // The settle hands the slot to B (the FRONT of the queue).
    guard.commit();
    assert_eq!(b_wakes.count(), 1, "B was woken with the slot");
    assert_eq!(d_wakes.count(), 0, "D is still waiting its turn");

    // A fresh task takes the free slot in the old model; in the new one
    // there is NO free slot: B holds the reservation.
    let (x_wakes, x_waker) = CountingWake::new();
    let mut cx_x = Context::from_waker(&x_waker);
    let mut x = std::pin::pin!(node.enter_async(4, 4, || {}));
    assert!(
        x.as_mut().poll(&mut cx_x).is_pending(),
        "X queues behind the reservation"
    );
    assert_eq!(node.queue_depth(), 2, "D and X wait, B holds the slot");

    // The queue is full: a LATE arrival is the one refused — not the task
    // that has been waiting since the first one.
    let mut late = std::pin::pin!(node.enter_async(5, 5, || {}));
    match late.as_mut().poll(&mut cx_x) {
        Poll::Ready(Err(EnterError::QueueFull)) => {}
        Poll::Ready(Err(err)) => {
            panic!("the late arrival must be refused with QueueFull, got {err:?}")
        }
        Poll::Ready(Ok(_)) => panic!("the late arrival must be refused"),
        Poll::Pending => panic!("the late arrival must be refused, got Pending"),
    }

    // B is admitted: it was first in line.
    let admitted = match b.as_mut().poll(&mut cx_b) {
        Poll::Ready(Ok(guard)) => guard,
        Poll::Ready(Err(err)) => panic!("B must be admitted, got {err:?}"),
        Poll::Pending => panic!("B must be admitted, got Pending"),
    };
    assert_eq!(admitted.header().task_id, 2, "B was first in line");
    admitted.commit();

    // D is next: the baton skips X and D? No — FIFO: D was queued before
    // X, so D is next.
    assert_eq!(d_wakes.count(), 1, "D is next in line");
    assert_eq!(x_wakes.count(), 0, "X waits its turn");
    let admitted_d = match d.as_mut().poll(&mut cx_d) {
        Poll::Ready(Ok(guard)) => guard,
        Poll::Ready(Err(err)) => panic!("D must be admitted, got {err:?}"),
        Poll::Pending => panic!("D must be admitted, got Pending"),
    };
    assert_eq!(admitted_d.header().task_id, 3);
    admitted_d.commit();

    assert_eq!(x_wakes.count(), 1, "X is last in line");
}

/// A CANCELLED waiter gives the reservation back: the slot never leaks
/// and the baton passes to the next waiter.
#[test]
fn a_cancelled_grant_returns_the_slot_and_hands_the_baton_on() {
    let node = SnubberNode::builder("fair/cancel")
        .max_in_flight(1)
        .queue_capacity(4)
        .build();
    let guard = node.enter(1, 1, || {}).expect("slot 1");

    let (b_wakes, b_waker) = CountingWake::new();
    let mut cx_b = Context::from_waker(&b_waker);
    let mut b = Box::pin(node.enter_async(2, 2, || {}));
    assert!(b.as_mut().poll(&mut cx_b).is_pending(), "B parks");
    let (c_wakes, c_waker) = CountingWake::new();
    let mut cx_c = Context::from_waker(&c_waker);
    let mut c = std::pin::pin!(node.enter_async(3, 3, || {}));
    assert!(c.as_mut().poll(&mut cx_c).is_pending(), "C parks");

    guard.commit();
    assert_eq!(b_wakes.count(), 1, "B holds the reservation");
    assert_eq!(c_wakes.count(), 0, "C still waits");

    // B is cancelled before it polls: the slot must come back.
    drop(b);
    assert_eq!(c_wakes.count(), 1, "the baton passed to C");
    assert!(
        !node.bulkhead_has_room(),
        "C holds the reservation now: the slot did not leak"
    );
    assert_eq!(node.queue_depth(), 0, "C left the queue");

    let admitted = match c.as_mut().poll(&mut cx_c) {
        Poll::Ready(Ok(guard)) => guard,
        Poll::Ready(Err(err)) => panic!("C must be admitted, got {err:?}"),
        Poll::Pending => panic!("C must be admitted, got Pending"),
    };
    assert_eq!(admitted.header().task_id, 3);
    admitted.commit();

    assert!(
        node.bulkhead_has_room(),
        "the slot came home with the last settle"
    );
}

/// `queue_capacity(0)` means the ASYNC QUEUE IS DISABLED: nobody may
/// park, so a caller that finds the bulkhead full is refused NOW. The old
/// `max(1)` floor turned a zero-capacity queue into a one-slot buffer —
/// one knob, two laws.
#[test]
fn a_zero_queue_capacity_refuses_immediately_without_parking() {
    let node = SnubberNode::builder("fair/zero-queue")
        .max_in_flight(1)
        .queue_capacity(0)
        .build();
    let _guard = node.enter(1, 1, || {}).expect("slot 1");

    let (_wakes, waker) = CountingWake::new();
    let mut cx = Context::from_waker(&waker);
    let mut f = std::pin::pin!(node.enter_async(2, 2, || {}));
    match f.as_mut().poll(&mut cx) {
        Poll::Ready(Err(EnterError::QueueFull)) => {}
        Poll::Ready(Err(err)) => panic!("a disabled queue must refuse, got {err:?}"),
        Poll::Ready(Ok(_)) => panic!("a disabled queue must refuse"),
        Poll::Pending => panic!("a disabled queue must refuse, got Pending"),
    }
    assert_eq!(node.queue_depth(), 0, "nobody parked");
    assert_eq!(
        node.stats().bulkhead_rejections,
        1,
        "a genuine refusal books the shed column"
    );
}

/// The SYNC admission horizon is its OWN knob now. `queue_capacity(0)`
/// disables it (no gauge, no spam); `admission_horizon(n)` arms it
/// explicitly, and the gauge stays telemetry-only — the admission still
/// proceeds and no policy action runs.
#[test]
fn the_admission_horizon_is_its_own_knob() {
    use snubber::FaultKind;

    // No explicit horizon + a zero-capacity queue = NO gauge: the old
    // "fires on every admission" reading is gone.
    let quiet = SnubberNode::builder("fair/horizon-off")
        .max_in_flight(4)
        .queue_capacity(0)
        .build();
    assert_eq!(quiet.admission_horizon(), 0, "the gauge is disabled");
    let g = quiet.enter(1, 1, || {}).expect("admitted");
    g.commit();
    assert_eq!(
        quiet.stats().reported[FaultKind::BufferOverflow.index()],
        0,
        "a disabled gauge books nothing"
    );

    // An explicit horizon arms the gauge — and only the gauge.
    let armed = SnubberNode::builder("fair/horizon-on")
        .max_in_flight(4)
        .queue_capacity(0)
        .admission_horizon(2)
        .build();
    assert_eq!(armed.admission_horizon(), 2);
    let first = armed.enter(1, 1, || {}).expect("admitted");
    let second = armed.enter(2, 2, || {}).expect("admitted");
    let third = armed
        .enter(3, 3, || {})
        .expect("the horizon is a gauge, not a refusal");
    assert_eq!(
        armed.stats().reported[FaultKind::BufferOverflow.index()],
        1,
        "the gauge fires once, at the horizon"
    );
    assert_eq!(
        armed.stats().bulkhead_rejections,
        0,
        "the gauge refuses nobody"
    );
    first.commit();
    second.commit();
    third.commit();
}

/// The FIFO law, stated plainly: the queue is served in the order the
/// tasks arrived.
#[test]
fn the_waiter_queue_is_served_in_order() {
    let node = SnubberNode::builder("fair/fifo")
        .max_in_flight(1)
        .queue_capacity(4)
        .build();
    let guard = node.enter(1, 1, || {}).expect("slot 1");

    let (b_wakes, b_waker) = CountingWake::new();
    let mut cx_b = Context::from_waker(&b_waker);
    let mut b = std::pin::pin!(node.enter_async(2, 2, || {}));
    assert!(b.as_mut().poll(&mut cx_b).is_pending());
    let (c_wakes, c_waker) = CountingWake::new();
    let mut cx_c = Context::from_waker(&c_waker);
    let mut c = std::pin::pin!(node.enter_async(3, 3, || {}));
    assert!(c.as_mut().poll(&mut cx_c).is_pending());

    guard.commit();
    assert_eq!(b_wakes.count(), 1, "the first in line is served first");
    assert_eq!(c_wakes.count(), 0, "the second waits");
    let admitted = match b.as_mut().poll(&mut cx_b) {
        Poll::Ready(Ok(guard)) => guard,
        Poll::Ready(Err(err)) => panic!("B must be admitted, got {err:?}"),
        Poll::Pending => panic!("B must be admitted, got Pending"),
    };
    assert_eq!(admitted.header().task_id, 2);
    admitted.commit();

    assert_eq!(c_wakes.count(), 1, "now the second is served");
    let admitted_c = match c.as_mut().poll(&mut cx_c) {
        Poll::Ready(Ok(guard)) => guard,
        Poll::Ready(Err(err)) => panic!("C must be admitted, got {err:?}"),
        Poll::Pending => panic!("C must be admitted, got Pending"),
    };
    assert_eq!(admitted_c.header().task_id, 3);
    admitted_c.commit();
}

/// The ABORT settle path hands the permit over, exactly like the commit
/// path. A settle that only WOKE the waiter (a hint) would let a fresh
/// arrival take the freed slot before the woken task was polled — the
/// inversion this whole file exists to prevent.
#[test]
fn an_abort_settles_into_a_reservation_not_a_hint() {
    let node = SnubberNode::builder("fair/abort")
        .max_in_flight(1)
        .queue_capacity(4)
        .build();
    let guard = node.enter(1, 1, || {}).expect("slot 1");

    let (b_wakes, b_waker) = CountingWake::new();
    let mut cx_b = Context::from_waker(&b_waker);
    let mut b = std::pin::pin!(node.enter_async(2, 2, || {}));
    assert!(b.as_mut().poll(&mut cx_b).is_pending(), "B parks");

    guard.abort("planned");
    assert_eq!(b_wakes.count(), 1, "the abort handed the slot to B");
    assert_eq!(node.queue_depth(), 0, "B left the queue: it holds the slot");

    // The stolen window: a fresh arrival may NOT take the reserved slot.
    let (c_wakes, c_waker) = CountingWake::new();
    let mut cx_c = Context::from_waker(&c_waker);
    let mut c = std::pin::pin!(node.enter_async(3, 3, || {}));
    assert!(
        c.as_mut().poll(&mut cx_c).is_pending(),
        "C may NOT take the reserved slot"
    );

    let admitted = match b.as_mut().poll(&mut cx_b) {
        Poll::Ready(Ok(guard)) => guard,
        Poll::Ready(Err(err)) => panic!("B must be admitted, got {err:?}"),
        Poll::Pending => panic!("B must be admitted, got Pending"),
    };
    assert_eq!(admitted.header().task_id, 2, "B keeps its place");
    admitted.commit();

    // The baton: B's settle hands the slot to C.
    assert_eq!(c_wakes.count(), 1, "C was woken with the slot");
    let admitted_c = match c.as_mut().poll(&mut cx_c) {
        Poll::Ready(Ok(guard)) => guard,
        Poll::Ready(Err(err)) => panic!("C must be admitted, got {err:?}"),
        Poll::Pending => panic!("C must be admitted, got Pending"),
    };
    assert_eq!(admitted_c.header().task_id, 3);
    admitted_c.commit();

    assert!(
        node.bulkhead_has_room(),
        "the slot came home with the last settle"
    );
}

/// A GRANTED waiter that is REFUSED at poll time gives the reservation
/// BACK, and the baton passes to the next waiter.
///
/// The refusal paths (breaker open, memory pressure, an expired lease)
/// all resolve to a terminal `Ready(Err(..))` WITHOUT touching the
/// reservation -- so the future's own teardown returns the permit. If a
/// refusal path ever consumed the reservation first, the slot would
/// LEAK: the bulkhead would stay full forever with nobody holding it.
/// The window between the wake and the poll is exactly where that bug
/// would live, so the test drives it.
#[test]
fn a_granted_waiter_refused_by_the_breaker_gives_the_slot_back() {
    use snubber::FaultKind;

    let node = SnubberNode::builder("fair/breaker")
        .max_in_flight(1)
        .queue_capacity(4)
        .build();
    let guard = node.enter(1, 1, || {}).expect("slot 1");

    let (b_wakes, b_waker) = CountingWake::new();
    let mut cx_b = Context::from_waker(&b_waker);
    let mut b = std::pin::pin!(node.enter_async(2, 2, || {}));
    assert!(b.as_mut().poll(&mut cx_b).is_pending(), "B parks");

    let (c_wakes, c_waker) = CountingWake::new();
    let mut cx_c = Context::from_waker(&c_waker);
    let mut c = std::pin::pin!(node.enter_async(3, 3, || {}));
    assert!(c.as_mut().poll(&mut cx_c).is_pending(), "C parks");

    guard.commit();
    assert_eq!(b_wakes.count(), 1, "B holds the reservation");

    // Between the wake and B's poll the breaker OPENS.
    node.report(FaultKind::Panic, 0, 0);

    match b.as_mut().poll(&mut cx_b) {
        Poll::Ready(Err(EnterError::BreakerOpen)) => {}
        Poll::Ready(Err(err)) => panic!("B must be refused with BreakerOpen, got {err:?}"),
        Poll::Ready(Ok(_)) => panic!("B must not be admitted while the breaker is open"),
        Poll::Pending => panic!("B holds the reservation: it must not re-park"),
    }

    // The refused reservation came back -- and the baton passed to C.
    assert_eq!(c_wakes.count(), 1, "the baton passed to C");
    assert!(
        !node.bulkhead_has_room(),
        "the slot is RESERVED for C now: a returned permit is not a lost one"
    );

    // C is refused too, and its permit comes home for good.
    match c.as_mut().poll(&mut cx_c) {
        Poll::Ready(Err(EnterError::BreakerOpen)) => {}
        Poll::Ready(Err(err)) => panic!("C must be refused with BreakerOpen, got {err:?}"),
        Poll::Ready(Ok(_)) => panic!("C must not be admitted while the breaker is open"),
        Poll::Pending => panic!("C must not re-park"),
    }
    assert!(
        node.bulkhead_has_room(),
        "the slot came home: no reservation leaked"
    );
}

/// The same window, the other refusal: MEMORY PRESSURE arrives after the
/// wake. The refusal happens before the node lock is even taken, so the
/// reservation must survive it untouched and be returned afterwards.
#[test]
fn a_granted_waiter_refused_by_memory_pressure_gives_the_slot_back() {
    let node = SnubberNode::builder("fair/memory")
        .max_in_flight(1)
        .queue_capacity(4)
        .memory_limits(8, 64)
        .build();
    let guard = node.enter(1, 1, || {}).expect("slot 1");

    let (b_wakes, b_waker) = CountingWake::new();
    let mut cx_b = Context::from_waker(&b_waker);
    let mut b = std::pin::pin!(node.enter_async(2, 2, || {}));
    assert!(b.as_mut().poll(&mut cx_b).is_pending(), "B parks");

    let (c_wakes, c_waker) = CountingWake::new();
    let mut cx_c = Context::from_waker(&c_waker);
    let mut c = std::pin::pin!(node.enter_async(3, 3, || {}));
    assert!(c.as_mut().poll(&mut cx_c).is_pending(), "C parks");

    guard.commit();
    assert_eq!(b_wakes.count(), 1, "B holds the reservation");

    // Pressure arrives between the wake and the poll.
    node.note_memory_kb(128);
    assert!(
        node.stats().memory_pressure,
        "128 KiB over the 64 KiB hard limit"
    );

    match b.as_mut().poll(&mut cx_b) {
        Poll::Ready(Err(EnterError::MemoryPressure)) => {}
        Poll::Ready(Err(err)) => panic!("B must be refused with MemoryPressure, got {err:?}"),
        Poll::Ready(Ok(_)) => panic!("a draining node must admit nothing"),
        Poll::Pending => panic!("B holds the reservation: it must not re-park"),
    }

    assert_eq!(c_wakes.count(), 1, "the baton passed to C");
    assert!(
        !node.bulkhead_has_room(),
        "the slot is RESERVED for C now: a returned permit is not a lost one"
    );

    match c.as_mut().poll(&mut cx_c) {
        Poll::Ready(Err(EnterError::MemoryPressure)) => {}
        Poll::Ready(Err(err)) => panic!("C must be refused with MemoryPressure, got {err:?}"),
        Poll::Ready(Ok(_)) => panic!("a draining node must admit nothing"),
        Poll::Pending => panic!("C must not re-park"),
    }
    assert!(
        node.bulkhead_has_room(),
        "the slot came home: no reservation leaked"
    );
}

/// And the third refusal: the LEASE expires while the granted waiter is
/// waiting for its turn. The TTL clock started at the FIRST park, so a
/// waiter that waited too long is refused -- and its reservation must
/// still come back.
#[test]
fn a_granted_waiter_whose_lease_expired_gives_the_slot_back() {
    let node = SnubberNode::builder("fair/ttl")
        .max_in_flight(1)
        .queue_capacity(4)
        .task_ttl(core::time::Duration::from_millis(1))
        .build();
    let guard = node.enter(1, 1, || {}).expect("slot 1");

    let (b_wakes, b_waker) = CountingWake::new();
    let mut cx_b = Context::from_waker(&b_waker);
    let mut b = std::pin::pin!(node.enter_async(2, 2, || {}));
    assert!(b.as_mut().poll(&mut cx_b).is_pending(), "B parks");

    let (c_wakes, c_waker) = CountingWake::new();
    let mut cx_c = Context::from_waker(&c_waker);
    let mut c = std::pin::pin!(node.enter_async(3, 3, || {}));
    assert!(c.as_mut().poll(&mut cx_c).is_pending(), "C parks");

    guard.commit();
    assert_eq!(b_wakes.count(), 1, "B holds the reservation");

    // The lease expires while B waits for its turn.
    std::thread::sleep(core::time::Duration::from_millis(30));

    match b.as_mut().poll(&mut cx_b) {
        Poll::Ready(Err(EnterError::QueueTtlExpired)) => {}
        Poll::Ready(Err(err)) => panic!("B must be refused with QueueTtlExpired, got {err:?}"),
        Poll::Ready(Ok(_)) => panic!("an expired lease must not admit"),
        Poll::Pending => panic!("B holds the reservation: it must not re-park"),
    }

    assert_eq!(c_wakes.count(), 1, "the baton passed to C");
    assert!(
        !node.bulkhead_has_room(),
        "the slot is RESERVED for C now: a returned permit is not a lost one"
    );

    match c.as_mut().poll(&mut cx_c) {
        Poll::Ready(Err(EnterError::QueueTtlExpired)) => {}
        Poll::Ready(Err(err)) => panic!("C must be refused with QueueTtlExpired, got {err:?}"),
        Poll::Ready(Ok(_)) => panic!("an expired lease must not admit"),
        Poll::Pending => panic!("C must not re-park"),
    }
    assert!(
        node.bulkhead_has_room(),
        "the slot came home: no reservation leaked"
    );
}

/// THE BARGE WINDOW (F44): a fresh arrival may not take the slot that
/// belongs to a task that is ALREADY QUEUED.
///
/// The window: the settle releases the slot outside the mutex and only
/// then hands it over. Before F44 the count dropped to zero in between,
/// and a fresh arrival that claimed the slot in that window took the
/// place of the queued waiter -- the FIFO law broken in the one place
/// the reservation could not cover it.
///
/// The fix: the waiter count rides in the SAME word as the slot count, so
/// the settle TRANSFERS the slot (the count never drops) whenever a
/// waiter is queued. The bulkhead stays FULL for the whole hand-off and
/// the ceiling alone refuses the newcomer.
///
/// The racer hammers the node while the holder settles. It must NEVER be
/// admitted while the waiter is queued.
#[test]
fn a_fresh_arrival_cannot_barge_in_front_of_a_queued_waiter() {
    use std::sync::atomic::AtomicBool;

    // Miri interprets every thread on one host core: the rounds and the
    // attempt floor are scaled there (the law: scale, never ignore), and
    // the wall-clock deadlines below are the only bound.
    const ROUNDS: usize = if cfg!(miri) { 4 } else { 40 };
    const ATTEMPTS: usize = if cfg!(miri) { 4 } else { 20 };
    for round in 0..ROUNDS {
        let node = SnubberNode::builder("fair/barge")
            .max_in_flight(1)
            .queue_capacity(4)
            .build();
        let holder = node.enter(1, 1, || {}).expect("slot 1");

        // B parks: it is announced and queued.
        let (b_wakes, b_waker) = CountingWake::new();
        let mut cx_b = Context::from_waker(&b_waker);
        let mut b = std::pin::pin!(node.enter_async(2, 2, || {}));
        assert!(b.as_mut().poll(&mut cx_b).is_pending(), "B parks");
        assert_eq!(node.queue_depth(), 1, "B is in the queue");

        // The racer: a fresh arrival that tries to take the slot while
        // the settle hands it over.
        let attempts = Arc::new(AtomicUsize::new(0));
        let admitted = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let racer = {
            let node = node.clone();
            let attempts = Arc::clone(&attempts);
            let admitted = Arc::clone(&admitted);
            let stop = Arc::clone(&stop);
            std::thread::spawn(move || {
                while !stop.load(Ordering::SeqCst) {
                    attempts.fetch_add(1, Ordering::SeqCst);
                    if let Ok(guard) = node.enter_auto(|| {}) {
                        admitted.fetch_add(1, Ordering::SeqCst);
                        guard.commit();
                    }
                }
            })
        };

        // Before the settle the bulkhead is full: the racer is refused
        // every time.
        let before = attempts.load(Ordering::SeqCst);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while attempts.load(Ordering::SeqCst) < before + ATTEMPTS {
            assert!(
                std::time::Instant::now() < deadline,
                "round {round}: the racer never ran"
            );
            std::thread::yield_now();
        }
        assert_eq!(
            admitted.load(Ordering::SeqCst),
            0,
            "round {round}: no room before the settle"
        );

        // The settle: the slot is TRANSFERRED to B, never released into
        // the open. The bulkhead stays full for the whole hand-off.
        holder.commit();
        assert_eq!(b_wakes.count(), 1, "the settle handed the slot to B");

        // The racer keeps hammering: it must NOT be admitted -- the slot
        // belongs to the queued waiter.
        let after = attempts.load(Ordering::SeqCst);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while attempts.load(Ordering::SeqCst) < after + ATTEMPTS {
            assert!(
                std::time::Instant::now() < deadline,
                "round {round}: the racer stopped running"
            );
            std::thread::yield_now();
        }
        assert_eq!(
            admitted.load(Ordering::SeqCst),
            0,
            "round {round}: a fresh arrival took the slot of a QUEUED waiter -- the \
             FIFO law is broken"
        );
        assert_eq!(node.in_flight(), 1, "the transferred slot is still counted");
        assert!(!node.bulkhead_has_room(), "the bulkhead stayed full");

        // B redeems the slot; only then may a fresh arrival in.
        stop.store(true, Ordering::SeqCst);
        racer.join().expect("racer");
        let guard = match b.as_mut().poll(&mut cx_b) {
            Poll::Ready(Ok(guard)) => guard,
            Poll::Ready(Err(err)) => panic!("B must be admitted, got {err:?}"),
            Poll::Pending => panic!("B must be admitted, got Pending"),
        };
        assert_eq!(guard.header().task_id, 2, "B keeps its place");
        guard.commit();
        assert!(
            node.bulkhead_has_room(),
            "the slot came home with the last settle"
        );
    }
}

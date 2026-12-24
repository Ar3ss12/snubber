//! THE TICKET QUEUE: a parked ticket keeps its place.
//!
//! The parking twin of the sync ticket (`node.admit_slot_async()`): when
//! the bulkhead is full the ticket waits in the node queue -- its waker,
//! 0 % CPU -- and is woken when a slot comes home.
//!
//! The hand-off is a RESERVATION: the slot travels WITH the waiter, so a
//! fresh arrival cannot barge in front of a ticket that already queued.
//! A cancelled ticket gives the permit BACK and the baton passes to the
//! next waiter: the queue never stops.
//!
//! The ticket carries NO rollback: the queue's hand-off is guard-shaped,
//! but a hand-off only moves a SLOT -- the four exits (commit / fail /
//! cancel / the declared bare Drop) stay the ticket's.
//!
//! Every test drives the future BY HAND (no executor, no sleeps): the
//! whole law is decided between a `wake()` and the next `poll()`.

use core::task::{Context, Poll, Waker};
use snubber::{EnterError, OverflowPolicy, SlotPermit, SnubberNode};
use std::future::Future;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::task::Wake;

/// A waker that COUNTS the wakes: the test can prove that the node
/// actually handed the slot to the ticket it promised.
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

/// The core law: the slot a parked ticket was woken for is ITS slot.
#[test]
fn a_parked_ticket_is_handed_the_slot_when_the_holder_commits() {
    let node = SnubberNode::builder("ticket/queue")
        .max_in_flight(1)
        .queue_capacity(4)
        .build();
    let holder = node.admit_slot().expect("the first slot");

    let (wakes, waker) = CountingWake::new();
    let mut cx = Context::from_waker(&waker);
    let mut parked = std::pin::pin!(node.admit_slot_async());
    assert!(
        parked.as_mut().poll(&mut cx).is_pending(),
        "the ticket parks"
    );
    assert_eq!(node.queue_depth(), 1, "the ticket is in the queue");
    assert_eq!(
        node.slot_started(),
        1,
        "a parked ticket is NOT an admission yet (the holder is the only one)"
    );

    holder.commit();
    assert_eq!(wakes.count(), 1, "the settle handed the slot to the ticket");
    assert_eq!(
        node.queue_depth(),
        0,
        "the ticket left the queue: it holds the slot"
    );

    let ticket = match parked.as_mut().poll(&mut cx) {
        Poll::Ready(Ok(ticket)) => ticket,
        Poll::Ready(Err(err)) => panic!("the ticket must be admitted, got {err:?}"),
        Poll::Pending => panic!("the ticket must be admitted, got Pending"),
    };
    assert_eq!(node.slot_started(), 2, "the admission is booked once");
    assert_eq!(node.in_flight(), 1, "the ticket holds the slot");
    ticket.commit();
    assert_eq!(node.in_flight(), 0, "the slot came home");
    assert_eq!(
        node.slot_committed(),
        2,
        "the holder and the ticket committed"
    );
}

/// The window that used to be stolen: between the wake and the poll a
/// FRESH ticket arrives. It may NOT take the reserved slot.
#[test]
fn a_fresh_ticket_cannot_steal_the_reserved_slot() {
    let node = SnubberNode::builder("ticket/queue")
        .max_in_flight(1)
        .queue_capacity(4)
        .build();
    let holder = node.admit_slot().expect("the first slot");

    let (a_wakes, a_waker) = CountingWake::new();
    let mut cx_a = Context::from_waker(&a_waker);
    let mut a = std::pin::pin!(node.admit_slot_async());
    assert!(a.as_mut().poll(&mut cx_a).is_pending(), "A parks");

    holder.commit();
    assert_eq!(a_wakes.count(), 1, "A owns the slot");

    let (b_wakes, b_waker) = CountingWake::new();
    let mut cx_b = Context::from_waker(&b_waker);
    let mut b = std::pin::pin!(node.admit_slot_async());
    assert!(
        b.as_mut().poll(&mut cx_b).is_pending(),
        "B may NOT take the reserved slot"
    );
    assert_eq!(node.queue_depth(), 1, "B parks behind the reservation");
    assert_eq!(b_wakes.count(), 0, "B was not woken: it has no slot");

    let ticket = match a.as_mut().poll(&mut cx_a) {
        Poll::Ready(Ok(ticket)) => ticket,
        Poll::Ready(Err(err)) => panic!("A must be admitted, got {err:?}"),
        Poll::Pending => panic!("A must be admitted, got Pending"),
    };
    assert_eq!(
        node.in_flight(),
        1,
        "one slot, two tickets: the count is exact"
    );
    // A's settle hands its slot to the queued B: the count never dips.
    ticket.commit();
    assert_eq!(b_wakes.count(), 1, "B owns the slot A gave back");
    assert_eq!(node.in_flight(), 1, "the slot travelled with the waiter");
    let ticket = match b.as_mut().poll(&mut cx_b) {
        Poll::Ready(Ok(ticket)) => ticket,
        Poll::Ready(Err(err)) => panic!("B must be admitted, got {err:?}"),
        Poll::Pending => panic!("B must be admitted, got Pending"),
    };
    ticket.commit();
    assert_eq!(node.in_flight(), 0, "the slot came home");
}

/// A cancelled ticket gives the permit BACK: a dropped task must not hold
/// a slot hostage.
#[test]
fn a_cancelled_parked_ticket_gives_the_slot_back() {
    let node = SnubberNode::builder("ticket/queue")
        .max_in_flight(1)
        .queue_capacity(4)
        .build();
    let holder = node.admit_slot().expect("the first slot");

    let (wakes, waker) = CountingWake::new();
    let mut cx = Context::from_waker(&waker);
    let mut parked = Box::pin(node.admit_slot_async());
    assert!(
        parked.as_mut().poll(&mut cx).is_pending(),
        "the ticket parks"
    );

    drop(parked);
    assert_eq!(wakes.count(), 0, "the cancelled ticket was not woken");
    assert_eq!(node.queue_depth(), 0, "the cancelled ticket left the queue");
    assert_eq!(node.in_flight(), 1, "the holder still holds the slot");

    holder.commit();
    assert_eq!(node.in_flight(), 0, "the slot came home: no hostage");
    assert_eq!(node.slot_started(), 1, "only the holder was an admission");
    assert_eq!(node.slot_committed(), 1);
}

/// The baton never stops: a cancelled GRANTED ticket hands its reserved
/// slot to the next waiter.
#[test]
fn a_cancelled_granted_ticket_hands_the_slot_to_the_next_waiter() {
    let node = SnubberNode::builder("ticket/queue")
        .max_in_flight(1)
        .queue_capacity(4)
        .build();
    let holder = node.admit_slot().expect("the first slot");

    let (a_wakes, a_waker) = CountingWake::new();
    let mut cx_a = Context::from_waker(&a_waker);
    let mut a = Box::pin(node.admit_slot_async());
    assert!(a.as_mut().poll(&mut cx_a).is_pending(), "A parks");

    let (b_wakes, b_waker) = CountingWake::new();
    let mut cx_b = Context::from_waker(&b_waker);
    let mut b = std::pin::pin!(node.admit_slot_async());
    assert!(b.as_mut().poll(&mut cx_b).is_pending(), "B parks behind A");
    assert_eq!(node.queue_depth(), 2);

    holder.commit();
    assert_eq!(a_wakes.count(), 1, "A owns the slot");

    // A dies before it redeems: the permit goes back to the queue.
    drop(a);
    assert_eq!(b_wakes.count(), 1, "the baton passed to B");
    assert_eq!(
        node.in_flight(),
        1,
        "the slot is still counted (a transfer)"
    );

    let ticket = match b.as_mut().poll(&mut cx_b) {
        Poll::Ready(Ok(ticket)) => ticket,
        Poll::Ready(Err(err)) => panic!("B must be admitted, got {err:?}"),
        Poll::Pending => panic!("B must be admitted, got Pending"),
    };
    assert_eq!(node.in_flight(), 1, "B holds the slot");
    ticket.commit();
    assert_eq!(node.in_flight(), 0, "the slot came home");
    assert_eq!(node.slot_committed(), 2, "the holder and B committed");
}

/// A full QUEUE refuses: the ticket never parks behind a full queue.
#[test]
fn a_full_queue_refuses_the_ticket_with_queue_full() {
    let node = SnubberNode::builder("ticket/queue")
        .max_in_flight(1)
        .queue_capacity(1)
        .build();
    let holder = node.admit_slot().expect("the first slot");

    let (a_wakes, waker_a) = CountingWake::new();
    let mut cx_a = Context::from_waker(&waker_a);
    let mut a = std::pin::pin!(node.admit_slot_async());
    assert!(a.as_mut().poll(&mut cx_a).is_pending(), "A parks");

    let (_b, waker_b) = CountingWake::new();
    let mut cx_b = Context::from_waker(&waker_b);
    let mut b = std::pin::pin!(node.admit_slot_async());
    match b.as_mut().poll(&mut cx_b) {
        Poll::Ready(Err(EnterError::QueueFull)) => {}
        Poll::Ready(Err(err)) => panic!("the queue is full: expected QueueFull, got {err:?}"),
        Poll::Ready(Ok(_)) => panic!("a full queue must not admit"),
        Poll::Pending => panic!("a full queue must refuse, not park"),
    }
    assert_eq!(node.queue_depth(), 1, "only A is in the queue");
    holder.commit();
    assert_eq!(node.in_flight(), 1, "the slot is A's reservation now");
    assert_eq!(a_wakes.count(), 1, "A owns the slot the holder gave back");
}

/// A DISABLED queue (capacity 0) refuses fast: nobody may park.
#[test]
fn a_disabled_queue_refuses_the_ticket_fast() {
    let node = SnubberNode::builder("ticket/queue")
        .max_in_flight(1)
        .queue_capacity(0)
        .build();
    let holder = node.admit_slot().expect("the first slot");

    let (_c, waker) = CountingWake::new();
    let mut cx = Context::from_waker(&waker);
    let mut parked = std::pin::pin!(node.admit_slot_async());
    match parked.as_mut().poll(&mut cx) {
        Poll::Ready(Err(EnterError::QueueFull)) => {}
        Poll::Ready(Err(err)) => panic!("the queue is disabled: expected QueueFull, got {err:?}"),
        Poll::Ready(Ok(_)) => panic!("a disabled queue must not admit"),
        Poll::Pending => panic!("a disabled queue must refuse, not park"),
    }
    assert_eq!(node.queue_depth(), 0, "nobody parked");
    assert_eq!(node.slot_started(), 1, "a refusal is NOT an admission");
    holder.commit();
    assert_eq!(node.in_flight(), 0, "the holder gave its slot back");
}

/// The eviction is honest: the oldest waiter is WOKEN, and its next poll
/// resolves to QueueFull instead of hanging as a zombie.
#[test]
fn the_evicted_ticket_resolves_with_queue_full() {
    let node = SnubberNode::builder("ticket/queue")
        .max_in_flight(1)
        .queue_capacity(1)
        .overflow(OverflowPolicy::EvictOldest)
        .build();
    let holder = node.admit_slot().expect("the first slot");

    let (a_wakes, a_waker) = CountingWake::new();
    let mut cx_a = Context::from_waker(&a_waker);
    let mut a = std::pin::pin!(node.admit_slot_async());
    assert!(a.as_mut().poll(&mut cx_a).is_pending(), "A parks");

    let (b_wakes, b_waker) = CountingWake::new();
    let mut cx_b = Context::from_waker(&b_waker);
    let mut b = std::pin::pin!(node.admit_slot_async());
    assert!(
        b.as_mut().poll(&mut cx_b).is_pending(),
        "B parks and evicts A"
    );
    holder.commit();
    assert_eq!(
        a_wakes.count(),
        1,
        "the evicted waiter is woken, not left hanging"
    );

    match a.as_mut().poll(&mut cx_a) {
        Poll::Ready(Err(EnterError::QueueFull)) => {}
        Poll::Ready(Err(err)) => panic!("an evicted ticket is refused, got {err:?}"),
        Poll::Ready(Ok(_)) => panic!("an evicted ticket must not be admitted"),
        Poll::Pending => panic!("an evicted ticket must resolve, not re-park"),
    }
    assert_eq!(b_wakes.count(), 1, "B owns the slot: A was evicted");
    let ticket = match b.as_mut().poll(&mut cx_b) {
        Poll::Ready(Ok(ticket)) => ticket,
        Poll::Ready(Err(err)) => panic!("B must be admitted, got {err:?}"),
        Poll::Pending => panic!("B must be admitted, got Pending"),
    };
    ticket.commit();
    assert_eq!(node.in_flight(), 0, "the slot came home");
}

/// The queue's TTL is the queue's TTL: a ticket that outlived its lease
/// is refused, and the refusal is NOT an admission.
#[test]
fn a_ticket_that_outlived_its_lease_is_refused() {
    let node = SnubberNode::builder("ticket/queue")
        .max_in_flight(1)
        .queue_capacity(4)
        .task_ttl_ms(20)
        .build();
    let holder = node.admit_slot().expect("the first slot");

    let (_c, waker) = CountingWake::new();
    let mut cx = Context::from_waker(&waker);
    let mut parked = std::pin::pin!(node.admit_slot_async());
    assert!(
        parked.as_mut().poll(&mut cx).is_pending(),
        "the ticket parks"
    );

    std::thread::sleep(core::time::Duration::from_millis(40));
    match parked.as_mut().poll(&mut cx) {
        Poll::Ready(Err(EnterError::QueueTtlExpired)) => {}
        Poll::Ready(Err(err)) => panic!("an expired lease is refused, got {err:?}"),
        Poll::Ready(Ok(_)) => panic!("an expired lease must not admit"),
        Poll::Pending => panic!("an expired lease must not re-park"),
    }
    assert_eq!(node.slot_started(), 1, "only the holder was an admission");
    holder.commit();
}

/// The ticket's ledger stays honest through the queue: a parked ticket is
/// not an admission, and the equation holds when it finally arrives.
#[test]
fn the_ticket_equation_holds_through_the_queue() {
    let node = SnubberNode::builder("ticket/queue")
        .max_in_flight(1)
        .queue_capacity(4)
        .benign_exits(snubber::BenignExits::ClientSide)
        .build();
    let holder = node.admit_slot().expect("the first slot");

    let (_c, waker) = CountingWake::new();
    let mut cx = Context::from_waker(&waker);
    let mut parked = std::pin::pin!(node.admit_slot_async());
    assert!(
        parked.as_mut().poll(&mut cx).is_pending(),
        "the ticket parks"
    );
    assert_eq!(node.slot_live(), 1, "the holder is the only live ticket");

    holder.commit();
    let ticket: SlotPermit = match parked.as_mut().poll(&mut cx) {
        Poll::Ready(Ok(ticket)) => ticket,
        Poll::Ready(Err(err)) => panic!("the ticket must be admitted, got {err:?}"),
        Poll::Pending => panic!("the ticket must be admitted, got Pending"),
    };
    ticket.cancel();
    assert_eq!(node.slot_started(), 2);
    assert_eq!(node.slot_committed(), 1);
    assert_eq!(node.slot_benign_releases(), 1);
    assert_eq!(node.slot_failed(), 0);
    assert_eq!(node.slot_live(), 0);
    assert_eq!(
        node.slot_started(),
        node.slot_committed() + node.slot_failed() + node.slot_benign_releases() + node.slot_live(),
        "the ticket's equation"
    );
}

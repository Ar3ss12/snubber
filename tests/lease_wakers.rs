//! The waker queue under a CLONED lease receiver.
//!
//! The receiver is Clone: K parallel reapers (and one spare clone for a
//! dead reaper) are supported. The mailbox must therefore hand ONE event
//! to ONE waiter -- and a cancelled wait must not strand the event, nor
//! steal it from the waiter that is still there.

use snubber::{LeaseChannel, LeaseEvent, LeaseSend};
use std::future::Future;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::{Context, Poll, RawWaker, RawWakerVTable, Waker};

// One counter per waiter slot: the data pointer of the waker IS the
// address of a real static object (Miri audits the provenance).
static WAKES: [AtomicUsize; 8] = [
    AtomicUsize::new(0),
    AtomicUsize::new(0),
    AtomicUsize::new(0),
    AtomicUsize::new(0),
    AtomicUsize::new(0),
    AtomicUsize::new(0),
    AtomicUsize::new(0),
    AtomicUsize::new(0),
];

/// A waker that COUNTS its wakes in the slot it was given.
fn counting_waker(slot: usize) -> Waker {
    fn clone(data: *const ()) -> RawWaker {
        RawWaker::new(data, &VT)
    }
    fn wake(data: *const ()) {
        let counter = data as *const AtomicUsize;
        // SAFETY: the data pointer is the address of a static AtomicUsize
        // (the slot), and it outlives every waker built from it.
        unsafe { (*counter).fetch_add(1, Ordering::SeqCst) };
    }
    fn wake_by_ref(data: *const ()) {
        wake(data);
    }
    fn drop(_: *const ()) {}
    static VT: RawWakerVTable = RawWakerVTable::new(clone, wake, wake_by_ref, drop);
    let ptr = &WAKES[slot] as *const AtomicUsize as *const ();
    // SAFETY: the vtable matches the data pointer's contract.
    unsafe { Waker::from_raw(RawWaker::new(ptr, &VT)) }
}

fn event(id: u64) -> LeaseEvent {
    LeaseEvent::new(id, 0, None, 0)
}

#[test]
fn one_event_goes_to_exactly_one_of_k_waiters() {
    let (tx, rx) = LeaseChannel::pair(8);
    let mut waiters = Vec::new();
    for slot in 0..4 {
        let mut fut = Box::pin(rx.recv_async());
        let waker = counting_waker(slot);
        let mut cx = Context::from_waker(&waker);
        assert!(
            fut.as_mut().poll(&mut cx).is_pending(),
            "waiter {slot} parks on its waker: zero CPU while it waits"
        );
        waiters.push(fut);
    }

    assert_eq!(tx.send(event(1)), LeaseSend::Sent);

    // Every parked waiter is woken (the mailbox wakes them ALL -- it does
    // not pick one), and exactly ONE of them takes the event.
    let mut taken = 0;
    for (slot, fut) in waiters.iter_mut().enumerate() {
        assert!(
            WAKES[slot].load(Ordering::SeqCst) > 0,
            "waiter {slot} was woken by the send"
        );
        let waker = counting_waker(slot);
        let mut cx = Context::from_waker(&waker);
        if let Poll::Ready(Some(delivery)) = fut.as_mut().poll(&mut cx) {
            assert_eq!(delivery.event.task_id, 1);
            taken += 1;
        }
    }
    assert_eq!(taken, 1, "ONE event, ONE waiter -- never two owners");
}

#[test]
fn the_losers_keep_waiting_for_the_next_event() {
    let (tx, rx) = LeaseChannel::pair(8);
    let mut waiters = Vec::new();
    for slot in 0..3 {
        let mut fut = Box::pin(rx.recv_async());
        let waker = counting_waker(slot);
        let mut cx = Context::from_waker(&waker);
        assert!(fut.as_mut().poll(&mut cx).is_pending());
        waiters.push(fut);
    }

    assert_eq!(tx.send(event(1)), LeaseSend::Sent);
    assert_eq!(tx.send(event(2)), LeaseSend::Sent);

    // Two events, three waiters: two of them got one, the third is STILL
    // parked -- and it is awake for the next one.
    let mut taken = 0;
    for (slot, fut) in waiters.iter_mut().enumerate() {
        let waker = counting_waker(slot);
        let mut cx = Context::from_waker(&waker);
        if let Poll::Ready(Some(_)) = fut.as_mut().poll(&mut cx) {
            taken += 1;
        }
    }
    assert_eq!(taken, 2, "two events, two owners");
    assert_eq!(
        tx.send(event(3)),
        LeaseSend::Sent,
        "the third event still has a parked waiter"
    );
}

#[test]
fn a_cancelled_wait_does_not_strand_the_event() {
    let (tx, rx) = LeaseChannel::pair(8);
    let rx2 = rx.clone();

    // Waiter A parks and is then CANCELLED (a select! branch lost).
    {
        let mut fut = std::pin::pin!(rx.recv_async());
        let waker = counting_waker(0);
        let mut cx = Context::from_waker(&waker);
        assert!(fut.as_mut().poll(&mut cx).is_pending());
    }

    // The event arrives with NO waiter registered: it must stay in the
    // queue, not vanish with the cancelled wait.
    assert_eq!(tx.send(event(7)), LeaseSend::Sent);

    // The next waiter (a fresh future) finds it.
    let mut fut = std::pin::pin!(rx2.recv_async());
    let waker = counting_waker(1);
    let mut cx = Context::from_waker(&waker);
    match fut.as_mut().poll(&mut cx) {
        Poll::Ready(Some(delivery)) => assert_eq!(delivery.event.task_id, 7),
        other => panic!("the event was stranded by the cancelled wait: {other:?}"),
    }
}

#[test]
fn a_cancelled_wait_does_not_steal_the_event_from_the_waiter_that_is_left() {
    let (tx, rx) = LeaseChannel::pair(8);
    let rx2 = rx.clone();

    // Waiter B parks FIRST and stays.
    let mut b = std::pin::pin!(rx2.recv_async());
    let waker = counting_waker(1);
    let mut cx = Context::from_waker(&waker);
    assert!(b.as_mut().poll(&mut cx).is_pending());

    // Waiter A parks and is cancelled: its waker is retired, and it must
    // not take the event that belongs to B.
    {
        let mut a = std::pin::pin!(rx.recv_async());
        let waker = counting_waker(0);
        let mut cx = Context::from_waker(&waker);
        assert!(a.as_mut().poll(&mut cx).is_pending());
    }

    assert_eq!(tx.send(event(9)), LeaseSend::Sent);

    // B is still parked and must get it -- a lost wakeup would leave the
    // event in the queue with every reaper asleep.
    let waker = counting_waker(1);
    let mut cx = Context::from_waker(&waker);
    match b.as_mut().poll(&mut cx) {
        Poll::Ready(Some(delivery)) => assert_eq!(delivery.event.task_id, 9),
        other => panic!("the event was stranded: {other:?}"),
    }
    assert!(
        WAKES[1].load(Ordering::SeqCst) > 0,
        "the surviving waiter was woken by the send"
    );
}

/// The PRICE of `wake_all`, COUNTED: every parked waiter is woken by
/// EVERY send.
///
/// The mailbox wakes them ALL, and that is exactly what makes a lost
/// wakeup impossible -- no waiter can be asleep while an event waits.
/// The price is a thundering herd: with K parked reapers, ONE event wakes
/// K wakers and exactly ONE of them takes the event. The count is the
/// measurement: the herd is K wakes PER SEND, not one wake per event.
///
/// Slots 4..8 are used on purpose: the other tests in this file use 0..4,
/// and the suite runs in parallel.
#[test]
fn every_send_wakes_every_parked_waiter() {
    const FIRST: usize = 4;
    const WAITERS: usize = 4;
    for counter in &WAKES[FIRST..FIRST + WAITERS] {
        counter.store(0, Ordering::SeqCst);
    }
    let (tx, rx) = LeaseChannel::pair(8);
    let mut waiters = Vec::new();
    for slot in FIRST..FIRST + WAITERS {
        let mut fut = Box::pin(rx.recv_async());
        let waker = counting_waker(slot);
        let mut cx = Context::from_waker(&waker);
        assert!(
            fut.as_mut().poll(&mut cx).is_pending(),
            "waiter {slot} parks on its waker"
        );
        waiters.push(fut);
    }

    assert_eq!(tx.send(event(1)), LeaseSend::Sent);
    for (index, counter) in WAKES[FIRST..FIRST + WAITERS].iter().enumerate() {
        assert_eq!(
            counter.load(Ordering::SeqCst),
            1,
            "waiter {index} is woken by the send"
        );
    }

    // The herd is per ARRIVAL, and the arrival RETIRES the waiters it
    // woke: the send drains the waiter list, so a waiter that was woken
    // and did not re-poll is not woken again. It is already AWAKE -- that
    // is why no wakeup is lost.
    assert_eq!(tx.send(event(2)), LeaseSend::Sent);
    for (index, counter) in WAKES[FIRST..FIRST + WAITERS].iter().enumerate() {
        assert_eq!(
            counter.load(Ordering::SeqCst),
            1,
            "waiter {index} was retired by the first wake: the send drains the waiter list"
        );
    }

    // Re-poll: two waiters take the two events, the others park again.
    let mut taken = 0;
    for (index, fut) in waiters.iter_mut().enumerate() {
        let waker = counting_waker(FIRST + index);
        let mut cx = Context::from_waker(&waker);
        if let Poll::Ready(Some(_)) = fut.as_mut().poll(&mut cx) {
            taken += 1;
        }
    }
    assert_eq!(taken, 2, "two events, two owners -- the herd lost nothing");

    // The two that parked again are woken by the next arrival: in a live
    // executor this is the repeating storm.
    assert_eq!(tx.send(event(3)), LeaseSend::Sent);
    let woken_again = WAKES[FIRST..FIRST + WAITERS]
        .iter()
        .filter(|counter| counter.load(Ordering::SeqCst) == 2)
        .count();
    assert_eq!(
        woken_again, 2,
        "the two re-parked waiters are woken again -- the herd repeats per arrival"
    );
}

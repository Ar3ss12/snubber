//! The lease RECEIVER: a bounded mailbox with a non-blocking read, a
//! blocking read and an ASYNC read that parks the task (no spin, no sleep,
//! no CPU) and works with any executor.
//!
//! The sleeps here are absent on purpose: every ordering in this suite is
//! an EVENT (a channel handshake, a waker), so the suite runs green under
//! Miri, where a duration is not an order.

use snubber::{
    FaultKind, LeaseChannel, LeaseDelivery, LeaseEvent, LeaseSend, LeaseSender, RecvFuture,
};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll, Wake, Waker};

/// A waker that only records that somebody woke it.
#[derive(Debug, Default)]
struct Flag(AtomicBool);

impl Wake for Flag {
    fn wake(self: Arc<Self>) {
        self.0.store(true, Ordering::SeqCst);
    }
    fn wake_by_ref(self: &Arc<Self>) {
        self.0.store(true, Ordering::SeqCst);
    }
}

/// Poll the future once with the given waker.
fn poll_once(fut: &mut RecvFuture, waker: &Waker) -> Poll<Option<LeaseDelivery>> {
    let mut cx = Context::from_waker(waker);
    Pin::new(fut).poll(&mut cx)
}

fn event(task_id: u64, stage: u32) -> LeaseEvent {
    LeaseEvent::new(task_id, stage, Some(FaultKind::ImplicitDrop), task_id * 10)
}

#[test]
fn try_recv_is_fifo_and_never_blocks() {
    let (tx, rx) = LeaseChannel::pair(4);
    assert!(rx.try_recv().is_none(), "an empty mailbox yields nothing");
    assert_eq!(tx.send(event(1, 1)), LeaseSend::Sent);
    assert_eq!(tx.send(event(2, 2)), LeaseSend::Sent);
    assert_eq!(rx.len(), 2);
    assert_eq!(rx.try_recv().map(|d| d.event.task_id), Some(1));
    assert_eq!(rx.try_recv().map(|d| d.event.task_id), Some(2));
    assert!(rx.try_recv().is_none());
    assert!(rx.is_empty());
}

#[test]
fn the_ceiling_is_hard_and_the_loss_is_counted() {
    let (tx, _rx) = LeaseChannel::pair(2);
    assert_eq!(tx.capacity(), 2);
    assert_eq!(tx.send(event(1, 1)), LeaseSend::Sent);
    assert_eq!(tx.send(event(2, 2)), LeaseSend::Sent);
    assert_eq!(tx.send(event(3, 3)), LeaseSend::Full, "the mailbox is FULL");
    assert_eq!(tx.dropped_full(), 1, "the loss is counted, never silent");
    assert_eq!(tx.dropped_gone(), 0);
}

#[test]
fn recv_blocks_until_an_event_arrives() {
    let (tx, rx) = LeaseChannel::pair(4);
    // The order is a HANDSHAKE (a channel), not a duration.
    let (ready_tx, ready_rx) = std::sync::mpsc::channel::<()>();
    let sender = std::thread::spawn(move || {
        ready_rx.recv().expect("the reader is ready");
        assert_eq!(
            tx.send(event(9, 3)),
            LeaseSend::Sent,
            "the event must LAND: a dropped verdict is a lost compensation"
        );
    });
    ready_tx.send(()).expect("handshake");
    let delivery = rx.recv().expect("the event arrives");
    assert_eq!(delivery.event.task_id, 9);
    assert_eq!(delivery.event.stage, 3);
    sender.join().expect("the sender finished");
}

#[test]
fn recv_async_parks_the_task_and_the_sender_wakes_it() {
    let (tx, rx) = LeaseChannel::pair(4);
    let flag = Arc::new(Flag::default());
    let waker = Waker::from(Arc::clone(&flag));
    let mut fut = rx.recv_async();

    assert!(
        poll_once(&mut fut, &waker).is_pending(),
        "an empty mailbox parks"
    );
    assert!(
        !flag.0.load(Ordering::SeqCst),
        "parking burns no CPU and wakes nobody"
    );

    assert_eq!(tx.send(event(5, 2)), LeaseSend::Sent);
    assert!(
        flag.0.load(Ordering::SeqCst),
        "the sender woke the parked task -- no poll, no sleep"
    );

    match poll_once(&mut fut, &waker) {
        Poll::Ready(Some(delivery)) => {
            assert_eq!(delivery.event.stage, 2);
            assert_eq!(
                delivery.event.context, 50,
                "the business key rides the event"
            );
        }
        other => panic!("the parked task must resolve: {other:?}"),
    }
}

#[test]
fn a_dropped_future_retires_its_waker() {
    let (tx, rx) = LeaseChannel::pair(4);
    let flag = Arc::new(Flag::default());
    let waker = Waker::from(Arc::clone(&flag));
    {
        let mut fut = rx.recv_async();
        assert!(poll_once(&mut fut, &waker).is_pending());
    } // the future is dropped here: a cancelled wait

    assert_eq!(tx.send(event(1, 1)), LeaseSend::Sent);
    assert!(
        !flag.0.load(Ordering::SeqCst),
        "a retired waker is never woken -- no dead task, no lost wakeup"
    );
}

#[test]
fn one_event_goes_to_exactly_one_waiter() {
    let (tx, rx) = LeaseChannel::pair(4);
    let flag_a = Arc::new(Flag::default());
    let flag_b = Arc::new(Flag::default());
    let waker_a = Waker::from(Arc::clone(&flag_a));
    let waker_b = Waker::from(Arc::clone(&flag_b));
    let mut fut_a = rx.recv_async();
    let mut fut_b = rx.recv_async();
    assert!(poll_once(&mut fut_a, &waker_a).is_pending());
    assert!(poll_once(&mut fut_b, &waker_b).is_pending());

    assert_eq!(tx.send(event(3, 1)), LeaseSend::Sent);

    let a = poll_once(&mut fut_a, &waker_a);
    let b = poll_once(&mut fut_b, &waker_b);
    assert!(
        matches!(a, Poll::Ready(Some(_))),
        "the first waiter takes it"
    );
    assert!(matches!(b, Poll::Pending), "the second one keeps waiting");
}

#[test]
fn the_channel_ends_when_the_last_sender_is_gone() {
    let (tx, rx) = LeaseChannel::pair(4);
    let flag = Arc::new(Flag::default());
    let waker = Waker::from(Arc::clone(&flag));
    drop(tx);

    let mut fut = rx.recv_async();
    assert!(
        matches!(poll_once(&mut fut, &waker), Poll::Ready(None)),
        "a reaper loop must END, not wait forever"
    );
    assert!(rx.recv().is_none(), "the blocking read ends too");
}

#[test]
fn a_closed_mailbox_ends_the_wait() {
    let (tx, rx) = LeaseChannel::pair(4);
    let flag = Arc::new(Flag::default());
    let waker = Waker::from(Arc::clone(&flag));
    rx.close();
    assert_eq!(tx.send(event(1, 1)), LeaseSend::Disconnected);
    assert_eq!(tx.dropped_gone(), 1);

    let mut fut = rx.recv_async();
    assert!(matches!(poll_once(&mut fut, &waker), Poll::Ready(None)));
}

#[test]
fn the_sender_counts_its_own_lifetime() {
    let (tx, rx) = LeaseChannel::pair(4);
    let clone: LeaseSender = tx.clone();
    drop(tx);
    // One sender is left: the channel is still open.
    assert_eq!(clone.send(event(1, 1)), LeaseSend::Sent);
    assert!(rx.try_recv().is_some());
    drop(clone);
    assert!(rx.recv().is_none(), "the last sender closed the channel");
}

//! The typed hand-off: a resource that survives a cancelled stack.
//!
//! Two channels, two kinds of truth: the LEASE events say WHICH
//! transaction died (stage + business key), the RESOURCE mailbox carries
//! the object the reaper must close. Each has exactly one owner.

use snubber::{AsyncResource, FaultKind, LeaseChannel, ResourceChannel, ResourceSend, SnubberNode};
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll, RawWaker, RawWakerVTable, Waker};

/// A resource that remembers whether it died.
struct DropSpy {
    id: u64,
    died: Arc<AtomicBool>,
}

impl Drop for DropSpy {
    fn drop(&mut self) {
        self.died.store(true, Ordering::SeqCst);
    }
}

/// A waker that does nothing: the futures under test are driven by hand.
fn noop_waker() -> Waker {
    fn clone(_: *const ()) -> RawWaker {
        RawWaker::new(std::ptr::null(), &VT)
    }
    fn wake(_: *const ()) {}
    fn wake_by_ref(_: *const ()) {}
    fn drop(_: *const ()) {}
    static VT: RawWakerVTable = RawWakerVTable::new(clone, wake, wake_by_ref, drop);
    unsafe { Waker::from_raw(RawWaker::new(std::ptr::null(), &VT)) }
}

#[test]
fn a_dropped_resource_reaches_the_reaper() {
    let died = Arc::new(AtomicBool::new(false));
    let (tx, rx) = ResourceChannel::pair::<DropSpy>(4);
    {
        // The scope dies here: the resource is handed over, NOT dropped.
        let _armed = AsyncResource::new(
            DropSpy {
                id: 7,
                died: Arc::clone(&died),
            },
            tx,
        );
    }

    let got = rx.try_recv().expect("the reaper got the resource");
    assert_eq!(got.value().id, 7);
    assert!(
        !died.load(Ordering::SeqCst),
        "the resource did NOT die on the dead stack"
    );
    drop(got);
    assert!(
        died.load(Ordering::SeqCst),
        "it died in the reaper's hands, where the async teardown can run"
    );
}

#[test]
fn a_committed_resource_never_reaches_the_reaper() {
    let (tx, rx) = ResourceChannel::pair::<u32>(4);
    let armed = AsyncResource::new(42u32, tx);
    assert!(armed.is_armed());
    let back = armed.into_inner();
    assert_eq!(back, Some(42), "the caller owns it again");
    assert!(rx.is_empty());
    assert!(rx.try_recv().is_none(), "the reaper never saw it");
}

#[test]
fn a_full_mailbox_counts_the_loss_instead_of_hiding_it() {
    let died = Arc::new(AtomicBool::new(false));
    let (tx, rx) = ResourceChannel::pair::<DropSpy>(1);
    {
        let _first = AsyncResource::new(
            DropSpy {
                id: 1,
                died: Arc::clone(&died),
            },
            tx.clone(),
        );
        let _second = AsyncResource::new(
            DropSpy {
                id: 2,
                died: Arc::clone(&died),
            },
            tx.clone(),
        );
    }

    assert_eq!(tx.dropped_full(), 1, "the loss is COUNTED");
    assert_eq!(rx.len(), 1, "one resource made it through");
    assert!(
        died.load(Ordering::SeqCst),
        "the resource that could not be handed over died HERE -- counted, not silent"
    );
}

#[test]
fn the_channel_ends_when_the_last_sender_is_gone() {
    let (tx, rx) = ResourceChannel::pair::<u32>(4);
    drop(tx);
    assert!(rx.try_recv().is_none());
    assert!(
        rx.recv().is_none(),
        "the blocking wait ends instead of parking forever"
    );
}

#[test]
fn the_receiver_parks_and_is_woken_by_the_sender() {
    let (tx, rx) = ResourceChannel::pair::<u32>(4);
    let mut fut = std::pin::pin!(rx.recv_async());
    let waker = noop_waker();
    let mut cx = Context::from_waker(&waker);
    assert!(
        fut.as_mut().poll(&mut cx).is_pending(),
        "the task parks on a waker: zero CPU while it waits"
    );
    assert_eq!(tx.send(99), ResourceSend::Sent);
    match fut.as_mut().poll(&mut cx) {
        Poll::Ready(Some(value)) => assert_eq!(*value.value(), 99),
        other => panic!("expected the resource, got {other:?}"),
    }
}

#[test]
fn one_resource_goes_to_exactly_one_of_k_waiters() {
    let (tx, rx) = ResourceChannel::pair::<u32>(4);
    let mut waiters = Vec::new();
    for _ in 0..3 {
        let mut fut = Box::pin(rx.recv_async());
        let waker = noop_waker();
        let mut cx = Context::from_waker(&waker);
        assert!(
            fut.as_mut().poll(&mut cx).is_pending(),
            "the waiter parks on a waker: zero CPU while it waits"
        );
        waiters.push(fut);
    }

    assert_eq!(tx.send(99), ResourceSend::Sent);

    // The mailbox wakes ALL the waiters and hands the resource to
    // exactly ONE of them -- the same machine as the lease channel.
    let mut taken = 0;
    for fut in &mut waiters {
        let waker = noop_waker();
        let mut cx = Context::from_waker(&waker);
        if let Poll::Ready(Some(hand)) = fut.as_mut().poll(&mut cx) {
            assert_eq!(*hand.value(), 99);
            taken += 1;
        }
    }
    assert_eq!(taken, 1, "ONE resource, ONE owner");
}

#[test]
fn a_cancelled_wait_does_not_strand_the_resource() {
    let (tx, rx) = ResourceChannel::pair::<u32>(4);
    let rx2 = rx.clone();

    // A waiter parks and is then CANCELLED (a select! branch lost).
    {
        let mut fut = std::pin::pin!(rx.recv_async());
        let waker = noop_waker();
        let mut cx = Context::from_waker(&waker);
        assert!(fut.as_mut().poll(&mut cx).is_pending());
    }

    // The resource arrives with NO waiter registered: it must stay in the
    // queue, not vanish with the cancelled wait.
    assert_eq!(tx.send(7), ResourceSend::Sent);

    let mut fut = std::pin::pin!(rx2.recv_async());
    let waker = noop_waker();
    let mut cx = Context::from_waker(&waker);
    match fut.as_mut().poll(&mut cx) {
        Poll::Ready(Some(hand)) => assert_eq!(*hand.value(), 7),
        other => panic!("the resource was stranded by the cancelled wait: {other:?}"),
    }
}

#[test]
fn a_cancelled_scope_hands_the_resource_over_and_tells_the_reaper() {
    let died = Arc::new(AtomicBool::new(false));
    let (rtx, rrx) = ResourceChannel::pair::<DropSpy>(4);
    let (ltx, lrx) = LeaseChannel::pair(16);
    let node = SnubberNode::builder("resource/cancel")
        .lease_sink(ltx)
        .build();

    let died2 = Arc::clone(&died);
    let node2 = node.clone();
    let mut fut = Box::pin(async move {
        // The resource lives INSIDE the transaction: it dies with it.
        let _armed = AsyncResource::new(DropSpy { id: 3, died: died2 }, rtx);
        let mut guard = node2.enter_async_auto(|| {}).await.expect("admitted");
        guard.set_context(9001);
        core::future::pending::<()>().await;
    });

    let waker = noop_waker();
    let mut cx = Context::from_waker(&waker);
    assert!(fut.as_mut().poll(&mut cx).is_pending());

    // Cancel: the stack dies -- the guard settles and the resource is
    // handed over.
    drop(fut);

    let ev = lrx.try_recv().expect("the reaper learned what died");
    assert_eq!(ev.event.kind, Some(FaultKind::ImplicitDrop));
    assert_eq!(
        ev.event.context, 9001,
        "the business key rides the death notice"
    );
    let got = rrx.try_recv().expect("the reaper owns the resource");
    assert_eq!(got.value().id, 3);
    assert!(
        !died.load(Ordering::SeqCst),
        "the resource is alive: the reaper can close it asynchronously"
    );
    let stats = node.stats();
    assert_eq!(stats.implicit_drops, 1);
    assert_eq!(
        node.in_flight(),
        1,
        "the slot stays until the compensation is done"
    );
    drop(ev);
    assert_eq!(node.in_flight(), 0, "the slot came home");
}

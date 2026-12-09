//! Pattern 26: The slot ticket -- one request, one slot, four exits.
//!
//! Run: `cargo run --example 26_http_perimeter_ticket`
//!
//! `docs/USER_GUIDE.md` Layer 2. A guard is the right primitive for a
//! transaction you OWN: it carries a rollback, checkpoints, stages. A
//! traffic perimeter needs something else -- the CLIENT is the one who
//! leaves, and a client that hangs up is ordinary traffic, not a server
//! fault.
//!
//! The ticket (`SlotPermit`) is that primitive:
//!
//! * `node.admit_slot()` -- ONE compare-exchange claims the slot: no
//!   mutex, no allocation;
//! * `commit()` -- the work succeeded (the lock-free settle);
//! * `fail(kind)` -- the BACKEND failed (the normal fault path: the
//!   mutex, a `FaultRecord`, the failure streak, the policy table);
//! * `cancel()` -- the CLIENT left (a known 4xx): benign -- one
//!   lock-free counter, no streak, no record;
//! * a bare Drop -- nobody declared the exit. FAIL-CLOSED by default;
//!   on a node that DECLARES `BenignExits::ClientSide` it is a
//!   client-side exit instead.
//!
//! The crate does not get more forgiving: it gets a DECLARED exit class.
//! And the async entry parks: `node.admit_slot_async()` waits in the
//! node queue (its waker, 0 % CPU) when the bulkhead is full, and the
//! hand-off is a RESERVATION -- a fresh arrival cannot barge in front of
//! a queued ticket.

use snubber::{BenignExits, BreakerState, FaultKind, SnubberNode};
use std::future::Future;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll, Wake, Waker};

/// A waker that COUNTS the wakes: the example can prove that the node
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

fn main() {
    // ---- 1. The happy path: one slot, given back --------------------
    let node = SnubberNode::builder("http").max_in_flight(8).build();

    let ticket = node.admit_slot().expect("admitted");
    assert_eq!(node.in_flight(), 1, "the ticket holds the slot");
    assert_eq!(node.slot_started(), 1);
    ticket.commit();
    assert_eq!(node.in_flight(), 0, "the slot came home");
    assert_eq!(node.slot_committed(), 1);
    println!(
        "[1] commit: the slot came home (started={} committed={})",
        node.slot_started(),
        node.slot_committed()
    );

    // ---- 2. The CLIENT left: a benign exit -------------------------
    // The code RUNS and knows the exit was client-side -> cancel().
    let ticket = node.admit_slot().expect("admitted");
    ticket.cancel();
    assert_eq!(node.slot_benign_releases(), 1);
    assert_eq!(node.slot_failed(), 0, "a client-side exit is not a failure");
    assert_eq!(
        node.stats().reported[FaultKind::ImplicitDrop.index()],
        0,
        "no fault was written"
    );
    println!("[2] cancel: the client left -- counted, no fault, no streak");

    // ---- 3. The exit where NO code runs: the node DECLARES it -------
    // A bare Drop cannot call a method, so its MEANING lives on the
    // node. On a STRICT node the same drop is a BUG (booked like a
    // forgotten guard); on a ClientSide node it is a client-side exit.
    let strict = SnubberNode::builder("http/strict")
        .max_in_flight(8)
        .trip_after_failures(1)
        .build();
    {
        let _forgotten = strict.admit_slot().expect("admitted");
    }
    assert_eq!(
        strict.stats().implicit_drops,
        1,
        "the fail-closed default: an uncommitted exit is a bug"
    );
    assert_eq!(
        strict.stats().breaker_state,
        BreakerState::HalfOpen,
        "and it feeds the failure streak"
    );

    let perimeter = SnubberNode::builder("http/perimeter")
        .max_in_flight(8)
        .trip_after_failures(1)
        .benign_exits(BenignExits::ClientSide)
        .build();
    for _ in 0..3 {
        let _forgotten = perimeter.admit_slot().expect("admitted");
    }
    assert_eq!(
        perimeter.stats().breaker_state,
        BreakerState::Closed,
        "three client disconnects do not take the node down"
    );
    assert_eq!(perimeter.slot_benign_releases(), 3);
    assert_eq!(perimeter.stats().implicit_drops, 0);
    println!("[3] benign node: 3 disconnects -> the breaker stays Closed");

    // ---- 4. The BACKEND failed: the normal fault path ---------------
    let backend = SnubberNode::builder("http/backend")
        .max_in_flight(8)
        .trip_after_failures(1)
        .build();
    backend
        .admit_slot()
        .expect("admitted")
        .fail(FaultKind::Timeout);
    assert_eq!(backend.slot_failed(), 1, "the failure is booked");
    assert_eq!(
        backend.stats().breaker_state,
        BreakerState::HalfOpen,
        "a backend failure DOES feed the streak"
    );
    println!("[4] fail: the backend failed -> the streak moved, the breaker tripped");

    // ---- 5. The async entry PARKS -----------------------------------
    // The bulkhead is full, so the ticket waits in the node queue. The
    // hand-off is a RESERVATION: the slot travels with the waiter.
    let queued = SnubberNode::builder("http/queued")
        .max_in_flight(1)
        .queue_capacity(4)
        .build();
    let holder = queued.admit_slot().expect("the first slot");

    let (wakes, waker) = CountingWake::new();
    let mut cx = Context::from_waker(&waker);
    let mut parked = queued.admit_slot_async();
    assert!(
        std::pin::Pin::new(&mut parked).poll(&mut cx).is_pending(),
        "the bulkhead is full: the ticket parks"
    );
    assert_eq!(queued.queue_depth(), 1, "the ticket is in the queue");

    holder.commit();
    assert_eq!(wakes.count(), 1, "the settle handed the slot to the ticket");
    let ticket = match std::pin::Pin::new(&mut parked).poll(&mut cx) {
        Poll::Ready(Ok(ticket)) => ticket,
        Poll::Ready(Err(err)) => panic!("the woken ticket must be admitted, got {err:?}"),
        Poll::Pending => panic!("the woken ticket must be admitted, got Pending"),
    };
    assert_eq!(
        queued.in_flight(),
        1,
        "the ticket holds the slot it was given"
    );
    ticket.commit();
    assert_eq!(queued.in_flight(), 0, "the slot came home");
    println!("[5] admit_slot_async: the ticket parked and was handed the slot");

    // ---- 6. What the operator sees ----------------------------------
    let mut card = String::new();
    snubber::write_triage_node(&mut card, &perimeter).expect("fmt::Write");
    let tickets_line = card
        .lines()
        .find(|line| line.trim_start().starts_with("tickets"))
        .unwrap_or("<no tickets line>");
    println!("[6] triage card: {}", tickets_line.trim());
    assert!(
        tickets_line.contains("benign=3"),
        "the card names the benign share: {tickets_line}"
    );
}

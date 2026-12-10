//! Pattern 23: The guard owns the TRANSACTION, not the RESOURCE.
//!
//! Run: `cargo run --example 23_async_resource`
//!
//! `docs/USER_GUIDE.md` §7b and §7e. A cancelled scope drops its futures
//! SYNCHRONOUSLY, on the spot: there is no `.await` left to run there.
//! A resource that needs an ASYNC teardown (a TLS `close_notify`, a
//! flushed outbox, a graceful protocol shutdown) would therefore die
//! mid-flight on the dead stack.
//!
//! The law: the guard bounds the life of a TRANSACTION (a slot, a stage,
//! a rollback). The RESOURCES are the app's objects -- and a resource
//! that needs an async teardown is handed over to a reaper instead:
//!
//! * `AsyncResource::new(resource, sink)` arms it;
//! * on `Drop` -- the dead stack -- the resource is MOVED into a bounded
//!   TYPED mailbox. The hand-off never blocks; a full mailbox COUNTS the
//!   loss (`dropped_full()`), and a resource that could not be handed
//!   over dies here: counted, not silent;
//! * on success the caller takes it back (`into_inner()`) and the
//!   reaper never sees it;
//! * the reaper gets a `ResourceHandover` -- the resource AND the
//!   `TeardownToken` that reports the END of the teardown. The token
//!   lives INSIDE the handover, so it cannot die before the teardown did;
//! * the reaper ACKNOWLEDGES (`settle_teardown()`). Without it the node
//!   books an UNFINISHED teardown: a reaper that died inside the
//!   teardown and a reaper that forgot to acknowledge look the same to
//!   the crate, and the resource may be HALF closed. The crate does not
//!   assume the best.
//!
//! A node-BOUND channel (`ResourceChannel::pair_bound`) makes the
//! resource side VISIBLE to the node: `pending_teardowns()` (resources
//! still open), `unfinished_teardowns()` (teardowns nobody proved
//! finished) and `is_quiescent()` -- the STRICT shutdown barrier, which
//! waits for the teardowns too, not only for the transactions.

use snubber::{AnomalyKind, AnomalyPolicy, AsyncResource, ResourceChannel, SnubberNode};

#[path = "_shared/executor.rs"]
mod executor;

use executor::block_on;

/// An app-side resource with an ASYNC teardown.
///
/// The crate has no opinion about what a resource is: `AsyncResource<T>`
/// is generic over ONE concrete type (no `Box<dyn Any>`, no type
/// erasure), so the reaper that closes it knows the type.
struct AppSocket {
    closed: bool,
    /// The teardown fails: the resource may end up HALF closed.
    fail: bool,
}

impl AppSocket {
    fn new(fail: bool) -> Self {
        Self {
            closed: false,
            fail,
        }
    }

    /// The async teardown: a flush + a close handshake.
    async fn shutdown(&mut self) -> Result<(), &'static str> {
        if self.fail {
            return Err("teardown failed");
        }
        self.closed = true;
        Ok(())
    }
}

fn main() {
    let node = SnubberNode::builder("gateway").max_in_flight(4).build();
    let (rtx, rrx) = ResourceChannel::pair_bound::<AppSocket>(8, &node);

    // ---- 1. The SUCCESS path: the caller keeps the resource ----------
    {
        let armed = AsyncResource::new(AppSocket::new(false), rtx.clone());
        assert!(armed.is_armed(), "the resource is armed for the hand-off");
        // `into_inner` returns an `Option`: the crate does not hand
        // out a value it cannot prove. The slot is filled by
        // construction, so the empty arm cannot be reached.
        let socket = match armed.into_inner() {
            Some(socket) => socket,
            None => panic!("the armed resource is always there"),
        };
        assert!(
            !socket.closed,
            "the caller owns it now: it never reached the reaper"
        );
    }
    assert_eq!(
        node.pending_teardowns(),
        0,
        "no hand-off, no teardown pending"
    );
    assert!(
        node.is_quiescent(),
        "no live transaction and no pending teardown"
    );

    // ---- 2. The dead stack: the resource goes to the reaper ---------
    let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
    let reaper = std::thread::spawn(move || {
        go_rx.recv().expect("handshake");
        let mut hand = rrx.recv().expect("one resource");
        // The teardown runs IN PLACE -- and it may FAIL.
        let closed = block_on(hand.value_mut().shutdown()).is_ok();
        if closed {
            // ONLY on Ok: the node can now PROVE the teardown ended.
            let _ = hand.settle_teardown();
        }
        // On Err the handover dies WITHOUT the acknowledgement: the node
        // books an unfinished teardown.
    });

    {
        let _armed = AsyncResource::new(AppSocket::new(false), rtx.clone());
        // The frame dies HERE: the resource is MOVED into the mailbox.
    }

    assert_eq!(
        node.pending_teardowns(),
        1,
        "the resource is still OPEN: its teardown has not ended"
    );
    assert!(
        !node.is_quiescent(),
        "the STRICT barrier stays shut while a resource is still open"
    );

    go_tx.send(()).expect("handshake");
    reaper.join().expect("the reaper finishes");

    assert_eq!(
        node.pending_teardowns(),
        0,
        "the teardown ended: the resource is closed"
    );
    assert_eq!(
        node.unfinished_teardowns(),
        0,
        "the reaper acknowledged: the teardown is PROVEN finished"
    );
    assert!(node.is_quiescent(), "the barrier opens now");

    // ---- 3. The teardown FAILS: the node says so ---------------------
    let node2 = SnubberNode::builder("gateway_broken").build();
    let (rtx2, rrx2) = ResourceChannel::pair_bound::<AppSocket>(8, &node2);
    {
        let _armed = AsyncResource::new(AppSocket::new(true), rtx2.clone());
        // the frame dies: the resource is handed over
    }
    let mut hand = rrx2.recv().expect("one resource");
    let closed = block_on(hand.value_mut().shutdown()).is_ok();
    assert!(!closed, "the teardown failed");
    // No acknowledgement: the resource may be HALF closed, and the crate
    // says so instead of assuming.
    drop(hand);
    assert_eq!(
        node2.unfinished_teardowns(),
        1,
        "nobody proved the teardown finished"
    );
    assert_eq!(
        node2.resource_handovers_lost(),
        0,
        "the hand-off was not lost"
    );

    // The gate that can SEE it: the node-level scan reads the columns the
    // fixed wire frame cannot carry.
    let anomalies = snubber::find_anomalies_for_node(&node2, &AnomalyPolicy::default());
    assert!(
        anomalies
            .iter()
            .any(|anomaly| anomaly.kind == AnomalyKind::UnfinishedTeardown),
        "the node-level gate sees the unproven teardown"
    );

    println!("ASYNC_RESOURCE: the transaction is the guard's, the resource is yours");
    println!(
        "ASYNC_RESOURCE: pending_teardowns={} unfinished_teardowns={} quiescent={}",
        node.pending_teardowns(),
        node2.unfinished_teardowns(),
        node.is_quiescent(),
    );
}

//! Pattern 22: The lease reaper -- ONE owner per failure.
//!
//! Run: `cargo run --example 22_lease_reaper`
//!
//! The 0.9.0 lease law in one file (`docs/USER_GUIDE.md` §7a, §7c, §7e):
//!
//! * the NODE owns the reaper mailbox (`lease_sink`): every NON-COMMIT
//!   settle of a typed guard fires ONE `LeaseEvent` -- the stage, the
//!   business key, the fault kind the node booked;
//! * the happy path is SILENT: `commit()` needs no compensation;
//! * the honest `Err` compensates IN PLACE (`scoped_async`): the stack is
//!   alive, so the compensation is awaited HERE -- with the slot still
//!   held (backpressure) and no lock held -- and NOTHING flies, because
//!   the compensation already ran;
//! * a DEAD stack (the frame died) has no `.await` left: the event flies
//!   and a reaper compensates;
//! * the slot travels INTO the delivery: the bulkhead stays FULL while
//!   the compensation runs, so the bulkhead bounds the LIVE EFFECT;
//! * the reaper ACKNOWLEDGES (`settle_compensated()`): a delivery dropped
//!   without it is booked as UNCOMPENSATED -- the crate cannot prove the
//!   compensation ran, so it says so instead of assuming.
//!
//! TWO owners for one failure would be a double refund. Here there is
//! exactly one owner per failure mode:
//!
//! | failure | who compensates | what flies |
//! |---|---|---|
//! | `Ok` | nobody | nothing |
//! | honest `Err` (stack alive) | the in-place compensation | nothing |
//! | dead stack | the reaper | one `LeaseEvent` |
//!
//! The reaper here is a plain `std` thread (`recv()` blocks the calling
//! thread). The async twin is `recv_async()`: it parks the TASK on a
//! waker -- 0% CPU, no sleep, no spin, no `spawn_blocking`. The crate
//! ships no executor, so the app brings its own
//! (`examples/_shared/executor.rs`).

use snubber::{AnomalyKind, AnomalyPolicy, EnterError, LeaseChannel, SnubberNode};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

#[path = "_shared/executor.rs"]
mod executor;

use executor::block_on;

fn main() {
    // The node OWNS the mailbox: the guard fires the event itself, on
    // every non-commit exit, AFTER the settle and with NO lock held.
    let (tx, rx) = LeaseChannel::pair(8);
    let node = SnubberNode::builder("orders")
        .max_in_flight(1)
        .lease_sink(tx)
        .build();

    // Two DIFFERENT compensations with two different owners:
    // the EMERGENCY one (sync, idempotent) and the BUSINESS one (async,
    // the reaper's job).
    let emergency = Arc::new(AtomicU64::new(0));
    let refunds = Arc::new(AtomicU64::new(0));

    // ---- 1. The happy path is SILENT --------------------------------
    {
        let em = Arc::clone(&emergency);
        let mut guard = node
            .enter_auto(move || {
                em.fetch_add(1, Ordering::SeqCst);
            })
            .expect("slot 1 is free");
        guard.checkpoint(1, "order_placed");
        guard.set_context(4711);
        guard.commit();
    }
    assert_eq!(
        emergency.load(Ordering::SeqCst),
        0,
        "a committed transaction runs no rollback"
    );
    assert!(
        rx.try_recv().is_none(),
        "a committed transaction flies nothing: there is nothing to compensate"
    );

    // ---- 2. The honest Err compensates IN PLACE ----------------------
    // The work returned Err, the stack is ALIVE, so the compensation is
    // awaited HERE. The sync rollback body is DISARMED on this path: it
    // would be a SECOND compensation for the same failure.
    let refunded = Arc::clone(&refunds);
    let outcome = block_on(node.scoped_async(
        move || async move {
            refunded.fetch_add(1, Ordering::SeqCst);
            Ok::<(), &'static str>(())
        },
        async { Err::<u32, &'static str>("gateway timeout") },
    ));
    assert!(outcome.is_err(), "the work failed");
    assert_eq!(
        refunds.load(Ordering::SeqCst),
        1,
        "the compensation ran ONCE, in place"
    );
    assert!(
        rx.try_recv().is_none(),
        "the in-place compensation IS the rollback for this failure: nothing flies"
    );

    // ---- 3. The DEAD stack: the reaper compensates -------------------
    // The reaper is a plain `std` thread here. `recv_async()` is the
    // async twin: it parks the TASK on a waker (0% CPU).
    let (have_tx, have_rx) = std::sync::mpsc::channel::<()>();
    let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
    let refunded = Arc::clone(&refunds);
    let reaper = std::thread::spawn(move || {
        let delivery = rx.recv().expect("one death notice");
        have_tx.send(()).expect("handshake");
        go_rx.recv().expect("handshake");
        refunded.fetch_add(1, Ordering::SeqCst);
        // "compensated": the slot comes home HERE.
        let _ = delivery.settle_compensated();
    });

    {
        let em = Arc::clone(&emergency);
        let mut guard = node
            .enter_auto(move || {
                em.fetch_add(1, Ordering::SeqCst);
            })
            .expect("slot 1 is free");
        guard.checkpoint(2, "gateway_charged");
        guard.set_context(4711);
        // The stack dies HERE: no commit, no abort -> the IMPLICIT DROP
        // fires the event. The sync body is the EMERGENCY cleanup (it
        // runs, here); the BUSINESS compensation is the reaper's job
        // (it flies).
    }

    have_rx.recv().expect("the reaper holds the delivery");
    // The slot rides the delivery: the bulkhead keeps counting the
    // transaction until the reaper is done, so a fresh arrival cannot
    // walk into the perimeter while the compensation runs.
    assert_eq!(
        node.enter_auto(|| {}).err(),
        Some(EnterError::BulkheadFull),
        "the slot is held by the delivery until the compensation is done"
    );
    go_tx.send(()).expect("handshake");
    reaper.join().expect("the reaper finishes");

    assert_eq!(
        refunds.load(Ordering::SeqCst),
        2,
        "the reaper compensated the dead transaction exactly once"
    );
    assert_eq!(
        emergency.load(Ordering::SeqCst),
        1,
        "the emergency body ran once, on the dead stack"
    );
    // The acknowledgement is what makes the two outcomes distinguishable.
    assert_eq!(node.compensated_deliveries(), 1);
    assert_eq!(node.uncompensated_deliveries(), 0);

    // ---- 4. A delivery nobody proved: the node SAYS so ---------------
    // The reaper dropped the delivery WITHOUT the acknowledgement: the
    // crate cannot prove the compensation ran, so it books the delivery
    // as UNCOMPENSATED instead of assuming the best.
    let (tx2, rx2) = LeaseChannel::pair(16);
    let node2 = SnubberNode::builder("payments").lease_sink(tx2).build();
    {
        let mut guard = node2.enter_auto(|| {}).expect("admitted");
        guard.checkpoint(3, "card_charged");
        guard.set_context(99);
        // the stack dies: the event flies
    }
    let delivery = rx2.recv().expect("one death notice");
    assert_eq!(
        delivery.event.context, 99,
        "the business key travels with the notice"
    );
    assert_eq!(delivery.event.stage, 3, "the stage travels with the notice");
    assert!(
        delivery.event.kind.is_some(),
        "an implicit drop books a fault kind: the reaper is told WHAT died"
    );
    drop(delivery); // no acknowledgement
    assert_eq!(
        node2.uncompensated_deliveries(),
        1,
        "nobody proved the compensation ran, so the node says so"
    );
    assert_eq!(node2.compensated_deliveries(), 0);

    // ---- 5. The gate that can SEE it -------------------------------
    // The snapshot is a FIXED wire frame, so the cold scan cannot carry
    // these columns. The NODE-level scan reads them -- a gate that cannot
    // see the protection is a gate that reads OK while it is broken.
    let anomalies = snubber::find_anomalies_for_node(&node2, &AnomalyPolicy::default());
    assert!(
        anomalies
            .iter()
            .any(|anomaly| anomaly.kind == AnomalyKind::Uncompensated),
        "the node-level gate sees the unproven compensation"
    );

    println!("LEASE_REAPER: one owner per failure; the slot outlives the death");
    println!(
        "LEASE_REAPER: compensated={} uncompensated={} emergency={} refunds={}",
        node.compensated_deliveries(),
        node2.uncompensated_deliveries(),
        emergency.load(Ordering::SeqCst),
        refunds.load(Ordering::SeqCst),
    );
}

//! Production template: one request, one transaction, one reaper.
//!
//! The handler holds a slot for the whole transaction; the work and the
//! deadline race in a `select!`; the lease channel carries the death notice
//! to a background reaper, and the resource mailbox carries the object that
//! needs an async teardown.
//!
//! The transaction has THREE exits, and this run shows all of them:
//!
//! | order | what happens | who compensates |
//! |---|---|---|
//! | 1 | the work wins | nobody -- the transaction commits silently |
//! | 2 | the DEADLINE wins and kills the frame | the REAPER -- the stack died with the work |
//! | 3 | the work fails | nobody -- the compensation ran IN PLACE |
//!
//! ONE owner per failure: order 2 is compensated by the reaper (the stack
//! died, there was no `.await` left to compensate on), order 3 is
//! compensated in place (the stack was alive). Never both for one
//! transaction -- two owners would mean two refunds for one dead order.
//!
//! Run:
//! ```powershell
//! cargo run --manifest-path templates/tokio_lease/Cargo.toml
//! ```

use snubber::{AsyncResource, LeaseChannel, ResourceChannel, ResourceSender, SnubberNode};
use std::error::Error;
use std::time::Duration;
use tokio::time::sleep;

/// The request budget. Order 2 sleeps past it.
const DEADLINE: Duration = Duration::from_millis(50);

/// A resource whose teardown is ASYNC: it cannot die on the stack that owns
/// it, so it moves to the reaper instead.
struct Outbox {
    lines: Vec<String>,
}

impl Outbox {
    async fn flush(&mut self) -> std::io::Result<()> {
        sleep(Duration::from_millis(5)).await;
        self.lines.clear();
        Ok(())
    }
}

/// The backend call, with its budget.
async fn do_work(order_id: u64) -> Result<(), Box<dyn Error + Send + Sync>> {
    match order_id {
        // The fast path: the work fits in the budget.
        1 => {
            sleep(Duration::from_millis(10)).await;
            Ok(())
        }
        // The slow path: the DEADLINE wins the race and kills this frame.
        2 => {
            sleep(Duration::from_millis(500)).await;
            Ok(())
        }
        // The honest failure: the backend said no, and the stack is alive.
        _ => Err("the backend refused the order".into()),
    }
}

/// ONE transaction: the slot is held for the whole work, and the resource
/// is armed before the first await.
///
/// The transaction lives in this future ON PURPOSE: when the deadline
/// kills the future, the transaction dies WITH it -- the guard fires its
/// death notice to the reaper, and the armed resource falls to the closer.
async fn run_transaction(
    node: &SnubberNode,
    res_tx: &ResourceSender<Outbox>,
    order_id: u64,
) -> Result<Outbox, Box<dyn Error + Send + Sync>> {
    // The slot is held for the whole transaction.
    let mut guard = node
        .enter_async_auto(|| {
            // The guard's OWN rollback: LOCAL cleanup only. The
            // BUSINESS compensation (the refund) belongs to whoever
            // OWNS this failure -- here, or in the reaper, but never
            // both: two owners would mean two refunds for one dead
            // transaction.
        })
        .await?;
    guard.set_context(order_id);

    // The resource is ARMED before the first await: if this frame dies
    // mid-flight, the resource MOVES to the closer instead of dying on
    // the stack that owned it.
    let armed = AsyncResource::new(
        Outbox {
            lines: vec![format!("receipt-{order_id}")],
        },
        res_tx.clone(),
    );

    match do_work(order_id).await {
        Ok(()) => {
            // SUCCESS: the resource comes back to the caller and the
            // transaction commits -- silently, no event, no compensation.
            guard.commit();
            // `into_inner` returns an `Option`: the crate does not
            // hand out a value it cannot prove. The armed slot is filled
            // by construction, so the empty arm cannot be reached.
            let resource = match armed.into_inner() {
                Some(resource) => resource,
                None => panic!("the armed resource is always there"),
            };
            Ok(resource)
        }
        Err(err) => {
            // The HONEST error: the stack is alive, so the compensation
            // runs HERE, in place, with the slot still held.
            //
            // The resource is taken BACK first: the compensation and the
            // closer must never own the same object, so it is closed here
            // and the closer never sees it.
            // The resource is taken BACK first, and the crate says
            // what it can prove: the armed slot is filled by
            // construction, so the empty arm cannot be reached.
            let mut outbox = match armed.into_inner() {
                Some(outbox) => outbox,
                None => panic!("the armed resource is always there"),
            };
            let _ = outbox.flush().await;
            println!("[request] order {order_id}: compensated in place");
            // The guard is disarmed AFTER the compensation: the
            // compensation already ran, so NO death notice flies and the
            // reaper has nothing left to do.
            guard.settle_compensated();
            Err(err)
        }
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    // One node owns the bulkhead, the breaker and the lease sink.
    let (lease_tx, lease_rx) = LeaseChannel::pair(64);
    let node = SnubberNode::builder("orders")
        .max_in_flight(8)
        .lease_sink(lease_tx)
        .build();

    // The reaper: it compensates the transactions that DIED -- the ones
    // whose stack was killed before the compensation could run.
    let reaper = tokio::spawn(async move {
        while let Some(delivery) = lease_rx.recv_async().await {
            let event = delivery.event;
            println!(
                "[reaper] order {} died at stage {}",
                event.context, event.stage
            );
            // ... compensate here: refund, release, retry ...
            // The compensation MUST be idempotent: a scope cancelled
            // DURING a compensation leaves the reaper to compensate too.
            println!("[reaper] order {}: the refund is issued", event.context);
            // The acknowledgement is what lets the slot come home.
            let _ = delivery.settle_compensated();
        }
    });

    // The resource mailbox: the objects that need an async teardown.
    let (res_tx, res_rx) = ResourceChannel::pair_bound::<Outbox>(16, &node);
    let closer = tokio::spawn(async move {
        while let Some(mut hand) = res_rx.recv_async().await {
            println!("[closer] tearing down {} line(s)", hand.value().lines.len());
            // The teardown runs IN PLACE -- and it may fail.
            let closed = hand.value_mut().flush().await.is_ok();
            if closed {
                // Only on Ok: the node can now PROVE the teardown ended.
                let _ = hand.settle_teardown();
            }
            // On Err the node books an unfinished teardown: the resource may
            // be half closed, and the crate says so instead of assuming.
        }
    });

    // The request path.
    for order_id in 1..=3u64 {
        // The deadline: a real request has a budget.
        let deadline = async {
            sleep(DEADLINE).await;
        };

        let outcome = tokio::select! {
            result = run_transaction(&node, &res_tx, order_id) => result,
            _ = deadline => Err("the deadline won".into()),
        };

        match outcome {
            Ok(outbox) => println!(
                "[request] order {order_id} committed with {} line(s)",
                outbox.lines.len()
            ),
            Err(err) => println!("[request] order {order_id} failed: {err}"),
        }
    }

    // The shutdown, in the order that makes it honest.
    //
    // 1. The BARRIER. `is_quiescent()` is the STRICT form: no live
    //    transaction AND no pending teardown. The reaper holds the slot
    //    of a dead transaction until it has compensated it, and the
    //    closer holds a teardown until it has flushed -- so THIS wait is
    //    what proves that nothing is still in flight.
    while !node.is_quiescent() {
        sleep(Duration::from_millis(10)).await;
    }

    // The books, read before the node goes.
    let stats = node.stats();
    println!(
        "[node] {} transactions started, {} trips, {} implicit drops",
        stats.total_started, stats.breaker_trips, stats.implicit_drops
    );

    // 2. The senders go: the resource mailbox first (its sender holds a
    //    handle to the node), then the node itself -- the node holds the
    //    lease mailbox's LAST sender, so dropping it CLOSES that channel
    //    and the reaper can end.
    drop(res_tx);
    drop(node);

    // 3. The background tasks end on their own: both mailboxes are closed.
    let _ = reaper.await;
    let _ = closer.await;
    Ok(())
}

#[cfg(test)]
mod tests {
    //! The TEMPLATE's own contract, pinned.
    //!
    //! The crate's suite proves the primitives; these tests prove that
    //! THIS template wires them the way the guide claims -- ONE owner per
    //! failure, the resource handed over instead of dropped, and a
    //! shutdown that waits for the barrier instead of guessing.

    use super::*;

    /// A node with the lease sink bound, so a dead transaction has
    /// somebody to tell.
    fn node() -> (SnubberNode, snubber::LeaseReceiver) {
        let (lease_tx, lease_rx) = LeaseChannel::pair(8);
        let node = SnubberNode::builder("test/orders")
            .max_in_flight(8)
            .lease_sink(lease_tx)
            .build();
        (node, lease_rx)
    }

    #[tokio::test]
    async fn the_success_path_commits_and_the_resource_comes_back() {
        let (node, lease_rx) = node();
        let (res_tx, res_rx) = ResourceChannel::pair_bound::<Outbox>(8, &node);

        let outbox = run_transaction(&node, &res_tx, 1)
            .await
            .expect("the work wins");
        assert_eq!(outbox.lines.len(), 1, "the receipt came back");
        assert_eq!(node.in_flight(), 0, "the committed slot came home");
        assert_eq!(node.stats().committed, 1);
        // The reaper heard NOTHING: there was no failure to compensate.
        assert!(lease_rx.try_recv().is_none(), "no death notice");
        // And the closer heard nothing: the resource was taken back.
        assert!(res_rx.try_recv().is_none(), "no handover");
        assert_eq!(node.pending_teardowns(), 0);
    }

    #[tokio::test]
    async fn the_honest_error_compensates_in_place_and_the_reaper_hears_nothing() {
        let (node, lease_rx) = node();
        let (res_tx, res_rx) = ResourceChannel::pair_bound::<Outbox>(8, &node);

        let outcome = run_transaction(&node, &res_tx, 3).await;
        assert!(outcome.is_err(), "the backend refused the order");
        // The slot came home WITH the compensation: the transaction is
        // over, and nobody else owns it.
        assert_eq!(node.in_flight(), 0);
        // The stack was alive, so NO death notice flies: the reaper has
        // nothing left to do, and nobody refunds twice.
        assert!(lease_rx.try_recv().is_none(), "no death notice");
        assert_eq!(node.uncompensated_deliveries(), 0);
        assert_eq!(node.compensated_deliveries(), 0);
        // The resource was taken back: the closer never owned it.
        assert!(res_rx.try_recv().is_none(), "no handover");
        assert_eq!(node.pending_teardowns(), 0);
    }

    #[tokio::test]
    async fn the_dead_stack_hands_the_slot_to_the_reaper_and_the_resource_to_the_closer() {
        let (node, lease_rx) = node();
        let (res_tx, res_rx) = ResourceChannel::pair_bound::<Outbox>(8, &node);

        // The deadline wins and DROPS the work future mid-flight.
        let outcome: Result<Outbox, Box<dyn Error + Send + Sync>> = tokio::select! {
            result = run_transaction(&node, &res_tx, 2) => result,
            _ = sleep(Duration::from_millis(20)) => Err("the deadline won".into()),
        };
        assert!(outcome.is_err());

        // The slot is STILL HELD: the transaction's effect is live until
        // the compensation is done (the slot travels with the delivery).
        assert_eq!(node.in_flight(), 1, "the slot outlives the death");
        assert!(!node.is_quiescent(), "the barrier is shut");

        // The reaper hears the death notice, with the business context.
        let delivery = lease_rx.try_recv().expect("the death notice");
        assert_eq!(delivery.event.context, 2, "the order id rides the notice");

        // The closer owns the resource now.
        let mut hand = res_rx.try_recv().expect("the resource handover");
        assert_eq!(node.pending_teardowns(), 1);
        hand.value_mut().flush().await.expect("the teardown");
        let _ = hand.settle_teardown();
        assert_eq!(node.pending_teardowns(), 0);

        // The acknowledgement brings the slot home -- and only then.
        let _ = delivery.settle_compensated();
        assert_eq!(node.in_flight(), 0);
        assert_eq!(node.compensated_deliveries(), 1);
        assert_eq!(node.uncompensated_deliveries(), 0);
        assert!(node.is_quiescent(), "the barrier opens");
    }

    #[tokio::test]
    async fn the_dead_stack_is_booked_as_an_implicit_drop() {
        // The crate does not assume the best: a frame that dies without
        // committing is booked, and the node says so.
        let (node, lease_rx) = node();
        let (res_tx, _res_rx) = ResourceChannel::pair_bound::<Outbox>(8, &node);

        let _: Result<Outbox, Box<dyn Error + Send + Sync>> = tokio::select! {
            result = run_transaction(&node, &res_tx, 2) => result,
            _ = sleep(Duration::from_millis(20)) => Err("the deadline won".into()),
        };

        assert_eq!(node.stats().implicit_drops, 1);
        // The delivery is still uncompensated: nobody has said so yet.
        assert_eq!(node.uncompensated_deliveries(), 0);
        let _delivery = lease_rx.try_recv().expect("the death notice");
    }
}

//! Production template: one request, one transaction, one reaper.
//!
//! The handler holds a slot for the whole transaction; the work and the
//! deadline race in a `select!`; the lease channel carries the death notice
//! to a background reaper, and the resource mailbox carries the object that
//! needs an async teardown.
//!
//! Run:
//! ```powershell
//! cargo run --manifest-path templates/tokio_lease/Cargo.toml
//! ```

use snubber::{AsyncResource, LeaseChannel, ResourceChannel, SnubberNode};
use std::error::Error;
use std::time::Duration;
use tokio::time::sleep;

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

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    // One node owns the bulkhead, the breaker and the lease sink.
    let (lease_tx, lease_rx) = LeaseChannel::pair(64);
    let node = SnubberNode::builder("orders")
        .max_in_flight(8)
        .lease_sink(lease_tx)
        .build();

    // The reaper: one task compensates the transactions that died.
    let reaper = tokio::spawn(async move {
        while let Some(delivery) = lease_rx.recv_async().await {
            let event = delivery.event;
            println!(
                "[reaper] order {} died at stage {}",
                event.context, event.stage
            );
            // ... compensate here: refund, release, retry ...
            // The acknowledgement is what lets the slot come home.
            let _ = delivery.settle_compensated();
        }
    });

    // The resource mailbox: the objects that need an async teardown.
    let (res_tx, res_rx) = ResourceChannel::pair_bound::<Outbox>(16, &node);
    let closer = tokio::spawn(async move {
        while let Some(mut hand) = res_rx.recv_async().await {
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
        // The slot is held for the whole transaction.
        let mut guard =
            node.enter_auto(|| println!("[request] rollback: release the order"))?;
        guard.set_context(order_id);

        // The work and the deadline race. Whoever wins, the slot comes home
        // exactly once: commit() on success, the rollback on the error path.
        let work = async {
            sleep(Duration::from_millis(10)).await;
            Ok::<(), std::io::Error>(())
        };
        let deadline = async {
            sleep(Duration::from_secs(1)).await;
        };
        let outcome = tokio::select! {
            result = work => result,
            _ = deadline => Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "the deadline won",
            )),
        };

        match outcome {
            Ok(()) => {
                guard.commit();
            }
            Err(err) => println!("[request] order {order_id} failed: {err}"),
        }

        // A resource that needs an async teardown: it is MOVED to the
        // reaper when the scope ends, and it comes back on success.
        let armed = AsyncResource::new(
            Outbox {
                lines: vec!["receipt".to_string()],
            },
            res_tx.clone(),
        );
        let _outbox = armed.into_inner();
    }

    // Let the reaper see the death notices, then read the node's own books.
    sleep(Duration::from_millis(50)).await;
    let stats = node.stats();
    println!(
        "[node] {} transactions started, {} trips",
        stats.total_started, stats.breaker_trips
    );
    drop((reaper, closer, res_tx));
    Ok(())
}

//! pace.rs — the async pace: the crate computes the friction wait, YOUR
//! timer sleeps it. Zero deps: the sleeper is a caller-supplied async fn.
//!
//! HAZARD: an `AdaptiveBlock` node still parks the OS thread inside
//! `enter()` when the bulkhead is full at the final admit — use
//! `enter_async` when the executor thread must never block.

use crate::node::{EnterError, SnubberNode, TrackedGuard};

/// Admit with an async pace: compute the friction wait, sleep in YOUR
/// runtime, then admit once. `sleep_fn(wait_ms)` is YOUR timer
/// (e.g. `|ms| tokio::time::sleep(Duration::from_millis(ms))`).
/// `AdviseOnly` / `Custom` nodes skip the sleep (`friction_wait_ms` = 0).
/// Caution on `AdaptiveBlock`: if the bulkhead is still full at the final
/// admit, `enter()` parks the OS thread (bounded by `max_wait_ms`) — use
/// `enter_async` when the executor thread must never block.
pub async fn enter_paced_async<F, Sf, SfFut>(
    node: &SnubberNode,
    epoch: u64,
    task_id: u64,
    rollback: F,
    sleep_fn: Sf,
) -> Result<TrackedGuard<F>, EnterError>
where
    F: FnOnce(),
    Sf: FnOnce(u64) -> SfFut,
    SfFut: core::future::Future<Output = ()>,
{
    let wait = node.friction_wait_ms();
    if wait > 0 {
        sleep_fn(wait).await;
    }
    node.enter(epoch, task_id, rollback)
}

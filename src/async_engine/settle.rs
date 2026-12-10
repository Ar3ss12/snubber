//! settle.rs — the two-step async settle: run the work, THEN settle the
//! guard. The guard crosses the `.await` legally (it holds no lock), so a
//! cancelled work future drops it and the RAII rollback runs without
//! leaking a slot.
//!
//! No runtime inside, no `block_on` — the caller `.await`s in ITS runtime.

use crate::node::TrackedGuard;

/// Run `work` to completion, then settle: `Ok(v)` → `commit()` + `v`,
/// `Err(e)` → `abort(reason)` + `e`. The guard crosses the `.await` legally
/// (no lock held between) — success is recorded on a LIVE operation only.
pub async fn settle_async<F, Fut, T, E>(
    guard: TrackedGuard<F>,
    reason: &'static str,
    work: Fut,
) -> Result<T, E>
where
    F: FnOnce(),
    Fut: core::future::Future<Output = Result<T, E>>,
{
    match work.await {
        Ok(v) => {
            guard.commit();
            Ok(v)
        }
        Err(e) => {
            guard.abort(reason);
            Err(e)
        }
    }
}

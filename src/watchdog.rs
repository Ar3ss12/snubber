//! watchdog.rs — panic isolation for foreign hooks and lock-free rollback-stall polling.
//!
//! The node releases its mutex BEFORE `isolate_once` runs (open-call), so a
//! panic cannot poison the ledger; under `std` the boundary is `catch_unwind`,
//! under `no_std` foreign closures must not panic.

#[cfg(feature = "std")]
use std::panic::{catch_unwind, AssertUnwindSafe};

/// Runs `cmd` behind a panic boundary (`catch_unwind` on `std`; direct call on `no_std`).
///
/// Returns `true` on normal return, `false` if an unwind was caught.
#[inline]
pub fn isolate_once<F: FnOnce()>(cmd: F) -> bool {
    #[cfg(feature = "std")]
    {
        catch_unwind(AssertUnwindSafe(cmd)).is_ok()
    }
    #[cfg(not(feature = "std"))]
    {
        cmd();
        true
    }
}

/// Active rollback body that exceeded a watcher's budget.
///
/// Lock-free observation only: unlike [`crate::FaultKind::RollbackStall`]
/// (recorded when a slow body returns), this names a body that is still running.
#[cfg(feature = "std")]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub struct RollbackStall {
    /// Admission epoch of the stalled rollback body.
    pub epoch: u64,
    /// Task id of the stalled rollback body.
    pub task_id: u64,
    /// Age of that body when observed, in milliseconds.
    pub elapsed_ms: u64,
    /// Threshold used for this check, in milliseconds.
    pub budget_ms: u64,
}

/// Checks if the oldest live rollback body exceeded `budget_ms` (lock-free, no alloc).
///
/// Returns `None` when `budget_ms == 0` or the node's own `rollback_budget_ms` is unset.
/// Prefer [`poll_rollback_node`] unless the observer intentionally uses a stricter SLA.
#[cfg(feature = "std")]
#[inline]
pub fn poll_rollback(node: &crate::SnubberNode, budget_ms: u64) -> Option<RollbackStall> {
    if budget_ms == 0 {
        return None;
    }
    let phase = node.rollback_phase();
    if !phase.active || phase.elapsed_ms <= budget_ms {
        return None;
    }
    Some(RollbackStall {
        epoch: phase.epoch,
        task_id: phase.task_id,
        elapsed_ms: phase.elapsed_ms,
        budget_ms,
    })
}

/// Checks if the oldest live rollback body exceeded the node's `rollback_budget_ms`
/// (lock-free, no alloc).
#[cfg(feature = "std")]
#[inline]
pub fn poll_rollback_node(node: &crate::SnubberNode) -> Option<RollbackStall> {
    poll_rollback(node, node.rollback_budget_ms())
}

/// Returns every live rollback body exceeding `budget_ms`, oldest first (lock-free).
///
/// A body beyond the registry's capacity (`max_in_flight + 4`, up to
/// `ROLLBACK_BODY_SLOTS_MAX`) is not in the list -- `node.rollback_phase()`
/// counts those in `untracked`. Allocates only when the clock is armed AND
/// a body is active: an unarmed node carries no stamp, so no body can be
/// late and the observer returns empty without walking the registry.
#[cfg(feature = "std")]
#[inline]
pub fn poll_rollback_all(node: &crate::SnubberNode, budget_ms: u64) -> Vec<RollbackStall> {
    if budget_ms == 0 || node.rollback_budget_ms() == 0 {
        return Vec::new();
    }
    node.rollback_bodies()
        .into_iter()
        .filter(|body| body.elapsed_ms > budget_ms)
        .map(|body| RollbackStall {
            epoch: body.epoch,
            task_id: body.task_id,
            elapsed_ms: body.elapsed_ms,
            budget_ms,
        })
        .collect()
}

/// Returns every live rollback body exceeding the node's `rollback_budget_ms`, oldest first.
#[cfg(feature = "std")]
#[inline]
pub fn poll_rollback_all_node(node: &crate::SnubberNode) -> Vec<RollbackStall> {
    poll_rollback_all(node, node.rollback_budget_ms())
}

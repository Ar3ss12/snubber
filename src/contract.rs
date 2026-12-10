//! contract.rs — test helpers for verifying rollback contracts.
//!
//! Full rollback invariants (idempotency, bounded execution, open-call safety,
//! and memory publication) live in `docs/INVARIANTS.md`.

/// Runs `body` twice and checks whether `witness` observes the same state after both runs.
///
/// Returns `true` if `body` is idempotent with respect to the state read by `witness`.
#[inline]
#[must_use]
pub fn check_idempotent<F, W, T>(mut body: F, mut witness: W) -> bool
where
    F: FnMut(),
    W: FnMut() -> T,
    T: PartialEq,
{
    body();
    let first = witness();
    body();
    let second = witness();
    first == second
}

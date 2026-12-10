//! lock.rs — poison-tolerant access to a lock the caller already holds:
//! the SAME `Mutex`, a counted poison recovery.
//!
//! WHY HERE: the trait needs a `SnubberNode` — it is an adapter over
//! `lock_poison_tolerant` — so it lives with the node, and the core-only
//! `protect` module keeps no `std` item of its own.

use super::SnubberNode;

/// The SAME [`Mutex`](std::sync::Mutex) the caller already holds -- it does
/// not replace the lock (the canonical law lives in
/// [`SnubberNode::lock_poison_tolerant`]). A poisoned lock recovers the
/// value through `into_inner()` and ticks one `poison_recoveries` on the
/// node, so the fault stays visible instead of panicking the caller.
///
/// The tick needs the ledger and is skipped while it is held, so a skipped
/// tick under-reports one recovery by design. The calling thread MUST NOT
/// hold the poisoned value, and the caller re-clamps the node slot bounds
/// after recovery where slot counts matter.
pub trait SafeLockExt<T> {
    /// Lock or recover: never panics on a poisoned mutex.
    fn safe_lock<'a>(&'a self, node: &SnubberNode) -> std::sync::MutexGuard<'a, T>;
}

impl<T> SafeLockExt<T> for std::sync::Mutex<T> {
    #[inline]
    fn safe_lock<'a>(&'a self, node: &SnubberNode) -> std::sync::MutexGuard<'a, T> {
        node.lock_poison_tolerant(self)
    }
}

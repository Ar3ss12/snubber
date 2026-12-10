//! Scoped resource encapsulation with transactional rollback guarantees.
//!
//! Provides [`Protected`]: a RAII wrapper that bounds a resource's lifetime
//! to an active transaction. The encapsulated resource is accessible transparently
//! via [`Deref`] and [`DerefMut`] while the transaction remains active.
//!
//! # Failure Semantics
//! - Successful completion: Calling [`Protected::commit`] disarms the guard and
//!   returns the inner resource by value.
//! - Failure / Panic / Early exit: If execution leaves the scope without calling
//!   `commit()`, the guard triggers its rollback closure and drops the resource,
//!   preventing stale or corrupted state access.

use super::SnubberGuard;
use core::ops::{Deref, DerefMut};

/// Poison-tolerant mutex access bound to a node ledger (`std` only).
///
/// Wraps the canonical recovery idiom used across `TrackedGuard`
/// settlement paths: on lock poisoning recovers via `into_inner()`
/// and records a `poison_recoveries` tick on `node` so the fault
/// stays visible in telemetry instead of panicking the caller.
///
/// The tick is best-effort: it uses `try_lock` on the ledger and is skipped
/// when the ledger is momentarily held (including by the calling thread),
/// because a synchronous re-lock from inside a node-locked section would
/// deadlock. A skipped tick under-reports one recovery by design.
///
/// The calling thread MUST NOT hold the poisoned value: recovery
/// extracts the inner guard and continues. Node slot bounds are
/// re-clamped by the caller after recovery where slot counts matter.
#[cfg(feature = "std")]
pub trait SafeLockExt<T> {
    /// Lock or recover: never panics on poisoned mutex.
    fn safe_lock<'a>(&'a self, node: &super::SnubberNode) -> std::sync::MutexGuard<'a, T>;
}

#[cfg(feature = "std")]
impl<T> SafeLockExt<T> for std::sync::Mutex<T> {
    #[inline]
    fn safe_lock<'a>(&'a self, node: &super::SnubberNode) -> std::sync::MutexGuard<'a, T> {
        node.lock_poison_tolerant(self)
    }
}

/// Resource bound to a transactional rollback guard.
///
/// Wraps an underlying value `T` alongside an active [`SnubberGuard`].
/// Transparent access to `T` is provided via [`Deref`] and [`DerefMut`].
/// Extracting `T` by value requires explicit completion via [`commit`](Self::commit).
#[must_use = "Protected resource must be consumed via commit() to retrieve the inner value, or dropped/aborted to trigger rollback"]
pub struct Protected<T, F: FnOnce()> {
    /// The guard. It is declared FIRST on purpose: the drop glue drops
    /// the fields in declaration order, so the rollback runs BEFORE the
    /// resource is released -- a rollback closure is allowed to read the
    /// protected resource, and taking it first handed the closure a
    /// freed value.
    guard: SnubberGuard<F>,
    /// The resource. It is NOT behind an `Option`: `new` fills the
    /// slot and only the consuming methods (`commit`, `abort`) move
    /// it out, so the slot holds structurally -- the invariant is in the
    /// type, not in a runtime check that has to panic when it fails.
    resource: T,
}

impl<T, F: FnOnce()> Protected<T, F> {
    /// Binds a resource to an armed transactional guard.
    #[inline]
    pub fn new(resource: T, guard: SnubberGuard<F>) -> Self {
        Self { guard, resource }
    }

    /// Access the underlying resource (read-only).
    #[inline]
    #[must_use]
    pub fn get(&self) -> &T {
        &self.resource
    }

    /// Access the underlying resource (read-write).
    #[inline]
    #[must_use]
    pub fn get_mut(&mut self) -> &mut T {
        &mut self.resource
    }

    /// Disarms the guard and extracts the inner resource upon clean completion.
    ///
    /// This is the sole method to reclaim ownership of `T`.
    #[inline]
    pub fn commit(self) -> T {
        // The guard is committed FIRST: its rollback is disarmed, never
        // run. The resource comes back by value -- and because neither
        // field is behind an `Option`, nothing here has to CHECK that
        // the slot holds: the type says it does.
        self.guard.commit();
        self.resource
    }

    /// Explicitly aborts the transaction, triggers rollback, and discards the resource.
    ///
    /// Preserves the authentic transaction header from the underlying guard.
    #[inline]
    pub fn abort(self, reason: &'static str) -> super::SnubberEvent<()> {
        // Rollback FIRST, resource second — the drop glue drops the
        // fields in declaration order, and the guard is declared first.
        // A rollback closure is allowed to read the protected resource;
        // taking it before the guard ran handed the closure a freed value.
        self.guard.abort(reason)
    }
}

impl<T, F: FnOnce()> Deref for Protected<T, F> {
    type Target = T;

    #[inline]
    fn deref(&self) -> &Self::Target {
        self.get()
    }
}

impl<T, F: FnOnce()> DerefMut for Protected<T, F> {
    #[inline]
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.get_mut()
    }
}

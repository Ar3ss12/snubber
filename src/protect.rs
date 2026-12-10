//! Scoped resource encapsulation with transactional rollback guarantees.
//!
//! A transaction either COMMITS -- the guard is disarmed and the resource
//! comes back -- or ROLLS BACK: the guard runs its rollback closure and the
//! resource is dropped. The resource cannot outlive the transaction.
//!
//! `Protected` is core-only; `SafeLockExt` needs `std` and lives with the
//! node (`snubber::node::SafeLockExt`).

use super::SnubberGuard;
use core::ops::{Deref, DerefMut};

#[cfg(feature = "std")]
pub use crate::node::SafeLockExt;

/// Resource bound to a transactional rollback guard.
///
/// The guard is declared FIRST: drop glue drops the fields in declaration
/// order, so the rollback runs BEFORE the resource is released.
#[must_use = "Protected resource must be consumed via commit() to retrieve the inner value, or dropped/aborted to trigger rollback"]
pub struct Protected<T, F: FnOnce()> {
    guard: SnubberGuard<F>,
    /// Not behind an `Option`: only `commit`/`abort` move it out.
    resource: T,
}

impl<T, F: FnOnce()> Protected<T, F> {
    /// Binds a resource to an armed guard.
    #[inline]
    pub fn new(resource: T, guard: SnubberGuard<F>) -> Self {
        Self { guard, resource }
    }

    /// Read-only access to the resource.
    #[inline]
    #[must_use]
    pub fn get(&self) -> &T {
        &self.resource
    }

    /// Mutable access to the resource.
    #[inline]
    #[must_use]
    pub fn get_mut(&mut self) -> &mut T {
        &mut self.resource
    }

    /// Disarms the guard and takes the resource back.
    #[inline]
    pub fn commit(self) -> T {
        // The guard FIRST: it disarms the rollback, so moving the resource
        // out cannot run it.
        self.guard.commit();
        self.resource
    }

    /// Runs the rollback and drops the resource -- an abort is a burn, so the
    /// resource is NOT returned (an async teardown belongs in
    /// `AsyncResource`). Returns the guard's event.
    #[inline]
    pub fn abort(self, reason: &'static str) -> super::SnubberEvent<()> {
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

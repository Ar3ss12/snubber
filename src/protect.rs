//! protect.rs — a resource bound to a transaction: it comes back on commit,
//! and it is rolled back and dropped on every other exit.

use super::SnubberGuard;
use core::ops::{Deref, DerefMut};

#[cfg(feature = "std")]
pub use crate::node::SafeLockExt;

/// A resource bound to a transaction: `commit()` takes it back, and every
/// other exit rolls it back and drops it.
///
/// The rollback runs BEFORE the resource is released: the resource is still
/// alive while the rollback executes.
#[must_use = "Protected resource must be consumed via commit() to retrieve the inner value, or dropped/aborted to trigger rollback"]
pub struct Protected<T, F: FnOnce()> {
    // INVARIANT: the guard field is declared FIRST -- drop glue drops the
    // fields in declaration order, so the rollback runs while the resource is
    // alive. Swap the two fields and the resource dies before the rollback.
    guard: SnubberGuard<F>,
    resource: T,
}

impl<T, F: FnOnce()> Protected<T, F> {
    /// Binds the resource to the guard.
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
        self.guard.commit();
        self.resource
    }

    /// Runs the rollback and drops the resource -- an abort is a burn, so the
    /// resource is NOT returned (an async teardown belongs in `AsyncResource`).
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

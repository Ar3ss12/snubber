//! The typed hand-off: a resource that survives a cancelled stack.
//!
//! # The law: the guard owns the TRANSACTION, not the RESOURCE
//!
//! `TrackedGuard` bounds the life of a TRANSACTION (a slot, a stage, a
//! rollback). It does not own your resources: a `TcpStream`, an io_uring
//! buffer, an uncommitted stream -- those are YOUR objects, and dropping
//! them is YOUR decision. The crate says so out loud, because the honest
//! failure mode is a guard that silently owns half your world.
//!
//! # Why a hand-off at all
//!
//! A cancelled scope (a `tokio::select!` kill, a panic unwind) drops its
//! futures SYNCHRONOUSLY, on the spot: there is no `.await` left to run
//! there. A resource that needs an ASYNC teardown (a TLS `close_notify`,
//! a flushed outbox, a graceful protocol shutdown) would therefore die
//! mid-flight on the dead stack.
//!
//! `AsyncResource` is the standard Rust answer, made honest:
//!
//! * the resource lives in an `Option<T>` -- the guard can TAKE it;
//! * on `Drop` (the dead stack), the resource is MOVED into a bounded
//!   typed mailbox, and the reaper task owns it from there;
//! * the hand-off never blocks: a full mailbox COUNTS the loss
//!   (`dropped_full()`) instead of hiding it, and the resource dies
//!   synchronously -- counted, not silent.
//!
//! The mailbox is the same machine as the lease channel (one generic
//! implementation, two payload types), so the reaper waits on a
//! `core::task::Waker` and burns ZERO CPU while it waits.
//!
//! # The honest limit
//!
//! A resource handed over is handed over ONCE: the reaper gets it, not
//! the transaction. If the transaction also needs compensating, that is a
//! different channel (the lease events carry the stage and the business
//! key). Two channels, two kinds of truth -- a DEATH NOTICE and a
//! RESOURCE -- and each has exactly one owner.

use super::mailbox::{Mailbox, MailboxReceiver, MailboxRecvFuture, MailboxSend, MailboxSender};
use core::future::Future;
use core::pin::Pin;
use core::task::{Context, Poll};
use std::sync::Arc;

/// The outcome of one resource hand-off.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ResourceSend {
    /// The reaper owns the resource now.
    Sent,
    /// The mailbox is FULL: the resource was dropped HERE (synchronously)
    /// and the loss is counted in `dropped_full()`.
    Full,
    /// The reaper is gone: the resource was dropped HERE and the loss is
    /// counted in `dropped_gone()`.
    Disconnected,
}

/// The sending half of a typed resource mailbox.
#[derive(Debug)]
pub struct ResourceSender<T> {
    inner: MailboxSender<T>,
}

impl<T> Clone for ResourceSender<T> {
    fn clone(&self) -> Self {
        // The clone is a LIVE sender: the channel must stay open while it
        // exists, so the count goes up with it (the counting lives in the
        // mailbox -- a derived Clone here would skip it and close the
        // channel under the clone).
        Self {
            inner: self.inner.clone(),
        }
    }
}

impl<T> ResourceSender<T> {
    /// Hand one resource over, without ever blocking.
    ///
    /// The resource is CONSUMED by the call: on `Full` or
    /// `Disconnected` it is dropped here, on this stack, and the loss is
    /// counted. A hand-off that could fail silently would be worse than
    /// the synchronous drop it replaces.
    pub fn send(&self, resource: T) -> ResourceSend {
        let (verdict, returned) = self.inner.send(resource);
        // The undelivered resource is dropped HERE, outside the mailbox
        // lock: its `Drop` is the app's teardown, and no foreign drop may
        // run under the mailbox lock.
        drop(returned);
        match verdict {
            MailboxSend::Sent => ResourceSend::Sent,
            MailboxSend::Full => ResourceSend::Full,
            MailboxSend::Disconnected => ResourceSend::Disconnected,
        }
    }

    /// Hand-offs lost to a full mailbox.
    #[must_use]
    pub fn dropped_full(&self) -> u64 {
        self.inner.dropped_full()
    }

    /// Hand-offs lost to a dead reaper.
    #[must_use]
    pub fn dropped_gone(&self) -> u64 {
        self.inner.dropped_gone()
    }

    /// The mailbox capacity (the hard ceiling).
    #[must_use]
    pub fn capacity(&self) -> usize {
        self.inner.capacity()
    }
}

/// The receiving half of a typed resource mailbox.
#[derive(Clone, Debug)]
pub struct ResourceReceiver<T> {
    inner: MailboxReceiver<T>,
}

impl<T> ResourceReceiver<T> {
    /// Take one resource if one is waiting.
    #[must_use]
    pub fn try_recv(&self) -> Option<T> {
        self.inner.try_recv()
    }

    /// Take one resource, BLOCKING the calling thread until one arrives.
    ///
    /// `None` when every sender is gone. Do NOT call it from an async
    /// task -- use `recv_async()` there.
    pub fn recv(&self) -> Option<T> {
        self.inner.recv()
    }

    /// Wait for one resource ASYNCHRONOUSLY (no spin, no sleep, no CPU).
    ///
    /// The returned future parks the TASK and is woken by the sender; it
    /// is a plain `std::future::Future`, so `tokio::select!` and every
    /// other executor can poll it. `None` when every sender is gone.
    pub fn recv_async(&self) -> ResourceRecvFuture<T> {
        ResourceRecvFuture {
            inner: self.inner.recv_async(),
        }
    }

    /// Resources waiting in the mailbox right now.
    #[must_use]
    pub fn len(&self) -> usize {
        self.inner.len()
    }

    /// Is the mailbox empty right now?
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Close the mailbox: every receiver sees the end of the channel.
    pub fn close(&self) {
        self.inner.close();
    }
}

/// The future behind `ResourceReceiver::recv_async()`.
///
/// Zero-bound like the mailbox itself: polling never duplicates a
/// resource. Cancellation-safe: the parked waker is retired on `Drop`,
/// identity-matched, so a wait dropped mid-flight (a timeout branch in a
/// `select!`) cannot leave a dead waker behind.
#[must_use = "recv_async parks until a resource arrives -- await it"]
pub struct ResourceRecvFuture<T> {
    inner: MailboxRecvFuture<T>,
}

impl<T> Future for ResourceRecvFuture<T> {
    type Output = Option<T>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        Pin::new(&mut this.inner).poll(cx)
    }
}

/// Typed resource mailbox: the send never blocks, the overflow is counted.
#[derive(Debug)]
pub struct ResourceChannel {
    _sealed: (),
}

impl ResourceChannel {
    /// Build a typed pair with `cap` slots.
    ///
    /// The sender is cheap and cloneable (one `Arc` plus counters, no
    /// allocation per resource); the receiver parks the task on a waker.
    #[must_use]
    pub fn pair<T>(cap: usize) -> (ResourceSender<T>, ResourceReceiver<T>) {
        let inner = Mailbox::<T>::new(cap);
        (
            ResourceSender {
                inner: MailboxSender::new(Arc::clone(&inner)),
            },
            ResourceReceiver {
                inner: MailboxReceiver::new(inner),
            },
        )
    }
}

/// A resource whose ASYNC teardown belongs to the reaper, not to the
/// cancelled stack.
///
/// The resource lives in an `Option<T>` so the owner can TAKE it back
/// (`into_inner`) when the transaction succeeds; on `Drop` -- the dead
/// stack -- the resource is MOVED into the typed mailbox and the reaper
/// task owns it from there.
///
/// `AsyncResource` is node-independent: it knows nothing about
/// transactions, slots or breakers. It is the RESOURCE half of a flow
/// whose TRANSACTION half is a `TrackedGuard`.
#[must_use = "an AsyncResource hands its resource to the reaper on drop -- commit() to keep it"]
pub struct AsyncResource<T> {
    /// The resource, until it is committed or handed over.
    slot: Option<T>,
    /// Where the resource goes when the stack dies.
    sink: Option<ResourceSender<T>>,
}

impl<T> AsyncResource<T> {
    /// Arm a resource for a typed hand-off.
    pub fn new(resource: T, sink: ResourceSender<T>) -> Self {
        Self {
            slot: Some(resource),
            sink: Some(sink),
        }
    }

    /// Take the resource back: the caller owns it again and the reaper
    /// never sees it.
    ///
    /// This is the SUCCESS path (the transaction committed, the resource
    /// is still needed) and the IN-PLACE COMPENSATION path (the
    /// compensation closed it right here, on a live stack).
    #[must_use]
    pub fn into_inner(mut self) -> T {
        // The slot is `Some` by construction: `new` fills it, and only
        // `into_inner` and `Drop` take it, and both consume `self`.
        #[allow(clippy::expect_used)]
        let resource = self.slot.take().expect("async resource invariant");
        // The sink goes with it: this resource will never be handed over.
        self.sink.take();
        resource
    }

    /// Is the resource still here (not yet committed, not yet handed over)?
    #[must_use]
    pub fn is_armed(&self) -> bool {
        self.slot.is_some()
    }
}

impl<T> Drop for AsyncResource<T> {
    fn drop(&mut self) {
        let Some(resource) = self.slot.take() else {
            // Already committed: the caller owns it.
            return;
        };
        let Some(sink) = self.sink.take() else {
            // No hand-off armed: the resource dies here, synchronously --
            // the honest fallback, and the only one the owner allowed.
            drop(resource);
            return;
        };
        // The hand-off never blocks. On `Full` / `Disconnected` the
        // resource is dropped HERE (the loss is counted by the sender),
        // because a hand-off that could vanish silently would be worse
        // than the synchronous drop it replaces.
        let _ = sink.send(resource);
    }
}

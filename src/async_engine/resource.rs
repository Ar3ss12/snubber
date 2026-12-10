//! resource.rs — The typed hand-off: a resource that survives a cancelled stack.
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
//!
//! # The resource is not closed until its teardown ended
//!
//! A handed-over resource is still OPEN: the reaper has to shut it down
//! (`stream.shutdown().await`), and until that await returns the socket
//! is alive. A node that cannot see this lies in its shutdown barrier --
//! `in_flight() == 0` while a neighbouring channel is still closing
//! sockets.
//!
//! So the hand-off carries the PROOF: the reaper receives a
//! [`ResourceHandover`], not a bare value. The handover owns the
//! resource AND a [`TeardownToken`], and the token reports the END of
//! the teardown when it dies. A node-bound channel (see
//! [`ResourceChannel::pair_bound`]) keeps the gauge: the node can count
//! the teardowns it still owes, and its shutdown barrier waits for them.

use super::mailbox::{Mailbox, MailboxReceiver, MailboxRecvFuture, MailboxSend, MailboxSender};
use crate::node::{NodeLedger, SnubberNode};
use core::future::Future;
use core::pin::Pin;
use core::task::{Context, Poll};
use std::sync::Arc;

/// The outcome of one resource hand-off.
#[must_use = "ResourceSend names whether the reaper will close the resource -- a dropped 'Full' is a LOST teardown, count it, never drop it"]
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

/// The token that reports the END of a teardown.
///
/// It lives INSIDE the [`ResourceHandover`], so it cannot die before the
/// teardown did: the reaper holds the handover across its `.await`, and
/// the gauge falls when the handover dies -- not when the reaper merely
/// TOOK the resource.
///
/// On a node-bound channel the token decrements the node's pending-teardown
/// gauge. On a plain channel it is inert: there is no node to report to.
#[must_use = "the token reports the end of the teardown -- keep it alive until the teardown is done"]
pub struct TeardownToken {
    ledger: Option<Arc<NodeLedger>>,
    /// The reaper ACKNOWLEDGED the teardown: it ran to the end.
    ///
    /// Without this flag the crate cannot prove the teardown finished,
    /// and it books the resource as an UNFINISHED teardown -- the same
    /// law as the lease side, where an unacknowledged delivery is
    /// booked as uncompensated.
    finished: bool,
}

impl TeardownToken {
    /// Is a teardown still owed? (`true` while the token is alive)
    #[must_use]
    pub fn is_pending(&self) -> bool {
        self.ledger.is_some()
    }
}

impl core::fmt::Debug for TeardownToken {
    /// A summary, never the ledger: the token is a PROMISE, and the
    /// node's books are read through the node.
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("TeardownToken")
            .field("pending", &self.is_pending())
            .finish()
    }
}

impl Drop for TeardownToken {
    fn drop(&mut self) {
        // The teardown is over (or was never needed): the node's gauge
        // falls. Saturating inside the ledger: the increment always
        // precedes this subtraction.
        let Some(ledger) = self.ledger.take() else {
            return;
        };
        if self.finished {
            // The reaper PROVED the teardown ran to the end.
            ledger.teardown_finished();
        } else {
            // Nobody proved it: the reaper may have died mid-teardown,
            // or it forgot to acknowledge. The crate does not assume
            // the best -- the resource may be HALF closed.
            ledger.teardown_unfinished();
        }
    }
}

/// One resource taken from the channel, WITH the token that reports the
/// end of its teardown.
///
/// The resource stays INSIDE the handover on purpose: the token cannot
/// outlive the teardown by accident, because the teardown can only reach
/// the resource through the handover.
///
/// ```rust,no_run
/// # use snubber::ResourceReceiver;
/// # async fn shutdown(_s: &mut String) {}
/// # async fn reaper(rx: &ResourceReceiver<String>) {
/// while let Some(mut hand) = rx.recv_async().await {
///     shutdown(hand.value_mut()).await;  // the handover is alive HERE
/// }   // <- the token dies here: the teardown is over
/// # }
/// ```
#[must_use = "the handover owns the resource AND the teardown token -- tear it down IN PLACE"]
pub struct ResourceHandover<T> {
    value: T,
    token: TeardownToken,
}

impl<T> ResourceHandover<T> {
    /// The resource (borrow it: the teardown happens IN PLACE).
    #[must_use]
    pub fn value(&self) -> &T {
        &self.value
    }

    /// The resource, mutably -- the in-place teardown.
    pub fn value_mut(&mut self) -> &mut T {
        &mut self.value
    }

    /// The teardown is DONE: the node books it as finished.
    ///
    /// The reaper calls this AFTER the async teardown returned. Without
    /// it the node books the teardown as NOT PROVEN -- the same law as
    /// the lease side, where an unacknowledged delivery is booked as
    /// uncompensated: a reaper that panicked mid-teardown and a reaper
    /// that forgot to acknowledge look the same to the crate, and the
    /// resource may be HALF closed.
    ///
    /// The handover is consumed: the gauge falls as the token dies, and
    /// the resource comes back to the caller.
    #[must_use = "the teardown must be proven -- acknowledge it after the teardown"]
    pub fn settle_teardown(self) -> T {
        let ResourceHandover { value, mut token } = self;
        token.finished = true;
        // The token dies HERE: the gauge falls, and the node books the
        // teardown as finished.
        drop(token);
        value
    }

    /// Take the resource and the token apart.
    ///
    /// The token must OUTLIVE the teardown: hold it until the teardown is
    /// done, then drop it. The node's pending-teardown gauge falls when
    /// the token dies.
    #[must_use = "the teardown token must outlive the teardown -- keep it"]
    pub fn into_parts(self) -> (T, TeardownToken) {
        let ResourceHandover { value, token } = self;
        (value, token)
    }
}

impl<T> core::fmt::Debug for ResourceHandover<T> {
    /// A summary, never the resource: the payload may be a socket the
    /// caller does not want printed (and `T` need not be `Debug`).
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("ResourceHandover")
            .field("token", &self.token)
            .finish()
    }
}

/// The sending half of a typed resource mailbox.
pub struct ResourceSender<T> {
    inner: MailboxSender<ResourceHandover<T>>,
    /// The node this channel is bound to (`None` = a plain channel).
    ///
    /// The binding is what makes the resource half VISIBLE: the losses
    /// land in the node's books, and the teardowns the node still owes
    /// are counted in its own column.
    node: Option<SnubberNode>,
}

impl<T> Clone for ResourceSender<T> {
    fn clone(&self) -> Self {
        // The clone is a LIVE sender: the channel must stay open while it
        // exists, so the count goes up with it (the counting lives in the
        // mailbox -- a derived Clone here would skip it and close the
        // channel under the clone).
        Self {
            inner: self.inner.clone(),
            node: self.node.clone(),
        }
    }
}

impl<T> core::fmt::Debug for ResourceSender<T> {
    /// A summary, never the payload and never the node's books.
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("ResourceSender")
            .field("mailbox", &self.inner)
            .field("bound", &self.node.is_some())
            .finish()
    }
}

impl<T> ResourceSender<T> {
    /// Hand one resource over, without ever blocking.
    ///
    /// The resource is CONSUMED by the call: on `Full` or
    /// `Disconnected` it is dropped here, on this stack, and the loss
    /// is counted. A hand-off that could fail silently would be worse
    /// than the synchronous drop it replaces.
    ///
    /// On a BOUND channel the loss is also booked in the node: a
    /// `BufferOverflow` (the mailbox was full) or a `ChannelDisconnected`
    /// (the reaper is gone). Before this, the loss existed only in the
    /// sender's counter -- invisible to the snapshot.
    pub fn send(&self, resource: T) -> ResourceSend {
        // The teardown is OWED from now on: the gauge rises BEFORE the
        // hand-off, so the token that reports its end can only die after
        // its increment (the gauge never goes negative).
        let ledger = self.node.as_ref().map(|node| Arc::clone(node.ledger()));
        if let Some(ledger) = ledger.as_ref() {
            ledger.teardown_started();
        }
        let payload = ResourceHandover {
            value: resource,
            token: TeardownToken {
                ledger,
                finished: false,
            },
        };
        let (verdict, returned) = self.inner.send(payload);
        // The undelivered resource is dropped HERE, outside the mailbox
        // lock: its `Drop` is the app's teardown, and no foreign drop may
        // run under the mailbox lock. The token dies with it, so the
        // gauge falls back: the teardown was never owed.
        drop(returned);
        match verdict {
            MailboxSend::Sent => ResourceSend::Sent,
            MailboxSend::Full => {
                self.report_loss(false);
                ResourceSend::Full
            }
            MailboxSend::Disconnected => {
                self.report_loss(true);
                ResourceSend::Disconnected
            }
        }
    }

    /// Book a lost hand-off in the bound node.
    ///
    /// The node's lock is taken HERE -- outside the mailbox lock (the
    /// send already released it), and outside any node lock the caller
    /// held: the hand-off happens on a dead stack, where no node lock is
    /// in force.
    fn report_loss(&self, disconnected: bool) {
        if let Some(node) = self.node.as_ref() {
            NodeLedger::report_resource_loss(node.ledger(), disconnected);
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

    /// Is this channel bound to a node? (the bound channel is the one the
    /// node can see: losses and pending teardowns).
    #[must_use]
    pub fn is_bound(&self) -> bool {
        self.node.is_some()
    }
}

/// The receiving half of a typed resource mailbox.
#[derive(Clone, Debug)]
pub struct ResourceReceiver<T> {
    inner: MailboxReceiver<ResourceHandover<T>>,
}

impl<T> ResourceReceiver<T> {
    /// Take one resource if one is waiting.
    #[must_use]
    pub fn try_recv(&self) -> Option<ResourceHandover<T>> {
        self.inner.try_recv()
    }

    /// Take one resource, BLOCKING the calling thread until one arrives.
    ///
    /// `None` when every sender is gone. Do NOT call it from an async
    /// task -- use `recv_async()` there.
    pub fn recv(&self) -> Option<ResourceHandover<T>> {
        self.inner.recv()
    }

    /// Wait for one resource ASYNCHRONOUSLY (no spin, no sleep, no CPU).
    ///
    /// The returned future parks the TASK and is woken by the sender; it
    /// is a plain `std::future::Future`, so `tokio::select!` and every
    /// other executor can poll it. `None` when every sender is gone.
    ///
    /// The result is a [`ResourceHandover`]: the resource AND the token
    /// that reports the end of its teardown.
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
    inner: MailboxRecvFuture<ResourceHandover<T>>,
}

impl<T> Future for ResourceRecvFuture<T> {
    type Output = Option<ResourceHandover<T>>;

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
    ///
    /// A PLAIN channel is invisible to any node: the losses live in the
    /// sender's counters and the teardowns have no gauge. Bind the
    /// channel to a node ([`ResourceChannel::pair_bound`]) when the
    /// shutdown barrier has to wait for the resources.
    #[must_use]
    pub fn pair<T>(cap: usize) -> (ResourceSender<T>, ResourceReceiver<T>) {
        Self::build(cap, None)
    }

    /// Build a typed pair BOUND to a node.
    ///
    /// The bound channel is VISIBLE to that node:
    ///
    /// * a lost hand-off (the mailbox was full, or the reaper is gone) is
    ///   booked in the node's faults -- a `BufferOverflow` or a
    ///   `ChannelDisconnected` -- instead of living only in the
    ///   sender's counter;
    /// * the teardowns the node still OWES are counted in its own column
    ///   (`pending_teardowns()`), so `is_quiescent()` does not open the
    ///   shutdown barrier while a socket is still being closed.
    ///
    /// The node is a handle (one `Arc`): binding costs no allocation
    /// per resource.
    #[must_use]
    pub fn pair_bound<T>(
        cap: usize,
        node: &SnubberNode,
    ) -> (ResourceSender<T>, ResourceReceiver<T>) {
        Self::build(cap, Some(node.clone()))
    }

    /// Build the pair, bound or plain.
    fn build<T>(cap: usize, node: Option<SnubberNode>) -> (ResourceSender<T>, ResourceReceiver<T>) {
        let inner = Mailbox::<ResourceHandover<T>>::new(cap);
        (
            ResourceSender {
                inner: MailboxSender::new(Arc::clone(&inner)),
                node,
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
/// stack -- the resource is MOVED into the typed mailbox, and the reaper
/// task owns it from there.
///
/// `AsyncResource` is node-independent: it knows nothing about
/// transactions, slots or breakers. It is the RESOURCE half of a flow
/// whose TRANSACTION half is a `TrackedGuard`.
///
/// # The ORDER: the hand-off happens when the frame dies
///
/// The hand-off happens at `Drop` -- that is, when the OWNING frame
/// dies. Inside an async scope that means: when the work COMPLETES.
/// On the honest-`Err` path of `scoped_async` the order is therefore:
///
/// 1. the work returns `Err`, its frame dies, and the resource is handed
///    to the background reaper;
/// 2. the in-place compensation runs.
///
/// So the compensation and the background reaper must NEVER own the same
/// resource. If the compensation has to close it, take it back on the
/// error path (`into_inner()`) and close it there -- then it never
/// reaches the reaper. The crate cannot defer the hand-off for you: the
/// frame's cleanup is the user's own code, and the crate does not reach
/// into it.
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
    ///
    /// The answer is an `Option`: the slot is filled by construction
    /// (`new` puts the resource in, and only `into_inner` and `Drop`
    /// take it out -- both of which consume `self`), so `None` cannot
    /// happen. But a value the crate CANNOT prove is not handed out as
    /// if it could: the honest shape is an `Option`, and the caller
    /// decides what an empty slot means.
    #[must_use]
    pub fn into_inner(mut self) -> Option<T> {
        // The sink goes with it: this resource will never be handed over,
        // so the sender dies here (with `self`) and the reaper sees the
        // channel end.
        self.slot.take()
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

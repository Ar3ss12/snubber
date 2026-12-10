//! lease.rs — Bounded lease channel: an honest, never-blocking mailbox, zero deps.
//!
//! The mailbox is OURS, not `std::sync::mpsc`: a reaper that waits for a
//! death must be able to WAIT without a spin, without a sleep and without
//! a foreign runtime -- so the queue carries `core::task::Waker` and
//! `LeaseReceiver::recv_async()` is a plain [`Future`] any executor can
//! poll (Tokio included: no `tokio` types are involved).
//!
//! The capacity ceiling is the point: a bounded queue caps memory
//! consumption during peak load, and an overflow is COUNTED
//! (`dropped_full` / `dropped_gone`) instead of vanishing.
//!
//! TWO producers, ONE truth:
//!
//! * [`AsyncLease`] -- a standalone RAII lease (no node involved).
//! * [`crate::node::TrackedGuard`] -- the typed transaction guard. A node
//!   bound to a [`LeaseSender`] reports EVERY non-commit settle as a
//!   [`LeaseEvent`]: the stage, the business context and the fault kind
//!   the node actually booked. The caller keeps ONE source of truth (the
//!   guard) instead of duplicating the stage in a second object.

use super::mailbox::{Mailbox, MailboxReceiver, MailboxRecvFuture, MailboxSend, MailboxSender};
use crate::policy::FaultKind;
use core::future::Future;
use core::pin::Pin;
use core::task::{Context, Poll};
use std::sync::Arc;

/// One lease event: what died, at which stage, for which business key.
///
/// `kind` is the fault the NODE booked, not a guess by the reaper:
///
/// * `Some(ImplicitDrop)` -- the guard was dropped without `commit()`
///   (an early `return`, a `?`, or a panic unwind -- the guard cannot tell
///   those three apart at `Drop` time, and the node books `Panic` only
///   when a supervisor catches it).
/// * `Some(Timeout)` -- the watchdog fired and the rollback ran.
/// * `None` -- a PLANNED abort (`TrackedGuard::abort`): the caller knows
///   why, the node books no fault kind for it, but the transaction still
///   needs compensating, so the event still flies.
///
/// A successful transaction sends NOTHING: `commit()` is silent.
///
/// `context` is the business correlation key (an `order_id`, a
/// `reservation_id`, ...): one `u64` that removes the need for an external
/// map from task id to business object. It may be set AFTER the admission
/// (`TrackedGuard::set_context`) because the id often only exists once
/// step 1 of the business flow has run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct LeaseEvent {
    /// Correlation id of the dead transaction.
    pub task_id: u64,
    /// Pipeline stage reached (`checkpoint`), reaper undoes up to here.
    pub stage: u32,
    /// The fault kind the node booked.
    ///
    /// `None` = a PLANNED abort: no fault kind was booked, but the
    /// compensation is still OWED -- the reaper must undo up to the stage.
    pub kind: Option<FaultKind>,
    /// Business correlation key (`order_id`, ...); `0` = unset.
    pub context: u64,
    /// The in-place compensation was INTERRUPTED.
    ///
    /// The transaction died WHILE its compensation was in flight: a
    /// `select!` kill above the compensation, a timeout, or a panic
    /// inside it. Whatever that compensation had already applied STAYS
    /// applied, so the transaction may be HALF-COMPENSATED.
    ///
    /// The reaper is not merely asked to compensate -- it is told that the
    /// previous attempt may have landed halfway. The compensation must be
    /// idempotent (the crate's rollback contract); this flag is what
    /// makes the difference VISIBLE instead of silent.
    ///
    /// `false` for every death that had no in-place compensation (a
    /// plain implicit drop, a planned abort, a watchdog timeout) and for
    /// the standalone `AsyncLease`, which owns no compensation.
    pub compensation_interrupted: bool,
}

impl LeaseEvent {
    /// Build an event. The constructor is the convenience path; the fields
    /// are public, so a struct literal works too.
    #[must_use]
    pub const fn new(task_id: u64, stage: u32, kind: Option<FaultKind>, context: u64) -> Self {
        Self {
            task_id,
            stage,
            kind,
            context,
            compensation_interrupted: false,
        }
    }

    /// Mark the event: the in-place compensation was INTERRUPTED.
    ///
    /// The reaper has to compensate AGAIN, and the transaction may be
    /// half-compensated. See
    /// [`compensation_interrupted`](Self::compensation_interrupted).
    #[must_use]
    pub const fn with_interrupted_compensation(mut self, interrupted: bool) -> Self {
        self.compensation_interrupted = interrupted;
        self
    }
}

/// One lease DELIVERY: the death notice AND the slot it still holds.
///
/// The notice is [`LeaseEvent`] (a `Copy` struct: what died, at which
/// stage, for which business key). The permit is NOT copyable: it is the
/// admission slot, and it comes home when the delivery is dropped -- i.e.
/// when the reaper is done with the compensation.
///
/// Keeping the slot inside the delivery is what makes the bulkhead
/// honest: a cancelled transaction is still LIVE (its effect is still
/// being undone), so it keeps its slot until the compensation finishes,
/// and a fresh arrival cannot walk into the perimeter meanwhile.
///
/// Hold the delivery across the compensation:
///
/// ```rust,no_run
/// # use snubber::LeaseReceiver;
/// # async fn refund_gateway(_order: u64, _stage: u32) {}
/// # async fn reaper(rx: &LeaseReceiver) {
/// while let Some(delivery) = rx.recv_async().await {
///     let ev = delivery.event;                      // Copy: the notice
///     refund_gateway(ev.context, ev.stage).await;   // the delivery is alive here
///     delivery.settle_compensated();                // <- "compensated": the slot comes home HERE
/// }
/// # }
/// ```
#[derive(Debug)]
pub struct LeaseDelivery {
    /// The death notice: the stage, the business key, the fault kind.
    pub event: LeaseEvent,
    /// The admission slot, held until this delivery is dropped.
    pub permit: Option<crate::node::LeasePermit>,
}

impl LeaseDelivery {
    /// Build a delivery without a slot (a standalone lease: no node, no
    /// slot to hold).
    #[must_use]
    pub const fn notice(event: LeaseEvent) -> Self {
        Self {
            event,
            permit: None,
        }
    }

    /// Take the delivery as COMPENSATED.
    ///
    /// The reaper calls this AFTER the compensation ran: the slot comes
    /// home and the node books the delivery as COMPENSATED.
    ///
    /// A delivery dropped WITHOUT this call is booked as UNCOMPENSATED:
    /// the crate cannot prove that the compensation ran, so it says so
    /// instead of assuming. On the wire the two outcomes look the same (a
    /// dropped permit releases the slot either way) -- the
    /// acknowledgement is what makes them distinguishable.
    ///
    /// A delivery lost to a FULL mailbox counts as uncompensated too: the
    /// transaction died and nobody will ever compensate it.
    #[must_use]
    pub fn settle_compensated(mut self) -> LeaseEvent {
        if let Some(permit) = self.permit.as_mut() {
            permit.mark_compensated();
        }
        let event = self.event;
        // The permit drops HERE: the slot comes home, and the node books
        // the outcome as COMPENSATED.
        drop(self);
        event
    }
}

impl From<LeaseEvent> for LeaseDelivery {
    /// A bare event becomes a delivery WITHOUT a slot: the caller has no
    /// node to hold one for.
    fn from(event: LeaseEvent) -> Self {
        Self::notice(event)
    }
}

/// The outcome of one lease send.
#[must_use = "LeaseSend names whether the reaper will see the event -- a dropped 'Full' is a LOST compensation, count it, never drop it"]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LeaseSend {
    /// The reaper will see the event.
    Sent,
    /// The mailbox is FULL: the event was dropped (and counted).
    Full,
    /// The reaper is gone: the event was dropped (and counted).
    Disconnected,
}

// The mailbox itself is the GENERIC one (`super::mailbox`): the lease
// events and the resource hand-off are the same machine with a different
// payload, and two implementations would be two sets of laws to keep in
// sync.

/// A cheap, cloneable handle to a bounded reaper mailbox.
///
/// The sender is ONE `Arc` over the queue plus three counters: cloning it
/// costs a refcount bump, never an allocation, and the guard holds it by
/// `Arc` clone only -- no `Arc<dyn Fn>` closure is built per request.
#[derive(Debug)]
pub struct LeaseSender {
    inner: MailboxSender<LeaseDelivery>,
}

impl Clone for LeaseSender {
    fn clone(&self) -> Self {
        // The clone is a LIVE sender: the channel must stay open while it
        // exists, so the count goes up with it. The counting lives in the
        // mailbox (a derived `Clone` here would skip it and close the
        // channel under the clone -- F47).
        Self {
            inner: self.inner.clone(),
        }
    }
}

impl LeaseSender {
    /// Fire one event without ever blocking.
    ///
    /// A `Full` mailbox is counted in [`dropped_full`](Self::dropped_full)
    /// and a dead reaper in [`dropped_gone`](Self::dropped_gone): the
    /// event never disappears without a trace.
    ///
    /// A bare [`LeaseEvent`] is accepted as well: it becomes a delivery
    /// WITHOUT a slot (a standalone lease has no node to hold one for).
    pub fn send(&self, delivery: impl Into<LeaseDelivery>) -> LeaseSend {
        let (verdict, returned) = self.inner.send(delivery.into());
        // The undelivered delivery is dropped HERE, OUTSIDE the mailbox
        // lock: its permit releases a bulkhead slot (and takes the node
        // lock), and no node lock may ever be taken under the mailbox
        // lock.
        drop(returned);
        match verdict {
            MailboxSend::Sent => LeaseSend::Sent,
            MailboxSend::Full => LeaseSend::Full,
            MailboxSend::Disconnected => LeaseSend::Disconnected,
        }
    }

    /// Events lost to a full mailbox.
    #[must_use]
    pub fn dropped_full(&self) -> u64 {
        self.inner.dropped_full()
    }

    /// Events lost to a disconnected reaper.
    #[must_use]
    pub fn dropped_gone(&self) -> u64 {
        self.inner.dropped_gone()
    }

    /// The mailbox capacity (the hard ceiling).
    #[must_use]
    pub fn capacity(&self) -> usize {
        self.inner.capacity()
    }

    /// PROMISE `slots` of the capacity to a node-bound sender.
    ///
    /// The crate uses this to hold the capacity contract: the mailbox
    /// must be able to hold EVERY death notice the node can produce.
    /// See
    /// [`SnubberNodeBuilder::lease_sink`](crate::node::SnubberNodeBuilder::lease_sink).
    pub(crate) fn try_reserve(&self, slots: usize) -> bool {
        self.inner.try_reserve(slots)
    }

    /// Give the promised slots back (the node died).
    pub(crate) fn release_reservation(&self, slots: usize) {
        self.inner.release_reservation(slots);
    }

    /// The slots promised to the node-bound senders right now.
    pub(crate) fn reserved(&self) -> usize {
        self.inner.reserved()
    }

    /// Death notices still QUEUED in the mailbox.
    ///
    /// The sender-side view of the backlog: the node can see how many
    /// transactions are waiting for the reaper. A backlog that only grows
    /// is a STUCK reaper -- and the slots those deliveries hold stay held
    /// too, so the shutdown barrier never opens.
    #[must_use]
    pub fn pending(&self) -> usize {
        self.inner.len()
    }
}
/// The receiving half of the bounded mailbox.
///
/// Three ways to wait, and they differ in what they cost:
///
/// * [`try_recv`](Self::try_recv) -- never blocks, never sleeps.
/// * [`recv`](Self::recv) -- blocks the CALLING THREAD. Never call it
///   from an async task: it would park the executor's worker.
/// * [`recv_async`](Self::recv_async) -- a [`Future`] that parks the TASK
///   and is woken by the sender. Zero CPU while it waits, and it works
///   with any executor (Tokio included): no `tokio` types are involved.
#[derive(Clone, Debug)]
pub struct LeaseReceiver {
    inner: MailboxReceiver<LeaseDelivery>,
}

impl LeaseReceiver {
    /// Take one event if one is waiting. `None` when the mailbox is empty.
    #[must_use]
    pub fn try_recv(&self) -> Option<LeaseDelivery> {
        self.inner.try_recv()
    }

    /// Take one event, BLOCKING the calling thread until one arrives.
    ///
    /// `None` when every sender is gone. Do NOT call this from an async
    /// task -- use [`recv_async`](Self::recv_async) there.
    pub fn recv(&self) -> Option<LeaseDelivery> {
        self.inner.recv()
    }

    /// Wait for one event ASYNCHRONOUSLY (no spin, no sleep, no CPU).
    ///
    /// The returned future parks the TASK and is woken by the sender; it
    /// is a plain [`std::future::Future`], so `tokio::select!` and every
    /// other executor can poll it. `None` when every sender is gone.
    ///
    /// ```rust
    /// # #![allow(dead_code)]
    /// use snubber::LeaseReceiver;
    ///
    /// async fn reaper(rx: &LeaseReceiver) {
    ///     while let Some(delivery) = rx.recv_async().await {
    ///         let ev = delivery.event;
    ///         let _ = (ev.stage, ev.context);
    ///         // The compensation is done: SAY SO, so the node does not
    ///         // book this transaction as uncompensated.
    ///         delivery.settle_compensated();
    ///     }
    /// }
    /// ```
    pub fn recv_async(&self) -> RecvFuture {
        RecvFuture {
            inner: self.inner.recv_async(),
        }
    }

    /// Events waiting in the mailbox right now.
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

/// The future behind [`LeaseReceiver::recv_async`].
///
/// Zero-bound like the mailbox itself: polling never duplicates an event.
///
/// Cancellation-safe: the waker parked while the future waits is
/// remembered in the future itself and retired on `Drop`, so a future
/// dropped mid-wait (a timeout branch in `select!`) cannot leave a dead
/// waker behind. Removal happens under the mailbox lock; the retired
/// entry is dropped AFTER the guard is released, because dropping a
/// `Waker` runs foreign executor code.
#[must_use = "recv_async parks until an event arrives -- await it"]
pub struct RecvFuture {
    inner: MailboxRecvFuture<LeaseDelivery>,
}

// The cancellation-safety lives in the mailbox: the parked waker is
// retired by the inner future's `Drop`, identity-matched, with the retired
// entry dropped AFTER the lock (dropping a `Waker` runs executor code).

impl Future for RecvFuture {
    type Output = Option<LeaseDelivery>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        // Unpin: the inner is an Arc plus an Option<Arc<AtomicBool>>.
        let this = self.get_mut();
        Pin::new(&mut this.inner).poll(cx)
    }
}

/// Bounded reaper mailbox: the send never blocks, the overflow is counted.
///
/// `LeaseChannel::pair(cap)` builds the pair; `LeaseChannel::fire` sends
/// without blocking. The struct itself is only the namespace
/// (Rust has no static-only impl without a type) -- never instantiated.
#[derive(Debug)]
pub struct LeaseChannel {
    _sealed: (),
}

impl LeaseChannel {
    /// Build with `cap` slots (1024 recommended for a storm fence).
    ///
    /// The capacity is a CONTRACT when the channel is bound to a node
    /// with
    /// [`SnubberNodeBuilder::lease_sink`](crate::node::SnubberNodeBuilder::lease_sink):
    /// the mailbox must hold EVERY death notice that node can produce --
    /// `max_in_flight` slots, or `max_in_flight + 1` under
    /// [`OverflowPolicy::EvictOldest`](crate::node::OverflowPolicy). A
    /// notice that does not fit is LOST FOREVER (nobody compensates that
    /// transaction and the node stays CRIT), so the builder REFUSES a
    /// channel that is too small.
    ///
    /// A standalone [`AsyncLease`] owns no bulkhead, so it needs no such
    /// promise: the capacity is a memory fence there.
    #[must_use]
    pub fn pair(cap: usize) -> (LeaseSender, LeaseReceiver) {
        let inner = Mailbox::<LeaseDelivery>::new(cap);
        (
            LeaseSender {
                inner: MailboxSender::new(Arc::clone(&inner)),
            },
            LeaseReceiver {
                inner: MailboxReceiver::new(inner),
            },
        )
    }

    /// Fire from a settle path: never blocks; on `Full` count
    /// `BufferOverflow`, on `Disconnected` count `ChannelDisconnected`.
    /// Returns `true` if the reaper will see it.
    #[must_use = "LeaseChannel::fire reports whether the reaper will see the event -- count the false leg, never drop it"]
    pub fn fire(tx: &LeaseSender, delivery: impl Into<LeaseDelivery>) -> bool {
        tx.send(delivery) == LeaseSend::Sent
    }
}

/// RAII lease tied to a bounded mailbox: on `Drop` without `commit()`,
/// fires the event carrying the last `stage` reached (`set_stage`) and
/// the business `context` (`set_context`).
///
/// Bounded by construction: the mailbox has a hard capacity ceiling (no
/// memory leaks during load spikes). The send in `Drop` never blocks the
/// worker thread. The `Full` / `Disconnected` legs are COUNTED by the
/// [`LeaseSender`] -- never swallowed.
#[must_use = "an uncommitted AsyncLease immediately sends an abort event on drop"]
#[derive(Debug)]
pub struct AsyncLease {
    tx: LeaseSender,
    task_id: u64,
    stage: u32,
    context: u64,
    committed: bool,
}

impl AsyncLease {
    /// Arm a lease for `task_id` wired to `tx`.
    pub const fn new(tx: LeaseSender, task_id: u64) -> Self {
        Self {
            tx,
            task_id,
            stage: 0,
            context: 0,
            committed: false,
        }
    }

    /// Mark the pipeline stage reached (survives `select!` cancel).
    #[inline]
    pub fn set_stage(&mut self, stage: u32) {
        self.stage = stage;
    }

    /// Current pipeline stage.
    #[inline]
    #[must_use]
    pub const fn stage(&self) -> u32 {
        self.stage
    }

    /// Attach the business correlation key (`order_id`, ...). May be set
    /// after the lease is armed.
    #[inline]
    pub fn set_context(&mut self, context: u64) {
        self.context = context;
    }

    /// The business correlation key (`0` = unset).
    #[inline]
    #[must_use]
    pub const fn context(&self) -> u64 {
        self.context
    }

    /// Disarm the lease: transaction succeeded, reaper has nothing to undo.
    #[inline]
    pub fn commit(mut self) {
        self.committed = true;
    }
}

impl Drop for AsyncLease {
    fn drop(&mut self) {
        if !self.committed {
            let ev = LeaseEvent::new(
                self.task_id,
                self.stage,
                Some(FaultKind::ImplicitDrop),
                self.context,
            );
            // A standalone lease owns NO node slot, so the delivery carries
            // no permit: there is nothing to hold.
            let _ = self.tx.send(LeaseDelivery::notice(ev));
        }
    }
}

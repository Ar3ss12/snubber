//! Bounded lease channel: an honest, never-blocking mailbox, zero deps.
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
    /// The fault kind the node booked (`None` = planned abort).
    pub kind: Option<FaultKind>,
    /// Business correlation key (`order_id`, ...); `0` = unset.
    pub context: u64,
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
        }
    }
}

/// The outcome of one lease send.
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
    inner: MailboxSender<LeaseEvent>,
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
    pub fn send(&self, ev: LeaseEvent) -> LeaseSend {
        match self.inner.send(ev) {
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
    inner: MailboxReceiver<LeaseEvent>,
}

impl LeaseReceiver {
    /// Take one event if one is waiting. `None` when the mailbox is empty.
    #[must_use]
    pub fn try_recv(&self) -> Option<LeaseEvent> {
        self.inner.try_recv()
    }

    /// Take one event, BLOCKING the calling thread until one arrives.
    ///
    /// `None` when every sender is gone. Do NOT call this from an async
    /// task -- use [`recv_async`](Self::recv_async) there.
    pub fn recv(&self) -> Option<LeaseEvent> {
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
    ///     while let Some(ev) = rx.recv_async().await {
    ///         let _ = (ev.stage, ev.context);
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
    inner: MailboxRecvFuture<LeaseEvent>,
}

// The cancellation-safety lives in the mailbox: the parked waker is
// retired by the inner future's `Drop`, identity-matched, with the retired
// entry dropped AFTER the lock (dropping a `Waker` runs executor code).

impl Future for RecvFuture {
    type Output = Option<LeaseEvent>;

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
    #[must_use]
    pub fn pair(cap: usize) -> (LeaseSender, LeaseReceiver) {
        let inner = Mailbox::<LeaseEvent>::new(cap);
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
    pub fn fire(tx: &LeaseSender, ev: LeaseEvent) -> bool {
        tx.send(ev) == LeaseSend::Sent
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
            let _ = self.tx.send(ev);
        }
    }
}

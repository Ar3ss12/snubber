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

use crate::policy::FaultKind;
use core::future::Future;
use core::pin::Pin;
use core::task::{Context, Poll, Waker};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};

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

/// One parked receiver: the waker plus the identity that retires it.
#[derive(Debug)]
struct LeaseWaiter {
    waker: Waker,
    /// Identity of the future that parked this waker: `Arc::ptr_eq`
    /// matches THIS future and no sibling (a shared waker would make a
    /// `will_wake`-based removal erase both).
    identity: Arc<AtomicBool>,
}

/// The mailbox state under its lock.
#[derive(Debug)]
struct LeaseState {
    queue: VecDeque<LeaseEvent>,
    /// No sender left: the receiver sees the end of the channel.
    closed: bool,
    waiters: Vec<LeaseWaiter>,
}

/// The bounded mailbox behind the sender/receiver pair.
#[derive(Debug)]
struct LeaseInner {
    state: Mutex<LeaseState>,
    /// Signals the BLOCKING receiver (`recv()`); the async path uses the
    /// waker list instead.
    cond: Condvar,
    cap: usize,
    /// Live senders: the count decides when the channel closes.
    senders: AtomicU64,
    dropped_full: AtomicU64,
    dropped_gone: AtomicU64,
}

impl LeaseInner {
    /// Lock or recover: a poisoned mailbox never panics the caller.
    fn lock_state(&self) -> MutexGuard<'_, LeaseState> {
        match self.state.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    /// The channel is over: wake every waiter and the blocking readers.
    fn close(&self) {
        let waiters = {
            let mut st = self.lock_state();
            st.closed = true;
            core::mem::take(&mut st.waiters)
        };
        // Wake OUTSIDE the lock: `Waker::wake` runs foreign executor code.
        for waiter in waiters {
            waiter.waker.wake();
        }
        self.cond.notify_all();
    }
}

/// A cheap, cloneable handle to a bounded reaper mailbox.
///
/// The sender is ONE `Arc` over the queue plus three counters: cloning it
/// costs a refcount bump, never an allocation, and the guard holds it by
/// `Arc` clone only -- no `Arc<dyn Fn>` closure is built per request.
#[derive(Debug)]
pub struct LeaseSender {
    inner: Arc<LeaseInner>,
}

impl Clone for LeaseSender {
    fn clone(&self) -> Self {
        // The clone is a LIVE sender: the channel must stay open while it
        // exists, so the count goes up with it. A derived `Clone` would
        // silently skip this and close the channel under the clone.
        self.inner.senders.fetch_add(1, Ordering::Relaxed);
        Self {
            inner: Arc::clone(&self.inner),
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
        let (waiters, verdict) = {
            let mut st = self.inner.lock_state();
            if st.closed {
                self.inner.dropped_gone.fetch_add(1, Ordering::Relaxed);
                (Vec::new(), LeaseSend::Disconnected)
            } else if st.queue.len() >= self.inner.cap {
                self.inner.dropped_full.fetch_add(1, Ordering::Relaxed);
                (Vec::new(), LeaseSend::Full)
            } else {
                st.queue.push_back(ev);
                (core::mem::take(&mut st.waiters), LeaseSend::Sent)
            }
        };
        // Wake OUTSIDE the lock: `Waker::wake` runs foreign executor code
        // and may take executor locks.
        for waiter in waiters {
            waiter.waker.wake();
        }
        self.inner.cond.notify_one();
        verdict
    }

    /// Events lost to a full mailbox.
    #[must_use]
    pub fn dropped_full(&self) -> u64 {
        self.inner.dropped_full.load(Ordering::Relaxed)
    }

    /// Events lost to a disconnected reaper.
    #[must_use]
    pub fn dropped_gone(&self) -> u64 {
        self.inner.dropped_gone.load(Ordering::Relaxed)
    }

    /// The mailbox capacity (the hard ceiling).
    #[must_use]
    pub fn capacity(&self) -> usize {
        self.inner.cap
    }
}

impl Drop for LeaseSender {
    fn drop(&mut self) {
        // The count is balanced by construction (every sender increments
        // on clone/new and decrements here), so the fetch never wraps.
        let left = self.inner.senders.fetch_sub(1, Ordering::AcqRel);
        if left == 1 {
            // The LAST sender is gone: the receiver sees the end of the
            // channel instead of waiting forever.
            self.inner.close();
        }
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
    inner: Arc<LeaseInner>,
}

impl LeaseReceiver {
    /// Take one event if one is waiting. `None` when the mailbox is empty.
    #[must_use]
    pub fn try_recv(&self) -> Option<LeaseEvent> {
        let mut st = self.inner.lock_state();
        st.queue.pop_front()
    }

    /// Take one event, BLOCKING the calling thread until one arrives.
    ///
    /// `None` when every sender is gone. Do NOT call this from an async
    /// task -- use [`recv_async`](Self::recv_async) there.
    pub fn recv(&self) -> Option<LeaseEvent> {
        let mut st = self.inner.lock_state();
        loop {
            if let Some(ev) = st.queue.pop_front() {
                return Some(ev);
            }
            if st.closed {
                return None;
            }
            st = match self.inner.cond.wait(st) {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
        }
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
            inner: Arc::clone(&self.inner),
            identity: None,
        }
    }

    /// Events waiting in the mailbox right now.
    #[must_use]
    pub fn len(&self) -> usize {
        self.inner.lock_state().queue.len()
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
    inner: Arc<LeaseInner>,
    /// Identity of THIS future's parked waker (`Arc::ptr_eq` matches).
    identity: Option<Arc<AtomicBool>>,
}

impl Drop for RecvFuture {
    fn drop(&mut self) {
        if let Some(flag) = self.identity.take() {
            // Identity-matched removal: only THIS future's entry is
            // retired, never a sibling's.
            let removed = {
                let mut st = self.inner.lock_state();
                st.waiters
                    .iter()
                    .position(|w| Arc::ptr_eq(&w.identity, &flag))
                    .map(|pos| st.waiters.swap_remove(pos))
            };
            // The retired entry owns a `Waker`, whose Drop runs executor
            // code and may take executor locks -- drop it AFTER the lock.
            drop(removed);
        }
    }
}

impl Future for RecvFuture {
    type Output = Option<LeaseEvent>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        // Unpin: the fields are an Arc plus an Option<Arc<AtomicBool>>.
        let this = self.get_mut();
        // Clone BEFORE the lock: `Waker::clone` runs foreign vtable code
        // and may allocate; no executor code under the mailbox lock.
        let waker = cx.waker().clone();
        let mut st = this.inner.lock_state();
        if let Some(ev) = st.queue.pop_front() {
            // Awake: retire our parked waker (if any) and drop it AFTER
            // the lock.
            let retired = this.identity.as_ref().and_then(|flag| {
                st.waiters
                    .iter()
                    .position(|w| Arc::ptr_eq(&w.identity, flag))
                    .map(|pos| st.waiters.swap_remove(pos))
            });
            drop(st);
            drop(retired);
            return Poll::Ready(Some(ev));
        }
        if st.closed {
            drop(st);
            return Poll::Ready(None);
        }
        // Park: register (or refresh) OUR waker -- identity-matched, so
        // a repeated poll never duplicates our entry.
        if let Some(flag) = this.identity.as_ref() {
            if let Some(slot) = st
                .waiters
                .iter_mut()
                .find(|w| Arc::ptr_eq(&w.identity, flag))
            {
                if !slot.waker.will_wake(&waker) {
                    let old = core::mem::replace(&mut slot.waker, waker);
                    drop(st);
                    // The replaced waker is dropped AFTER the lock.
                    drop(old);
                }
                return Poll::Pending;
            }
        }
        let flag = Arc::new(AtomicBool::new(false));
        this.identity = Some(Arc::clone(&flag));
        st.waiters.push(LeaseWaiter {
            waker,
            identity: flag,
        });
        Poll::Pending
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
        let cap = cap.max(1);
        let inner = Arc::new(LeaseInner {
            state: Mutex::new(LeaseState {
                queue: VecDeque::new(),
                closed: false,
                waiters: Vec::new(),
            }),
            cond: Condvar::new(),
            cap,
            senders: AtomicU64::new(1),
            dropped_full: AtomicU64::new(0),
            dropped_gone: AtomicU64::new(0),
        });
        (
            LeaseSender {
                inner: Arc::clone(&inner),
            },
            LeaseReceiver { inner },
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

//! mailbox.rs — One bounded mailbox, generic over the payload.
//!
//! Two public families sit on this implementation:
//!
//! * the LEASE events -- a copyable struct, the death notification;
//! * the RESOURCE hand-off -- a typed value the reaper takes ownership of.
//!
//! The laws are the same for both, because they are the same machine:
//!
//! * the send NEVER blocks (a settling path must not park a worker);
//! * a FULL mailbox is COUNTED, never a silent loss;
//! * the last sender gone CLOSES the channel, so a receiver's wait ends
//!   instead of parking forever;
//! * the async wait parks on a `core::task::Waker` and burns ZERO CPU
//!   while it waits.

use core::fmt;
use core::future::Future;
use core::pin::Pin;
use core::task::{Context, Poll, Waker};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};

/// The verdict of one non-blocking send.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum MailboxSend {
    /// The receiver will see the value.
    Sent,
    /// The mailbox is FULL: the value was dropped (and counted).
    Full,
    /// The receiver is gone: the value was dropped (and counted).
    Disconnected,
}

/// One parked receiver: the waker plus the identity that retires it.
struct Waiter {
    waker: Waker,
    /// Identity of the future that parked this waker: `Arc::ptr_eq`
    /// matches THIS future and no sibling (a shared waker would make a
    /// `will_wake`-based removal erase both).
    identity: Arc<AtomicBool>,
}

/// The mailbox state under its lock.
struct State<T> {
    queue: VecDeque<T>,
    /// No sender left: the receiver sees the end of the channel.
    closed: bool,
    waiters: Vec<Waiter>,
}

/// The bounded mailbox behind the sender/receiver pair.
pub(crate) struct Mailbox<T> {
    state: Mutex<State<T>>,
    /// Signals the BLOCKING receiver (`recv()`); the async path uses the
    /// waker list instead.
    cond: Condvar,
    cap: usize,
    /// The slots PROMISED to the node-bound senders.
    ///
    /// Every node that binds this mailbox promises the number of slots
    /// its bulkhead can occupy (`max_in_flight`, `+ 1` under
    /// `EvictOldest`): the mailbox may not hold more than `cap` death
    /// notices, and a notice that does not fit is LOST FOREVER. The
    /// promises may never add up to more than the capacity -- two nodes
    /// on one channel cannot overcommit it -- and a promise goes back
    /// when the node that took it dies. A queued notice HOLDS that node's
    /// ledger (the notice carries the slot), so the promise outlives the
    /// node's HANDLE: it comes back only after the reaper has taken the
    /// old notices.
    reserved: AtomicUsize,
    /// Live senders: the count decides when the channel closes.
    senders: AtomicU64,
    dropped_full: AtomicU64,
    dropped_gone: AtomicU64,
}

impl<T> fmt::Debug for Mailbox<T> {
    /// A summary, never the payload: the payload may be a resource the
    /// caller does not want printed (and `T` need not be `Debug`).
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Mailbox")
            .field("cap", &self.cap)
            .field("senders", &self.senders.load(Ordering::Relaxed))
            .field("dropped_full", &self.dropped_full.load(Ordering::Relaxed))
            .field("dropped_gone", &self.dropped_gone.load(Ordering::Relaxed))
            .finish()
    }
}

impl<T> Mailbox<T> {
    /// Build a mailbox with `cap` slots (at least one).
    pub(crate) fn new(cap: usize) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(State {
                queue: VecDeque::new(),
                closed: false,
                waiters: Vec::new(),
            }),
            cond: Condvar::new(),
            cap: cap.max(1),
            reserved: AtomicUsize::new(0),
            senders: AtomicU64::new(1),
            dropped_full: AtomicU64::new(0),
            dropped_gone: AtomicU64::new(0),
        })
    }

    /// Lock or recover: a poisoned mailbox never panics the caller.
    fn lock_state(&self) -> MutexGuard<'_, State<T>> {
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

    /// Hand one value over without ever blocking.
    ///
    /// The value comes BACK when it could not be delivered (`Full` /
    /// `Disconnected`): the caller drops it OUTSIDE the mailbox lock.
    /// That matters because a value may own a permit, and dropping a
    /// permit releases a bulkhead slot (and takes the node lock) -- no
    /// node lock may ever be taken under the mailbox lock.
    pub(crate) fn send(&self, value: T) -> (MailboxSend, Option<T>) {
        let (waiters, verdict, returned) = {
            let mut st = self.lock_state();
            if st.closed {
                self.dropped_gone.fetch_add(1, Ordering::Relaxed);
                (Vec::new(), MailboxSend::Disconnected, Some(value))
            } else if st.queue.len() >= self.cap {
                self.dropped_full.fetch_add(1, Ordering::Relaxed);
                (Vec::new(), MailboxSend::Full, Some(value))
            } else {
                st.queue.push_back(value);
                (core::mem::take(&mut st.waiters), MailboxSend::Sent, None)
            }
        };
        // Wake OUTSIDE the lock: `Waker::wake` runs foreign executor code
        // and may take executor locks.
        for waiter in waiters {
            waiter.waker.wake();
        }
        self.cond.notify_one();
        (verdict, returned)
    }

    /// Take one value if one is waiting.
    pub(crate) fn try_recv(&self) -> Option<T> {
        let mut st = self.lock_state();
        st.queue.pop_front()
    }

    /// Take one value, BLOCKING the calling thread until one arrives.
    pub(crate) fn recv(&self) -> Option<T> {
        let mut st = self.lock_state();
        loop {
            if let Some(value) = st.queue.pop_front() {
                return Some(value);
            }
            if st.closed {
                return None;
            }
            st = match self.cond.wait(st) {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
        }
    }

    /// Wait for one value ASYNCHRONOUSLY (no spin, no sleep, no CPU).
    pub(crate) fn recv_async(self: &Arc<Self>) -> MailboxRecvFuture<T> {
        MailboxRecvFuture {
            inner: Arc::clone(self),
            identity: None,
        }
    }

    /// Values waiting in the mailbox right now.
    pub(crate) fn len(&self) -> usize {
        self.lock_state().queue.len()
    }

    /// Values lost to a full mailbox.
    pub(crate) fn dropped_full(&self) -> u64 {
        self.dropped_full.load(Ordering::Relaxed)
    }

    /// Values lost to a disconnected receiver.
    pub(crate) fn dropped_gone(&self) -> u64 {
        self.dropped_gone.load(Ordering::Relaxed)
    }

    /// The mailbox capacity (the hard ceiling).
    pub(crate) fn capacity(&self) -> usize {
        self.cap
    }

    /// PROMISE `slots` of the capacity to a node-bound sender.
    ///
    /// The promise IS the capacity contract: the mailbox cannot hold
    /// more than `cap` death notices, and a notice that does not fit is
    /// LOST FOREVER (nobody compensates that transaction, the node
    /// books `uncompensated_deliveries` and stays CRIT). A node-bound
    /// sender therefore takes the number of slots its bulkhead can
    /// occupy, and the promises together may never exceed the capacity.
    ///
    /// Returns `false` when the promise cannot be kept: the caller
    /// refuses the configuration instead of accepting a mailbox that
    /// cannot hold what it will produce.
    pub(crate) fn try_reserve(&self, slots: usize) -> bool {
        let mut current = self.reserved.load(Ordering::Acquire);
        loop {
            let next = current.saturating_add(slots);
            if next > self.cap {
                return false;
            }
            match self.reserved.compare_exchange_weak(
                current,
                next,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return true,
                Err(actual) => current = actual,
            }
        }
    }

    /// Give the promised slots BACK (the node died).
    ///
    /// Saturating: the gauge never goes below zero. The promise was
    /// taken before it can be returned, so the subtraction cannot
    /// underflow in practice -- and the law says every counter moves
    /// without wrapping.
    pub(crate) fn release_reservation(&self, slots: usize) {
        let mut current = self.reserved.load(Ordering::Acquire);
        loop {
            let next = current.saturating_sub(slots);
            match self.reserved.compare_exchange_weak(
                current,
                next,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return,
                Err(actual) => current = actual,
            }
        }
    }

    /// The slots promised to the node-bound senders right now.
    pub(crate) fn reserved(&self) -> usize {
        self.reserved.load(Ordering::Acquire)
    }
}

/// The sending half: a cheap, cloneable handle.
pub(crate) struct MailboxSender<T> {
    inner: Arc<Mailbox<T>>,
}

impl<T> fmt::Debug for MailboxSender<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MailboxSender")
            .field("inner", &self.inner)
            .finish()
    }
}

impl<T> MailboxSender<T> {
    /// Wrap a mailbox as the sending half.
    pub(crate) fn new(inner: Arc<Mailbox<T>>) -> Self {
        Self { inner }
    }

    /// Hand one value over without ever blocking.
    pub(crate) fn send(&self, value: T) -> (MailboxSend, Option<T>) {
        self.inner.send(value)
    }

    /// Values lost to a full mailbox.
    pub(crate) fn dropped_full(&self) -> u64 {
        self.inner.dropped_full()
    }

    /// Values lost to a disconnected receiver.
    pub(crate) fn dropped_gone(&self) -> u64 {
        self.inner.dropped_gone()
    }

    /// The mailbox capacity (the hard ceiling).
    pub(crate) fn capacity(&self) -> usize {
        self.inner.capacity()
    }

    /// PROMISE `slots` of the capacity to a node-bound sender.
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

    /// Values waiting in the mailbox right now.
    ///
    /// The SENDER side of the backlog: the node (and whoever watches the
    /// reaper) can see how many death notices are still QUEUED -- the
    /// number that tells a stuck reaper from a quiet one.
    pub(crate) fn len(&self) -> usize {
        self.inner.len()
    }
}

impl<T> Clone for MailboxSender<T> {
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

impl<T> Drop for MailboxSender<T> {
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

/// The receiving half.
pub(crate) struct MailboxReceiver<T> {
    inner: Arc<Mailbox<T>>,
}

impl<T> fmt::Debug for MailboxReceiver<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MailboxReceiver")
            .field("inner", &self.inner)
            .finish()
    }
}

impl<T> MailboxReceiver<T> {
    /// Wrap a mailbox as the receiving half.
    pub(crate) fn new(inner: Arc<Mailbox<T>>) -> Self {
        Self { inner }
    }

    /// Take one value if one is waiting.
    pub(crate) fn try_recv(&self) -> Option<T> {
        self.inner.try_recv()
    }

    /// Take one value, BLOCKING the calling thread until one arrives.
    pub(crate) fn recv(&self) -> Option<T> {
        self.inner.recv()
    }

    /// Wait for one value ASYNCHRONOUSLY.
    pub(crate) fn recv_async(&self) -> MailboxRecvFuture<T> {
        self.inner.recv_async()
    }

    /// Values waiting in the mailbox right now.
    pub(crate) fn len(&self) -> usize {
        self.inner.len()
    }

    /// Close the mailbox: every receiver sees the end of the channel.
    pub(crate) fn close(&self) {
        self.inner.close();
    }
}

impl<T> Clone for MailboxReceiver<T> {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

/// The future behind the async wait.
pub(crate) struct MailboxRecvFuture<T> {
    inner: Arc<Mailbox<T>>,
    /// Identity of THIS future's parked waker (`Arc::ptr_eq` matches).
    identity: Option<Arc<AtomicBool>>,
}

impl<T> Drop for MailboxRecvFuture<T> {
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

impl<T> Future for MailboxRecvFuture<T> {
    type Output = Option<T>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        // Unpin: the fields are an Arc plus an Option<Arc<AtomicBool>>.
        let this = self.get_mut();
        // Clone BEFORE the lock: `Waker::clone` runs foreign vtable code
        // and may allocate; no executor code under the mailbox lock.
        let waker = cx.waker().clone();
        let mut st = this.inner.lock_state();
        if let Some(value) = st.queue.pop_front() {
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
            return Poll::Ready(Some(value));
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
        st.waiters.push(Waiter {
            waker,
            identity: flag,
        });
        Poll::Pending
    }
}

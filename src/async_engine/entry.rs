//! entry.rs — Async entry queue: `enter_async()` on `core::task::Waker`, zero deps.
//!
//! When `max_in_flight` is full the future does NOT spin retries — it
//! parks its [`core::task::Waker`] in the node queue and sleeps at 0% CPU.
//! Any `commit/abort/drop` hands the freed slot to ONE waiter OUTSIDE the
//! lock (PHASE B — foreign wake, never under the mutex).
//!
//! THE HANDOFF IS A RESERVATION, NOT A HINT: the slot moves WITH the
//! waiter (it is marked granted and stays counted in `in_flight`), so a
//! fresh arrival cannot barge in front of a task that already queued, and
//! a queued task is never refused with `QueueFull` after it was woken.
//! A granted future redeems the slot on its next poll; a future that is
//! dropped (cancelled) or refused GIVES THE PERMIT BACK, and the node
//! hands it to the next waiter. The baton never stops.
//!
//! Eviction and cancellation are honest: `OverflowPolicy::EvictOldest`
//! marks the evicted future's flag and WAKES it, so its next poll
//! resolves to `Err(EnterError::QueueFull)` instead of hanging forever;
//! dropping a parked future deregisters exactly its own queue entry.
//!
//! Cancellation handoff: a settle hands the slot to ONE winner and wakes
//! it after unlocking. If that task is dropped in the gap, `Drop for
//! EnterFuture` returns the reserved slot in `deregister_waiter` and hands
//! it to the next waiter, so a quiescent node cannot strand the queue (no
//! "next settle" needed).
//! `EnterFuture::poll` retires its own queue entry on every terminal
//! `Ready`, so an early refusal (memory/TTL/breaker/stale/queue-full/rate)
//! never leaves a ghost entry squatting `queue_limit`.
//!
//! Works with Tokio, async-std, smol, embassy — anything polling `Future`.
//! Queue is capped (`queue_limit`, default 32; the over-limit policy applies —
//! default `RejectNew`, so a full queue refuses, it never evicts). Atomic
//! admission reserves the slot and only consumes the rollback on success —
//! no lost wakeup, no burnt `FnOnce`.

use crate::node::{
    self, CoordSpace, EnterError, NanoClock, SnubberNode, TrackedGuard, WaiterState,
};
use core::future::Future;
use core::pin::Pin;
use core::task::{Context, Poll};
use std::sync::Arc;

/// Future of one async admission (`node.enter_async(...)`).
#[must_use = "futures do nothing unless you `.await` or poll them"]
pub struct EnterFuture<F: FnOnce()> {
    node: SnubberNode,
    epoch: u64,
    task_id: u64,
    /// Which epoch space the coordinates live in (see [`CoordSpace`]).
    space: CoordSpace,
    rollback: Option<F>,
    loc: &'static core::panic::Location<'static>,
    /// TTL clock: stamped when the future first PARKS (first `waiters`
    /// entry), not at construction — an executor may buffer the future
    /// long before the first poll, and "expired in queue" must mean it
    /// really queued.
    enqueued_at_ms: Option<u64>,
    /// Identity of this future's parked queue entry (`Arc` pointer
    /// equality with the node's `ParkedWaiter.state`). `None` until the
    /// future actually parks — the ready admission path stays alloc-free.
    /// `Drop` and every re-park deregister through this state, so one
    /// future owns at most one queue entry at any moment.
    ///
    /// The same state carries the node's RESERVATION: when a settle
    /// frees a slot, the node marks this future granted and the slot
    /// WAITS for it. A granted future redeems the slot on its next poll,
    /// and no fresh arrival can take it in the meantime.
    parked: Option<Arc<WaiterState>>,
}

impl<F: FnOnce()> EnterFuture<F> {
    pub(crate) fn new(
        node: SnubberNode,
        epoch: u64,
        task_id: u64,
        space: CoordSpace,
        rollback: F,
        loc: &'static core::panic::Location<'static>,
    ) -> Self {
        Self {
            node,
            epoch,
            task_id,
            space,
            rollback: Some(rollback),
            loc,
            enqueued_at_ms: None,
            parked: None,
        }
    }
}

impl<F: FnOnce()> Drop for EnterFuture<F> {
    fn drop(&mut self) {
        // Deregister unconditionally: a spec-legal spurious re-poll can
        // admit this future while its queue entry is still parked, so a
        // `parked`-gated drop would leak a ghost waiter that consumes
        // queue capacity forever. `deregister_waiter` is identity-matched
        // and idempotent — the normal wake -> pop path pays a no-op scan.
        if let Some(state) = &self.parked {
            self.node.deregister_waiter(state);
        }
    }
}

impl<F: FnOnce() + Unpin> Future for EnterFuture<F> {
    type Output = Result<TrackedGuard<F>, EnterError>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        if this.parked.as_ref().is_some_and(|state| state.is_evicted()) {
            // The evictor already popped our entry; the flag is the verdict,
            // not a live slot. Clear it so Drop does not wake an extra waiter.
            this.parked = None;
            return Poll::Ready(Err(EnterError::QueueFull));
        }
        let mut parked_slot: Option<Arc<WaiterState>> = None;
        let attempt = this.node.enter_async_attempt(crate::node::AsyncAttempt {
            epoch: this.epoch,
            task_id: this.task_id,
            space: this.space,
            loc: this.loc,
            rollback: &mut this.rollback,
            waker: cx.waker(),
            parked_out: &mut parked_slot,
            prior_state: this.parked.as_ref(),
            enqueued_at_ms: &mut this.enqueued_at_ms,
        });
        if attempt.is_pending() {
            let new_state = parked_slot.take();
            if let Some(new) = &new_state {
                // An executor whose waker differs per poll never matches
                // `will_wake`, so each full re-park pushes a second queue
                // entry. Retire our previous entry: one future owns
                // exactly one waiter slot at any moment.
                if let Some(old) = &this.parked {
                    if !Arc::ptr_eq(old, new) {
                        this.node.deregister_waiter(old);
                    }
                }
            }
            this.parked = new_state;
            return attempt;
        }
        match &attempt {
            // Ready, but a spurious re-poll may have admitted us while our
            // own queue entry is still parked: retire whatever entry this
            // future still owns (identity-matched, no-op when the settle
            // path already popped it). A RESERVATION that was not consumed
            // (the admission was refused) goes back to the node HERE: the
            // permit never leaks and the baton passes to the next waiter.
            Poll::Ready(Ok(_)) | Poll::Ready(Err(_)) => {
                if let Some(old) = this.parked.take() {
                    this.node.deregister_waiter(&old);
                }
            }
            Poll::Pending => {}
        }
        attempt
    }
}

/// Future of one async SLOT-TICKET admission
/// (`node.admit_slot_async()`).
///
/// The parking twin of the sync ticket: when the bulkhead is full the
/// future parks its [`core::task::Waker`] in the node queue and is woken
/// when a slot comes home. The hand-off is a RESERVATION (the slot moves
/// WITH the waiter), so a fresh arrival cannot barge in front of a queued
/// ticket, and a dropped (cancelled) ticket gives the permit BACK so the
/// baton never stops.
///
/// The ticket carries NO rollback: the queue's hand-off is guard-shaped,
/// but a hand-off only moves a slot -- the four exits (commit / fail /
/// cancel / the declared bare Drop) stay the ticket's.
#[must_use = "futures do nothing unless you `.await` or poll them"]
pub struct SlotPermitFuture {
    node: SnubberNode,
    loc: &'static core::panic::Location<'static>,
    /// Identity of this future's parked queue entry (`Arc` pointer
    /// equality with the node's `ParkedWaiter.state`). `None` until the
    /// future actually parks -- the ready path stays alloc-free.
    parked: Option<Arc<WaiterState>>,
    /// TTL origin: stamped when the ticket first PARKS, not when the
    /// future is built.
    enqueued_at_ms: Option<u64>,
}

impl SlotPermitFuture {
    pub(crate) fn new(node: SnubberNode, loc: &'static core::panic::Location<'static>) -> Self {
        Self {
            node,
            loc,
            parked: None,
            enqueued_at_ms: None,
        }
    }
}

impl Drop for SlotPermitFuture {
    fn drop(&mut self) {
        // Deregister unconditionally: a spec-legal spurious re-poll can
        // admit this future while its queue entry is still parked, and a
        // `parked`-gated drop would leak a ghost waiter that eats queue
        // capacity forever. `deregister_waiter` is identity-matched and
        // idempotent -- a GRANTED future that dies hands its slot back
        // and the baton passes to the next waiter.
        if let Some(state) = &self.parked {
            self.node.deregister_waiter(state);
        }
    }
}

impl Future for SlotPermitFuture {
    type Output = Result<crate::node::SlotPermit, crate::node::EnterError>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        if this.parked.as_ref().is_some_and(|state| state.is_evicted()) {
            // The evictor already popped our entry; the flag is the
            // verdict, not a live slot.
            this.parked = None;
            return Poll::Ready(Err(crate::node::EnterError::QueueFull));
        }
        let mut parked_slot: Option<Arc<WaiterState>> = None;
        let attempt = this
            .node
            .admit_slot_async_attempt(crate::node::SlotAttempt {
                loc: this.loc,
                waker: cx.waker(),
                parked_out: &mut parked_slot,
                prior_state: this.parked.as_ref(),
                enqueued_at_ms: &mut this.enqueued_at_ms,
            });
        if attempt.is_pending() {
            let new_state = parked_slot.take();
            if let Some(new) = &new_state {
                // An executor whose waker differs per poll never matches
                // `will_wake`, so each full re-park pushes a second queue
                // entry. Retire the previous one: one future owns exactly
                // one waiter slot at any moment.
                if let Some(old) = &this.parked {
                    if !Arc::ptr_eq(old, new) {
                        this.node.deregister_waiter(old);
                    }
                }
            }
            this.parked = new_state;
            return attempt;
        }
        match &attempt {
            // Ready: retire whatever queue entry this future still owns
            // (identity-matched, a no-op when the settle path already
            // popped it). A RESERVATION that was not consumed goes back to
            // the node HERE: the permit never leaks.
            Poll::Ready(Ok(_)) | Poll::Ready(Err(_)) => {
                if let Some(old) = this.parked.take() {
                    this.node.deregister_waiter(&old);
                }
            }
            Poll::Pending => {}
        }
        attempt
    }
}

/// Profiled variant of [`EnterFuture`]: arms an
/// [`ExecutionProfile`](crate::ExecutionProfile) on the guard the moment
/// admission succeeds.
///
/// The default `enter_async*` future carries no profile fields and reads
/// no clock. Here the wall clock is read at construction and at the
/// successful poll; `admit_us` therefore covers the queue wait.
#[must_use = "futures do nothing unless you `.await` or poll them"]
pub struct ProfiledEnterFuture<F: FnOnce()> {
    inner: EnterFuture<F>,
    wall: NanoClock,
    cpu: Option<NanoClock>,
    t_enter: u64,
}

impl<F: FnOnce() + Unpin> ProfiledEnterFuture<F> {
    fn new(inner: EnterFuture<F>, wall: NanoClock, cpu: Option<NanoClock>) -> Self {
        Self {
            inner,
            wall,
            cpu,
            t_enter: wall(),
        }
    }
}

impl<F: FnOnce() + Unpin> Future for ProfiledEnterFuture<F> {
    type Output = Result<TrackedGuard<F>, EnterError>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        match Pin::new(&mut this.inner).poll(cx) {
            Poll::Ready(Ok(mut guard)) => {
                let t_admit = (this.wall)();
                let cpu_admit = this.cpu.map(|f| f()).unwrap_or(0);
                guard.arm_profile(this.wall, this.cpu, this.t_enter, t_admit, cpu_admit);
                Poll::Ready(Ok(guard))
            }
            other => other,
        }
    }
}

impl SnubberNode {
    /// Async admission with an execution profile (`std` clock, explicit ids).
    ///
    /// Same queue/waker machinery as [`SnubberNode::enter_async`]; the
    /// profile arms on the successful poll. `F` must be `Unpin` (same
    /// requirement as awaiting the plain future).
    #[track_caller]
    pub fn enter_async_profiled<F: FnOnce() + Unpin>(
        &self,
        epoch: u64,
        task_id: u64,
        rollback: F,
    ) -> ProfiledEnterFuture<F> {
        self.enter_async_profiled_with_clock(epoch, task_id, node::std_mono_ns, None, rollback)
    }

    /// Async admission with an execution profile and auto sequence ids.
    #[track_caller]
    pub fn enter_async_auto_profiled<F: FnOnce() + Unpin>(
        &self,
        rollback: F,
    ) -> ProfiledEnterFuture<F> {
        self.enter_async_auto_profiled_with_clock(node::std_mono_ns, None, rollback)
    }

    /// Async admission with injected nanosecond clocks (fake-clock tests).
    #[track_caller]
    pub fn enter_async_profiled_with_clock<F: FnOnce() + Unpin>(
        &self,
        epoch: u64,
        task_id: u64,
        wall: NanoClock,
        cpu: Option<NanoClock>,
        rollback: F,
    ) -> ProfiledEnterFuture<F> {
        let loc = core::panic::Location::caller();
        let inner = EnterFuture::new(
            self.clone(),
            epoch,
            task_id,
            CoordSpace::Caller,
            rollback,
            loc,
        );
        ProfiledEnterFuture::new(inner, wall, cpu)
    }

    /// Async admission with an execution profile and auto sequence ids.
    ///
    /// The coordinates are MINTED, so they live in the crate's own space:
    /// the EpochGate (the wire's gate) has nothing to say about them.
    #[track_caller]
    pub fn enter_async_auto_profiled_with_clock<F: FnOnce() + Unpin>(
        &self,
        wall: NanoClock,
        cpu: Option<NanoClock>,
        rollback: F,
    ) -> ProfiledEnterFuture<F> {
        let seq = self.next_sequence();
        let loc = core::panic::Location::caller();
        let inner = EnterFuture::new(self.clone(), seq, seq, CoordSpace::Minted, rollback, loc);
        ProfiledEnterFuture::new(inner, wall, cpu)
    }
}

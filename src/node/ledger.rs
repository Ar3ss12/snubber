//! ledger.rs — The ledger: the node's inner state, the ledger itself, the rollback stamp.

use super::*;

impl Drop for NodeLedger {
    fn drop(&mut self) {
        // The promise goes home with the node. No node lock is taken
        // here: the ledger's Drop owns nothing but the mailbox gauge.
        if self.lease_reservation > 0 {
            if let Some(sink) = self.lease_sink.as_ref() {
                sink.release_reservation(self.lease_reservation);
            }
        }
    }
}

impl NodeLedger {
    /// A resource was handed over to a node-bound channel: a teardown is
    /// now OWED, and the shutdown barrier must wait for it.
    ///
    /// The increment happens BEFORE the hand-off, so the token that
    /// reports the teardown's end can only die after its increment: the
    /// gauge never goes negative.
    pub(crate) fn teardown_started(&self) {
        self.resource
            .pending_teardowns
            .fetch_add(1, Ordering::Relaxed);
    }

    /// The teardown ended (or was never needed): the gauge falls.
    ///
    /// The teardown was PROVEN (the reaper acknowledged it), so nothing
    /// is booked as unfinished.
    pub(crate) fn teardown_finished(&self) {
        // Saturating: the gauge never goes below zero (the increment
        // always precedes the subtraction). The compare-exchange is the
        // saturating decrement written out -- a plain fetch_sub could
        // wrap, and the law says every counter moves without wrapping.
        let mut current = self.resource.pending_teardowns.load(Ordering::Relaxed);
        loop {
            if current == 0 {
                return;
            }
            match self.resource.pending_teardowns.compare_exchange_weak(
                current,
                current - 1,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => return,
                Err(actual) => current = actual,
            }
        }
    }

    /// The teardown was NOT proven finished: the gauge falls and the
    /// node books an unfinished teardown.
    ///
    /// The reaper died mid-teardown (a panic, a cancellation) or it never
    /// acknowledged the teardown: the crate cannot tell the two apart,
    /// and it does not assume the best -- the resource may be HALF
    /// closed.
    pub(crate) fn teardown_unfinished(&self) {
        self.teardown_finished();
        self.resource.unfinished.fetch_add(1, Ordering::Relaxed);
    }

    /// A resource hand-off was LOST: the mailbox was full, or the reaper
    /// is gone. The resource died on the spot -- and the node says so.
    ///
    /// The loss lands in the node's own column AND in the node's fault
    /// books: a BufferOverflow (the mailbox was full) or a
    /// ChannelDisconnected (the reaper is gone). Before this, the loss
    /// existed only in the sender's counter: invisible to the snapshot
    /// and to the node's telemetry.
    pub(crate) fn report_resource_loss(node: &Arc<NodeLedger>, disconnected: bool) {
        let kind = if disconnected {
            FaultKind::ChannelDisconnected
        } else {
            FaultKind::BufferOverflow
        };
        node.resource.lost.fetch_add(1, Ordering::Relaxed);
        let loc = core::panic::Location::caller();
        let mut inner = lock_ledger(node);
        let record = FaultRecord {
            context: 0,
            kind,
            node: inner.name.clone(),
            file: loc.file(),
            line: loc.line(),
            header: TransactionHeader::new(0, 0),
            detail: None,
            stage: 0,
            stage_label: None,
            queue_wait_ms: 0,
            elapsed_ms: 0,
            retry_count: 0,
        };
        let mut outcome = SnubberNode::record_locked(&mut inner, kind, 0);
        drop(inner);
        publish_fault_arc(node, &mut outcome, &record);
        SnubberNode::emit(outcome, record);
    }
}

#[cfg(feature = "std")]
pub(super) fn rollback_body_enter(ledger: &NodeLedger) -> usize {
    let me = ledger as *const NodeLedger as usize;
    ROLLBACK_BODY.try_with(|slot| slot.replace(me)).unwrap_or(0)
}

#[cfg(not(feature = "std"))]
pub(super) fn rollback_body_enter(_ledger: &NodeLedger) -> usize {
    0
}

#[cfg(feature = "std")]
pub(super) fn rollback_body_leave(prev: usize) {
    let _ = ROLLBACK_BODY.try_with(|slot| slot.set(prev));
}

#[cfg(not(feature = "std"))]
pub(super) fn rollback_body_leave(_prev: usize) {}

impl<'a> RollbackStamp<'a> {
    /// Begin a body: bumps the live counter, marks the rolling thread and
    /// registers the body in the node's live-body registry — one atomic
    /// RMW, one TLS write, one slot claim, and no clock read unless a
    /// budget armed it.
    ///
    /// The registry is what makes the phase view per-body: the old
    /// node-global `epoch`/`task_id`/clock scalars belonged to whichever
    /// body started LAST, so a watcher could read one body's age next to
    /// another body's identity.
    pub(super) fn begin(ledger: &'a NodeLedger, epoch: u64, task_id: u64, budget_ms: u64) -> Self {
        let mirror = &ledger.rollback;
        let armed_at_ms = if budget_ms > 0 { now_ms() } else { 0 };
        // Count FIRST: the body is running from this instruction on, and the
        // re-entry marker must see it.
        mirror.active.fetch_add(1, Ordering::Relaxed);
        // Register the body. The clock stamp is per body too: `IDLE_MS`
        // when no budget armed the clock, so an unarmed body never lends an
        // age to the next one (and a settled body never lends one at all —
        // it releases its slot on close).
        let stamped_ms = if budget_ms > 0 { armed_at_ms } else { IDLE_MS };
        let slot = mirror.bodies.claim(epoch, task_id, stamped_ms);
        let prev_body = rollback_body_enter(ledger);
        Self {
            ledger,
            armed_at_ms,
            budget_ms,
            prev_body,
            tls: true,
            billed: false,
            slot,
        }
    }

    /// Begin an ASYNC compensation body: the same registry slot, the same
    /// budget, but NO thread-local marker.
    ///
    /// The body spans an `.await`, so it does not own the thread: the
    /// executor may run other tasks on it, and the thread-local
    /// "inside a rollback body" pointer would then mark THEIR admissions
    /// as re-entrant. The registry slot and the budget are kept -- the
    /// async compensation IS a rollback body and the phase view must name
    /// it like any other.
    pub(super) fn begin_async(
        ledger: &'a NodeLedger,
        epoch: u64,
        task_id: u64,
        budget_ms: u64,
    ) -> Self {
        let mirror = &ledger.rollback;
        let armed_at_ms = if budget_ms > 0 { now_ms() } else { 0 };
        mirror.active.fetch_add(1, Ordering::Relaxed);
        let stamped_ms = if budget_ms > 0 { armed_at_ms } else { IDLE_MS };
        let slot = mirror.bodies.claim(epoch, task_id, stamped_ms);
        Self {
            ledger,
            armed_at_ms,
            budget_ms,
            prev_body: 0,
            tls: false,
            billed: false,
            slot,
        }
    }

    /// Close the window NOW and return the overrun, ms.
    ///
    /// Called right after the body returns, before the settle: the caller
    /// builds the `RollbackStall` record only when this is `Some`, so the
    /// hot path pays nothing for the verdict it rarely needs.
    pub(super) fn finish(&mut self) -> Option<u64> {
        if self.billed {
            return None;
        }
        self.billed = true;
        self.close()
    }

    /// Bring the counter (and the TLS marker) home exactly once, bill the
    /// duration when a budget armed the clock, and name an overrun.
    pub(super) fn close(&mut self) -> Option<u64> {
        let mirror = &self.ledger.rollback;
        // Release the slot FIRST. The body is done, so its record must stop
        // answering for it before the counter drops: a body that kept its
        // slot would go on naming a SETTLED transaction, and its clock
        // stamp would be the age the next body inherits — the false
        // `RollbackStall` this registry exists to prevent. Only the owner
        // of a slot releases it, so this store cannot race a claim.
        if let Some(slot) = self.slot.take() {
            mirror.bodies.release(slot);
        }
        mirror.active.fetch_sub(1, Ordering::Relaxed);
        if self.tls {
            rollback_body_leave(self.prev_body);
        }
        if self.budget_ms == 0 {
            return None;
        }
        let elapsed = now_ms().saturating_sub(self.armed_at_ms);
        let _ = mirror.max_ms.fetch_max(elapsed, Ordering::Relaxed);
        if elapsed > self.budget_ms {
            mirror.stalls.fetch_add(1, Ordering::Relaxed);
            Some(elapsed)
        } else {
            None
        }
    }
}

impl Drop for RollbackStamp<'_> {
    fn drop(&mut self) {
        if !self.billed {
            self.billed = true;
            // A panicking body has no caller-side `finish()`; the books
            // still come home, but no verdict is minted for an unwind.
            let _ = self.close();
        }
    }
}

/// Hard slot invariant (ALWAYS active, release-safe — never `debug_assert`).
/// `EvictOldest` admission deliberately overbooks by one, so the legal
/// ceiling is `max + 1`. Everything else clamps hard: counters use
/// `saturating_add/sub` everywhere, this is the back-stop that repairs
/// a torn state instead of vanishing in `--release`.
///
/// F38: the occupancy lives in the lock-free admission book. The CLAIM
/// path enforces the ceiling BY CONSTRUCTION (the compare-exchange
/// refuses a full book), so this is the REPAIR that runs on the
/// poison-recovery path: a torn state is repaired, never trusted.
#[inline]
pub(super) fn hard_clamp_slots(inner: &mut NodeInner) {
    let slot_ceiling = inner.max_in_flight.saturating_add(1);
    inner.admission.clamp(slot_ceiling);
}

/// Free helper for `TrackedGuard` paths (no `self: SnubberNode` there —
/// only `Arc<Mutex<NodeInner>>`). Same ZERO-PANIC rule: clones BEFORE
/// the second lock, pointer moves under it.
/// Poison-tolerant lock of the node ledger. Shared by every settle and
/// publish site: on poisoning, recover via `into_inner()`, tick one
/// `poison_recoveries` and clamp the slots so the breaker never reads a
/// torn write. Mirrors `SnubberNode::lock`.
pub(super) fn lock_ledger(ledger: &NodeLedger) -> std::sync::MutexGuard<'_, NodeInner> {
    match ledger.books.lock() {
        Ok(g) => g,
        Err(poison) => {
            let mut g = poison.into_inner();
            g.stats.poison_recoveries = g.stats.poison_recoveries.saturating_add(1);
            hard_clamp_slots(&mut g);
            g
        }
    }
}

/// Record a named `RollbackStall`: the body RETURNED, only late.
///
/// Same pipeline as every other fault — `reported[]` bump, policy,
/// console budget, flight ring — so the ring entry is the observable
/// "which transaction sat inside a rollback body" signal, next to the
/// lock-free [`RollbackPhase`] view.
pub(super) fn record_rollback_stall(node: &Arc<NodeLedger>, site: RollbackStallSite) {
    let mut inner = lock_ledger(node);
    let record = FaultRecord {
        context: 0,
        kind: FaultKind::RollbackStall,
        node: inner.name.clone(),
        file: site.file,
        line: site.line,
        header: site.header,
        detail: Some(FaultDetail::Static("rollback overran budget")),
        stage: site.stage,
        stage_label: site.stage_label,
        queue_wait_ms: site.queue_wait_ms,
        elapsed_ms: site.elapsed_ms,
        retry_count: site.retry_count,
    };
    let mut outcome = SnubberNode::record_locked(&mut inner, FaultKind::RollbackStall, 0);
    drop(inner);
    publish_fault_arc(node, &mut outcome, &record);
    SnubberNode::emit(outcome, record);
}

pub(super) fn publish_fault_arc(
    node: &Arc<NodeLedger>,
    outcome: &mut ReportOutcome,
    record: &FaultRecord,
) {
    outcome.snapshot.last_fault = Some(record.clone());
    // The same column as in `publish_fault`: the ledger holds a handle to
    // the counter the node handle bumps, so the snapshot a hook reads says
    // the truth (the counter is deliberately outside the mutex).
    outcome.snapshot.memory_rejections = node.memory_rejections.load(Ordering::Relaxed);
    let owned = record.clone();
    let slot = FlightSlot {
        kind: record.kind,
        epoch: record.header.epoch,
        task_id: record.header.task_id,
        file: record.file,
        line: record.line,
    };
    {
        let mut inner = lock_ledger(node);
        inner.stats.last_fault = Some(owned);
        push_flight_inner(&mut inner, slot);
    }
}

//! permits.rs — The permits: the perimeter ticket and the lease permit.

use super::*;

use super::ledger::{lock_ledger, publish_fault_arc};
use super::profile::streak_trip_locked;
use super::settle::note_outcome;

impl SlotPermit {
    /// Build an ARMED ticket (crate-internal: the admission paths).
    ///
    /// The constructor is crate-internal on purpose: the ticket's EXITS
    /// are the public API, and a ticket that could be minted outside an
    /// admission would let a caller own a slot the node never counted.
    pub(crate) fn armed(node: Arc<NodeLedger>, arming: TicketArming) -> Self {
        Self {
            node,
            header: arming.header,
            file: arming.file,
            line: arming.line,
            lane: arming.lane,
            state: TicketState::Armed,
            is_probe: arming.is_probe,
            passthrough: arming.passthrough,
        }
    }

    /// The admission coordinates of this ticket.
    #[must_use]
    pub fn header(&self) -> &TransactionHeader {
        &self.header
    }

    /// SUCCESS: the work finished. The lock-free settle.
    ///
    /// The committed column moves, the failure streak resets (a success
    /// wipes the streak, whatever it was) and the slot is released --
    /// or TRANSFERRED to a queued waiter, so a fresh arrival cannot
    /// barge in front of the queue.
    ///
    /// No mutex, no allocation, no `FaultRecord`.
    pub fn commit(mut self) {
        self.state = TicketState::Committed;
        let node = &self.node;
        if self.passthrough {
            return;
        }
        node.admission.tickets.committed();
        let book = &node.admission;
        let waker = if self.is_probe || book.failure_window() > 0 {
            // A probe closes the breaker, and an armed window has to
            // CLOSE a batch: both are locked paths.
            let mut inner = lock_ledger(node);
            book.reset_streak();
            note_outcome(&mut inner, false);
            if self.is_probe {
                book.set_breaker(BreakerState::Closed);
                inner.half_open_probe = false;
            }
            let transferred = release_slot_inner(&mut inner, self.lane);
            let waker = hand_off_slot(&mut inner, transferred);
            // The node lock is released BEFORE the wake (PHASE B).
            drop(inner);
            waker
        } else {
            // F42: the streak reset goes FIRST -- the success that freed
            // the slot happened BEFORE any failure that slips into it.
            book.reset_streak();
            let transferred = book.release_or_transfer(self.lane);
            if book.in_flight() == 0 {
                // The node drained: the preempt request must not outlive
                // the occupancy it was raised for.
                book.set_preempt_requested(false);
            }
            if transferred {
                // The slot is already counted for the waiter: hand it over.
                let mut inner = lock_ledger(node);
                let waker = hand_off_slot(&mut inner, true);
                drop(inner);
                waker
            } else {
                None
            }
        };
        if let Some(w) = waker {
            w.wake();
        }
    }

    /// The BACKEND failed: the normal fault path.
    ///
    /// The kind is the caller's NAME for the failure: the crate never
    /// invents a category it cannot book, so until a dedicated kind
    /// exists for it the application picks the closest existing one (a
    /// timeout is a [`FaultKind::Timeout`], a dead backend connection
    /// is a [`FaultKind::ChannelDisconnected`]).
    ///
    /// The fault is booked like any other: the mutex, a
    /// [`FaultRecord`], the failure streak (so the breaker can open),
    /// the policy table. The slot is released exactly once.
    pub fn fail(mut self, kind: FaultKind) {
        self.state = TicketState::Failed;
        let node = &self.node;
        if self.passthrough {
            return;
        }
        node.admission.tickets.failed();
        let record = self.fault_record(kind);
        let mut inner = lock_ledger(node);
        if matches!(kind, FaultKind::ImplicitDrop) {
            inner.stats.implicit_drops = inner.stats.implicit_drops.saturating_add(1);
        }
        note_outcome(&mut inner, true);
        streak_trip_locked(&mut inner);
        if self.is_probe {
            // The probe failed: downstream is still degraded -> back to Open.
            inner.admission.set_breaker(BreakerState::Open);
            inner.half_open_probe = false;
        }
        let mut outcome = SnubberNode::record_locked(&mut inner, kind, 0);
        let transferred = release_slot_inner(&mut inner, self.lane);
        let waker = hand_off_slot(&mut inner, transferred);
        // The node lock is released BEFORE the wake (PHASE B).
        drop(inner);
        publish_fault_arc(node, &mut outcome, &record);
        SnubberNode::emit(outcome, record);
        if let Some(w) = waker {
            w.wake();
        }
    }

    /// The CLIENT left: a benign exit.
    ///
    /// A known 4xx, a cancelled request, a client that hung up BEFORE
    /// the handler could say anything. It is NOT a failure of the
    /// service: one lock-free counter, no streak, no `FaultRecord`, no
    /// mutex.
    ///
    /// This is the explicit twin of the bare Drop on a
    /// [`BenignExits::ClientSide`] node -- the caller knows the exit
    /// was client-side, so it says so instead of letting the Drop guess.
    pub fn cancel(mut self) {
        self.settle_benign();
    }

    /// Build the fault record for this exit (PHASE B: no lock held).
    pub(super) fn fault_record(&self, kind: FaultKind) -> FaultRecord {
        FaultRecord {
            kind,
            node: self.node.name.clone(),
            file: self.file,
            line: self.line,
            header: self.header,
            detail: None,
            stage: 0,
            stage_label: None,
            queue_wait_ms: 0,
            elapsed_ms: 0,
            retry_count: 0,
            context: 0,
        }
    }

    /// The benign settle: ONE lock-free counter and the slot release.
    ///
    /// No mutex, no allocation, no `FaultRecord`, no lease event, no
    /// streak: the exit is counted, nothing else happens.
    pub(super) fn settle_benign(&mut self) {
        self.state = TicketState::Cancelled;
        let node = &self.node;
        if self.passthrough {
            return;
        }
        node.admission.tickets.benign();
        let book = &node.admission;
        let transferred = book.release_or_transfer(self.lane);
        if book.in_flight() == 0 {
            book.set_preempt_requested(false);
        }
        if transferred {
            // The slot is already counted for the waiter: hand it over.
            let mut inner = lock_ledger(node);
            let waker = hand_off_slot(&mut inner, true);
            drop(inner);
            if let Some(w) = waker {
                w.wake();
            }
        }
    }

    /// The FAIL-CLOSED settle: a bare Drop on a strict node.
    ///
    /// The exit nobody declared is a BUG, and it is booked exactly like
    /// a forgotten guard: a `FaultRecord`, the failure streak, the
    /// policy table. The slot is released exactly once.
    pub(super) fn settle_fail_closed(&mut self) {
        self.state = TicketState::Failed;
        let node = &self.node;
        if self.passthrough {
            return;
        }
        node.admission.tickets.failed();
        let record = self.fault_record(FaultKind::ImplicitDrop);
        let mut inner = lock_ledger(node);
        inner.stats.implicit_drops = inner.stats.implicit_drops.saturating_add(1);
        note_outcome(&mut inner, true);
        streak_trip_locked(&mut inner);
        if self.is_probe {
            inner.admission.set_breaker(BreakerState::Open);
            inner.half_open_probe = false;
        }
        let mut outcome = SnubberNode::record_locked(&mut inner, FaultKind::ImplicitDrop, 0);
        let transferred = release_slot_inner(&mut inner, self.lane);
        let waker = hand_off_slot(&mut inner, transferred);
        // The node lock is released BEFORE the wake (PHASE B).
        drop(inner);
        publish_fault_arc(node, &mut outcome, &record);
        SnubberNode::emit(outcome, record);
        if let Some(w) = waker {
            w.wake();
        }
    }
}

impl core::fmt::Debug for SlotPermit {
    /// A summary, never the ledger: the ticket is a SLOT, and the node's
    /// books are read through the node methods.
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("SlotPermit")
            .field("header", &self.header)
            .field("lane", &self.lane)
            .field("state", &self.state)
            .finish()
    }
}

impl Drop for SlotPermit {
    /// Nobody declared the exit: the node's POLICY decides what it means.
    ///
    /// Fail-closed by default (the exit is a bug, booked as an
    /// `ImplicitDrop`); on a `BenignExits::ClientSide` node it is a
    /// client-side exit (one lock-free counter, no mutex).
    fn drop(&mut self) {
        if self.state != TicketState::Armed {
            return;
        }
        let policy = self.node.benign_exits;
        match policy {
            BenignExits::ClientSide => self.settle_benign(),
            BenignExits::Strict => self.settle_fail_closed(),
        }
    }
}

impl LeasePermit {
    /// The priority lane this slot was counted in.
    #[must_use]
    pub fn lane(&self) -> usize {
        self.lane
    }

    /// Mark the compensation as DONE: the delivery is settled.
    ///
    /// Crate-internal: LeaseDelivery::settle_compensated calls it right
    /// before the permit drops.
    pub(crate) fn mark_compensated(&mut self) {
        self.compensated = true;
    }

    /// The permit is not a DELIVERY: no reaper is bound, so there is
    /// nothing to acknowledge and no delivery column may move.
    ///
    /// Crate-internal: `emit_lease` calls it on the no-reaper path, where
    /// the permit's only job is to bring the slot home.
    pub(crate) fn unbook(&mut self) {
        self.counted = false;
    }
}

impl core::fmt::Debug for LeasePermit {
    /// A summary, never the ledger: the permit is a SLOT, and the node's
    /// books are read through `stats()`.
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("LeasePermit")
            .field("lane", &self.lane)
            .finish()
    }
}

impl Drop for LeasePermit {
    fn drop(&mut self) {
        let node = Arc::clone(&self.node);
        let lane = self.lane;
        // The delivery's OUTCOME is booked BEFORE the slot moves: a
        // reaper that compensated and a reaper that gave up must NOT look
        // the same in the node's books.
        //
        // A permit that never became a DELIVERY (no reaper was bound) books
        // nothing: there was no acknowledgement to miss.
        if self.counted {
            node.lease.book(self.compensated);
        }
        // F44: the release and the question "is somebody waiting?" are ONE
        // atomic step -- a queued waiter inherits the slot, so a fresh
        // arrival cannot barge in front of it.
        let book = Arc::clone(&node.admission);
        let transferred = book.release_or_transfer(lane);
        if book.in_flight() == 0 {
            // The node drained: the preempt request must not outlive the
            // occupancy it was raised for.
            book.set_preempt_requested(false);
        }
        if transferred {
            // The slot is already counted for the waiter: hand it over.
            let mut inner = lock_ledger(&node);
            let waker = hand_off_slot(&mut inner, true);
            // The node lock is released BEFORE the wake (PHASE B).
            drop(inner);
            if let Some(w) = waker {
                w.wake();
            }
        }
    }
}

//! admission.rs — The admission pipeline: every way in, and the scoped transactions.

use super::*;

use super::settle::{console_attached, needs_stamp, note_outcome, refill_tokens};

impl SnubberNode {
    // [ANCHOR: LOW_LEVEL_ENTRY] — thin low-level wrappers: explicit epoch /
    // explicit task-id / no_alloc flavours over the same enter_inner.
    /// ⚠️ *Low-level primitive.* If you are building a background worker or
    /// daemon, prefer the canonical [`Self::arm_probe_auto`].
    ///
    /// Arm a tracked guard: breaker + epoch + bulkhead checks, then arm.
    ///
    /// On success returns a [`TrackedGuard`] that settles the books on
    /// `commit` / `abort` / implicit `Drop` with `#[track_caller]`
    /// coordinates of THIS call site (the arming line).
    ///
    /// Lane is `Normal`. For the emergency lane use
    /// [`enter_with_priority`](Self::enter_with_priority).
    #[track_caller]
    pub fn enter<F: FnOnce()>(
        &self,
        epoch: u64,
        task_id: u64,
        rollback: F,
    ) -> Result<TrackedGuard<F>, EnterError> {
        self.enter_inner(epoch, task_id, CoordSpace::Caller, None, rollback)
    }

    /// Arm a tracked guard on an explicit priority lane (Phase 1).
    ///
    /// ⚠️ *Low-level primitive.* If you are building a background worker or
    /// daemon, prefer the canonical [`Self::arm_probe_auto`].
    ///
    /// Same breaker → epoch → bulkhead → queue → commit pipeline as
    /// [`enter`](Self::enter); the lane is stamped on the guard
    /// (`TrackedGuard::priority`). Occupancy that matches the configured
    /// [`PreemptPolicy`] victim set (default: `Critical` over pure
    /// `Background`) files a cooperative preempt request instead of
    /// bouncing: the node flips `preempt_requested` (lock released!),
    /// counts one `Preempted`, and the caller retries — the victims
    /// observe `Directive::Preempted` on their own `TaskConduit` and
    /// yield themselves (R5, zero deadlock).
    #[track_caller]
    pub fn enter_with_priority<F: FnOnce()>(
        &self,
        priority: Priority,
        epoch: u64,
        task_id: u64,
        rollback: F,
    ) -> Result<TrackedGuard<F>, EnterError> {
        let loc = core::panic::Location::caller();
        let header = TransactionHeader::new(epoch, task_id);
        let node_name = self.name.clone();
        let arming = FaultRecord {
            context: 0,
            kind: FaultKind::ImplicitDrop,
            node: node_name,
            file: loc.file(),
            line: loc.line(),
            header,
            detail: None,
            stage: 0,
            stage_label: None,
            queue_wait_ms: 0,
            elapsed_ms: 0,
            retry_count: 0,
        };
        self.enter_armed_with_priority(arming, priority, CoordSpace::Caller, rollback)
    }

    /// Cooperative preempt request pending? (Phase 1 diagnostics.)
    ///
    /// `true` after a `Critical` admission found pure-`Background`
    /// occupancy; cleared when a victim settles or a `Critical` is
    /// admitted. Workers poll this (or their `TaskConduit`) at the
    /// points they CAN reach — the node never forces (R5).
    #[must_use]
    pub fn preempt_requested(&self) -> bool {
        self.admission.preempt_requested()
    }

    /// Live priority histogram: armed guards per lane
    /// `[Background, Normal, Critical]` (Phase 1 diagnostics).
    #[must_use]
    pub fn lane_in_flight(&self) -> [usize; 3] {
        self.admission.lanes()
    }

    /// Live occupancy: armed guards PLUS outstanding reservations.
    ///
    /// The depth gauge for the bulkhead, read lock-free (one atomic load,
    /// no ledger lock) — a supervisor may poll it while admissions run.
    /// It is a GAUGE, not a book: the accounting columns live in
    /// the `stats()` snapshot.
    #[must_use]
    pub fn in_flight(&self) -> usize {
        self.admission.in_flight()
    }

    /// Tickets admitted on this node (the ticket's own ledger).
    ///
    /// The ticket keeps its OWN four columns: the guard's books describe
    /// guard transactions, and the cold frame derives its depth from
    /// them. These counters are NODE-level (the way
    /// [`compensated_deliveries`](Self::compensated_deliveries) lives)
    /// and do NOT ride in the frozen v8 frame.
    #[must_use]
    pub fn slot_started(&self) -> u64 {
        self.inner.admission.tickets.started.load(Ordering::Relaxed)
    }

    /// Tickets that finished successfully (`commit`).
    #[must_use]
    pub fn slot_committed(&self) -> u64 {
        self.inner
            .admission
            .tickets
            .committed
            .load(Ordering::Relaxed)
    }

    /// Tickets whose exit was booked as a fault (`fail`, or a bare Drop
    /// on a strict node).
    #[must_use]
    pub fn slot_failed(&self) -> u64 {
        self.inner.admission.tickets.failed.load(Ordering::Relaxed)
    }

    /// Tickets that exited as a client-side exit (`cancel`, or a bare
    /// Drop on a [`BenignExits::ClientSide`] node).
    #[must_use]
    pub fn slot_benign_releases(&self) -> u64 {
        self.inner.admission.tickets.benign.load(Ordering::Relaxed)
    }

    /// Tickets still in flight (admitted, not settled).
    ///
    /// The ticket's equation:
    /// `slot_started == slot_committed + slot_failed + slot_benign_releases + slot_live`.
    #[must_use]
    pub fn slot_live(&self) -> u64 {
        self.slot_started()
            .saturating_sub(self.slot_committed())
            .saturating_sub(self.slot_failed())
            .saturating_sub(self.slot_benign_releases())
    }

    /// The shared ledger (crate-internal).
    ///
    /// The node-bound resource channel's teardown token decrements the
    /// pending-teardown gauge through it: one ledger, one gauge.
    pub(crate) fn ledger(&self) -> &Arc<NodeLedger> {
        &self.inner
    }

    /// Configured preemption victim set (Phase 1 diagnostics).
    #[must_use]
    pub fn preempt_policy(&self) -> PreemptPolicy {
        self.lock().preempt_policy
    }

    /// Ask the junior occupants to yield (Phase 1, cooperative).
    ///
    /// Sets `preempt_requested` + counts one `Preempted` (own column,
    /// operational shedding, never trips the breaker) when the node's
    /// occupancy matches the configured [`PreemptPolicy`] victim set.
    /// Otherwise a no-op returning `false`. The caller (a senior
    /// admission path) releases the lock and retries — victims settle
    /// themselves via their own conduits.
    pub fn request_preempt(&self) -> bool {
        let mut inner = self.lock();
        if !preempt_victims(&inner, Priority::Critical) {
            return false;
        }
        if inner.admission.preempt_requested() {
            return true;
        }
        inner.admission.set_preempt_requested(true);
        let detail = match inner.preempt_policy {
            PreemptPolicy::BackgroundOnly => "critical over background",
            PreemptPolicy::StrictSenior => "strictly senior over junior lanes",
        };
        let mut outcome = Self::record_locked(&mut inner, FaultKind::Preempted, 7);
        drop(inner);
        let record = FaultRecord {
            context: 0,
            kind: FaultKind::Preempted,
            node: self.name.clone(),
            file: file!(),
            line: line!(),
            header: TransactionHeader::new(0, 0),
            detail: Some(FaultDetail::Static(detail)),
            stage: 0,
            stage_label: None,
            queue_wait_ms: 0,
            elapsed_ms: 0,
            retry_count: 0,
        };
        self.publish_fault(&mut outcome, &record);
        Self::emit(outcome, record);
        true
    }

    /// ⚠️ *Low-level primitive.* If you are building a background worker or
    /// daemon, prefer the canonical [`Self::arm_probe_auto`].
    ///
    /// Arm a tracked guard in an EXPLICIT generation (Path-1 supervisor).
    ///
    /// Same breaker + epoch + bulkhead pipeline as [`SnubberNode::enter`],
    /// but the header carries `generation` from the supervisor's
    /// [`GenerationClock`](crate::GenerationClock): a restarted worker
    /// re-handshakes (`gen+1, epoch=1`) instead of wedging on the dead
    /// lineage's `last_seen`. Packets from previous generations are rejected by
    /// the gate itself. Coordinates are THIS call site.
    #[track_caller]
    pub fn enter_with_generation<F: FnOnce()>(
        &self,
        generation: u64,
        epoch: u64,
        task_id: u64,
        rollback: F,
    ) -> Result<TrackedGuard<F>, EnterError> {
        let loc = core::panic::Location::caller();
        let header = TransactionHeader::with_generation(generation, epoch, task_id);
        let node_name = self.name.clone();
        let arming = FaultRecord {
            context: 0,
            kind: FaultKind::ImplicitDrop,
            node: node_name,
            file: loc.file(),
            line: loc.line(),
            header,
            detail: None,
            stage: 0,
            stage_label: None,
            queue_wait_ms: 0,
            elapsed_ms: 0,
            retry_count: 0,
        };
        self.enter_armed(arming, CoordSpace::Caller, rollback)
    }

    /// ⚠️ *Low-level primitive.* If you are building a background worker or
    /// daemon, prefer the canonical [`Self::arm_probe_auto`].
    ///
    /// Arm a NAMEABLE guard: same breaker + epoch + bulkhead pipeline as
    /// [`SnubberNode::enter`], but the rollback is boxed once at arming
    /// time and the returned [`ErasedGuard`](crate::ErasedGuard) fits
    /// struct fields (`struct App { hold: Option<ErasedGuard> }`).
    ///
    /// PROBE admission: the slot + epoch are reserved through the REAL
    /// pipeline and the slot is released AT ENTRY, without booking a
    /// success. The returned erased guard owns ONLY the user's rollback.
    /// Consequences (honest, not hidden):
    /// * `commit()` on the erased guard disarms the rollback and books
    ///   the outcome THEN: `committed += 1`, one window outcome, failure
    ///   streak reset. Nothing is booked at admission, so a guard that
    ///   never commits cannot inflate the success rate.
    /// * `Drop` without `commit` runs the user's rollback — the hardware
    ///   is still protected; the slot was already released at admission,
    ///   the node books one planned abort (`explicit_aborts += 1`, so the
    ///   depth gauge balances) and no phantom implicit-drop.
    /// * If the admission landed while the breaker was HalfOpen, the
    ///   probe settles with the ERASED guard's outcome: `commit()` →
    ///   Closed, drop/abort → Open (a failed probe re-opens — the
    ///   downstream was NOT healthy).
    /// * The bulkhead ceiling applies at ADMISSION only: the slot is
    ///   released there, so LIVE erased guards are not bounded by
    ///   `max_in_flight`. Use [`Self::enter_erased`] when the
    ///   ceiling must bound live transactions.
    ///
    /// Use `enter` when you need typed per-guard settle accounting; use
    /// `arm_probe` when the guard must LIVE in a struct but must not
    /// hold a slot.
    ///
    /// Requires `alloc` (the box). Coordinates are THIS call site.
    #[track_caller]
    #[cfg(feature = "alloc")]
    pub fn arm_probe<F: FnOnce() + Send + 'static>(
        &self,
        epoch: u64,
        task_id: u64,
        rollback: F,
    ) -> Result<crate::ErasedGuard<crate::ProbeSlot>, EnterError> {
        self.arm_erased::<crate::ProbeSlot, _>(epoch, task_id, CoordSpace::Caller, rollback)
    }

    /// Arm a NAMEABLE guard that HOLDS its bulkhead slot until settle.
    ///
    /// Same breaker + epoch + bulkhead pipeline, same boxed rollback and
    /// same deferred probe settlement as [`Self::arm_probe`] — the one
    /// difference is the slot: it is NOT released at entry. Consequences:
    /// * `max_in_flight` becomes a real ceiling for LIVE erased
    ///   transactions: a second admission past it is refused with
    ///   [`EnterError::BulkheadFull`] (the caller is the queue, exactly as
    ///   on the sync path).
    /// * `commit()`, `abort()` and `Drop` each release exactly ONE slot
    ///   and wake one parked `enter_async` waiter; the release is booked
    ///   in the same lock as the outcome, so `in_flight` never leaks and
    ///   never double-books.
    /// * A panicking user rollback still settles first (the guard's
    ///   `catch_unwind` swallows the panic; the slot comes home).
    ///
    /// Requires `alloc` (the box). Coordinates are THIS call site.
    #[track_caller]
    #[cfg(feature = "alloc")]
    pub fn enter_erased<F: FnOnce() + Send + 'static>(
        &self,
        epoch: u64,
        task_id: u64,
        rollback: F,
    ) -> Result<crate::ErasedGuard<crate::HoldingSlot>, EnterError> {
        self.arm_erased::<crate::HoldingSlot, _>(epoch, task_id, CoordSpace::Caller, rollback)
    }

    /// Shared admission for both erased flavours: the [`SlotKind`] decides
    /// whether the bulkhead slot is kept (`Some(lane)`) or released at
    /// entry, so the flag and the returned type cannot disagree.
    ///
    /// [`SlotKind`]: crate::SlotKind
    #[track_caller]
    #[cfg(feature = "alloc")]
    pub(super) fn arm_erased<K: crate::SlotKind, F: FnOnce() + Send + 'static>(
        &self,
        epoch: u64,
        task_id: u64,
        space: CoordSpace,
        rollback: F,
    ) -> Result<crate::ErasedGuard<K>, EnterError> {
        let hold = K::HOLDS_SLOT;
        // Pass-through transit: count lock-free, drop the user rollback
        // UNINVOKED, hand back an empty erased guard (its Drop runs `|| {}`,
        // a no-op — hardware stays dirty by construction). No probe, no
        // slot, no EpochGate. The `epoch`/`task_id` args are ignored.
        if self.passthrough {
            self.passthrough_admissions.fetch_add(1, Ordering::Relaxed);
            let _ = rollback;
            let _ = (epoch, task_id);
            return Ok(crate::ErasedGuard::<K>::settled_noop());
        }
        // Single admission: reserve slot + epoch, settle the probe so the
        // books are clean, then hand the user a nameable rollback owner.
        // Rejection returns BEFORE boxing: zero cost on the cold path.
        // The admission guard's probe role is DEFERRED, not consumed
        // here: a throwaway `commit()` would close the breaker while
        // the real transaction's outcome is still unknown. The erased
        // guard settles the breaker when ITS outcome lands (commit →
        // Closed, drop/abort → Open — a failed probe re-opens).
        let probed = self.enter_inner(epoch, task_id, space, None, || {})?;
        let (was_probe, held_lane) = {
            let mut g = probed;
            let was_probe = g.is_probe;
            g.is_probe = false;
            // Probe: release the slot now WITHOUT booking a success. A
            // throwaway `commit()` used to write `committed += 1` and a
            // clean breaker outcome before any work ran, inflating
            // `success_rate_per_mille` and resetting the failure streak.
            // Holding: keep the slot; the lane comes back for the settle.
            let lane = g.settle_erased_arm(!hold);
            (was_probe, if hold { Some(lane) } else { None })
        };
        let node = self.clone();
        let loc = core::panic::Location::caller();
        Ok(crate::ErasedGuard::<K>::from_settle(Box::new(
            ErasedTransaction {
                node,
                was_probe,
                held_lane,
                epoch,
                task_id,
                loc,
                rollback: Some(rollback),
                token: None,
            },
        )))
    }

    /// Next monotonically minted sequence ticket for this node (lock-free `AtomicU64`).
    ///
    /// `Relaxed` is deliberate: `fetch_add` still returns a unique value
    /// from one total modification order, which is all the ticket needs.
    /// Two threads may call it in a different order than their admissions
    /// reach the node — no memory ordering can turn a ticket into a
    /// wall-clock stamp.
    ///
    /// The ticket is a COORDINATE, not a wire epoch: it names one
    /// transaction in the flight tape and the fault records. It lives in
    /// the crate's own space and is NOT policed by the [`EpochGate`] —
    /// the gate is the WIRE's gate, and two producers sharing one counter
    /// is what used to shed live transactions as stale.
    ///
    /// [`EpochGate`]: crate::EpochGate
    #[inline]
    pub fn next_sequence(&self) -> u64 {
        self.auto_seq.fetch_add(1, Ordering::Relaxed)
    }

    /// ⚠️ *Low-level primitive.* If you are building a background worker or
    /// daemon, prefer the canonical [`Self::arm_probe_auto`].
    ///
    /// Arm a tracked guard with automatic monotonic sequence minting.
    #[track_caller]
    pub fn enter_auto<F: FnOnce()>(&self, rollback: F) -> Result<TrackedGuard<F>, EnterError> {
        let seq = self.next_sequence();
        self.enter_inner(seq, seq, CoordSpace::Minted, None, rollback)
    }

    /// Admit ONE perimeter request: a slot ticket.
    ///
    /// The HTTP-perimeter primitive: the cheapest admission the crate has
    /// (ONE compare-exchange, no mutex, no allocation), with a four-way
    /// exit contract (commit / fail / cancel / the declared bare Drop).
    ///
    /// The rules:
    /// * AUTO coordinates (minted): no wire epoch, no profiler, no
    ///   closure, no stages -- a ticket is one request;
    /// * the LOCK-FREE fast path is taken when the node has no rate
    ///   limiter, the overbooking policy is `RejectNew`, the horizon is
    ///   not reached and the breaker is Closed;
    /// * every refusal is booked EXACTLY ONCE by the locked path (the
    ///   fast path never books a fault, it only steps aside).
    ///
    /// The refusals are the guard's: `BulkheadFull`, `BreakerOpen`,
    /// `RateLimited`, `MemoryPressure`.
    #[track_caller]
    pub fn admit_slot(&self) -> Result<SlotPermit, EnterError> {
        let loc = core::panic::Location::caller();
        self.admit_slot_inner(loc)
    }

    /// The admission core of the ticket (PHASE A/B/C, no duplication).
    pub(super) fn admit_slot_inner(
        &self,
        loc: &'static core::panic::Location<'static>,
    ) -> Result<SlotPermit, EnterError> {
        let seq = self.next_sequence();
        let header = TransactionHeader::new(seq, seq);
        let lane = Priority::Normal.code() as usize;
        // Pass-through transit (canary law, sealed at build): open doors
        // -- count lock-free, book nothing, hand back a ticket that
        // settles to no-op.
        if self.passthrough {
            self.passthrough_admissions.fetch_add(1, Ordering::Relaxed);
            return Ok(SlotPermit::armed(
                Arc::clone(&self.inner),
                TicketArming {
                    header,
                    file: loc.file(),
                    line: loc.line(),
                    lane,
                    is_probe: false,
                    passthrough: true,
                },
            ));
        }
        // Memory pressure refuses BEFORE the mutex (same law as the
        // guard): one relaxed flag bump, no lock contention with a
        // watchdog that may be snapshotting.
        if self.memory_pressure.load(Ordering::Acquire) {
            self.memory_rejections.fetch_add(1, Ordering::Relaxed);
            return Err(EnterError::MemoryPressure);
        }
        // Re-entrancy law: an attempt from inside THIS node's own
        // rollback body (same thread) is refused -- the body already
        // holds a slot.
        if let Some(err) = self.note_reentry() {
            return Err(err);
        }
        // LOCK-FREE FAST PATH: no rate limiter, no overbooking, the
        // horizon is not reached and the breaker is Closed -> ONE
        // compare-exchange claims the slot and the node mutex is never
        // touched.
        //
        // The locked path below owns EVERY refusal: the fast path never
        // books a fault, it only steps aside.
        if self.rate_per_sec == 0
            && self.overflow == OverflowPolicy::RejectNew
            && !(self.admission_horizon > 0 && self.admission.in_flight() >= self.admission_horizon)
            && self.admission.try_claim_slot(self.max_in_flight, lane)
        {
            return Ok(SlotPermit::armed(
                Arc::clone(&self.inner),
                TicketArming {
                    header,
                    file: loc.file(),
                    line: loc.line(),
                    lane,
                    is_probe: false,
                    passthrough: false,
                },
            ));
        }
        // The clock is read BEFORE the mutex: the token bucket must not
        // call it while the node books are locked.
        let entered_at_ms = if self.rate_per_sec > 0 { now_ms() } else { 0 };
        let mut inner = self.lock();
        // 1. Breaker: OPEN fails fast; HALF_OPEN admits exactly one probe.
        match inner.admission.breaker() {
            BreakerState::Open => {
                let mut outcome = Self::record_locked(&mut inner, FaultKind::BreakerOpen, 1);
                drop(inner);
                let record = FaultRecord {
                    kind: FaultKind::BreakerOpen,
                    ..self.ticket_arming(header, loc)
                };
                self.publish_fault(&mut outcome, &record);
                Self::emit(outcome, record);
                return Err(EnterError::BreakerOpen);
            }
            BreakerState::HalfOpen => {
                if inner.half_open_probe {
                    let mut outcome = Self::record_locked(&mut inner, FaultKind::BreakerOpen, 1);
                    drop(inner);
                    let record = FaultRecord {
                        kind: FaultKind::BreakerOpen,
                        ..self.ticket_arming(header, loc)
                    };
                    self.publish_fault(&mut outcome, &record);
                    Self::emit(outcome, record);
                    return Err(EnterError::BreakerOpen);
                }
                inner.half_open_probe = true;
            }
            BreakerState::Closed => {}
        }
        // 2. Horizon gauge: telemetry only -- the admission is NOT
        // refused here (counting a bulkhead rejection would double-book
        // an admission that goes on to succeed).
        if inner.admission_horizon > 0 && inner.admission.in_flight() >= inner.admission_horizon {
            let mut outcome = Self::record_telemetry_locked(&mut inner, FaultKind::BufferOverflow);
            drop(inner);
            let record = FaultRecord {
                kind: FaultKind::BufferOverflow,
                ..self.ticket_arming(header, loc)
            };
            self.publish_fault(&mut outcome, &record);
            Self::emit(outcome, record);
            inner = self.lock();
        }
        // 3. Token bucket: at most rate_per_sec admissions per second.
        if inner.rate_per_sec > 0 {
            let rate = inner.rate_per_sec;
            let (last_ms, tokens) =
                refill_tokens(inner.rate_last_ms, inner.rate_tokens, entered_at_ms, rate);
            inner.rate_last_ms = last_ms;
            inner.rate_tokens = tokens;
            if inner.rate_tokens < 1.0 {
                if inner.admission.breaker() == BreakerState::HalfOpen {
                    inner.half_open_probe = false;
                }
                let mut outcome = Self::record_locked(&mut inner, FaultKind::RateLimited, 6);
                drop(inner);
                let record = FaultRecord {
                    kind: FaultKind::RateLimited,
                    ..self.ticket_arming(header, loc)
                };
                self.publish_fault(&mut outcome, &record);
                Self::emit(outcome, record);
                return Err(EnterError::RateLimited);
            }
            inner.rate_tokens -= 1.0;
        }
        // 4. PHASE C (commit): the slot is RESERVED first -- the
        // compare-exchange, not the earlier peek, is the authority.
        let ceiling = match inner.overflow {
            OverflowPolicy::EvictOldest => inner.max_in_flight.saturating_add(1),
            OverflowPolicy::RejectNew => inner.max_in_flight,
        };
        if !inner.admission.reserve(ceiling) {
            if inner.admission.breaker() == BreakerState::HalfOpen {
                inner.half_open_probe = false;
            }
            let mut outcome = Self::record_locked(&mut inner, FaultKind::BulkheadFull, 3);
            drop(inner);
            let record = FaultRecord {
                kind: FaultKind::BulkheadFull,
                ..self.ticket_arming(header, loc)
            };
            self.publish_fault(&mut outcome, &record);
            Self::emit(outcome, record);
            return Err(EnterError::BulkheadFull);
        }
        inner.admission.commit_ticket(lane);
        let was_half_open =
            inner.admission.breaker() == BreakerState::HalfOpen && inner.half_open_probe;
        drop(inner);
        Ok(SlotPermit::armed(
            Arc::clone(&self.inner),
            TicketArming {
                header,
                file: loc.file(),
                line: loc.line(),
                lane,
                is_probe: was_half_open,
                passthrough: false,
            },
        ))
    }

    /// Admit ONE perimeter request as a slot ticket -- the PARKING
    /// variant.
    ///
    /// The same four exits as [`Self::admit_slot`], but the admission may
    /// WAIT: when the bulkhead is full the future parks its
    /// [`core::task::Waker`] in the node queue and is woken when a slot
    /// comes home. The hand-off is a RESERVATION (the slot travels WITH
    /// the waiter), so a fresh arrival cannot barge in front of a queued
    /// ticket.
    ///
    /// A full QUEUE refuses with [`EnterError::QueueFull`] (the queue's
    /// ceiling is `queue_limit`; `0` disables the queue and the ticket
    /// refuses fast). A task TTL that expires in the queue refuses with
    /// [`EnterError::QueueTtlExpired`].
    ///
    /// The ticket carries NO rollback: the queue's hand-off is
    /// guard-shaped, but a hand-off only moves a SLOT -- the ticket's
    /// exits stay the ticket's.
    #[track_caller]
    pub fn admit_slot_async(&self) -> crate::async_engine::SlotPermitFuture {
        let loc = core::panic::Location::caller();
        crate::async_engine::SlotPermitFuture::new(self.clone(), loc)
    }

    /// The admission core of the PARKING ticket (one poll of the future).
    ///
    /// The mirror of [`Self::enter_async_attempt`], without the rollback,
    /// the wire epoch and the profiler: the ticket is one request, one
    /// slot, four exits. The queue handshake, the announce, the TTL, the
    /// breaker, the token bucket and the hand-off are the SAME laws the
    /// guard's async path obeys -- one queue, one baton.
    pub(crate) fn admit_slot_async_attempt(
        &self,
        a: SlotAttempt<'_>,
    ) -> core::task::Poll<Result<SlotPermit, EnterError>> {
        let SlotAttempt {
            loc,
            waker,
            parked_out,
            prior_state,
            enqueued_at_ms,
        } = a;
        let seq = self.next_sequence();
        let header = TransactionHeader::new(seq, seq);
        let lane = Priority::Normal.code() as usize;
        // Pass-through transit: a dummy ticket that books nothing.
        if self.passthrough {
            self.passthrough_admissions.fetch_add(1, Ordering::Relaxed);
            return core::task::Poll::Ready(Ok(SlotPermit::armed(
                Arc::clone(&self.inner),
                TicketArming {
                    header,
                    file: loc.file(),
                    line: loc.line(),
                    lane,
                    is_probe: false,
                    passthrough: true,
                },
            )));
        }
        // Memory pressure: never park a waker behind a draining node.
        if self.memory_pressure.load(Ordering::Acquire) {
            self.memory_rejections.fetch_add(1, Ordering::Relaxed);
            return core::task::Poll::Ready(Err(EnterError::MemoryPressure));
        }
        // The re-entrancy law is the guard's: a poll from inside this
        // node's own rollback body is refused NOW, not parked.
        if let Some(err) = self.note_reentry() {
            return core::task::Poll::Ready(Err(err));
        }
        // LOCK-FREE FAST PATH: a fresh arrival (never parked), no rate
        // limiter, no overbooking policy, the horizon not reached and
        // the breaker Closed -> ONE compare-exchange claims the slot.
        if prior_state.is_none()
            && self.rate_per_sec == 0
            && self.overflow == OverflowPolicy::RejectNew
            && !(self.admission_horizon > 0 && self.admission.in_flight() >= self.admission_horizon)
            && self.admission.try_claim_slot(self.max_in_flight, lane)
        {
            return core::task::Poll::Ready(Ok(SlotPermit::armed(
                Arc::clone(&self.inner),
                TicketArming {
                    header,
                    file: loc.file(),
                    line: loc.line(),
                    lane,
                    is_probe: false,
                    passthrough: false,
                },
            )));
        }
        let now = now_ms();
        // The TTL clock starts when the ticket PARKS, not when the future
        // is built: an executor may buffer the future long before the
        // first poll, and "expired in queue" must mean it really queued.
        let wait_ms = now.saturating_sub(enqueued_at_ms.unwrap_or(now));
        // The waker is cloned BEFORE the lock: `Waker::clone` invokes
        // foreign vtable code (and may allocate), and no executor code
        // runs under the node mutex.
        let waker = waker.clone();
        let mut inner = self.lock();
        // 0. Task TTL: a ticket that waited too long in the queue is
        // refused -- the queue is not a place to rot.
        if inner.task_ttl_ms > 0 && wait_ms > inner.task_ttl_ms {
            let record = FaultRecord {
                context: 0,
                kind: FaultKind::Timeout,
                node: inner.name.clone(),
                file: loc.file(),
                line: loc.line(),
                header,
                detail: Some(FaultDetail::Static("task ttl expired in queue")),
                stage: 0,
                stage_label: None,
                queue_wait_ms: wait_ms,
                elapsed_ms: 0,
                retry_count: 0,
            };
            let mut outcome = Self::record_locked(&mut inner, FaultKind::Timeout, 0);
            drop(inner);
            self.publish_fault(&mut outcome, &record);
            Self::emit(outcome, record);
            return core::task::Poll::Ready(Err(EnterError::QueueTtlExpired));
        }
        // 1. Breaker: OPEN fails fast; HALF_OPEN admits exactly one probe.
        match inner.admission.breaker() {
            BreakerState::Open => {
                let record = FaultRecord {
                    context: 0,
                    kind: FaultKind::BreakerOpen,
                    node: inner.name.clone(),
                    file: loc.file(),
                    line: loc.line(),
                    header,
                    detail: None,
                    stage: 0,
                    stage_label: None,
                    queue_wait_ms: wait_ms,
                    elapsed_ms: 0,
                    retry_count: 0,
                };
                let mut outcome = Self::record_locked(&mut inner, FaultKind::BreakerOpen, 1);
                drop(inner);
                self.publish_fault(&mut outcome, &record);
                Self::emit(outcome, record);
                return core::task::Poll::Ready(Err(EnterError::BreakerOpen));
            }
            BreakerState::HalfOpen => {
                if inner.half_open_probe {
                    let record = FaultRecord {
                        context: 0,
                        kind: FaultKind::BreakerOpen,
                        node: inner.name.clone(),
                        file: loc.file(),
                        line: loc.line(),
                        header,
                        detail: None,
                        stage: 0,
                        stage_label: None,
                        queue_wait_ms: wait_ms,
                        elapsed_ms: 0,
                        retry_count: 0,
                    };
                    let mut outcome = Self::record_locked(&mut inner, FaultKind::BreakerOpen, 1);
                    drop(inner);
                    self.publish_fault(&mut outcome, &record);
                    Self::emit(outcome, record);
                    return core::task::Poll::Ready(Err(EnterError::BreakerOpen));
                }
                inner.half_open_probe = true;
            }
            BreakerState::Closed => {}
        }
        // A GRANTED waiter owns a slot: the node reserved it when a settle
        // freed one. It skips the bulkhead check and does NOT claim a
        // second slot -- the permit it holds IS the slot.
        let granted = prior_state.is_some_and(|state| state.is_granted());
        // 2. Bulkhead: if full, park the waker and return Pending.
        //
        // F39 HANDSHAKE: the settle releases the slot OUTSIDE the lock,
        // so a waiter that decides to park must ANNOUNCE itself BEFORE it
        // re-reads the occupancy. One of the two orders always sees the
        // other -- no lost wakeup.
        let mut announce: Option<ParkAnnounce> = None;
        if !granted && inner.admission.in_flight() >= inner.max_in_flight {
            let armed = ParkAnnounce::arm(Arc::clone(&inner.admission));
            if inner.admission.in_flight() >= inner.max_in_flight {
                announce = Some(armed);
            }
            // else: the slot came home while we were deciding -- the
            // announce is withdrawn and the admission claims it itself.
        }
        if let Some(mut announce) = announce {
            if inner.admission.breaker() == BreakerState::HalfOpen {
                inner.half_open_probe = false;
            }
            // Identity dedup: update THIS ticket's own queue entry.
            if let Some(prev) = prior_state {
                if let Some(slot) = inner
                    .waiters
                    .iter_mut()
                    .find(|w| Arc::ptr_eq(&w.state, prev))
                {
                    // Swap the waker but drop the replaced one AFTER the
                    // lock: dropping a `Waker` runs executor code.
                    let old = core::mem::replace(&mut slot.waker, waker);
                    *parked_out = Some(Arc::clone(prev));
                    drop(inner);
                    drop(old);
                    return core::task::Poll::Pending;
                }
                // The entry is gone: an evictor retired it -> the honest
                // verdict is `QueueFull`.
                if prev.is_evicted() {
                    drop(inner);
                    return core::task::Poll::Ready(Err(EnterError::QueueFull));
                }
            }
            // The waiter-queue ceiling. `0` means the queue is DISABLED:
            // nobody may park, so a full bulkhead is refused NOW.
            let q_cap = inner.queue_limit;
            let queue_closed = q_cap == 0;
            let mut evicted_waker: Option<core::task::Waker> = None;
            let evict_oldest = !queue_closed
                && inner.waiters.len() >= q_cap
                && matches!(inner.overflow, OverflowPolicy::EvictOldest);
            if queue_closed || inner.waiters.len() >= q_cap {
                if evict_oldest {
                    // Evict the oldest waiter WOKEN, never silently: its
                    // next poll resolves to an honest `QueueFull`.
                    evicted_waker = evict_oldest_waiter(&mut inner);
                } else {
                    let record = FaultRecord {
                        context: 0,
                        kind: FaultKind::BufferOverflow,
                        node: inner.name.clone(),
                        file: loc.file(),
                        line: loc.line(),
                        header,
                        detail: Some(FaultDetail::Static("wait queue full")),
                        stage: 0,
                        stage_label: None,
                        queue_wait_ms: wait_ms,
                        elapsed_ms: 0,
                        retry_count: 0,
                    };
                    let mut outcome = Self::record_locked(&mut inner, FaultKind::BufferOverflow, 3);
                    drop(inner);
                    self.publish_fault(&mut outcome, &record);
                    Self::emit(outcome, record);
                    return core::task::Poll::Ready(Err(EnterError::QueueFull));
                }
            }
            // The handshake state is minted here, under the lock: the
            // single unavoidable park allocation. It never runs on the
            // admitted steady path.
            let state = Arc::new(WaiterState::new());
            *parked_out = Some(Arc::clone(&state));
            *enqueued_at_ms = Some(now);
            inner.waiters.push_back(ParkedWaiter { waker, state });
            announce.disarm();
            // Telemetry parity with the guard's async arm: the eviction
            // goes through `record_locked` + the per-kind policy.
            let evicted_record = evicted_waker.as_ref().map(|_| FaultRecord {
                context: 0,
                kind: FaultKind::EvictedOldest,
                node: inner.name.clone(),
                file: loc.file(),
                line: loc.line(),
                header,
                detail: Some(FaultDetail::Static("oldest async waiter evicted")),
                stage: 0,
                stage_label: None,
                queue_wait_ms: wait_ms,
                elapsed_ms: 0,
                retry_count: 0,
            });
            let evicted_outcome = evicted_record
                .as_ref()
                .map(|_| Self::record_locked(&mut inner, FaultKind::EvictedOldest, 4));
            drop(inner);
            if let (Some(record), Some(mut outcome)) = (evicted_record, evicted_outcome) {
                self.publish_fault(&mut outcome, &record);
                Self::emit(outcome, record);
            }
            if let Some(w) = evicted_waker {
                w.wake();
            }
            return core::task::Poll::Pending;
        }
        // 3. Token bucket: at most rate_per_sec admissions per second.
        if inner.rate_per_sec > 0 {
            let rate = inner.rate_per_sec;
            let (last_ms, tokens) = refill_tokens(inner.rate_last_ms, inner.rate_tokens, now, rate);
            inner.rate_last_ms = last_ms;
            inner.rate_tokens = tokens;
            if inner.rate_tokens < 1.0 {
                if inner.admission.breaker() == BreakerState::HalfOpen {
                    inner.half_open_probe = false;
                }
                let node_name = inner.name.clone();
                let mut outcome = Self::record_locked(&mut inner, FaultKind::RateLimited, 6);
                drop(inner);
                let record = FaultRecord {
                    context: 0,
                    kind: FaultKind::RateLimited,
                    node: node_name,
                    file: loc.file(),
                    line: loc.line(),
                    header,
                    detail: None,
                    stage: 0,
                    stage_label: None,
                    queue_wait_ms: wait_ms,
                    elapsed_ms: 0,
                    retry_count: 0,
                };
                self.publish_fault(&mut outcome, &record);
                Self::emit(outcome, record);
                return core::task::Poll::Ready(Err(EnterError::RateLimited));
            }
            inner.rate_tokens -= 1.0;
        }
        // 4. Commit slot: the occupancy lives in the lock-free book.
        if !granted && !inner.admission.reserve(inner.max_in_flight) {
            if inner.admission.breaker() == BreakerState::HalfOpen {
                inner.half_open_probe = false;
            }
            let record = FaultRecord {
                context: 0,
                kind: FaultKind::BulkheadFull,
                node: inner.name.clone(),
                file: loc.file(),
                line: loc.line(),
                header,
                detail: None,
                stage: 0,
                stage_label: None,
                queue_wait_ms: wait_ms,
                elapsed_ms: 0,
                retry_count: 0,
            };
            let mut outcome = Self::record_locked(&mut inner, FaultKind::BulkheadFull, 3);
            drop(inner);
            self.publish_fault(&mut outcome, &record);
            Self::emit(outcome, record);
            return core::task::Poll::Ready(Err(EnterError::BulkheadFull));
        }
        if granted {
            // The slot is ALREADY counted in the admission book: it moved
            // from the settling holder to this waiter. Consume the
            // reservation instead of claiming a second slot.
            if let Some(state) = prior_state {
                state.revoke();
            }
        }
        inner.admission.commit_ticket(lane);
        let is_probe = inner.admission.breaker() == BreakerState::HalfOpen && inner.half_open_probe;
        drop(inner);
        core::task::Poll::Ready(Ok(SlotPermit::armed(
            Arc::clone(&self.inner),
            TicketArming {
                header,
                file: loc.file(),
                line: loc.line(),
                lane,
                is_probe,
                passthrough: false,
            },
        )))
    }

    /// The arming record of a ticket admission (PHASE B: no lock held).
    pub(super) fn ticket_arming(
        &self,
        header: TransactionHeader,
        loc: &'static core::panic::Location<'static>,
    ) -> FaultRecord {
        FaultRecord {
            kind: FaultKind::ImplicitDrop,
            node: self.name.clone(),
            file: loc.file(),
            line: loc.line(),
            header,
            detail: None,
            stage: 0,
            stage_label: None,
            queue_wait_ms: 0,
            elapsed_ms: 0,
            retry_count: 0,
            context: 0,
        }
    }

    /// Arm a guard with an execution profile, auto sequence IDs, `std` clock.
    ///
    /// Same admission pipeline as [`enter_auto`](Self::enter_auto); the
    /// returned guard carries a boxed `ProfileState` so
    /// [`TrackedGuard::checkpoint_timed`] and
    /// [`TrackedGuard::commit_profiled`] can attribute wall/CPU time.
    /// Plain `enter_auto` reads no clock and allocates nothing.
    #[track_caller]
    pub fn enter_auto_profiled<F: FnOnce()>(
        &self,
        rollback: F,
    ) -> Result<TrackedGuard<F>, EnterError> {
        self.enter_profiled_with_clock(std_mono_ns, None, rollback)
    }

    /// Arm a profiled guard with explicit epoch / task-id coordinates.
    #[track_caller]
    pub fn enter_profiled<F: FnOnce()>(
        &self,
        epoch: u64,
        task_id: u64,
        rollback: F,
    ) -> Result<TrackedGuard<F>, EnterError> {
        self.attach_profile(
            epoch,
            task_id,
            CoordSpace::Caller,
            std_mono_ns,
            None,
            rollback,
        )
    }

    /// Arm a profiled guard with injected nanosecond clocks.
    ///
    /// `wall` is required; `cpu` is the on-CPU sampler (same shape as
    /// [`TrackedGuard::with_cpu_sampler`] but nanosecond). Auto sequence
    /// IDs. Fake clocks in tests make every duration deterministic.
    #[track_caller]
    pub fn enter_profiled_with_clock<F: FnOnce()>(
        &self,
        wall: NanoClock,
        cpu: Option<NanoClock>,
        rollback: F,
    ) -> Result<TrackedGuard<F>, EnterError> {
        let seq = self.next_sequence();
        self.attach_profile(seq, seq, CoordSpace::Minted, wall, cpu, rollback)
    }

    #[track_caller]
    pub(super) fn attach_profile<F: FnOnce()>(
        &self,
        epoch: u64,
        task_id: u64,
        space: CoordSpace,
        wall: NanoClock,
        cpu: Option<NanoClock>,
        rollback: F,
    ) -> Result<TrackedGuard<F>, EnterError> {
        let t_enter = wall();
        let cpu_admit = cpu.map(|f| f()).unwrap_or(0);
        let mut guard = self.enter_inner(epoch, task_id, space, None, rollback)?;
        let t_admit = wall();
        guard.arm_profile(wall, cpu, t_enter, t_admit, cpu_admit);
        Ok(guard)
    }

    /// ⚠️ *Low-level primitive.* If you are building a background worker or
    /// daemon, prefer the canonical [`Self::arm_probe_auto`].
    ///
    /// Arm a checked guard with automatic monotonic sequence minting.
    #[track_caller]
    pub fn enter_checked_auto<P, V, F: FnOnce()>(
        &self,
        params: &P,
        invariant: V,
        rollback: F,
    ) -> Result<TrackedGuard<F>, EnterError>
    where
        V: FnOnce(&P) -> Result<(), &'static str>,
    {
        let seq = self.next_sequence();
        self.enter_checked_in(seq, seq, CoordSpace::Minted, params, invariant, rollback)
    }

    // [ANCHOR: CANONICAL_ENTRY] — take one of these two, ignore the rest:
    // daemon/thread → arm_probe_auto (or enter_erased_auto),
    // micro-transaction → scoped(_checked).
    /// Execute fallible work within a protected transaction scope.
    ///
    /// - If `work()` returns `Ok(T)`, automatically commits the transaction.
    /// - If `work()` returns `Err(E)` or panics during unwinding, the guard drops and executes `rollback()`.
    ///
    /// Eliminates boilerplate by managing transaction lifecycle automatically.
    ///
    /// # Errors
    /// Returns [`SnubberError::Admission`] if the node rejects entry (e.g. breaker open, bulkhead full).
    /// Returns [`SnubberError::Work`] if `work()` returns an error.
    ///
    /// # Examples
    /// ```rust
    /// use snubber::SnubberNode;
    /// let node = SnubberNode::builder("db_tx").build();
    /// let res = node.scoped(
    ///     || { /* rollback hardware / database */ },
    ///     || {
    ///         // do risky work
    ///         Ok::<i32, &'static str>(42)
    ///     }
    /// );
    /// assert_eq!(res.unwrap(), 42);
    /// ```
    #[track_caller]
    pub fn scoped<T, E, R, W>(&self, rollback: R, work: W) -> Result<T, SnubberError<E>>
    where
        R: FnOnce(),
        W: FnOnce() -> Result<T, E>,
    {
        let guard = self.enter_auto(rollback)?;
        match work() {
            Ok(outcome) => {
                guard.commit();
                Ok(outcome)
            }
            Err(err) => {
                guard.abort("work_error");
                Err(SnubberError::Work(err))
            }
        }
    }

    /// Async scope with an IN-PLACE async compensation.
    ///
    /// The honest-`Err` case is the ONE failure mode where the stack is
    /// still alive: the future returned an error, the task keeps running,
    /// the executor is right there. Nothing has to be shipped to another
    /// task -- the compensation can be AWAITED here, with the slot still
    /// held (backpressure) and no lock held.
    ///
    /// * `Ok` -- the guard commits, silently, as always.
    /// * `Err` -- the sync rollback body is DISARMED (never run) and
    ///   `compensate()` is awaited HERE. The compensation IS the rollback
    ///   for this failure mode: two owners would mean two refunds for one
    ///   dead transaction. No lease event flies -- the reaper has nothing
    ///   left to do.
    /// * the compensation failed too -- the error carries BOTH failures
    ///   ([`SnubberError::CompensationFailed`]); a silent half-compensation
    ///   is the one thing this crate refuses to hide.
    /// * the scope was CANCELLED (a `select!` kill, a panic unwind) --
    ///   the guard drops, the sync body runs, the lease event flies and
    ///   the reaper compensates. There is no `.await` left to run here:
    ///   the stack is dead.
    ///
    /// The compensation MUST be idempotent: a scope cancelled DURING the
    /// compensation leaves the reaper to compensate too (the crate's
    /// rollback contract demands idempotency -- a refund that runs twice
    /// is a double spend).
    ///
    /// A RESOURCE armed inside the work is handed over when the work's
    /// frame dies -- that is, BEFORE this compensation runs. The
    /// compensation must therefore never own that resource too: take it
    /// back on the error path (`AsyncResource::into_inner()`) if it has
    /// to close it. Two owners for one resource is the one thing the
    /// crate refuses.
    ///
    /// The deadline is cooperative, so it cannot be checked while the
    /// compensation is awaited: bound the compensation itself (your own
    /// timeout). The armed `rollback_budget_ms` still names an overrun.
    ///
    /// # Examples
    /// ```rust,no_run
    /// # async fn run() -> Result<(), snubber::SnubberError<&'static str>> {
    /// use snubber::SnubberNode;
    /// let node = SnubberNode::builder("orders").build();
    /// // The work and the compensation share ONE error type.
    /// let work = async { Ok::<u32, &'static str>(42) };
    /// let compensate = || async { Ok::<(), &'static str>(()) };
    /// let receipt = node.scoped_async(compensate, work).await?;
    /// # let _ = receipt;
    /// # Ok(()) }
    /// ```
    pub async fn scoped_async<T, E, C, Cf, W>(
        &self,
        compensate: C,
        work: W,
    ) -> Result<T, SnubberError<E>>
    where
        C: FnOnce() -> Cf,
        Cf: core::future::Future<Output = Result<(), E>>,
        W: core::future::Future<Output = Result<T, E>>,
    {
        // The guard is armed with an EMPTY sync body: the compensation of
        // the honest-`Err` path is async and runs in place, and on a dead
        // stack the lease event is what the reaper acts on. The sync body
        // would be a SECOND compensation for the same failure.
        let guard = self
            .enter_async_auto(|| {})
            .await
            .map_err(SnubberError::Admission)?;
        match work.await {
            Ok(outcome) => {
                guard.commit();
                Ok(outcome)
            }
            Err(err) => {
                // The compensation runs HERE: the stack is alive, the slot
                // is STILL HELD (backpressure), and no lock is held. The
                // crate owns the ORDER: it awaits the compensation and
                // disarms the guard AFTER it, so "disarm before the
                // compensation" is impossible here too.
                match guard.compensate(compensate()).await {
                    Ok(()) => Err(SnubberError::Work(err)),
                    Err(error) => Err(SnubberError::CompensationFailed { work: err, error }),
                }
            }
        }
    }

    /// Sealed scope: `scoped` + an opt-in `!Send + !Sync` context token.
    ///
    /// `scoped`/`scoped_checked`/`transition` remain untouched for API compatibility.
    /// This opt-in variant binds the work closure to the current stack at
    /// the TYPE level: `work` receives `&ScopeToken`, a zero-size token
    /// that cannot cross a thread boundary. Attempting to pass it into
    /// `thread::spawn(move || ...)` is a compile-time error
    /// (``*const ()` cannot be sent between threads safely``).
    ///
    /// Honest limit (documented, not hidden): the token blocks CONTEXT
    /// LEAKAGE, not a bare `spawn` that never touches it. A `spawn` that
    /// ignores `ctx` still compiles — banning a global free function by
    /// types is impossible. What the token guarantees: no conduit, no
    /// guard-adjacent handle, no scope-local reference can be carried
    /// into the detached thread by accident.
    ///
    /// # Examples
    ///
    /// PASS doctest: the sealed scope runs the work on THIS thread.
    /// The LEAK case is proven by `tests/compile_gates.rs`-style negative
    /// reasoning instead: `ScopeToken` holds `*const ()`, which is `!Send`
    /// (E0277, verified during development) — any closure capturing `ctx`
    /// becomes `!Send` and `thread::spawn` rejects it. A `compile_fail`
    /// fence is deliberately NOT kept here: HRTB `for<'a>` unifies the
    /// closure against the *caller's* lifetime in doctest context, so the
    /// leak example compiles in the doctest harness while failing in real
    /// generic code — a fence that passes when it should fail is worse
    /// than no fence (fake-green, F1).
    ///
    /// ```rust
    /// use snubber::SnubberNode;
    /// let node = SnubberNode::builder("db_tx").build();
    /// let res = node.scoped_sealed(
    ///     || { /* rollback */ },
    ///     |_ctx| {
    ///         // `_ctx: &ScopeToken` — capture it into spawn in real code
    ///         // and rustc answers E0277 (`*const ()` cannot be sent).
    ///         Ok::<i32, &'static str>(42)
    ///     }
    /// );
    /// assert_eq!(res.unwrap(), 42);
    /// ```
    #[track_caller]
    pub fn scoped_sealed<T, E, R, W>(&self, rollback: R, work: W) -> Result<T, SnubberError<E>>
    where
        R: FnOnce(),
        W: for<'a> FnOnce(&ScopeToken<'a>) -> Result<T, E>,
    {
        let guard = self.enter_auto(rollback)?;
        let token = ScopeToken::new();
        match work(&token) {
            Ok(outcome) => {
                guard.commit();
                Ok(outcome)
            }
            Err(err) => {
                guard.abort("work_error");
                Err(SnubberError::Work(err))
            }
        }
    }

    /// Execute fallible work within a protected scope guarded by semantic parameter validation.
    ///
    /// Validates `params` via `invariant` BEFORE allocating a slot or arming the guard:
    /// - If validation fails, returns `SnubberError::Admission(EnterError::InvariantBreach)`. Neither
    ///   `rollback()` nor `work()` are executed.
    /// - If validation passes, executes `work(params)`. Commits on `Ok(T)` and rolls back on `Err(E)`.
    ///
    /// # Examples
    /// ```rust
    /// use snubber::{snub_check, SnubberNode};
    /// let node = SnubberNode::builder("orders").build();
    /// let amount: i64 = 100;
    /// let res = node.scoped_checked(
    ///     &amount,
    ///     |amt| { snub_check!(*amt > 0, "amount must be positive"); Ok(()) },
    ///     || { /* rollback order reservation */ },
    ///     |amt| {
    ///         Ok::<i64, &'static str>(amt * 2)
    ///     }
    /// );
    /// assert_eq!(res.unwrap(), 200);
    /// ```
    #[track_caller]
    pub fn scoped_checked<P, T, E, V, R, W>(
        &self,
        params: &P,
        invariant: V,
        rollback: R,
        work: W,
    ) -> Result<T, SnubberError<E>>
    where
        V: FnOnce(&P) -> Result<(), &'static str>,
        R: FnOnce(),
        W: FnOnce(&P) -> Result<T, E>,
    {
        let guard = self.enter_checked_auto(params, invariant, rollback)?;
        match work(params) {
            Ok(outcome) => {
                guard.commit();
                Ok(outcome)
            }
            Err(err) => {
                guard.abort("work_error");
                Err(SnubberError::Work(err))
            }
        }
    }

    /// Transactional state machine (ONE enum, not three flags).
    ///
    /// The spaghetti cure: instead of `is_active + current_state + flag`
    /// drifting apart, the caller owns ONE `state: S` and moves it in
    /// exactly one place. `work` executes inside the admission boundary; on `Ok` the
    /// new state sticks + guard commits; on `Err`/panic the OLD state
    /// is restored (caller passes `&mut`, we write back only success)
    /// and the guard rolls back. No half-moved enums, ever.
    ///
    /// For COMPILE-TIME legal edges see [`transition_checked`](Self::transition_checked): declare
    /// `impl LegalMove<Next> for State` per allowed rib and the compiler
    /// rejects `Terminated -> Running` before a byte is generated.
    /// This method stays permissive on purpose (dynamic topologies,
    /// deserialized states) — reach for the checked sibling where the
    /// graph is closed and must never drift.
    ///
    /// # Examples
    /// ```rust
    /// use snubber::SnubberNode;
    /// #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    /// enum Machine { Idle, Running }
    /// let node = SnubberNode::builder("machine-sm").build();
    /// let mut state = Machine::Idle;
    /// node.transition(&mut state, Machine::Running, || {}, |s| {
    ///     assert_eq!(*s, Machine::Idle);
    ///     Ok::<(), &'static str>(())
    /// })
    /// .unwrap();
    /// assert_eq!(state, Machine::Running);
    /// ```
    #[track_caller]
    pub fn transition<S, T, E, R, W>(
        &self,
        state: &mut S,
        next: S,
        rollback: R,
        work: W,
    ) -> Result<T, SnubberError<E>>
    where
        R: FnOnce(),
        W: FnOnce(&mut S) -> Result<T, E>,
    {
        let guard = self.enter_auto(rollback)?;
        match work(state) {
            Ok(outcome) => {
                *state = next;
                guard.commit();
                Ok(outcome)
            }
            Err(err) => {
                guard.abort("work_error");
                Err(SnubberError::Work(err))
            }
        }
    }

    /// Checked state machine: `transition` + compile-time legal edges.
    ///
    /// Declare one rib per allowed move in YOUR automaton — and nothing
    /// else compiles. The rib carries the conversion, so the work closure
    /// operates on the OLD state and the transition logic swaps in the NEW one
    /// only on success:
    ///
    /// ```rust
    /// use snubber::{LegalMove, SnubberNode};
    /// #[derive(Debug, PartialEq)]
    /// struct Idle; #[derive(Debug, PartialEq)]
    /// struct Running;
    /// struct Terminated;
    /// impl LegalMove<Running> for Idle {
    ///     fn convert(_from: Self) -> Running { Running }
    /// }
    /// // NOTE: no `impl LegalMove<Running> for Terminated` — that rib
    /// // does not exist, and the compiler says so (E0277).
    /// let node = SnubberNode::builder("sm").build();
    /// let (st, ()) = node.transition_checked(
    ///     Idle,
    ///     || {},
    ///     |_old: &mut Idle| Ok::<(), &'static str>(())
    /// ).unwrap();
    /// assert_eq!(st, Running);
    /// ```
    ///
    /// ```compile_fail,E0277
    /// use snubber::{LegalMove, SnubberNode};
    /// struct Terminated; struct Running;
    /// // No rib declared — this must NOT compile (E0277: trait bound
    /// // `LegalMove<Running>` is not satisfied for `Terminated`).
    /// let node = SnubberNode::builder("sm").build();
    /// let _ = node.transition_checked(
    ///     Terminated,
    ///     || {},
    ///     |_: &mut Terminated| Ok::<(), &'static str>(())
    /// );
    /// ```
    #[track_caller]
    pub fn transition_checked<S, Next, T, E, R, W>(
        &self,
        state: S,
        rollback: R,
        work: W,
    ) -> Result<(Next, T), SnubberError<E>>
    where
        R: FnOnce(),
        S: LegalMove<Next>,
        W: FnOnce(&mut S) -> Result<T, E>,
    {
        let guard = self.enter_auto(rollback)?;
        let mut state = state;
        match work(&mut state) {
            Ok(outcome) => {
                // The rib IS the conversion: consume the old state, build the new.
                // Zero `unsafe`, zero layout guessing — one impl per legal edge.
                let next = S::convert(state);
                guard.commit();
                Ok((next, outcome))
            }
            Err(err) => {
                guard.abort("work_error");
                Err(SnubberError::Work(err))
            }
        }
    }

    /// # 🟢 CANONICAL APPLICATION ENTRY (for threads, workers & daemons)
    ///
    /// **This is the primary method for 95% of use cases.** Returns an
    /// [`ErasedGuard`](crate::ErasedGuard) which can be stored in a struct
    /// field (`Option<ErasedGuard>`), lives across awaits and loop
    /// iterations, and settles exactly once in the epilogue.
    ///
    /// Arm a nameable erased guard with automatic monotonic sequence minting.
    ///
    /// NOT an `enter_*`: the bulkhead slot is RELEASED at admission. This
    /// guard owns the ROLLBACK only — never the slot. `max_in_flight(N)`
    /// bounds CONCURRENT ADMISSIONS, not live probe guards: two daemons
    /// admitted one after the other both run, and no ceiling stops the
    /// second one. If the ceiling must bound LIVE work, use
    /// [`Self::enter_erased_auto`] — the law is that `enter_*` means you
    /// took a slot and hold it until you settle. The scope law with its
    /// boundary spelled out: `docs/USER_GUIDE.md`, "The iron law: the worker
    /// takes the slot".
    ///
    /// **Bulkhead scope:** the ceiling bounds CONCURRENT ADMISSIONS, never
    /// live probe guards. The scope law with its boundary spelled out:
    /// `docs/USER_GUIDE.md`, "The iron law: the worker takes the slot".
    #[track_caller]
    #[cfg(feature = "alloc")]
    pub fn arm_probe_auto<F: FnOnce() + Send + 'static>(
        &self,
        rollback: F,
    ) -> Result<crate::ErasedGuard<crate::ProbeSlot>, EnterError> {
        let seq = self.next_sequence();
        self.arm_erased::<crate::ProbeSlot, _>(seq, seq, CoordSpace::Minted, rollback)
    }

    /// HOLDING erased guard with automatic monotonic sequence minting.
    ///
    /// THE LAW: `enter_*` means ONE thing — you took a bulkhead slot and
    /// hold it until `commit()` / `abort()` / `Drop`. The slot is NEVER
    /// released early by an `enter_*`, so `max_in_flight(N)` bounds N
    /// LIVE transactions.
    ///
    /// Same as [`Self::enter_erased`], but the `(epoch, task_id)`
    /// pair is minted from the node's lock-free counter. The slot stays
    /// booked until `commit()` / `abort()` / `Drop`, so `max_in_flight`
    /// bounds LIVE erased transactions.
    #[track_caller]
    #[cfg(feature = "alloc")]
    pub fn enter_erased_auto<F: FnOnce() + Send + 'static>(
        &self,
        rollback: F,
    ) -> Result<crate::ErasedGuard<crate::HoldingSlot>, EnterError> {
        let seq = self.next_sequence();
        self.arm_erased::<crate::HoldingSlot, _>(seq, seq, CoordSpace::Minted, rollback)
    }

    /// Spawn a guarded worker: thread + guard + leash in ONE call.
    ///
    /// The anti-recipe killer: instead of `spawn` outside + `enter`
    /// inside remembered by heart, this binds all three at construction.
    /// The worker arms `arm_probe_auto(rollback)` as its FIRST line
    /// (lane `Normal`), runs `work(conduit)` with the
    /// [`TaskConduit`](crate::TaskConduit) leash (checkpoints carry
    /// `Pause`/`Cancel`/`Preempted` from Phase 1), then `commit()`s.
    /// Panic inside `work` → `ErasedGuard::Drop` runs the rollback.
    /// Admission refusal (bulkhead/breaker) → `work` never runs, the
    /// `JoinHandle` yields `Err(Admission(..))` — join and see why.
    ///
    /// # Thread-safety contract (enforced at compile time)
    ///
    /// ```compile_fail
    /// use snubber::SnubberNode;
    /// use std::rc::Rc;
    ///
    /// let node = SnubberNode::builder("leak").max_in_flight(1).build();
    /// // `Rc` is `!Send`: smuggling it into the worker closure must NOT compile.
    /// let not_thread_safe = Rc::new(42u32);
    /// let _ = node.spawn_guarded(
    ///     move || {
    ///         let _ = not_thread_safe.clone();
    ///     },
    ///     0u64,
    ///     |_conduit: snubber::TaskConduit<u64, ()>| {},
    /// );
    /// ```
    ///
    /// Owner (R1): this constructor. No sleeps inside (F14), no killer
    /// threads (R5) — the leash is cooperative.
    ///
    /// # Examples
    /// ```rust,no_run
    /// use snubber::{SnubberNode, TaskConduit};
    /// let node = SnubberNode::builder("worker").max_in_flight(1).build();
    /// let (join, handle) = node.spawn_guarded(|| {}, 0u64, |conduit: TaskConduit<u64, ()>| {
    ///     conduit.update_state(|s| *s = 1);
    /// });
    /// handle.send_directive(snubber::Directive::Cancel("stop"));
    /// join.join().expect("worker").expect("admitted");
    /// ```
    #[track_caller]
    #[cfg(feature = "alloc")]
    pub fn spawn_guarded<S, R, W, D>(
        &self,
        rollback: R,
        initial_state: S,
        work: W,
    ) -> crate::SpawnedGuard<S, D>
    where
        R: FnOnce() + Send + 'static,
        W: FnOnce(crate::TaskConduit<S, D>) + Send + 'static,
        S: Send + Sync + 'static,
        D: Send + 'static,
    {
        let (conduit, handle) = crate::TaskConduit::pair(initial_state);
        let node = self.clone();
        let join = std::thread::spawn(move || -> Result<(), SnubberError<()>> {
            // The LAW: `spawn_guarded` HOLDS the bulkhead slot for the
            // whole worker, so `max_in_flight(N)` really bounds N live
            // workers. The old shape armed a PROBE here (the slot was
            // released at entry), which let two workers run at once on a
            // node configured for one.
            let guard = node.enter_erased_auto(rollback)?;
            work(conduit);
            guard.commit();
            Ok(())
        });
        (join, handle)
    }

    /// ⚠️ *Low-level primitive.* If you are building a background worker or
    /// daemon, prefer the canonical [`Self::arm_probe_auto`].
    ///
    /// Arm a nameable erased guard supervised across process boundaries.
    ///
    /// 1. Emits the armed `ProcessToken` to `stdout` if running under a supervisor (`SNUBBER_SUPERVISED`).
    /// 2. If rollback runs (unwind/abort), notifies the supervisor via `ProcessToken::commit(seq)`.
    /// 3. If clean `commit()` is called, notifies the supervisor via `ProcessToken::commit(seq)`.
    ///
    /// Same bulkhead note as [`Self::arm_probe`]: this is a
    /// [`ProbeSlot`](crate::ProbeSlot) admission, so LIVE supervised guards
    /// are not bounded by `max_in_flight` — enforce an in-flight ceiling in
    /// the daemon.
    #[track_caller]
    #[cfg(feature = "alloc")]
    pub fn arm_supervised_probe<F>(
        &self,
        mut token: crate::ProcessToken,
        rollback: F,
    ) -> Result<crate::ErasedGuard<crate::ProbeSlot>, EnterError>
    where
        F: FnOnce() + Send + 'static,
    {
        let seq = self.next_sequence();
        token.task = seq;
        token.emit_if_supervised();

        // Probe settlement is DEFERRED to the erased guard's real
        // outcome — see `arm_probe`. The supervised path stays a PROBE
        // admission on purpose: a slot that outlives a process generation
        // change would block the replacement (see the scope law in
        // `docs/USER_GUIDE.md`).
        let probed = self.enter_inner(seq, seq, CoordSpace::Minted, None, || {})?;
        let was_probe = {
            let mut g = probed;
            let was_probe = g.is_probe;
            g.is_probe = false;
            g.settle_erased_arm(true);
            was_probe
        };
        let node = self.clone();
        let loc = core::panic::Location::caller();
        Ok(crate::ErasedGuard::<crate::ProbeSlot>::from_settle(
            Box::new(ErasedTransaction {
                node,
                was_probe,
                held_lane: None,
                epoch: seq,
                task_id: seq,
                loc,
                rollback: Some(rollback),
                token: Some(token),
            }),
        ))
    }

    /// ⚠️ *Low-level primitive.* If you are building a background worker or
    /// daemon, prefer the canonical [`Self::arm_probe_auto`].
    ///
    /// Arm a tracked guard behind an admission boundary invariant gate.
    ///
    /// Rust types are not enough: `rate: u32` accepts `0` (division by
    /// zero) and `999999` (saturated dispatcher) with a straight face. The
    /// `invariant` predicate enforces domain constraints for this node —
    /// it runs BEFORE the epoch gate and the bulkhead, so poison never
    /// advances a generation counter and never occupies a slot:
    ///
    /// ```rust
    /// use snubber::SnubberNode;
    /// struct Params { rate: u32, jitter_percent: u32 }
    /// let node = SnubberNode::builder("worker").build();
    /// let p = Params { rate: 120, jitter_percent: 20 };
    /// let guard = node.enter_checked(1, 7, &p, |p| {
    ///     if p.rate == 0 || p.rate > 200 { return Err("rate == 0 or rate > 200"); }
    ///     if p.jitter_percent > 100 { return Err("jitter_percent > 100"); }
    ///     Ok(())
    /// }, || {})?;
    /// # Ok::<(), snubber::EnterError>(())
    /// ```
    ///
    /// On breach: `PoisonedPayload` policy fires with `detail` = the
    /// predicate's static reason, `EnterError::InvariantBreach(reason)`
    /// returns to the caller, and the hardware is untouched
    /// (`total_started` does not move, the gate does not advance).
    /// Coordinates are the `enter_checked` call site (`#[track_caller]`),
    /// capturing the precise boundary assertion site without runtime overhead.
    ///
    /// The predicate must be pure and fast (no I/O, no locks) — it runs
    /// while holding no node lock, before any admission check.
    #[track_caller]
    pub fn enter_checked<P, V, F: FnOnce()>(
        &self,
        epoch: u64,
        task_id: u64,
        params: &P,
        invariant: V,
        rollback: F,
    ) -> Result<TrackedGuard<F>, EnterError>
    where
        V: FnOnce(&P) -> Result<(), &'static str>,
    {
        self.enter_checked_in(
            epoch,
            task_id,
            CoordSpace::Caller,
            params,
            invariant,
            rollback,
        )
    }

    /// Shared checked admission: the invariant runs first, then the normal
    /// pipeline. `space` says whose epoch space the coordinates live in.
    #[track_caller]
    pub(super) fn enter_checked_in<P, V, F: FnOnce()>(
        &self,
        epoch: u64,
        task_id: u64,
        space: CoordSpace,
        params: &P,
        invariant: V,
        rollback: F,
    ) -> Result<TrackedGuard<F>, EnterError>
    where
        V: FnOnce(&P) -> Result<(), &'static str>,
    {
        match invariant(params) {
            Ok(()) => self.enter_inner(epoch, task_id, space, None, rollback),
            Err(reason) => {
                let loc = core::panic::Location::caller();
                let mut inner = self.lock();
                let record = FaultRecord {
                    context: 0,
                    kind: FaultKind::PoisonedPayload,
                    node: inner.name.clone(),
                    file: loc.file(),
                    line: loc.line(),
                    header: TransactionHeader::new(epoch, task_id),
                    detail: Some(FaultDetail::Static(reason)),
                    stage: 0,
                    stage_label: None,
                    queue_wait_ms: 0,
                    elapsed_ms: 0,
                    retry_count: 0,
                };
                let mut outcome = Self::record_locked(&mut inner, FaultKind::PoisonedPayload, 5);
                drop(inner);
                self.publish_fault(&mut outcome, &record);
                Self::emit(outcome, record);
                Err(EnterError::InvariantBreach(reason))
            }
        }
    }

    /// Shared admission pipeline (breaker → epoch → bulkhead → queue).
    /// `detail` threads through to the arming record for future gates.
    ///
    // [ANCHOR: ADMISSION_PHASE] — the load-bearing pipeline, PHASE A/B/C.
    /// PHASE MAP (load-bearing, not cosmetic):
    /// * PHASE A (under lock): non-allocating snapshot only — breaker flag,
    ///   gate observe, slot integers, one `Arc` refcount bump in
    ///   `record_locked`. No `format!`, no `String`, no record clones.
    /// * PHASE B (NO lock): `arming.clone()`, `format!`, `record.clone()`
    ///   (`FaultDetail::Owned` allocates), friction math, hooks, console.
    /// * PHASE C (under lock): `saturating_*` writes + `hard_clamp_slots`.
    ///
    /// TELEMETRY: every `Err` below bumps its own counter
    /// (`breaker_rejections` / `stale_epochs_rejected` /
    /// `bulkhead_rejections`) so `attempts == started + rejections` — no
    /// refusal vanishes into the void (the "1 of 40000" lesson).
    ///
    /// `#[track_caller]` here is load-bearing: `enter` / `enter_checked`
    /// are `#[inline]`-friendly one-line forwarders, so `Location::caller`
    /// inside `enter_inner` resolves to the USER's call site, not to the
    /// forwarder line. If a future refactor makes the forwarders opaque,
    /// pass the location explicitly instead.
    #[track_caller]
    pub(super) fn enter_inner<F: FnOnce()>(
        &self,
        epoch: u64,
        task_id: u64,
        space: CoordSpace,
        detail: Option<FaultDetail>,
        rollback: F,
    ) -> Result<TrackedGuard<F>, EnterError> {
        let loc = core::panic::Location::caller();
        let header = TransactionHeader::new(epoch, task_id);
        // PHASE A HEAD: read the node name under a SHORT lock. `NodeName`
        // is not `Copy`, but cloning it is one `Arc` refcount bump (or a
        // `&'static str` copy) — no heap allocation. Then build `arming`
        // OUTSIDE: its `detail: Option<FaultDetail>` may own an
        // `alloc::String`, and cloning it under the lock would allocate.
        let node_name = self.name.clone();
        let arming = FaultRecord {
            context: 0,
            kind: FaultKind::ImplicitDrop,
            node: node_name,
            file: loc.file(),
            line: loc.line(),
            header,
            detail,
            stage: 0,
            stage_label: None,
            queue_wait_ms: 0,
            elapsed_ms: 0,
            retry_count: 0,
        };
        self.enter_armed(arming, space, rollback)
    }

    /// Shared admission core: breaker → epoch → bulkhead → queue → commit.
    /// `enter` / `enter_with_generation` build `arming` (coords + header)
    /// and funnel HERE — one pipeline, no duplication, no drift.
    /// Priority defaults to `Normal`: use `enter_armed_with_priority`
    /// (or `enter_with_priority`) to name a lane.
    pub(super) fn enter_armed<F: FnOnce()>(
        &self,
        arming: FaultRecord,
        space: CoordSpace,
        rollback: F,
    ) -> Result<TrackedGuard<F>, EnterError> {
        self.enter_armed_with_priority(arming, Priority::Normal, space, rollback)
    }

    /// Shared admission core with an explicit priority lane (Phase 1).
    ///
    /// Same breaker → epoch → bulkhead → queue → commit pipeline; the
    /// lane is stamped on the guard (`TrackedGuard::priority`) and into
    /// the live `lane_in_flight` histogram (integers only, PHASE C).
    /// `Critical` over pure-`Background` occupancy files a cooperative
    /// preempt request (`preempt_requested`) instead of bouncing — the
    /// victims yield themselves via their own `TaskConduit` (R5).
    pub(super) fn enter_armed_with_priority<F: FnOnce()>(
        &self,
        arming: FaultRecord,
        priority: Priority,
        space: CoordSpace,
        rollback: F,
    ) -> Result<TrackedGuard<F>, EnterError> {
        // Pass-through transit (canary law, sealed at build): open doors —
        // count lock-free, drop the rollback UNINVOKED (`let _` frees its
        // captures without running the body), return a dummy guard that
        // never touches slots/breaker/EpochGate. BEFORE any lock.
        if self.passthrough {
            return Ok(self.enter_passthrough_dummy(arming, Some(rollback)));
        }
        // Memory pressure refuses BEFORE the mutex: one relaxed flag bump,
        // no lock contention with a watchdog that may be snapshotting.
        // Counted in the lock-free `memory_rejections` column.
        if self.memory_pressure.load(Ordering::Acquire) {
            self.memory_rejections.fetch_add(1, Ordering::Relaxed);
            return Err(EnterError::MemoryPressure);
        }
        // Re-entrancy law: an attempt from inside THIS node's own rollback
        // body (same thread) is booked; `Refuse` refuses it before any
        // lock (the body already holds the bulkhead slot — a silent
        // refusal would read as `BulkheadFull`, hiding the real cause).
        if let Some(err) = self.note_reentry() {
            return Err(err);
        }
        let header = arming.header;
        let epoch = header.epoch;
        let task_id = header.task_id;
        // One clock read at admission entry, outside the lock: `now_ms`
        // reads the OS clock, and the token bucket below must not call it
        // while holding the node mutex. The stamp is read once, so two
        // admissions can reach the lock out of order; `refill_tokens`
        // keeps `rate_last_ms` monotonic, which is what stops an older
        // stamp from crediting the same wall time twice. The read is
        // skipped entirely when the bucket is disarmed (the default):
        // one clock per admission measured ~40 ns, a third of the whole
        // guarded entry.
        // LOCK-FREE FAST PATH (F38): minted coordinates, no rate limiter,
        // no priority lane to clear, breaker Closed and room in the
        // bulkhead -> ONE compare-exchange claims the slot and the node
        // mutex is never touched.
        //
        // The locked pipeline below owns EVERY refusal: the fast path
        // never books a fault, it only steps aside. A full bulkhead, an
        // open breaker, a rate limiter, a wire epoch, the overbooking
        // policy and a reached horizon all fall through, and the locked
        // path books the telemetry exactly once.
        if space == CoordSpace::Minted
            && priority == Priority::Normal
            && self.rate_per_sec == 0
            && self.overflow == OverflowPolicy::RejectNew
            && !(self.admission_horizon > 0 && self.admission.in_flight() >= self.admission_horizon)
            && self.admission.try_claim(self.max_in_flight, 1)
        {
            let deadline = self.timeout_ms;
            return Ok(TrackedGuard {
                node: self.inner.clone(),
                guard: Some(crate::SnubberGuard::new(epoch, task_id, rollback)),
                arming,
                settled: false,
                is_passthrough: false,
                is_probe: false,
                priority: Priority::Normal,
                armed_at_ms: if needs_stamp(deadline) { now_ms() } else { 0 },
                rollback_budget_ms: self.rollback_budget_ms,
                deadline_ms: deadline,
                cpu_budget_ms: self.cpu_budget_ms,
                stall_ceiling_ms: self.stall_ceiling_ms,
                cpu_sampler: None,
                cpu_sampler_shared: None,
                armed_cpu_ms: 0,
                stage: 0,
                stage_label: None,
                context: 0,
                compensation_in_flight: false,
                queue_wait_ms: 0,
                retry_count: 0,
                profile: None,
                envelope: self.envelope,
            });
        }
        let entered_at_ms = if self.rate_per_sec > 0 { now_ms() } else { 0 };
        let mut inner = self.lock();

        // 1. Breaker: OPEN fails fast; HALF_OPEN admits exactly one probe.
        // PHASE A (under lock): integers + Arc bump only — see record_locked.
        match inner.admission.breaker() {
            BreakerState::Open => {
                let mut outcome = Self::record_locked(&mut inner, FaultKind::BreakerOpen, 1);
                drop(inner);
                let record = FaultRecord {
                    context: 0,
                    kind: FaultKind::BreakerOpen,
                    ..arming.clone()
                };
                self.publish_fault(&mut outcome, &record);
                Self::emit(outcome, record);
                return Err(EnterError::BreakerOpen);
            }
            BreakerState::HalfOpen => {
                if inner.half_open_probe {
                    let mut outcome = Self::record_locked(&mut inner, FaultKind::BreakerOpen, 1);
                    drop(inner);
                    let record = FaultRecord {
                        context: 0,
                        kind: FaultKind::BreakerOpen,
                        ..arming.clone()
                    };
                    self.publish_fault(&mut outcome, &record);
                    Self::emit(outcome, record);
                    return Err(EnterError::BreakerOpen);
                }
                inner.half_open_probe = true;
            }
            BreakerState::Closed => {}
        }

        // 2. Epoch: stale packets never touch hardware.
        // F3 CONTRACT: HARD refusal, no hidden retry in-crate. The bounded
        // stale-retry loop lives ONLY in `tests/concurrency_stress.rs` (storm
        // imitation). Smuggling a retry here turns fail-fast into a lot.
        // PEEK, don't observe: the epoch is adopted only at arming, so a
        // BulkheadFull/RateLimited rejection leaves the caller's epoch
        // free — the retry with the same header stays fresh. Mirrors the
        // async attempt (observe at slot commit).
        //
        // The gate polices the CALLER's coordinates only (`CoordSpace::Caller`):
        // it is the wire's gate, one producer, one epoch sequence. A MINTED
        // ticket is fresh by construction and lives in the crate's own space
        // — comparing it against the wire's epoch is what used to shed live
        // transactions (a minted 100 that lost the race to a minted 101).
        if space == CoordSpace::Caller && !inner.gate.peek(&header) {
            if inner.admission.breaker() == BreakerState::HalfOpen {
                inner.half_open_probe = false;
            }
            let mut outcome = Self::record_locked(&mut inner, FaultKind::StaleEpoch, 2);
            drop(inner);
            let record = FaultRecord {
                context: 0,
                kind: FaultKind::StaleEpoch,
                ..arming.clone()
            };
            self.publish_fault(&mut outcome, &record);
            Self::emit(outcome, record);
            return Err(EnterError::StaleEpoch);
        }

        // Caller-side parking time accumulated in the bulkhead branch.
        // The caller is the queue here: `RejectNew` refuses immediately,
        // `BlockCaller`/`AdaptiveBlock` sleep in place. The value lands in
        // `FaultRecord.queue_wait_ms` and `TrackedGuard::queue_wait_ms`.
        let mut parked_ms = 0u64;

        // 3. Bulkhead: bounded slots, policy-driven overflow.
        // `BlockCaller(ms)` per-kind action parks the CALLER (lock
        // released!) up to `ms`, then re-checks once. Admit if a slot freed,
        // else reject as BulkheadFull. No condvar, no wakeups — the slot
        // frees when some OTHER thread settles its guard.
        // `BackpressurePolicy::AdaptiveBlock` (node level) does the same
        // through the friction function instead of a const: wait =
        // min(friction(in_flight, max), max_wait_ms), shed past depth cap.
        //
        // Phase 1 preemption (strict, cooperative, zero-deadlock): a
        // senior admission whose victim set matches `preempt_victims`
        // files ONE `Preempted` request (flag + counter, lock released!)
        // and then falls through to the normal `BulkheadFull` refusal —
        // the CALLER retries after its victims yield. Under the default
        // `BackgroundOnly` only `Critical` knocks, and only pure
        // `Background` occupancy; equal-or-senior lanes never preempt
        // (no inversion). The node never waits holding the lock.
        if inner.admission.in_flight() >= inner.max_in_flight {
            if !inner.admission.preempt_requested() && preempt_victims(&inner, priority) {
                inner.admission.set_preempt_requested(true);
                let mut outcome = Self::record_locked(&mut inner, FaultKind::Preempted, 7);
                drop(inner);
                let record = FaultRecord {
                    context: 0,
                    kind: FaultKind::Preempted,
                    ..arming.clone()
                };
                self.publish_fault(&mut outcome, &record);
                Self::emit(outcome, record);
                inner = self.lock();
            }
            match inner.overflow {
                OverflowPolicy::RejectNew => {
                    // PHASE A snapshot: Copy out everything the friction math
                    // needs, then DROP the lock — the foreign `friction_fn`
                    // runs OUTSIDE (PHASE B). Foreign code under a lock =
                    // deadlock by definition + poison on panic.
                    let snap_in_flight = inner.admission.in_flight();
                    let snap_max = inner.max_in_flight;
                    let snap_policy = inner.backpressure_policy;
                    let snap_friction = inner.friction_fn.clone();
                    let snap_pressure = inner.pressure_fn.clone();
                    // Custom reaction = shared closure handler OR the legacy
                    // fn-pointer variant. The handler wins when both are set.
                    let custom_mode = snap_pressure.is_some()
                        || matches!(snap_policy, BackpressurePolicy::Custom(_));
                    let snap_action = inner.policies[FaultKind::BulkheadFull.index()].action;
                    drop(inner);
                    // PHASE B (no lock): foreign + float math here.
                    // u128 intermediates: the sync twin's product overflowed
                    // u64 for a large `max_wait_ms`; same fix, same curve.
                    let max = snap_max.max(1) as u128;
                    let depth = (snap_in_flight as u128 * 255 / max).min(255) as u8;
                    let cap = match snap_policy {
                        BackpressurePolicy::AdaptiveBlock { max_wait_ms, .. } => max_wait_ms.max(1),
                        _ => 1000,
                    };
                    let friction_wait = match snap_friction {
                        Some(f) => self.run_admission_hook(|| {
                            f(
                                u32::try_from(snap_in_flight).unwrap_or(u32::MAX),
                                u32::try_from(snap_max).unwrap_or(u32::MAX),
                            )
                        }),
                        None => {
                            1u64.saturating_add((u128::from(depth) * u128::from(cap) / 255) as u64)
                        }
                    };
                    let legacy_ms = match snap_action {
                        FaultAction::BlockCaller(ms) => ms,
                        _ => 0,
                    };
                    let (park_ms, shed_now) = if custom_mode {
                        (0, false)
                    } else if matches!(snap_action, FaultAction::BreakerOpen) {
                        // Explicit per-kind override (mirrors BlockCaller,
                        // which also reaches parking from the policy side):
                        // reject the caller NOW, no friction park — "as if
                        // the circuit breaker were OPEN" (FaultAction doc).
                        // NOT the default action anymore: the default
                        // BulkheadFull policy defers parking to the
                        // node-level BackpressurePolicy so AdaptiveBlock
                        // can park as documented.
                        (0, true)
                    } else {
                        match snap_policy {
                            BackpressurePolicy::AdaptiveBlock {
                                max_wait_ms,
                                shed_deeper_than,
                            } => {
                                if shed_deeper_than.is_some_and(|d| depth > d) {
                                    (0, true)
                                } else {
                                    (friction_wait.min(max_wait_ms.max(1)), false)
                                }
                            }
                            BackpressurePolicy::Custom(_) | BackpressurePolicy::AdviseOnly => {
                                (0, false)
                            }
                        }
                    };
                    // PHASE C: re-lock for the verdict (fresh state!).
                    // Re-check under the FRESH lock: a slot may have freed
                    // while PHASE B ran (no TOCTOU — admit if free).
                    inner = self.lock();
                    if inner.admission.in_flight() < inner.max_in_flight {
                        // Freed while computing — skip the wait/reject arm.
                        // Not an immediate admit: the pacing park below
                        // still applies before the slot is taken.
                    } else {
                        let _wait_ms_inner = if legacy_ms > 0 { legacy_ms } else { park_ms };
                        if custom_mode {
                            // The advisory never exceeds the node's own
                            // pacing ceiling (`cap`): advising a longer
                            // wait than AdaptiveBlock itself would ever
                            // sleep makes the telemetry lie.
                            let bp = Backpressure::new(
                                friction_wait.min(cap),
                                depth,
                                FaultKind::BulkheadFull,
                            );
                            drop(inner);
                            if let Some(react) = snap_pressure {
                                self.run_admission_hook(|| react(bp));
                            } else if let BackpressurePolicy::Custom(react) = snap_policy {
                                self.run_admission_hook(|| react(bp));
                            }
                            inner = self.lock();
                            if inner.admission.in_flight() < inner.max_in_flight {
                                // Freed while reacting — skip the reject
                                // arm; the pacing park below still applies
                                // before the slot is taken.
                            } else {
                                if inner.admission.breaker() == BreakerState::HalfOpen {
                                    inner.half_open_probe = false;
                                }
                                let mut outcome =
                                    Self::record_locked(&mut inner, FaultKind::BulkheadFull, 3);
                                drop(inner);
                                let record = FaultRecord {
                                    context: 0,
                                    kind: FaultKind::BulkheadFull,
                                    ..arming.clone()
                                };
                                self.publish_fault(&mut outcome, &record);
                                Self::emit(outcome, record);
                                return Err(EnterError::BulkheadFull);
                            }
                        } else if shed_now {
                            // Load shedding: past the depth cap, no parking.
                            if inner.admission.breaker() == BreakerState::HalfOpen {
                                inner.half_open_probe = false;
                            }
                            let mut outcome =
                                Self::record_locked(&mut inner, FaultKind::BulkheadFull, 3);
                            drop(inner);
                            let record = FaultRecord {
                                context: 0,
                                kind: FaultKind::BulkheadFull,
                                ..arming.clone()
                            };
                            self.publish_fault(&mut outcome, &record);
                            Self::emit(outcome, record);
                            return Err(EnterError::BulkheadFull);
                        }
                    }
                    let wait_ms = if legacy_ms > 0 { legacy_ms } else { park_ms };
                    parked_ms = wait_ms;
                    if wait_ms > 0 {
                        drop(inner);
                        std::thread::sleep(core::time::Duration::from_millis(wait_ms));
                        inner = self.lock();
                        if inner.admission.in_flight() < inner.max_in_flight {
                            // Slot freed while parked — fall through to admit.
                        } else {
                            if inner.admission.breaker() == BreakerState::HalfOpen {
                                inner.half_open_probe = false;
                            }
                            let mut outcome =
                                Self::record_locked(&mut inner, FaultKind::BulkheadFull, 3);
                            drop(inner);
                            let record = FaultRecord {
                                context: 0,
                                kind: FaultKind::BulkheadFull,
                                ..arming.clone()
                            };
                            self.publish_fault(&mut outcome, &record);
                            Self::emit(outcome, record);
                            return Err(EnterError::BulkheadFull);
                        }
                    } else if inner.admission.in_flight() >= inner.max_in_flight {
                        // Still full with a zero-wait policy: refuse. (A
                        // zero wait means the policy never sleeps — the
                        // reject IS the pacing.) If the PHASE C re-check
                        // above verified a free slot, this arm is skipped
                        // and the caller falls through to admit; the old
                        // unconditional reject refused a verified-free slot
                        // whenever `wait_ms` was 0.
                        if inner.admission.breaker() == BreakerState::HalfOpen {
                            inner.half_open_probe = false;
                        }
                        let mut outcome =
                            Self::record_locked(&mut inner, FaultKind::BulkheadFull, 3);
                        drop(inner);
                        let record = FaultRecord {
                            context: 0,
                            kind: FaultKind::BulkheadFull,
                            ..arming.clone()
                        };
                        self.publish_fault(&mut outcome, &record);
                        Self::emit(outcome, record);
                        return Err(EnterError::BulkheadFull);
                    }
                }
                OverflowPolicy::EvictOldest => {
                    // Overbooking is capped at exactly ONE extra slot: the
                    // legal ceiling is `max + 1` (see `hard_clamp_slots`).
                    // If that slot is taken too, the caller is refused — a
                    // second overbook would be erased by the clamp while
                    // the extra live guard kept its real slot, eroding
                    // `in_flight` accounting and desynchronizing
                    // `lane_in_flight` from it (which silently disables
                    // Critical-over-Background preemption forever).
                    if inner.admission.in_flight() >= inner.max_in_flight.saturating_add(1) {
                        if inner.admission.breaker() == BreakerState::HalfOpen {
                            inner.half_open_probe = false;
                        }
                        let mut outcome =
                            Self::record_locked(&mut inner, FaultKind::BulkheadFull, 3);
                        drop(inner);
                        let record = FaultRecord {
                            context: 0,
                            kind: FaultKind::BulkheadFull,
                            ..arming.clone()
                        };
                        self.publish_fault(&mut outcome, &record);
                        Self::emit(outcome, record);
                        return Err(EnterError::BulkheadFull);
                    }
                    let mut outcome = Self::record_locked(&mut inner, FaultKind::EvictedOldest, 4);
                    drop(inner);
                    let record = FaultRecord {
                        context: 0,
                        kind: FaultKind::EvictedOldest,
                        ..arming.clone()
                    };
                    self.publish_fault(&mut outcome, &record);
                    Self::emit(outcome, record);
                    inner = self.lock();
                }
            }
        }

        // 4. Queue horizon: backpressure gauge when the buffer is full.
        // Telemetry record only: the call is NOT refused here, so counting a
        // bulkhead rejection would double-book an admission that goes on to
        // succeed, and executing `policy.action` here would trip a breaker
        // or raise the alert flag on an admission that goes through.
        // `record_telemetry_locked` books the `reported[BufferOverflow]`
        // metric + console line and skips every policy command.
        if inner.admission_horizon > 0 && inner.admission.in_flight() >= inner.admission_horizon {
            let mut outcome = Self::record_telemetry_locked(&mut inner, FaultKind::BufferOverflow);
            drop(inner);
            let record = FaultRecord {
                context: 0,
                kind: FaultKind::BufferOverflow,
                ..arming.clone()
            };
            self.publish_fault(&mut outcome, &record);
            Self::emit(outcome, record);
            inner = self.lock();
        }

        // 5. Token bucket: at most rate_per_sec admissions per second.
        if inner.rate_per_sec > 0 {
            let rate = inner.rate_per_sec;
            let (last_ms, tokens) =
                refill_tokens(inner.rate_last_ms, inner.rate_tokens, entered_at_ms, rate);
            inner.rate_last_ms = last_ms;
            inner.rate_tokens = tokens;
            if inner.rate_tokens < 1.0 {
                if inner.admission.breaker() == BreakerState::HalfOpen {
                    inner.half_open_probe = false;
                }
                let mut outcome = Self::record_locked(&mut inner, FaultKind::RateLimited, 6);
                drop(inner);
                // PHASE B: the record (and its optional owned detail) is
                // built OUTSIDE the lock — same contract as every other
                // rejection arm.
                let record = FaultRecord {
                    context: 0,
                    kind: FaultKind::RateLimited,
                    ..arming.clone()
                };
                self.publish_fault(&mut outcome, &record);
                Self::emit(outcome, record);
                return Err(EnterError::RateLimited);
            }
            inner.rate_tokens -= 1.0;
        }

        // PHASE C (commit): the occupancy lives in the lock-free book.
        //
        // The slot is RESERVED first (one compare-exchange against the
        // policy ceiling): a fast-path admission may have taken the last
        // slot while this caller was parking, and the exchange — not the
        // earlier peek — is the authority. A refused reservation is a
        // real BulkheadFull, booked like every other refusal.
        //
        // The epoch is adopted AFTER the reservation: a rejection must
        // leave the caller's coordinates free (a full bulkhead never
        // burns the wire epoch). A header that lost the race to a higher
        // epoch is genuinely late — it hands the reservation straight
        // back and refuses as StaleEpoch without burning a slot.
        let lane = (priority.code() as usize).min(Priority::MAX_INDEX);
        let ceiling = match inner.overflow {
            OverflowPolicy::EvictOldest => inner.max_in_flight.saturating_add(1),
            OverflowPolicy::RejectNew => inner.max_in_flight,
        };
        if !inner.admission.reserve(ceiling) {
            if inner.admission.breaker() == BreakerState::HalfOpen {
                inner.half_open_probe = false;
            }
            let mut outcome = Self::record_locked(&mut inner, FaultKind::BulkheadFull, 3);
            drop(inner);
            let record = FaultRecord {
                context: 0,
                kind: FaultKind::BulkheadFull,
                ..arming.clone()
            };
            self.publish_fault(&mut outcome, &record);
            Self::emit(outcome, record);
            return Err(EnterError::BulkheadFull);
        }
        if space == CoordSpace::Caller && !inner.gate.observe(&header) {
            // The reserved slot goes straight back: a stale epoch never
            // becomes an admission.
            inner.admission.undo_reserve();
            if inner.admission.breaker() == BreakerState::HalfOpen {
                inner.half_open_probe = false;
            }
            let mut outcome = Self::record_locked(&mut inner, FaultKind::StaleEpoch, 2);
            drop(inner);
            let record = FaultRecord {
                context: 0,
                kind: FaultKind::StaleEpoch,
                ..arming.clone()
            };
            self.publish_fault(&mut outcome, &record);
            Self::emit(outcome, record);
            return Err(EnterError::StaleEpoch);
        }
        inner.admission.commit(lane);
        if priority == Priority::Critical {
            inner.admission.set_preempt_requested(false);
        }
        let was_half_open =
            inner.admission.breaker() == BreakerState::HalfOpen && inner.half_open_probe;
        let deadline = inner.timeout_ms;
        let cpu_budget = inner.cpu_budget_ms;
        let stall_ceiling = inner.stall_ceiling_ms;
        let envelope = inner.envelope;
        drop(inner);

        Ok(TrackedGuard {
            node: self.inner.clone(),
            guard: Some(crate::SnubberGuard::new(epoch, task_id, rollback)),
            arming,
            settled: false,
            is_passthrough: false,
            is_probe: was_half_open,
            priority,
            armed_at_ms: if needs_stamp(deadline) { now_ms() } else { 0 },
            rollback_budget_ms: self.rollback_budget_ms,
            deadline_ms: deadline,
            cpu_budget_ms: cpu_budget,
            stall_ceiling_ms: stall_ceiling,
            cpu_sampler: None,
            cpu_sampler_shared: None,
            armed_cpu_ms: 0,
            stage: 0,
            stage_label: None,
            context: 0,
            compensation_in_flight: false,
            queue_wait_ms: parked_ms,
            retry_count: 0,
            profile: None,
            envelope,
        })
    }

    /// Pass-through dummy admission (canary law): lock-free count, drop the
    /// user rollback UNINVOKED, return a guard that settles to no-op.
    /// `let _ = rollback;` frees the closure captures WITHOUT executing
    /// the body — the foreign resource stays dirty by construction.
    pub(super) fn enter_passthrough_dummy<F: FnOnce()>(
        &self,
        arming: FaultRecord,
        rollback: Option<F>,
    ) -> TrackedGuard<F> {
        self.passthrough_admissions.fetch_add(1, Ordering::Relaxed);
        // The user's rollback is freed UNINVOKED: dropping the `Option`
        // runs the closure's captures, never its body -- the foreign
        // resource stays dirty by construction. An empty slot (the
        // impossible case) frees nothing, which is the same outcome.
        drop(rollback);
        TrackedGuard {
            node: self.inner.clone(),
            guard: None,
            arming,
            settled: false,
            is_passthrough: true,
            is_probe: false,
            priority: Priority::Normal,
            armed_at_ms: 0,
            rollback_budget_ms: 0,
            deadline_ms: 0,
            cpu_budget_ms: 0,
            stall_ceiling_ms: 0,
            cpu_sampler: None,
            cpu_sampler_shared: None,
            armed_cpu_ms: 0,
            stage: 0,
            stage_label: None,
            context: 0,
            compensation_in_flight: false,
            queue_wait_ms: 0,
            retry_count: 0,
            profile: None,
            envelope: ExecutionEnvelope::off(),
        }
    }

    /// Manually close the breaker after an external recovery.
    pub fn reset_breaker(&self) {
        let mut inner = self.lock();
        inner.admission.set_breaker(BreakerState::Closed);
        inner.half_open_probe = false;
        inner.admission.streak_reset();
    }

    /// Success settlement for the erased admissions
    /// ([`Self::arm_probe`] / [`Self::arm_supervised_probe`]):
    /// booked when the ERASED guard's `commit()` runs, never at
    /// admission. Mirrors the sync commit: `committed += 1`, one window
    /// outcome, failure streak reset, and a HalfOpen probe closes.
    ///
    /// A holding admission (`held_lane = Some(lane)`) releases its slot in
    /// the same lock that books the outcome and wakes ONE parked waiter
    /// outside it — exactly one release per transaction, as on the sync path.
    #[cfg(feature = "alloc")]
    pub(super) fn settle_erased_commit(&self, was_probe: bool, held_lane: Option<usize>) {
        let book = Arc::clone(&self.admission);
        let waker = if was_probe || book.failure_window() > 0 {
            let mut inner = self.lock();
            book.book_commit();
            note_outcome(&mut inner, false);
            inner.stats.window_outcomes = inner.window_outcomes;
            inner.stats.window_failures = inner.window_failures;
            if was_probe {
                inner.half_open_probe = false;
                book.set_breaker(BreakerState::Closed);
            }
            let waker = match held_lane {
                Some(lane) => {
                    let transferred = release_slot_inner(&mut inner, lane);
                    hand_off_slot(&mut inner, transferred)
                }
                None => None,
            };
            // The node lock is released BEFORE the wake (PHASE B): the
            // waker is foreign code.
            drop(inner);
            waker
        } else {
            // LOCK-FREE SETTLE (F39): the erased success settle too.
            //
            // F42: the streak reset goes BEFORE the release -- the locked
            // arm above has always done that, and a failure that lands
            // after the slot came back must not be erased by a late
            // `store(0)`.
            book.book_commit();
            let mut transferred = false;
            if let Some(lane) = held_lane {
                // F44: the release and the question "is somebody waiting?"
                // are ONE compare-exchange. A queued waiter gets the slot
                // TRANSFERRED (the count never drops), so a fresh arrival
                // cannot barge in front of it.
                transferred = book.release_or_transfer(lane);
                if book.in_flight() == 0 {
                    book.set_preempt_requested(false);
                }
            }
            if transferred {
                // The slot is already counted for the waiter: hand it over.
                let mut inner = self.lock();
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

    /// Failure settlement for the erased admissions: a rollback (drop or
    /// panic) books one planned abort and re-opens a HalfOpen probe — the
    /// downstream was NOT healthy. The slot was already released at
    /// admission, so `explicit_aborts` is the counter that balances the
    /// `total_started` the admission booked (no phantom `implicit_drops`,
    /// no permanently drifting depth gauge). Planned aborts do not feed
    /// the failure streak, matching the sync `abort()` path.
    #[cfg(feature = "alloc")]
    pub(super) fn settle_erased_rollback(&self, was_probe: bool, held_lane: Option<usize>) {
        let waker = {
            let mut inner = self.lock();
            inner.stats.explicit_aborts = inner.stats.explicit_aborts.saturating_add(1);
            if was_probe {
                inner.half_open_probe = false;
                inner.admission.set_breaker(BreakerState::Open);
            }
            let waker = match held_lane {
                Some(lane) => {
                    let transferred = release_slot_inner(&mut inner, lane);
                    hand_off_slot(&mut inner, transferred)
                }
                None => None,
            };
            // The node lock is released BEFORE the wake (PHASE B): the
            // waker is foreign code.
            drop(inner);
            waker
        };
        if let Some(w) = waker {
            w.wake();
        }
    }

    /// Compile-time error budget: bake `MAX_ERRORS` into the call site.
    ///
    /// Returns a builder with the console reporter armed for at most
    /// `MAX_ERRORS` lines per node lifetime. The budget is a const
    /// generic — `SnubberNode::with_error_budget::<8>("drv")` vs
    /// `SnubberNode::with_error_budget::<0>("drv")` (silent) are different
    /// types of intent, checked at compile time, with zero runtime cost.
    ///
    /// When `MAX_ERRORS == 0` the node still records hooks + `stats()`,
    /// it just never prints.
    pub fn with_error_budget<const MAX_ERRORS: usize>(
        name: impl Into<NodeName>,
    ) -> SnubberNodeBuilder {
        SnubberNode::builder(name)
            .console_report(MAX_ERRORS > 0)
            .console_cap(MAX_ERRORS)
    }

    /// Console reporter with auto-detect: prints only when stderr is a
    /// real console (desktop daemon / CLI session), never into a pipe,
    /// file redirect, or a GUI/service process without a terminal.
    ///
    /// Detection is one [`std::io::IsTerminal`] probe at build time
    /// (stable since Rust 1.70, our MSRV — no FFI, no `unsafe`), so there
    /// is no per-fault syscall. Combine with
    /// [`SnubberNode::with_error_budget`] for the cap:
    ///
    /// ```rust,no_run
    /// use snubber::SnubberNode;
    /// let node = SnubberNode::console_node::<8>("win32_driver");
    /// ```
    pub fn console_node<const MAX_ERRORS: usize>(name: impl Into<NodeName>) -> SnubberNode {
        Self::with_error_budget::<MAX_ERRORS>(name)
            .console_report(self::console_attached())
            .build()
    }

    /// Bulkhead probe: `true` if `in_flight < max_in_flight` right now.
    #[must_use]
    pub fn bulkhead_has_room(&self) -> bool {
        self.admission.in_flight() < self.max_in_flight
    }

    /// Single atomic admission attempt for `enter_async`:
    /// Checks breaker, epoch gate, bulkhead, and token bucket.
    /// If bulkhead is full, parks `waker` in `inner.waiters` and returns `Pending`
    /// WITHOUT consuming `rollback`!
    pub(crate) fn enter_async_attempt<F: FnOnce()>(
        &self,
        a: AsyncAttempt<'_, F>,
    ) -> core::task::Poll<Result<TrackedGuard<F>, EnterError>> {
        let AsyncAttempt {
            epoch,
            task_id,
            space,
            loc,
            rollback,
            waker,
            parked_out,
            prior_state,
            enqueued_at_ms,
        } = a;
        // Pass-through transit: ready dummy NOW, never park a Waker.
        // Consumes the rollback UNINVOKED (`take` + `let _` frees captures
        // without running the body). No lock, no queue, no EpochGate.
        if self.passthrough {
            // The body travels through an Option (the future may park
            // before the admission lands), and the take can only fail if
            // the future was polled AFTER it returned Ready -- a caller
            // bug. The body is freed UNINVOKED here either way, so an
            // empty slot is handled, not panicked.
            let rb = rollback.take();
            let arming = FaultRecord {
                context: 0,
                kind: FaultKind::ImplicitDrop,
                node: self.passthrough_name(),
                file: loc.file(),
                line: loc.line(),
                header: TransactionHeader::new(epoch, task_id),
                detail: None,
                stage: 0,
                stage_label: None,
                queue_wait_ms: 0,
                elapsed_ms: 0,
                retry_count: 0,
            };
            return core::task::Poll::Ready(Ok(self.enter_passthrough_dummy(arming, rb)));
        }
        // Memory pressure: never park a waker behind a draining node.
        // The rollback stays in `Option`; the future drop frees it.
        if self.memory_pressure.load(Ordering::Acquire) {
            self.memory_rejections.fetch_add(1, Ordering::Relaxed);
            return core::task::Poll::Ready(Err(EnterError::MemoryPressure));
        }
        // Same law as the sync path: a poll on the thread that is inside
        // this node's rollback body is booked; `Refuse` answers NOW
        // instead of parking the waker behind the body's own slot.
        if let Some(err) = self.note_reentry() {
            return core::task::Poll::Ready(Err(err));
        }
        // LOCK-FREE FAST PATH (F38): a fresh arrival (never parked),
        // minted coordinates, no rate limiter, breaker Closed and room in
        // the bulkhead -> ONE compare-exchange claims the slot. No mutex,
        // no waker clone, no clock read.
        //
        // A future that already parked keeps the slow path: its TTL
        // origin, its queue entry and its reservation are the slow
        // path's business.
        if space == CoordSpace::Minted
            && prior_state.is_none()
            && self.rate_per_sec == 0
            && self.overflow == OverflowPolicy::RejectNew
            && !(self.admission_horizon > 0 && self.admission.in_flight() >= self.admission_horizon)
            && self.admission.try_claim(self.max_in_flight, 1)
        {
            let deadline = self.timeout_ms;
            let arming = FaultRecord {
                context: 0,
                kind: FaultKind::ImplicitDrop,
                node: self.name.clone(),
                file: loc.file(),
                line: loc.line(),
                header: TransactionHeader::new(epoch, task_id),
                detail: None,
                stage: 0,
                stage_label: None,
                queue_wait_ms: 0,
                elapsed_ms: 0,
                retry_count: 0,
            };
            // The body travels through an Option (the future may park before
            // the admission lands), and the take can only fail if the
            // future was polled AFTER it returned Ready -- a caller bug.
            // The guard takes the slot AS IT IS: the v0.1 guard runs the
            // body only if the slot holds one, so an empty slot means
            // "no body to run" instead of a panic in the admission path.
            let rb = rollback.take();
            let guard = crate::SnubberGuard::new_with_slot(epoch, task_id, rb);
            return core::task::Poll::Ready(Ok(TrackedGuard {
                guard: Some(guard),
                node: self.inner.clone(),
                arming,
                deadline_ms: deadline,
                cpu_budget_ms: self.cpu_budget_ms,
                stall_ceiling_ms: self.stall_ceiling_ms,
                cpu_sampler: None,
                cpu_sampler_shared: None,
                armed_cpu_ms: 0,
                armed_at_ms: if needs_stamp(deadline) { now_ms() } else { 0 },
                rollback_budget_ms: self.rollback_budget_ms,
                settled: false,
                is_passthrough: false,
                is_probe: false,
                priority: Priority::Normal,
                stage: 0,
                stage_label: None,
                context: 0,
                compensation_in_flight: false,
                queue_wait_ms: 0,
                retry_count: 0,
                profile: None,
                envelope: self.envelope,
            }));
        }
        let now = now_ms();
        // The TTL clock starts when the future actually PARKS (first
        // `waiters` entry), not at future construction: an executor may
        // buffer a future long before the first poll, and "expired in
        // queue" must mean it really queued.
        let wait_ms = now.saturating_sub(enqueued_at_ms.unwrap_or(now));
        let header = TransactionHeader::new(epoch, task_id);
        // Clone the waker BEFORE the lock: `Waker::clone` invokes foreign
        // vtable code (and may allocate). The parked entry then owns a
        // plain value, so no executor code runs under the node mutex.
        let waker = waker.clone();
        let mut inner = self.lock();

        // 0. Task TTL check: if task waited longer than task_ttl_ms, fail fast.
        if inner.task_ttl_ms > 0 && wait_ms > inner.task_ttl_ms {
            let record = FaultRecord {
                context: 0,
                kind: FaultKind::Timeout,
                node: inner.name.clone(),
                file: loc.file(),
                line: loc.line(),
                header,
                detail: Some(FaultDetail::Static("task ttl expired in queue")),
                stage: 0,
                stage_label: None,
                queue_wait_ms: wait_ms,
                elapsed_ms: 0,
                retry_count: 0,
            };
            let mut outcome = Self::record_locked(&mut inner, FaultKind::Timeout, 0);
            drop(inner);
            self.publish_fault(&mut outcome, &record);
            Self::emit(outcome, record);
            return core::task::Poll::Ready(Err(EnterError::QueueTtlExpired));
        }

        // 1. Breaker: OPEN fails fast; HALF_OPEN admits exactly one probe.
        match inner.admission.breaker() {
            BreakerState::Open => {
                let record = FaultRecord {
                    context: 0,
                    kind: FaultKind::BreakerOpen,
                    node: inner.name.clone(),
                    file: loc.file(),
                    line: loc.line(),
                    header,
                    detail: None,
                    stage: 0,
                    stage_label: None,
                    queue_wait_ms: wait_ms,
                    elapsed_ms: 0,
                    retry_count: 0,
                };
                let mut outcome = Self::record_locked(&mut inner, FaultKind::BreakerOpen, 1);
                drop(inner);
                self.publish_fault(&mut outcome, &record);
                Self::emit(outcome, record);
                return core::task::Poll::Ready(Err(EnterError::BreakerOpen));
            }
            BreakerState::HalfOpen => {
                if inner.half_open_probe {
                    let record = FaultRecord {
                        context: 0,
                        kind: FaultKind::BreakerOpen,
                        node: inner.name.clone(),
                        file: loc.file(),
                        line: loc.line(),
                        header,
                        detail: None,
                        stage: 0,
                        stage_label: None,
                        queue_wait_ms: wait_ms,
                        elapsed_ms: 0,
                        retry_count: 0,
                    };
                    let mut outcome = Self::record_locked(&mut inner, FaultKind::BreakerOpen, 1);
                    drop(inner);
                    self.publish_fault(&mut outcome, &record);
                    Self::emit(outcome, record);
                    return core::task::Poll::Ready(Err(EnterError::BreakerOpen));
                }
                inner.half_open_probe = true;
            }
            BreakerState::Closed => {}
        }

        // 2. Epoch: stale packets never touch hardware.
        // A generation bump is ALWAYS fresh (re-handshake): a rebooted
        // client's first packet must not be dropped, even at epoch 0 —
        // it would be retransmitted forever against a gate that already
        // adopted the generation. Mirrors `EpochGate::observe`. The
        // epoch itself is adopted at slot commit (step 5) — a queue
        // rejection here must not burn the caller's coordinates.
        if space == CoordSpace::Caller && !inner.gate.peek(&header) {
            if inner.admission.breaker() == BreakerState::HalfOpen {
                inner.half_open_probe = false;
            }
            let record = FaultRecord {
                context: 0,
                kind: FaultKind::StaleEpoch,
                node: inner.name.clone(),
                file: loc.file(),
                line: loc.line(),
                header,
                detail: None,
                stage: 0,
                stage_label: None,
                queue_wait_ms: wait_ms,
                elapsed_ms: 0,
                retry_count: 0,
            };
            let mut outcome = Self::record_locked(&mut inner, FaultKind::StaleEpoch, 2);
            drop(inner);
            self.publish_fault(&mut outcome, &record);
            Self::emit(outcome, record);
            return core::task::Poll::Ready(Err(EnterError::StaleEpoch));
        }

        // A GRANTED waiter owns a slot: the node reserved it when a
        // settle freed one (see `hand_off_slot`). It skips the bulkhead
        // check and does NOT claim a second slot at admission — the
        // permit it holds IS the slot. This is what makes the queue
        // FAIR: a fresh arrival can no longer barge in front of a task
        // that already queued.
        let granted = prior_state.is_some_and(|state| state.is_granted());

        // 3. Bulkhead: if full, park the waker and return Pending WITHOUT consuming rollback!
        //
        // F39 HANDSHAKE: the settle releases the slot OUTSIDE the lock, so
        // a waiter that decides to park must ANNOUNCE itself BEFORE it
        // re-reads the occupancy. The settle releases, THEN reads the depth;
        // the waiter announces, THEN reads the occupancy. With the fences
        // in `park_announce` / `release_or_transfer` the two orders force
        // one of the two to see the other: either this waiter sees the freed
        // slot and admits ITSELF, or the settle sees the announced waiter
        // and hands the slot over. Without the announce the settle could
        // read an empty depth between this waiter's occupancy read and its
        // push -- a parked waiter with a free slot and nobody left to wake
        // it (a lost wakeup).
        let mut announce: Option<ParkAnnounce> = None;
        if !granted && inner.admission.in_flight() >= inner.max_in_flight {
            let armed = ParkAnnounce::arm(Arc::clone(&inner.admission));
            if inner.admission.in_flight() >= inner.max_in_flight {
                // Still full: the waiter really parks, and the announce
                // becomes the queued depth.
                announce = Some(armed);
            }
            // else: the slot came home while we were deciding. `armed`
            // drops here and withdraws the announce; the admission below
            // continues and claims the slot itself.
        }
        if let Some(mut announce) = announce {
            if inner.admission.breaker() == BreakerState::HalfOpen {
                inner.half_open_probe = false;
            }

            // Identity dedup: update THIS future's own queue entry, matched
            // by its `evicted` flag. Two futures polled by one task share a
            // waker, so a `will_wake` scan would cross-match and orphan the
            // sibling's entry (flag minted for B overwrote A's waiter).
            if let Some(prev) = prior_state {
                if let Some(slot) = inner
                    .waiters
                    .iter_mut()
                    .find(|w| Arc::ptr_eq(&w.state, prev))
                {
                    // Swap the waker but drop the replaced one AFTER the
                    // lock: dropping a `Waker` runs executor code, which may
                    // take its own locks or panic.
                    let old = core::mem::replace(&mut slot.waker, waker);
                    *parked_out = Some(Arc::clone(prev));
                    // TTL origin stays at the FIRST park: `enqueued_at_ms`
                    // was stamped when this entry was pushed. Re-stamping
                    // here would let a spurious re-poll loop starve the
                    // `task_ttl` check forever.
                    drop(inner);
                    drop(old);
                    return core::task::Poll::Pending;
                }
                // The entry is gone. If an evictor retired it (the flag is
                // stored under this same lock), the documented verdict for
                // that future is `QueueFull`: re-parking here would burn a
                // fresh slot and could evict a bystander. A settle pop
                // leaves the flag clear — that re-park is honest.
                if prev.is_evicted() {
                    drop(inner);
                    return core::task::Poll::Ready(Err(EnterError::QueueFull));
                }
            }

            // The waiter-queue ceiling. `0` means the queue is DISABLED:
            // nobody may park, so an async caller that finds the bulkhead
            // full is refused NOW. The old `max(1)` floor silently turned
            // a zero-capacity queue into a one-slot buffer — one knob, two
            // laws. The sync admission horizon has its own knob
            // (`admission_horizon`), so the two never share a number by
            // accident.
            let q_cap = inner.queue_limit;
            let queue_closed = q_cap == 0;
            let mut evicted_waker: Option<core::task::Waker> = None;
            // `EvictOldest` needs a waiter to evict; a DISABLED queue has
            // none, so it refuses exactly like `RejectNew` does.
            let evict_oldest = !queue_closed
                && inner.waiters.len() >= q_cap
                && matches!(inner.overflow, OverflowPolicy::EvictOldest);
            if queue_closed || inner.waiters.len() >= q_cap {
                if evict_oldest {
                    // Evict the oldest waiter WOKEN, never silently: mark
                    // its future so the woken task's re-poll resolves to
                    // an honest `QueueFull` instead of hanging as a
                    // zombie. Wake happens OUTSIDE the lock (PHASE B).
                    evicted_waker = evict_oldest_waiter(&mut inner);
                    // `stats.evicted` is bumped by `record_locked` below
                    // (bump kind 4, parity with the sync arm) — do not
                    // double-count here.
                } else {
                    let record = FaultRecord {
                        context: 0,
                        kind: FaultKind::BufferOverflow,
                        node: inner.name.clone(),
                        file: loc.file(),
                        line: loc.line(),
                        header,
                        detail: Some(FaultDetail::Static("wait queue full")),
                        stage: 0,
                        stage_label: None,
                        queue_wait_ms: wait_ms,
                        elapsed_ms: 0,
                        retry_count: 0,
                    };
                    let mut outcome = Self::record_locked(&mut inner, FaultKind::BufferOverflow, 3);
                    drop(inner);
                    self.publish_fault(&mut outcome, &record);
                    Self::emit(outcome, record);
                    return core::task::Poll::Ready(Err(EnterError::QueueFull));
                }
            }
            // The handshake state is minted here, under the lock. Hoisting
            // it above `self.lock()` would allocate on every admitted poll
            // to save one allocation on the cold "bulkhead full" path, so
            // this is the single unavoidable park allocation. It never runs
            // on the admitted steady path.
            let state = Arc::new(WaiterState::new());
            *parked_out = Some(Arc::clone(&state));
            *enqueued_at_ms = Some(now);
            inner.waiters.push_back(ParkedWaiter { waker, state });
            // The depth gauge is atomic: the lock-free settle reads it to
            // decide whether it must take the mutex for the hand-off. The
            // announce already moved it (the F39 handshake), and the waiter
            // is now IN the queue -- so the announce IS the depth.
            announce.disarm();
            // Telemetry parity with the sync EvictOldest arm: the eviction
            // goes through `record_locked` + the per-kind policy, so a
            // user's `.policy(EvictedOldest, ..)` fires on the async path
            // too. `record_locked` books `stats.evicted` (bump code 4) AND
            // `reported[EvictedOldest]` (the unconditional slot), so the
            // `evicted_oldest_total` export is non-zero on this path.
            let evicted_record = evicted_waker.as_ref().map(|_| FaultRecord {
                context: 0,
                kind: FaultKind::EvictedOldest,
                node: inner.name.clone(),
                file: loc.file(),
                line: loc.line(),
                header,
                detail: Some(FaultDetail::Static("oldest async waiter evicted")),
                stage: 0,
                stage_label: None,
                queue_wait_ms: wait_ms,
                elapsed_ms: 0,
                retry_count: 0,
            });
            let evicted_outcome = evicted_record
                .as_ref()
                .map(|_| Self::record_locked(&mut inner, FaultKind::EvictedOldest, 4));
            drop(inner);
            if let (Some(record), Some(mut outcome)) = (evicted_record, evicted_outcome) {
                self.publish_fault(&mut outcome, &record);
                Self::emit(outcome, record);
            }
            if let Some(w) = evicted_waker {
                w.wake();
            }
            return core::task::Poll::Pending;
        }

        // 4. Token bucket: at most rate_per_sec admissions per second.
        if inner.rate_per_sec > 0 {
            let rate = inner.rate_per_sec;
            let (last_ms, tokens) = refill_tokens(inner.rate_last_ms, inner.rate_tokens, now, rate);
            inner.rate_last_ms = last_ms;
            inner.rate_tokens = tokens;
            if inner.rate_tokens < 1.0 {
                if inner.admission.breaker() == BreakerState::HalfOpen {
                    inner.half_open_probe = false;
                }
                let node_name = inner.name.clone();
                let mut outcome = Self::record_locked(&mut inner, FaultKind::RateLimited, 6);
                drop(inner);
                let record = FaultRecord {
                    context: 0,
                    kind: FaultKind::RateLimited,
                    node: node_name,
                    file: loc.file(),
                    line: loc.line(),
                    header,
                    detail: None,
                    stage: 0,
                    stage_label: None,
                    queue_wait_ms: wait_ms,
                    elapsed_ms: 0,
                    retry_count: 0,
                };
                self.publish_fault(&mut outcome, &record);
                Self::emit(outcome, record);
                return core::task::Poll::Ready(Err(EnterError::RateLimited));
            }
            inner.rate_tokens -= 1.0;
        }

        // 5. Commit slot. The occupancy lives in the lock-free book: the
        // slot is RESERVED first (one compare-exchange), and the epoch is
        // adopted only AFTER the reservation succeeded. A queue rejection
        // above never burns the caller's coordinates, and a header that
        // lost the race to a higher epoch is shed as stale, exactly like
        // the sync path (never silently admitted).
        let lane = 1usize; // the async lane is Normal
        if !granted && !inner.admission.reserve(inner.max_in_flight) {
            if inner.admission.breaker() == BreakerState::HalfOpen {
                inner.half_open_probe = false;
            }
            let record = FaultRecord {
                context: 0,
                kind: FaultKind::BulkheadFull,
                node: inner.name.clone(),
                file: loc.file(),
                line: loc.line(),
                header,
                detail: None,
                stage: 0,
                stage_label: None,
                queue_wait_ms: wait_ms,
                elapsed_ms: 0,
                retry_count: 0,
            };
            let mut outcome = Self::record_locked(&mut inner, FaultKind::BulkheadFull, 3);
            drop(inner);
            self.publish_fault(&mut outcome, &record);
            Self::emit(outcome, record);
            return core::task::Poll::Ready(Err(EnterError::BulkheadFull));
        }
        if space == CoordSpace::Caller && !inner.gate.observe(&header) {
            if !granted {
                // The reserved slot goes straight back: a stale epoch
                // never becomes an admission.
                inner.admission.undo_reserve();
            }
            if inner.admission.breaker() == BreakerState::HalfOpen {
                inner.half_open_probe = false;
            }
            let record = FaultRecord {
                context: 0,
                kind: FaultKind::StaleEpoch,
                node: inner.name.clone(),
                file: loc.file(),
                line: loc.line(),
                header,
                detail: None,
                stage: 0,
                stage_label: None,
                queue_wait_ms: wait_ms,
                elapsed_ms: 0,
                retry_count: 0,
            };
            let mut outcome = Self::record_locked(&mut inner, FaultKind::StaleEpoch, 2);
            drop(inner);
            self.publish_fault(&mut outcome, &record);
            Self::emit(outcome, record);
            return core::task::Poll::Ready(Err(EnterError::StaleEpoch));
        }
        if granted {
            // The permit is ALREADY counted in the admission book: the slot
            // moved from the settling guard to this waiter. Consume the
            // reservation (the slot now belongs to the guard) instead of
            // claiming a second one.
            if let Some(state) = prior_state {
                state.revoke();
            }
        }
        inner.admission.commit(lane);

        // The probe ROLE, not just the breaker position: `half_open_probe`
        // is released whenever this attempt parks or is shed, so a later
        // admission must not inherit it merely because the breaker is
        // still HalfOpen.
        let is_probe = inner.admission.breaker() == BreakerState::HalfOpen && inner.half_open_probe;
        let deadline_ms = inner.timeout_ms;
        let cpu_budget_ms = inner.cpu_budget_ms;
        let stall_ceiling_ms = inner.stall_ceiling_ms;
        let envelope = inner.envelope;
        let node_arc = self.inner.clone();
        let node_name = inner.name.clone();
        drop(inner);

        // The lock is released; the body travels through an Option (the
        // future may park before the admission lands), and the take can
        // only fail if the future was polled AFTER it returned Ready -- a
        // caller bug. The guard takes the slot AS IT IS: the v0.1 guard
        // runs the body only if the slot holds one, so an empty slot
        // means "no body to run" instead of stranding the closure
        // uncalled AND panicking on the way out.
        let rb = rollback.take();
        let guard = crate::SnubberGuard::new_with_slot(epoch, task_id, rb);
        let arming = FaultRecord {
            context: 0,
            kind: FaultKind::ImplicitDrop,
            node: node_name,
            file: loc.file(),
            line: loc.line(),
            header,
            detail: None,
            stage: 0,
            stage_label: None,
            queue_wait_ms: wait_ms,
            elapsed_ms: 0,
            retry_count: 0,
        };
        core::task::Poll::Ready(Ok(TrackedGuard {
            guard: Some(guard),
            node: node_arc,
            arming,
            deadline_ms,
            cpu_budget_ms,
            stall_ceiling_ms,
            cpu_sampler: None,
            cpu_sampler_shared: None,
            armed_cpu_ms: 0,
            armed_at_ms: if needs_stamp(deadline_ms) { now } else { 0 },
            rollback_budget_ms: self.rollback_budget_ms,
            settled: false,
            is_passthrough: false,
            is_probe,
            priority: Priority::Normal,
            stage: 0,
            stage_label: None,
            context: 0,
            compensation_in_flight: false,
            queue_wait_ms: wait_ms,
            retry_count: 0,
            profile: None,
            envelope,
        }))
    }

    /// Deregister one parked async waiter by its future's identity flag.
    ///
    /// Called from `Drop for EnterFuture` when a parked future is dropped:
    /// without this its queue entry squats a slot forever and later
    /// admissions starve behind a waker nobody will wake.
    /// Cancellation also HANDS OFF: a settle pops one winner and wakes it
    /// outside the lock; if that task is dropped before polling, its queue
    /// entry is already gone and nobody would wake the next waiter on a
    /// quiescent node. Handing the slot to the next waiter whenever a slot
    /// is genuinely free closes that hole — as a RESERVATION, so the next
    /// waiter cannot be barged in front of either.
    ///
    /// A future that was GRANTED a slot and goes away without using it
    /// gives the permit BACK here: a cancelled task must not hold a slot
    /// hostage, and the baton passes to the next waiter.
    pub(crate) fn deregister_waiter(&self, state: &Arc<WaiterState>) {
        let (removed, handoff) = {
            let mut inner = self.lock();
            let (removed, handoff) = if state.is_granted() {
                // This future OWNS a reserved slot and goes away without
                // using it: GIVE THE PERMIT BACK and hand it to the next
                // waiter. The baton never stops — a cancelled task must
                // not hold a slot hostage.
                state.revoke();
                // The permit was RESERVED, never booked: it goes back
                // without touching the histogram or the gauge -- and
                // WITHOUT dropping the count (F44): the next waiter
                // INHERITS it (a transfer, not a release-and-reserve), so
                // the count never dips while the queue is not empty.
                let handoff = hand_off_slot(&mut inner, true);
                (None, handoff)
            } else {
                // A state identifies exactly one queue entry (re-parks
                // update in place), so locating and removing it drops
                // nothing else. The removed `ParkedWaiter` — and its
                // `Waker` — is returned and dropped after the lock is
                // released.
                let removed = inner
                    .waiters
                    .iter()
                    .position(|w| Arc::ptr_eq(&w.state, state))
                    .and_then(|idx| inner.waiters.remove(idx));
                if removed.is_some() {
                    inner.admission.waiter_left();
                }
                // A genuinely free slot goes to the next waiter — as a
                // RESERVATION, so a fresh arrival cannot barge in front
                // of it either.
                let handoff = if inner.admission.in_flight() < inner.max_in_flight {
                    hand_off_slot(&mut inner, false)
                } else {
                    None
                };
                (removed, handoff)
            };
            // The node lock is released BEFORE the wake (PHASE B).
            drop(inner);
            (removed, handoff)
        };
        drop(removed);
        if let Some(w) = handoff {
            w.wake();
        }
    }
}

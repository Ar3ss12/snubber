//! settle.rs — The settle: the arms of a tracked transaction, and the helpers around them.

use super::*;

use super::ledger::{lock_ledger, publish_fault_arc, record_rollback_stall};
use super::profile::{streak_trip_locked, to_us};

impl<F: FnOnce()> TrackedGuard<F> {
    /// Has this guard passed its watchdog deadline?
    /// Returns `false` if no timeout was configured (`deadline_ms == 0`) or if already settled.
    #[inline]
    #[must_use]
    pub fn is_expired(&self) -> bool {
        if self.settled || self.deadline_ms == 0 {
            false
        } else {
            now_ms().saturating_sub(self.armed_at_ms) > self.deadline_ms
        }
    }

    /// Mark the pipeline stage reached (checkpoint for the reaper).
    ///
    /// Survives `select!` kill: when the future is cancelled mid-`.await`,
    /// the implicit-drop record carries the last `stage`, so the reaper
    /// knows what to undo (stage 1 → undo step 1 only, not the world).
    /// Monotonic use expected (`0 → 1 → 2…`); overwrites are caller's bug.
    #[inline]
    pub fn set_stage(&mut self, stage: u32) {
        self.stage = stage;
    }

    /// Current checkpoint (0 = no checkpoint yet).
    #[inline]
    #[must_use]
    pub fn stage(&self) -> u32 {
        self.stage
    }

    /// Human-readable label of the last checkpoint (`None` if no checkpoint set).
    #[inline]
    #[must_use]
    pub fn stage_label(&self) -> Option<&'static str> {
        self.stage_label
    }

    /// Site data for a `RollbackStall` verdict on this guard's settle path:
    /// the admission coordinates, not the drop site, so a post-mortem names
    /// the transaction that overran.
    pub(super) fn rollback_stall_site(&self, elapsed_ms: u64) -> RollbackStallSite {
        RollbackStallSite {
            file: self.arming.file,
            line: self.arming.line,
            header: self.arming.header,
            stage: self.stage,
            stage_label: self.stage_label,
            queue_wait_ms: self.queue_wait_ms,
            elapsed_ms,
            retry_count: self.retry_count,
        }
    }

    /// Set stage + label in one call (combined [`set_stage`](Self::set_stage)).
    ///
    /// ```text
    /// guard.checkpoint(1, "connected");
    /// guard.checkpoint(2, "headers_sent");
    /// ```
    ///
    /// Survives `select!` kill: the implicit-drop record carries both the
    /// numeric stage AND the label, so the reaper/supervisor knows exactly
    /// what step to undo.
    #[inline]
    pub fn checkpoint(&mut self, stage: u32, label: &'static str) {
        self.stage = stage;
        self.stage_label = Some(label);
    }

    /// Attach the business correlation key (an `order_id`, a
    /// `reservation_id`, ...).
    ///
    /// It rides the lease event the node fires on every non-commit
    /// settle, so the reaper learns WHICH order to compensate -- no
    /// external map from task id to business object.
    ///
    /// May be set AFTER the admission: in a real flow the id often only
    /// exists once step 1 has run (`let order_id = db.insert_pending()?`).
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

    /// Checkpoint + business key in one call.
    ///
    /// Same bookkeeping as [`checkpoint`](Self::checkpoint) plus the
    /// correlation key: one call names the stage, the label and the order.
    #[inline]
    pub fn checkpoint_ctx(&mut self, stage: u32, label: &'static str, context: u64) {
        self.stage = stage;
        self.stage_label = Some(label);
        self.context = context;
    }

    /// Timed checkpoint: close the previous stage and attribute its wall time.
    ///
    /// Same bookkeeping as [`checkpoint`](Self::checkpoint) (the fault
    /// record still carries `stage` + `label`), plus the elapsed time since
    /// the previous timed checkpoint lands in the guard's
    /// [`ExecutionProfile`] under the previous label/kind.
    ///
    /// A guard armed by plain `enter*` has no profile: this degrades to
    /// [`checkpoint`](Self::checkpoint) with zero clock reads.
    #[inline]
    pub fn checkpoint_timed(&mut self, stage: u32, label: &'static str, kind: StageKind) {
        if let Some(p) = self.profile.as_mut() {
            let now = (p.wall)();
            p.checkpoint(now, label, kind);
        }
        self.stage = stage;
        self.stage_label = Some(label);
    }

    /// Profile accumulated so far, without settling (`None` on plain guards).
    #[must_use]
    pub fn profile_snapshot(&self) -> Option<ExecutionProfile> {
        let p = self.profile.as_ref()?;
        let now = (p.wall)();
        let cpu_now = p.cpu.map(|f| f()).unwrap_or(0);
        Some(p.snapshot_at(now, cpu_now))
    }

    /// Settle paths may drop the guard normally: `Drop` early-returns because
    /// `settled` is set, and the `node` `Arc` inside the guard must be
    /// released (`mem::forget` here leaked one `NodeInner` per transaction).
    #[inline]
    pub(super) fn release_profile(&mut self) {
        drop(self.profile.take());
    }

    /// Arm profiling on an already-admitted guard (async entry hook).
    #[inline]
    pub(crate) fn arm_profile(
        &mut self,
        wall: NanoClock,
        cpu: Option<NanoClock>,
        t_enter: u64,
        t_admit: u64,
        cpu_admit: u64,
    ) {
        self.profile = Some(Box::new(ProfileState::new(
            wall,
            cpu,
            t_enter,
            t_admit,
            cpu_admit,
            self.queue_wait_ms,
        )));
    }

    /// Commit and return the execution profile alongside the event.
    ///
    /// `work_wall_us` stops at the commit call; `settle_us` measures the
    /// call itself, so the two never overlap. A plain guard (no profile)
    /// returns a zeroed profile — no clocks were armed.
    pub fn commit_profiled(mut self) -> (SnubberEvent<()>, ExecutionProfile) {
        let Some(state) = self.profile.take() else {
            return (self.commit(), ExecutionProfile::default());
        };
        let wall = state.wall;
        let cpu_now = state.cpu.map(|f| f()).unwrap_or(0);
        let mut profile = state.snapshot_at(wall(), cpu_now);
        let settle_start = wall();
        let event = self.commit();
        profile.settle_us = to_us(wall().saturating_sub(settle_start));
        (event, profile)
    }

    /// Commit and judge the settlement against the node's
    /// [`ExecutionEnvelope`].
    ///
    /// Same profile accounting as [`commit_profiled`](Self::commit_profiled):
    /// `work_wall_us` stops at the commit call. The wall half is judged only
    /// when the guard was armed by a profiled entry (`enter_profiled*` /
    /// `enter_auto_profiled`) — a plain guard has no clock evidence and gets
    /// [`TimeVerdict::Inside`]. The payload half is exact for any guard: it
    /// uses the caller's byte count for the value being committed.
    ///
    /// Underflow and overflow tick their own stats columns
    /// ([`SnubberStats::envelope_underflows`] /
    /// [`SnubberStats::envelope_overflows`]); neither feeds the breaker —
    /// an envelope miss is telemetry, not a transaction failure.
    #[must_use = "the verdict is the point: an underflow is a silent wrong answer, not a success"]
    pub fn commit_enveloped(
        self,
        payload_bytes: u64,
    ) -> (SnubberEvent<()>, ExecutionProfile, EnvelopeVerdict) {
        let profiled = self.profile.is_some();
        let envelope = self.envelope;
        let node = self.node.clone();
        let (event, profile) = self.commit_profiled();
        if envelope.is_off() {
            return (event, profile, EnvelopeVerdict::inside());
        }
        let time = if profiled {
            envelope.time_verdict(u64::from(profile.work_wall_us))
        } else {
            TimeVerdict::Inside
        };
        let verdict = EnvelopeVerdict {
            time,
            payload: envelope.payload_verdict(payload_bytes),
        };
        if verdict.has_underflow() || verdict.has_overflow() {
            let mut inner = lock_ledger(&node);
            if verdict.has_underflow() {
                inner.stats.envelope_underflows = inner.stats.envelope_underflows.saturating_add(1);
            }
            if verdict.has_overflow() {
                inner.stats.envelope_overflows = inner.stats.envelope_overflows.saturating_add(1);
            }
        }
        (event, profile, verdict)
    }

    /// Milliseconds spent waiting in the queue before admission (0 for sync enter).
    #[inline]
    #[must_use]
    pub fn queue_wait_ms(&self) -> u64 {
        self.queue_wait_ms
    }

    /// Number of retries already performed for this logical task.
    #[inline]
    #[must_use]
    pub fn retry_count(&self) -> u32 {
        self.retry_count
    }

    /// Set the retry count on this guard (e.g. from an outer retry loop / reconciliation queue).
    #[inline]
    pub fn set_retry_count(&mut self, retries: u32) {
        self.retry_count = retries;
    }

    /// Fluent builder: set the retry count on this guard.
    #[inline]
    pub fn with_retry_count(mut self, retries: u32) -> Self {
        self.retry_count = retries;
        self
    }

    /// Attach a CPU-time sampler (`CpuClock` backend from the app).
    ///
    /// The sampler is a plain `fn() -> u64` (no closure, no alloc, no
    /// lock): ms the current thread spent on-CPU. Armed once — the
    /// arming sample is taken NOW so `check_timeout` measures deltas.
    /// Without a sampler the guard runs wall-only (as before).
    ///
    /// Use [`Self::with_cpu_sampler_shared`] when the reading needs
    /// captured state (a thread handle, a worker's own counter).
    #[inline]
    pub fn with_cpu_sampler(mut self, sampler: fn() -> u64) -> Self {
        self.armed_cpu_ms = sampler();
        self.cpu_sampler = Some(sampler);
        self
    }

    /// Attach a CPU-time sampler that captures state.
    ///
    /// Same contract as [`Self::with_cpu_sampler`] — armed on attach,
    /// delta measured on every check — but the closure may own the
    /// per-thread counter it reads. This is the only path that allocates
    /// (the `Arc` already exists; the guard stores one fat pointer) and
    /// it lives in `node`, which is `std`-gated: `core`/`alloc` layers
    /// never see this field. Takes precedence over the plain `fn` when
    /// both are attached. The `UnwindSafe + RefUnwindSafe` bounds keep
    /// `TrackedGuard`'s auto traits intact (they were part of the 0.6
    /// surface and the semver gate holds them).
    #[inline]
    pub fn with_cpu_sampler_shared(
        mut self,
        sampler: Arc<dyn Fn() -> u64 + Send + Sync + UnwindSafe + RefUnwindSafe>,
    ) -> Self {
        self.armed_cpu_ms = sampler();
        self.cpu_sampler_shared = Some(sampler);
        self
    }

    /// One CPU-time read: the capture-capable sampler wins, then the
    /// plain `fn`, else 0 (wall-only guard).
    #[inline]
    pub(super) fn cpu_now(&self) -> u64 {
        match (self.cpu_sampler, self.cpu_sampler_shared.as_deref()) {
            (Some(sample), _) => sample(),
            (None, Some(sample)) => sample(),
            (None, None) => 0,
        }
    }

    /// Stall verdict right now without settling: wall-only when no CPU
    /// sampler is attached, SPIN vs SLEEP when it is, DEADLOCK at the
    /// stall ceiling when the CPU stayed still past it.
    #[inline]
    #[must_use]
    pub fn stall_kind(&self) -> crate::StallKind {
        if self.settled || self.deadline_ms == 0 {
            return crate::StallKind::WithinBudget;
        }
        let wall_delta = now_ms().saturating_sub(self.armed_at_ms);
        let cpu_delta = self.cpu_now().saturating_sub(self.armed_cpu_ms);
        crate::classify_stall_ceiling(
            wall_delta,
            cpu_delta,
            self.deadline_ms,
            self.cpu_budget_ms,
            self.stall_ceiling_ms,
        )
    }

    /// Copy-snapshot of the guard's current state (stage, timing, deadline, retries).
    /// No lock, no allocation — all fields are `Copy`.
    #[must_use]
    pub fn state_snapshot(&self) -> GuardSnapshot {
        GuardSnapshot {
            header: self.arming.header,
            stage: self.stage,
            stage_label: self.stage_label,
            queue_wait_ms: self.queue_wait_ms,
            elapsed_ms: elapsed_since_stamp(self.armed_at_ms),
            deadline_ms: self.deadline_ms,
            retry_count: self.retry_count,
        }
    }

    /// Settle asynchronously: run `commit_fut` across `.await`, then `commit()`
    /// on `Ok` or `abort("async_settle_failed")` on `Err`.
    ///
    /// The guard holds NO lock across `.await` points — it commits only on success.
    pub async fn settle_async<Fut, T, E>(self, commit_fut: Fut) -> Result<T, E>
    where
        Fut: core::future::Future<Output = Result<T, E>>,
    {
        crate::async_engine::settle::settle_async(self, "async_settle_failed", commit_fut).await
    }

    /// Settle asynchronously with an explicit abort reason on error.
    pub async fn settle_async_with_reason<Fut, T, E>(
        self,
        reason: &'static str,
        commit_fut: Fut,
    ) -> Result<T, E>
    where
        Fut: core::future::Future<Output = Result<T, E>>,
    {
        crate::async_engine::settle::settle_async(self, reason, commit_fut).await
    }

    /// Arming header (stamped at `enter`).
    #[must_use]
    pub fn header(&self) -> TransactionHeader {
        self.arming.header
    }

    /// Priority lane this guard was admitted on (Phase 1 preemption).
    /// `Background` guards are the ones a `Critical` admission may ask
    /// to yield via `Directive::Preempted` on their own `TaskConduit`.
    #[must_use]
    pub fn priority(&self) -> Priority {
        self.priority
    }

    /// Arming coordinates (the `enter` call site).
    #[must_use]
    pub fn arming_site(&self) -> (&'static str, u32) {
        (self.arming.file, self.arming.line)
    }

    /// Emit `Ack` for this transaction.
    pub fn ack<T>(&self) -> SnubberEvent<T> {
        SnubberEvent::Ack {
            header: self.arming.header,
        }
    }

    /// Emit `Progress` carrying a live payload.
    pub fn progress<T>(&self, payload: T) -> SnubberEvent<T> {
        SnubberEvent::Progress {
            header: self.arming.header,
            payload,
        }
    }

    /// Admission-only settle used by the erased handoff: books NO success
    /// and returns the lane the admission stamped.
    ///
    /// `release = true` (probe admissions) releases the slot now and wakes
    /// ONE parked waiter. `release = false` (holding admissions) leaves the
    /// slot booked: the erased transaction releases it at settle, exactly
    /// once, through the same `release_slot_inner`.
    ///
    /// The erased guard owns the real outcome; a throwaway `commit()` here
    /// would fabricate `committed + 1` and a clean breaker outcome before
    /// the work ran. The inner rollback is the erased path's `|| {}`, so
    /// dropping it has no hardware effect.
    pub(crate) fn settle_erased_arm(mut self, release: bool) -> usize {
        let lane = (self.priority.code() as usize).min(Priority::MAX_INDEX);
        if self.settled {
            return lane;
        }
        self.settled = true;
        if let Some(g) = self.guard.take() {
            drop(g); // `|| {}` — no hardware effect
        }
        self.release_profile();
        if !release {
            return lane;
        }
        let waker = {
            let mut inner = lock_ledger(&self.node);
            let transferred = release_slot_inner(&mut inner, lane);
            let waker = hand_off_slot(&mut inner, transferred);
            // The node lock is released BEFORE the wake (PHASE B).
            drop(inner);
            waker
        };
        if let Some(w) = waker {
            w.wake();
        }
        lane
    }

    /// Success path: hardware rollback disarmed, books settled.
    /// Wakes ONE parked `enter_async` waiter (outside the lock, PHASE B).
    /// Pass-through dummy: no-op — mark settled, return Committed, touch nothing.
    pub fn commit(mut self) -> SnubberEvent<()> {
        if self.is_passthrough {
            self.settled = true;
            let event = SnubberEvent::Committed {
                header: self.arming.header,
            };
            self.release_profile();
            return event;
        }
        // The settle arms consume `self`, so the slot is `Some` exactly
        // once: a second settle cannot be called from outside. The branch
        // is HANDLED, the way the v0.1 guard handles its own empty slot:
        // a library must not die on an invariant it can PROVE holds. The
        // first settle already released the slot; this one says the
        // transaction was settled twice.
        let Some(guard) = self.guard.take() else {
            return SnubberEvent::Aborted {
                header: self.arming.header,
                reason: "already settled",
            };
        };
        let event = guard.commit();
        self.settled = true;
        let node = self.node.clone();
        let is_probe = self.is_probe;
        let lane = (self.priority.code() as usize).min(Priority::MAX_INDEX);
        self.release_profile();
        // F39: the SUCCESS settle takes NO mutex. The slot, the committed
        // column and the streak live in the lock-free book; the node mutex
        // is touched ONLY when a parked waiter has to be handed the freed
        // slot -- the hand-off is a QUEUE operation, and the queue is
        // mutex-protected.
        let book = Arc::clone(&node.admission);
        let waker = if is_probe || book.failure_window() > 0 {
            // A probe closes the breaker, and an armed window has to
            // CLOSE a batch: both are locked paths.
            let mut inner = lock_ledger(&node);
            book.book_commit();
            note_outcome(&mut inner, false);
            inner.stats.window_outcomes = inner.window_outcomes;
            inner.stats.window_failures = inner.window_failures;
            if is_probe {
                book.set_breaker(BreakerState::Closed);
                inner.half_open_probe = false;
            }
            let transferred = release_slot_inner(&mut inner, lane);
            let waker = hand_off_slot(&mut inner, transferred);
            // The node lock is released BEFORE the wake (PHASE B).
            drop(inner);
            waker
        } else {
            // LOCK-FREE SETTLE (F39): reset the streak, book the outcome,
            // release the slot, clear the preempt request if the node
            // drained. No mutex, no allocation.
            //
            // F42: the streak reset goes FIRST. The success that freed the
            // slot happened BEFORE any failure that slips into it, so a
            // late `store(0)` would erase that failure and the breaker
            // would never trip. The locked arm has always reset before
            // the release; this arm now matches it.
            book.book_commit();
            // F44: the release and the question "is somebody waiting?"
            // are ONE compare-exchange. A queued waiter gets the slot
            // TRANSFERRED (the count never drops), so a fresh arrival
            // cannot barge in front of it. A waiter that parks right after
            // this exchange finds the free slot under the lock and admits
            // itself -- no park, no lost wakeup.
            let transferred = book.release_or_transfer(lane);
            if book.in_flight() == 0 {
                book.set_preempt_requested(false);
            }
            if transferred {
                // The slot is already counted for the waiter: hand it over.
                let mut inner = lock_ledger(&node);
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
        event
    }

    /// Cooperative watchdog: call at every loop iteration / progress emit.
    ///
    /// * No deadline armed (`timeout_ms = 0`) → `WithinBudget`, zero cost
    ///   beyond one clock read.
    /// * Within budget → `WithinBudget`.
    /// * Wall lease blown → hardware rollback runs NOW (guard consumed),
    ///   `Timeout` policy fires with the CHECK coordinates, streak fed.
    ///   The verdict distinguishes the cause: `TimedOut` (sleep / block /
    ///   wall-only, no CPU sampler) vs `SpinDetected` (CPU budget also
    ///   consumed — hot `loop {}`) vs `DeadlockSuspected` (silence at the
    ///   stall ceiling with still CPU — wedged lock / dead pipe). All
    ///   settle identically; the caller MUST stop working and propagate —
    ///   transaction already settled.
    pub fn check_timeout(mut self) -> Result<Self, TimeoutCheck> {
        // Pass-through dummy: no deadline armed (deadline_ms = 0 by
        // construction) — always within budget, never settles.
        if self.is_passthrough {
            return Ok(self);
        }
        if self.settled {
            return Ok(self);
        }
        let wall_delta = now_ms().saturating_sub(self.armed_at_ms);
        if self.deadline_ms == 0 || wall_delta <= self.deadline_ms {
            return Ok(self);
        }
        let cpu_delta = self.cpu_now().saturating_sub(self.armed_cpu_ms);
        let verdict = crate::classify_stall_ceiling(
            wall_delta,
            cpu_delta,
            self.deadline_ms,
            self.cpu_budget_ms,
            self.stall_ceiling_ms,
        );
        let spin = verdict == crate::StallKind::CpuSpin;
        let dead = verdict == crate::StallKind::DeadlockStall;
        // Deadline blown: settle as Timeout (rollback + policy + streak).
        self.settled = true;
        let loc = core::panic::Location::caller();
        let header = self.arming.header;
        let node_name = self.arming.node.clone();
        let lane = (self.priority.code() as usize).min(Priority::MAX_INDEX);
        let stalled_ms = {
            // Phase window: the body runs here, outside the ledger lock.
            let mut rollback_stamp = RollbackStamp::begin(
                &self.node,
                self.arming.header.epoch,
                self.arming.header.task_id,
                self.rollback_budget_ms,
            );
            if let Some(g) = self.guard.take() {
                drop(g); // hardware rollback runs HERE
            }
            // Close the window before the settle: the verdict is minted
            // outside the lock, like every other fault record.
            rollback_stamp.finish()
        };
        // Stamp the settle AFTER the rollback (so its duration is billed)
        // but BEFORE the lock: the clock must not be read under the node
        // mutex.
        let settled_at_ms = now_ms();
        let mut inner = lock_ledger(&self.node);
        // NO slot release here: the compensation still has to run, so the
        // transaction's effect is still live and the bulkhead must keep
        // counting it. The slot travels to the reaper.
        // A timed-out probe is a probe FAILURE: without this the
        // `half_open_probe` flag stayed armed forever and the breaker
        // wedged in HalfOpen (every admission read "probe in flight").
        // Matches `abort()`: re-open so the cooling window restarts.
        if self.is_probe {
            inner.admission.set_breaker(BreakerState::Open);
            inner.half_open_probe = false;
        }
        inner.timeouts_fired = inner.timeouts_fired.saturating_add(1);
        // `reported[Timeout]` is bumped by `record_locked` below (the code-0
        // arm owns it for every path); bumping it here too would double the
        // watchdog metric.
        if dead {
            inner.deadlock_suspected = inner.deadlock_suspected.saturating_add(1);
            inner.stats.deadlock_suspected = inner.deadlock_suspected;
        }
        note_outcome(&mut inner, true);
        // Watchdog timeouts feed the streak: a hung task IS a failure
        // (the doc says "streak fed" — the trip was missing). A probe
        // is skipped here: its failure already re-opened the breaker
        // above, and a streak trip must not schedule a fresh probe
        // over that verdict.
        if !self.is_probe {
            streak_trip_locked(&mut inner);
        }
        inner.stats.timeouts_fired = inner.timeouts_fired;
        inner.stats.window_outcomes = inner.window_outcomes;
        inner.stats.window_failures = inner.window_failures;
        let record = FaultRecord {
            kind: FaultKind::Timeout,
            node: node_name,
            context: self.context,
            file: loc.file(),
            line: loc.line(),
            header,
            detail: Some(FaultDetail::Static(if spin {
                "cpu spin past budget"
            } else if dead {
                "silence past stall ceiling"
            } else {
                "deadline exceeded"
            })),
            stage: self.stage,
            stage_label: self.stage_label,
            queue_wait_ms: self.queue_wait_ms,
            elapsed_ms: settled_at_ms.saturating_sub(self.armed_at_ms),
            retry_count: self.retry_count,
        };
        let mut outcome = SnubberNode::record_locked(&mut inner, FaultKind::Timeout, 0);
        // The freed slot travels WITH the woken waiter (a RESERVATION),
        // exactly as on the commit path. A hint here would let a fresh
        // arrival barge in front of a task that has been queued since the
        // start (F34).
        drop(inner);
        publish_fault_arc(&self.node, &mut outcome, &record);
        SnubberNode::emit(outcome, record);
        if let Some(elapsed_ms) = stalled_ms {
            record_rollback_stall(&self.node, self.rollback_stall_site(elapsed_ms));
        }
        // The watchdog is the one death the guard can NAME: the reaper
        // gets the timeout kind, not a guess -- and the slot it holds
        // stays held until the compensation is done.
        let permit = Some(LeasePermit {
            node: Arc::clone(&self.node),
            lane,
            compensated: false,
            counted: true,
        });
        self.emit_lease(
            Some(FaultKind::Timeout),
            permit,
            self.compensation_in_flight,
        );
        self.release_profile();
        Err(if spin {
            TimeoutCheck::SpinDetected
        } else if dead {
            TimeoutCheck::DeadlockSuspected
        } else {
            TimeoutCheck::TimedOut
        })
    }

    /// Windowed-batch position for dashboards: `(outcomes, failures)` in
    /// the currently open batch. Mirrored into `SnubberStats` on settle.
    /// Planned failure path: rollback NOW, no breaker trip. A panicking
    /// rollback is swallowed under `std` — the delegated
    /// `SnubberGuard::abort` owns the catcher, same contract as `Drop`.
    /// Pass-through dummy: no-op — mark settled, return Aborted, touch nothing.
    ///
    /// A planned abort books NO fault kind, but it is NOT a no-op: the
    /// transaction still needs undoing. With a reaper bound, the death
    /// notice still flies (its `kind` is `None`) and the reaper undoes up
    /// to the stage — "planned" names the FAULT KIND, not the work. Only
    /// a `commit()` and a `scoped_async` that compensated IN PLACE leave
    /// the reaper with nothing to do.
    pub fn abort(mut self, reason: &'static str) -> SnubberEvent<()> {
        if self.is_passthrough {
            self.settled = true;
            let event = SnubberEvent::Aborted {
                header: self.arming.header,
                reason,
            };
            self.release_profile();
            return event;
        }
        // Same single-settle invariant as the commit arm above: handled,
        // not panicked. The first settle already ran the body and booked
        // the abort; this one says so instead of dying.
        let Some(guard) = self.guard.take() else {
            return SnubberEvent::Aborted {
                header: self.arming.header,
                reason: "already settled",
            };
        };
        // Phase window: the body runs here, OUTSIDE the ledger lock
        // (Invariant 6). Scoped to the body: the settle below is
        // lock-guarded bookkeeping, not user code — `active` may fall a
        // hair before the slot comes home, by design.
        let (event, stalled_ms) = {
            let mut rollback_stamp = RollbackStamp::begin(
                &self.node,
                self.arming.header.epoch,
                self.arming.header.task_id,
                self.rollback_budget_ms,
            );
            let event = guard.abort(reason);
            (event, rollback_stamp.finish())
        };
        self.settled = true;
        let node = self.node.clone();
        let is_probe = self.is_probe;
        let lane = (self.priority.code() as usize).min(Priority::MAX_INDEX);
        self.release_profile();
        {
            let mut inner = lock_ledger(&node);
            // NO slot release here: the compensation still has to run, so
            // the transaction's effect is still live and the bulkhead
            // must keep counting it. The slot travels to the reaper.
            inner.stats.explicit_aborts = inner.stats.explicit_aborts.saturating_add(1);
            // Planned aborts do NOT feed the breaker streak — but a
            // failed probe still re-opens: a probe that aborts confirmed
            // the downstream is still degraded.
            if is_probe {
                inner.admission.set_breaker(BreakerState::Open);
                inner.half_open_probe = false;
            }
            // The node lock is released BEFORE the event flies (PHASE B).
            drop(inner);
        }
        if let Some(elapsed_ms) = stalled_ms {
            record_rollback_stall(&node, self.rollback_stall_site(elapsed_ms));
        }
        // A planned abort books NO fault kind (the node only counts
        // `explicit_aborts`), but the transaction still needs
        // compensating: the reaper MUST hear about it — and the slot it
        // holds stays held until the compensation is done.
        let permit = Some(LeasePermit {
            node: Arc::clone(&self.node),
            lane,
            compensated: false,
            counted: true,
        });
        self.emit_lease(None, permit, self.compensation_in_flight);
        event
    }

    /// Mark the in-place ASYNC compensation as IN FLIGHT.
    ///
    /// Crate-internal: `scoped_async` calls it right before it awaits
    /// the compensation. A guard that DIES with the flag set lost its
    /// compensation MID-FLIGHT -- the transaction may be half-compensated
    /// and the reaper has to know it.
    pub(crate) fn mark_compensation_started(&mut self) {
        self.compensation_in_flight = true;
    }

    /// Mark the in-place compensation as FINISHED (it ran to the end).
    ///
    /// After this the guard settles as usual: no interruption to report.
    pub(crate) fn mark_compensation_finished(&mut self) {
        self.compensation_in_flight = false;
    }

    /// Run the BUSINESS compensation IN PLACE, then disarm this guard.
    ///
    /// The manual twin of [`SnubberNode::scoped_async`]: the caller owns
    /// the WORK, the crate owns the ORDER.
    ///
    /// * the compensation is awaited HERE, on the LIVE stack, with the
    ///   slot still held (backpressure) and no lock held;
    /// * the sync rollback body is DISARMED, never run: the in-place
    ///   compensation IS the rollback for this failure mode -- two owners
    ///   would mean two refunds for one dead transaction;
    /// * the lease event does NOT fly: the compensation already happened
    ///   on this stack, so the reaper has nothing left to do;
    /// * the guard is CONSUMED, so "disarm before the compensation" is
    ///   IMPOSSIBLE BY CONSTRUCTION: the early-disarm footgun (a
    ///   compensation lost with nobody to redo it) has no door here.
    ///
    /// A cancellation DURING the compensation (a `select!` kill above it,
    /// a timeout, a panic inside it) is the one case this guard cannot
    /// finish: it dies ARMED, the lease event flies, and the event says
    /// `compensation_interrupted` -- the previous attempt may have
    /// landed HALFWAY, so the reaper compensates again, idempotently.
    ///
    /// The compensation MUST be idempotent: an interruption means the
    /// business operation may be applied TWICE (half by the interrupted
    /// attempt, once by the reaper). That is the crate's rollback
    /// contract -- a refund that runs twice is a double spend.
    ///
    /// The deadline is cooperative, so it cannot be checked while the
    /// compensation is awaited: bound the compensation yourself (your own
    /// timeout). The armed `rollback_budget_ms` still names an overrun.
    ///
    /// # Examples
    /// ```rust,no_run
    /// # use snubber::SnubberNode;
    /// # async fn run(node: &SnubberNode, order: u64) -> Result<(), ()> {
    /// # fn emergency_cleanup() {}
    /// # async fn gateway_refund(_order: u64) {}
    /// # let mut guard = node.enter_auto(emergency_cleanup).expect("admit");
    /// # guard.set_context(order);
    /// // The compensation runs IN PLACE and the guard is disarmed AFTER
    /// // it: "disarm before the compensation" has no door here.
    /// guard.compensate(async { gateway_refund(order).await; Ok::<(), ()>(()) }).await?;
    /// # Ok(()) }
    /// ```
    pub async fn compensate<Cf, E>(mut self, compensate: Cf) -> Result<(), E>
    where
        Cf: core::future::Future<Output = Result<(), E>>,
    {
        // The body is registered as a live rollback body so the phase
        // view names it like any other -- but WITHOUT the thread-local
        // marker, which does not survive an await.
        let node = Arc::clone(&self.node);
        let epoch = self.arming.header.epoch;
        let task_id = self.arming.header.task_id;
        let budget_ms = self.rollback_budget_ms;
        let mut stamp = RollbackStamp::begin_async(&node, epoch, task_id, budget_ms);
        // The compensation is IN FLIGHT from here on. If this future is
        // cancelled DURING the await, the guard dies with the flag set and
        // the reaper is told that the previous attempt may have landed
        // HALFWAY (the flag rides the lease event).
        self.mark_compensation_started();
        let compensated = compensate.await;
        self.mark_compensation_finished();
        let stalled = stamp.finish();
        let site = stalled.map(|elapsed| self.rollback_stall_site(elapsed));
        // Disarm the sync body and settle WITHOUT a lease event: the
        // compensation already happened on this stack.
        self.settle_compensated();
        if let Some(site) = site {
            record_rollback_stall(&node, site);
        }
        compensated
    }

    /// Settle WITHOUT a rollback body and WITHOUT a lease event: the
    /// caller already compensated IN PLACE.
    ///
    /// The sync body is DISARMED, not run: the in-place compensation IS
    /// the rollback for this failure mode, and two owners would mean two
    /// refunds for one dead transaction. The books mirror [`abort`](Self::abort)
    /// (a planned failure: no fault kind, no breaker streak,
    /// `explicit_aborts` + 1), and NO lease event flies -- the reaper has
    /// nothing left to do, because the compensation already happened on
    /// this stack.
    ///
    /// Use it when the compensation could be awaited (the stack was
    /// alive). Use [`abort`](Self::abort) when it could not: then the body
    /// runs here and the reaper is told.
    ///
    /// ⚠️ **Disarm AFTER the compensation, never before.** This method
    /// means "the compensation ALREADY RAN": it disarms the guard AND
    /// stops the lease event from flying. Call it before the compensation
    /// and a cancellation in between loses the compensation with nobody
    /// to redo it -- the node books a clean planned abort and the reaper
    /// hears nothing. [`SnubberNode::scoped_async`] keeps that order
    /// (the disarm happens after the `await`); if you compensate by
    /// hand, keep it too.
    pub fn settle_compensated(mut self) -> SnubberEvent<()> {
        if self.is_passthrough {
            self.settled = true;
            let event = SnubberEvent::Aborted {
                header: self.arming.header,
                reason: "compensated",
            };
            self.release_profile();
            return event;
        }
        // Same single-settle invariant as the commit and abort arms: the
        // slot is `Some` exactly once, and a double settle is a bug worth
        // hearing about, not a silent no-op. "Hearing about it" is the
        // EVENT, not a panic: the crate does not die on an invariant it
        // can prove, and the first settle already brought the slot home.
        let Some(guard) = self.guard.take() else {
            return SnubberEvent::Aborted {
                header: self.arming.header,
                reason: "already settled",
            };
        };
        // Disarm: the body is DROPPED, never run. The compensation already
        // happened in place -- running the body now would be a second
        // compensation for one failure.
        let event = guard.disarm("compensated");
        self.settled = true;
        let node = self.node.clone();
        let is_probe = self.is_probe;
        let lane = (self.priority.code() as usize).min(Priority::MAX_INDEX);
        self.release_profile();
        let waker = {
            let mut inner = lock_ledger(&node);
            let transferred = release_slot_inner(&mut inner, lane);
            inner.stats.explicit_aborts = inner.stats.explicit_aborts.saturating_add(1);
            // A probe that fails confirms the downstream is still degraded:
            // same law as `abort`.
            if is_probe {
                inner.admission.set_breaker(BreakerState::Open);
                inner.half_open_probe = false;
            }
            let waker = hand_off_slot(&mut inner, transferred);
            // The node lock is released BEFORE the wake (PHASE B).
            drop(inner);
            waker
        };
        if let Some(w) = waker {
            w.wake();
        }
        event
    }

    /// Settle an implicit drop: count the bug, feed the breaker, report.
    ///
    /// Bullet 3 — slot leak, CLOSED BY CONSTRUCTION (not by audit):
    /// every settle path (`commit` / `abort` / `check_timeout` timeout /
    /// THIS function) releases the live occupancy exactly once,
    /// guarded by `self.settled`. The slot lifetime == the guard lifetime
    /// when NO reaper is bound (success, `?`, panic, timeout — the counter
    /// always comes home). WITH a reaper bound, the slot travels into the
    /// lease delivery and comes home when the delivery drops — the
    /// transaction is still live until its compensation is done (F50).
    /// `EvictOldest` admission deliberately overbooks by one (the evicted
    /// owner's drop settles as its own implicit-drop — honest accounting).
    /// Pass-through dummy: mark settled, touch nothing (rollback already
    /// dropped uninvoked at admission; books never saw this guard).
    pub(super) fn settle_implicit(&mut self) {
        if self.is_passthrough {
            self.settled = true;
            return;
        }
        self.settled = true;
        let stage = self.stage;
        let lane = (self.priority.code() as usize).min(Priority::MAX_INDEX);
        // The in-place compensation was IN FLIGHT when this guard died:
        // the transaction may be HALF-COMPENSATED and the reaper has to
        // compensate again. The node counts it (lock-free, exact) and the
        // lease event carries the flag.
        let compensation_interrupted = self.compensation_in_flight;
        if compensation_interrupted {
            self.node
                .rollback
                .interrupted
                .fetch_add(1, Ordering::Relaxed);
        }
        let record = FaultRecord {
            kind: FaultKind::ImplicitDrop,
            stage,
            context: self.context,
            stage_label: self.stage_label,
            queue_wait_ms: self.queue_wait_ms,
            elapsed_ms: elapsed_since_stamp(self.armed_at_ms),
            retry_count: self.retry_count,
            ..self.arming.clone()
        };
        let mut inner = lock_ledger(&self.node);
        // NO slot release here: the transaction's EFFECT is still live
        // until the compensation finishes, and the bulkhead must keep
        // counting it. The slot travels to the reaper in the delivery.
        inner.stats.implicit_drops = inner.stats.implicit_drops.saturating_add(1);
        note_outcome(&mut inner, true);
        inner.stats.window_outcomes = inner.window_outcomes;
        inner.stats.window_failures = inner.window_failures;
        streak_trip_locked(&mut inner);
        // Probe that settled implicitly: downstream still degraded → back to Open.
        if self.is_probe {
            inner.admission.set_breaker(BreakerState::Open);
            inner.half_open_probe = false;
        }
        let mut outcome = SnubberNode::record_locked(&mut inner, FaultKind::ImplicitDrop, 0);
        drop(inner);
        publish_fault_arc(&self.node, &mut outcome, &record);
        SnubberNode::emit(outcome, record);
        // The reaper learns the death AFTER the node settled: the books
        // are consistent, and only then does the business side get told
        // to compensate. The slot rides the delivery: it comes home when
        // the compensation is done, not when the guard died.
        let permit = Some(LeasePermit {
            node: Arc::clone(&self.node),
            lane,
            compensated: false,
            counted: true,
        });
        self.emit_lease(
            Some(FaultKind::ImplicitDrop),
            permit,
            self.compensation_in_flight,
        );
    }

    /// Report this guard's death to the bound reaper mailbox.
    ///
    /// Fires on EVERY non-commit exit: an implicit drop (an early
    /// `return`, a `?`, or a panic unwind -- the guard cannot tell those
    /// three apart at `Drop` time), a planned abort and a watchdog
    /// timeout. `commit()` is silent: the transaction succeeded, there is
    /// nothing to compensate.
    ///
    /// The event carries the stage, the business context and the fault
    /// kind the node booked (`None` = a planned abort, which books no
    /// kind). ONE source of truth -- the guard -- so the caller never
    /// mirrors the stage into a second object.
    pub(super) fn emit_lease(
        &self,
        kind: Option<FaultKind>,
        mut permit: Option<LeasePermit>,
        compensation_interrupted: bool,
    ) {
        let Some(sink) = self.node.lease_sink.as_ref() else {
            // No reaper is bound: there was NO delivery, so no delivery
            // column may move -- the compensation happened IN PLACE (the
            // sync body ran, or the caller compensated by hand) and the
            // slot comes home NOW (the permit drops right here).
            //
            // Booking an uncompensated delivery here would be a FALSE
            // alarm: a node that never had a reaper would sit at CRIT for
            // a transaction it compensated itself.
            if let Some(p) = permit.as_mut() {
                p.unbook();
            }
            drop(permit);
            return;
        };
        let ev = crate::async_engine::LeaseEvent::new(
            self.arming.header.task_id,
            self.stage,
            kind,
            self.context,
        )
        .with_interrupted_compensation(compensation_interrupted);
        // The slot rides the delivery: the bulkhead keeps counting the
        // transaction until the reaper is done with the compensation.
        let delivery = crate::async_engine::LeaseDelivery { event: ev, permit };
        if sink.send(delivery) == crate::async_engine::LeaseSend::Full {
            // The mailbox is FULL: the reaper would never learn that this
            // transaction died. Book it in the node instead of letting the
            // event vanish silently.
            self.report_lease_overflow();
        }
    }

    /// Book a full reaper mailbox in the node.
    ///
    /// The lease event is the reaper's ONLY channel to learn that a
    /// transaction died; if the mailbox is full the event is gone. The
    /// node books `BufferOverflow` (operational: no breaker trip, no
    /// rollback) so the loss shows up in the node's telemetry instead of
    /// vanishing quietly.
    pub(super) fn report_lease_overflow(&self) {
        let loc = core::panic::Location::caller();
        let mut inner = lock_ledger(&self.node);
        let record = FaultRecord {
            context: self.context,
            kind: FaultKind::BufferOverflow,
            node: inner.name.clone(),
            file: loc.file(),
            line: loc.line(),
            header: self.arming.header,
            detail: None,
            stage: self.stage,
            stage_label: self.stage_label,
            queue_wait_ms: self.queue_wait_ms,
            elapsed_ms: 0,
            retry_count: self.retry_count,
        };
        let mut outcome = SnubberNode::record_locked(&mut inner, FaultKind::BufferOverflow, 0);
        drop(inner);
        publish_fault_arc(&self.node, &mut outcome, &record);
        SnubberNode::emit(outcome, record);
    }
}

/// Feed BOTH breaker modes from one settled outcome: reset the
/// consecutive streak on success, advance it + the windowed batch
/// on failure, trip by whichever mode fires first.
pub(super) fn note_outcome(inner: &mut NodeInner, failed: bool) {
    // Windowed batch always observes (when armed).
    if inner.failure_window > 0 {
        inner.window_outcomes = inner.window_outcomes.saturating_add(1);
        if failed {
            inner.window_failures = inner.window_failures.saturating_add(1);
        }
        if inner.window_outcomes >= inner.failure_window as u64 {
            let pct = inner.window_failures.saturating_mul(100) / inner.window_outcomes.max(1);
            if pct >= inner.failure_threshold_percent as u64
                && inner.admission.breaker() == BreakerState::Closed
                && inner.admission.set_breaker(BreakerState::HalfOpen)
            {
                inner.half_open_probe = false;
                inner.stats.breaker_trips = inner.stats.breaker_trips.saturating_add(1);
            }
            inner.window_outcomes = 0;
            inner.window_failures = 0;
        }
    }
    if failed {
        inner.admission.streak_add();
    } else {
        inner.admission.streak_reset();
    }
}

/// One-shot check: is stderr attached to a real console?
///
/// Safe [`std::io::IsTerminal`] probe (stable since Rust 1.70, matching
/// our MSRV) — no FFI, no `unsafe`, `#![forbid(unsafe_code)]` stays.
/// Called once per `console_node` construction, never per fault.
pub(super) fn console_attached() -> bool {
    use std::io::IsTerminal;
    std::io::stderr().is_terminal()
}

/// Does an admission need a wall stamp?
///
/// `armed_at_ms` exists only for the watchdog: every reader
/// (`is_expired`, `stall_kind`, `check_timeout`) returns early when
/// `deadline_ms == 0`. Stamping an unarmed guard would pay one OS clock
/// read per admission for a value nobody reads.
#[inline]
pub(super) fn needs_stamp(deadline_ms: u64) -> bool {
    deadline_ms > 0
}

/// Milliseconds since an admission stamp; `0` when no stamp was taken.
///
/// A guard armed inside the first millisecond of the process also reads 0
/// here — the same value a stamped-but-just-armed guard would report, so
/// the sentinel never invents a duration.
#[inline]
pub(super) fn elapsed_since_stamp(armed_at_ms: u64) -> u64 {
    if armed_at_ms == 0 {
        0
    } else {
        now_ms().saturating_sub(armed_at_ms)
    }
}

/// Refill the token bucket for one admission stamp.
///
/// `now` is read BEFORE the node mutex, so two admissions can reach the
/// lock out of order and hand this a stamp older than `rate_last_ms`.
/// Moving the stamp backwards would credit the same wall time twice —
/// one free burst above `rate_per_sec` — so the stamp only moves forward.
#[inline]
pub(super) fn refill_tokens(rate_last_ms: u64, tokens: f64, now: u64, rate: u32) -> (u64, f64) {
    if now > rate_last_ms {
        let elapsed = (now - rate_last_ms) as f64 / 1000.0;
        (
            now,
            (tokens + elapsed * f64::from(rate)).min(f64::from(rate)),
        )
    } else {
        (rate_last_ms, tokens)
    }
}

//! telemetry.rs — The node: its shape, its counters, its snapshot, its faults.

use super::*;

use super::profile::streak_trip_locked;

impl SnubberNode {
    /// Start a builder: `SnubberNode::builder("win32_driver")`.
    ///
    /// Accepts `&'static str` (zero-allocation
    /// [`NodeName::Static`](crate::NodeName)) or an owned runtime name:
    /// `SnubberNode::builder(format!("shard-{id}"))`.
    #[must_use]
    pub fn builder(name: impl Into<NodeName>) -> SnubberNodeBuilder {
        SnubberNodeBuilder::new(name)
    }

    /// Preset: desktop daemon / GUI app (automation script, Tauri, Win32 hooks).
    /// Single-flight critical path, breaker on 3 consecutive drops,
    /// console reporter armed with a small budget.
    #[must_use]
    pub fn desktop(name: impl Into<NodeName>) -> SnubberNode {
        Self::builder(name)
            .max_in_flight(1)
            .queue_limit(32)
            .trip_after_failures(3)
            .console_report(true)
            .console_cap(8)
            .build()
    }

    /// Preset: embedded / firmware (`no_std`-friendly intent).
    /// Tight bulkhead, no console spam (hooks/stats only), breaker on
    /// first repeated failure — silence over noise on the wire.
    #[must_use]
    pub fn embedded(name: impl Into<NodeName>) -> SnubberNode {
        Self::builder(name)
            .max_in_flight(4)
            .queue_limit(16)
            .trip_after_failures(2)
            .console_report(false)
            .console_cap(0)
            .build()
    }

    /// Preset: server / high-throughput service.
    /// Wide bulkhead, windowed-batch breaker (50 of a batch of 100 failed),
    /// fail-fast overflow, no console (exporters poll `stats()`).
    #[must_use]
    pub fn server(name: impl Into<NodeName>) -> SnubberNode {
        Self::builder(name)
            .max_in_flight(1024)
            .queue_limit(4096)
            .overflow(OverflowPolicy::RejectNew)
            .trip_after_failures(0)
            .failure_rate(100, 50)
            .console_report(false)
            .console_cap(0)
            .build()
    }

    /// Node name (for reports). Clones the shared label — an `Arc`
    /// increment on [`NodeName::Owned`](crate::NodeName), allocation-free
    /// on the static arm.
    pub fn name(&self) -> NodeName {
        self.name.clone()
    }

    /// Who owns the wait on this node (for [`crate::AsyncGate`]).
    /// `Copy` read under a short lock — the gate asserts `AdviseOnly`
    /// at construction so async paths never park a thread (F14).
    pub fn backpressure_policy_kind(&self) -> &'static str {
        self.lock().backpressure_policy.kind_name()
    }

    /// `true` if admitting on this node could park the caller thread
    /// (`BlockCaller` action or `AdaptiveBlock` policy) — forbidden
    /// behind an async runtime (freezes the worker, F14).
    pub fn backpressure_is_async_forbidden(&self) -> bool {
        let inner = self.lock();
        let legacy = matches!(
            inner.policies[FaultKind::BulkheadFull.index()].action,
            FaultAction::BlockCaller(_)
        );
        let adaptive = matches!(
            inner.backpressure_policy,
            BackpressurePolicy::AdaptiveBlock { .. }
        );
        legacy || adaptive
    }

    /// FIFO depth of parked `enter_async` waiters (diagnostics, tests).
    #[must_use]
    pub fn waiter_len(&self) -> usize {
        self.admission.waiters_pending()
    }

    /// Configured payload budget in bytes (0 = unlimited).
    #[must_use]
    pub fn payload_budget_bytes(&self) -> usize {
        self.lock().payload_budget_bytes
    }

    /// Async waiter queue depth right now (`waiters.len()`).
    ///
    /// Only the async admission path parks tasks in a queue. A synchronous
    /// node has no waiter queue: `RejectNew` refuses immediately, and
    /// `BlockCaller`/`AdaptiveBlock` park the caller thread in place —
    /// that time is reported by `TrackedGuard::queue_wait_ms` instead.
    #[must_use]
    pub fn queue_depth(&self) -> usize {
        self.admission.waiters_pending()
    }

    /// Hard ceiling for [`queue_depth`](Self::queue_depth)
    /// (`queue_limit` / `queue_capacity` builder knob).
    ///
    /// `0` means the async waiter queue is DISABLED: nobody may park, so
    /// an async caller that finds the bulkhead full is refused NOW with
    /// `EnterError::QueueFull`.
    #[must_use]
    pub fn queue_capacity(&self) -> usize {
        self.lock().queue_limit
    }

    /// The SYNC admission horizon (the backpressure gauge).
    ///
    /// When live admissions reach this number the node records ONE
    /// `BufferOverflow` telemetry event — the admission still proceeds and
    /// no policy action runs. `0` disables the gauge.
    ///
    /// The default follows the queue capacity, so an unchanged builder
    /// behaves exactly as before; set it explicitly
    /// ([`SnubberNodeBuilder::admission_horizon`]) when the gauge and the
    /// async waiter queue must differ.
    #[must_use]
    pub fn admission_horizon(&self) -> usize {
        self.lock().admission_horizon
    }

    /// Admit checking payload budget first. If `payload_size > payload_budget_bytes`,
    /// fails fast with [`EnterError::PayloadBudgetExceeded`] before touching slots or hardware.
    #[track_caller]
    pub fn enter_with_payload_budget<F: FnOnce()>(
        &self,
        epoch: u64,
        task_id: u64,
        payload_size: usize,
        rollback: F,
    ) -> Result<TrackedGuard<F>, EnterError> {
        let budget = self.payload_budget_bytes();
        if budget > 0 && payload_size > budget {
            let loc = core::panic::Location::caller();
            let mut inner = self.lock();
            let record = FaultRecord {
                context: 0,
                kind: FaultKind::PoisonedPayload,
                node: inner.name.clone(),
                file: loc.file(),
                line: loc.line(),
                header: TransactionHeader::new(epoch, task_id),
                detail: Some(FaultDetail::Static("payload budget exceeded")),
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
            return Err(EnterError::PayloadBudgetExceeded(payload_size));
        }
        self.enter_inner(epoch, task_id, CoordSpace::Caller, None, rollback)
    }

    /// Friction wait under the CURRENT load, ms (same spring as the sync
    /// `AdaptiveBlock` path: custom curve or `1 + depth * cap / 255`).
    /// `AdviseOnly` nodes return `0` (nothing to pace — admit now).
    /// The handler is cloned (`Arc`, one atomic increment) under the lock
    /// and invoked AFTER it is dropped — a capturing closure may call back
    /// into anything without deadlocking the node. The CALLER sleeps
    /// (async: YOUR timer via `enter_paced_async`).
    #[must_use]
    pub fn friction_wait_ms(&self) -> u64 {
        let (policy, handler, in_flight, max_in_flight) = {
            let inner = self.lock();
            (
                inner.backpressure_policy,
                inner.friction_fn.clone(),
                inner.admission.in_flight(),
                inner.max_in_flight,
            )
        };
        let BackpressurePolicy::AdaptiveBlock { max_wait_ms, .. } = policy else {
            return 0;
        };
        // u128 intermediate: `depth * cap` with a large `max_wait_ms` overflowed
        // u64 in the product before the division, wrapping the wait on release.
        let max = max_in_flight.max(1) as u128;
        let depth = (in_flight as u128 * 255 / max).min(255) as u8;
        let cap = max_wait_ms.max(1);
        match handler {
            Some(f) => f(
                u32::try_from(in_flight).unwrap_or(u32::MAX),
                u32::try_from(max_in_flight).unwrap_or(u32::MAX),
            )
            .min(cap),
            None => 1u64.saturating_add((u128::from(depth) * u128::from(cap) / 255) as u64),
        }
    }

    /// Async admission: park the `Waker` at 0% CPU when full, wake on free.
    /// Returns [`crate::EnterFuture`]: `Ok(guard)` on a freed slot, every
    /// other refusal (`BreakerOpen`/`RateLimited`/`StaleEpoch`/poison) NOW.
    /// Never spins; preserves the rollback closure across sleeps.
    #[track_caller]
    pub fn enter_async<F: FnOnce()>(
        &self,
        epoch: u64,
        task_id: u64,
        rollback: F,
    ) -> crate::EnterFuture<F> {
        let loc = core::panic::Location::caller();
        crate::EnterFuture::new(
            self.clone(),
            epoch,
            task_id,
            CoordSpace::Caller,
            rollback,
            loc,
        )
    }

    /// Async admission with automatically minted monotonic sequence coordinates.
    #[track_caller]
    pub fn enter_async_auto<F: FnOnce()>(&self, rollback: F) -> crate::EnterFuture<F> {
        let seq = self.next_sequence();
        let loc = core::panic::Location::caller();
        crate::EnterFuture::new(self.clone(), seq, seq, CoordSpace::Minted, rollback, loc)
    }

    /// Admit with an async pace: compute the friction wait, sleep in YOUR
    /// runtime, then admit once. `sleep_fn(wait_ms)` is YOUR timer
    /// (e.g. `|ms| tokio::time::sleep(Duration::from_millis(ms))`).
    /// `AdviseOnly` / `Custom` nodes skip the sleep; a still-full
    /// `AdaptiveBlock` node parks the OS thread in the final `enter()`
    /// (bounded by `max_wait_ms`) — use `enter_async` when the executor
    /// thread must never block.
    pub async fn enter_paced_async<F, Sf, SfFut>(
        &self,
        epoch: u64,
        task_id: u64,
        rollback: F,
        sleep_fn: Sf,
    ) -> Result<TrackedGuard<F>, EnterError>
    where
        F: FnOnce(),
        Sf: FnOnce(u64) -> SfFut,
        SfFut: core::future::Future<Output = ()>,
    {
        crate::async_engine::pace::enter_paced_async(self, epoch, task_id, rollback, sleep_fn).await
    }

    /// Copy-snapshot of the live telemetry counters.
    ///
    /// Watchdog settlement is cooperative, not polled here: a blown
    /// deadline is declared `Timeout` by [`TrackedGuard::check_timeout`],
    /// which the guard owner calls at its loop edge. `stats()` reaps
    /// nothing — the node cannot see live guards (deadlines live on the
    /// guard side), so there is no background reaper either.
    ///
    /// HONEST NOTE: this is a cold diagnostic path, NOT hot PHASE A/C.
    /// `last_fault: Option<FaultRecord>` may own `FaultDetail::Owned`
    /// (`String`), so `.clone()` can allocate under this short lock.
    /// Poison here is counted in `poison_recoveries` via `lock()` — the
    /// admission pipeline (`enter_inner`/`record_locked`) stays ZERO-PANIC.
    /// SCOPE (F10): once per second this is free. At 160 CPS in a hot
    /// loop the `last_fault` clone WILL appear in the profiler — snapshot
    /// rarely and cache, or split counters from `last_fault`.
    // [ANCHOR: BREAKER_STATS] — supervision & reporting: report/report_auto,
    // reset_breaker, stats, take_alert, reported.
    pub fn stats(&self) -> SnubberStats {
        self.reap_timeouts();
        let mut stats = {
            let inner = self.lock();
            let mut s = inner.stats.clone();
            // Memory/queue gauges live in `inner` (not the counter struct):
            // fill them here so one cached stats() is a complete picture.
            s.memory_used_kb = inner.memory.used_kb();
            s.memory_peak_kb = inner.memory.peak_kb();
            s.memory_soft_kb = inner.memory.soft_kb();
            s.memory_hard_kb = inner.memory.hard_kb();
            s.memory_pressure = inner.memory_pressure.load(Ordering::Relaxed);
            s.queue_depth = self.admission.waiters_pending() as u64;
            s.queue_capacity = inner.queue_limit as u64;
            s
        };
        // Columns filled lock-free, outside the mutex.
        stats.total_started = self.admission.total_started();
        // F39: the committed column and the breaker position live in the
        // lock-free book -- the stats card keeps NO second copy.
        stats.committed = self.admission.committed();
        stats.breaker_state = self.admission.breaker();
        stats.passthrough_admissions = self.passthrough_admissions.load(Ordering::Relaxed);
        stats.memory_rejections = self.memory_rejections.load(Ordering::Relaxed);
        stats
    }

    /// The rollback budget this node was built with, in milliseconds.
    ///
    /// `0` means the clock is not armed: no body is timed, and
    /// [`crate::watchdog::poll_rollback`] can never name a stall. Read by
    /// the observer so its threshold cannot drift from the builder's.
    #[must_use]
    #[inline]
    pub fn rollback_budget_ms(&self) -> u64 {
        self.rollback_budget_ms
    }

    /// Lock-free rollback-phase view: is a rollback body running, for how
    /// long, and for which transaction?
    ///
    /// Answered from plain atomics — no ledger lock, no allocation — so a
    /// supervisor may call it while the body is parked or wedged. A body
    /// that re-takes a FOREIGN mutex and hangs shows as `active` with a
    /// growing `elapsed_ms` (when a budget armed the clock) forever; that
    /// is the signal, not a bug: nothing inside the crate can revoke it.
    ///
    /// `elapsed_ms`/`max_ms`/`stalls` stay `0` until
    /// [`SnubberNodeBuilder::rollback_budget_ms`] arms the clock;
    /// `active`/`epoch`/`task_id`/`reentries` need no budget.
    #[must_use]
    pub fn rollback_phase(&self) -> RollbackPhase {
        let mirror = &self.inner.rollback;
        let active = mirror.active.load(Ordering::Relaxed);
        // The OLDEST live body is the one a watcher measures: its age and
        // its identity come from the SAME registry slot, so the view can
        // never mix two bodies (the node-global scalars did exactly that).
        let (epoch, task_id, elapsed_ms) = if active == 0 {
            (0, 0, 0)
        } else {
            match mirror.bodies.oldest() {
                Some(body) => {
                    let elapsed = if body.start_ms == IDLE_MS {
                        0
                    } else {
                        now_ms().saturating_sub(body.start_ms)
                    };
                    (body.epoch, body.task_id, elapsed)
                }
                // A body runs, but the registry could not hold it (the
                // registry was full): the view says "unnamed" instead of
                // inventing an identity.
                None => (0, 0, 0),
            }
        };
        RollbackPhase {
            active: active > 0,
            epoch,
            task_id,
            elapsed_ms,
            budget_ms: self.rollback_budget_ms,
            max_ms: mirror.max_ms.load(Ordering::Relaxed),
            stalls: mirror.stalls.load(Ordering::Relaxed),
            interrupted: mirror.interrupted.load(Ordering::Relaxed),
            untracked: mirror.bodies.untracked.load(Ordering::Relaxed),
            reentries: mirror.reentries.load(Ordering::Relaxed),
        }
    }

    /// In-place ASYNC compensations that were INTERRUPTED.
    ///
    /// The scope was cancelled (or the compensation panicked) while the
    /// compensation was IN FLIGHT: the transaction may be
    /// HALF-COMPENSATED, and the reaper was told so through the lease
    /// event's `compensation_interrupted` flag.
    ///
    /// The counter is the node's own column (lock-free, exact). It is
    /// NOT part of the `stats()` snapshot: that one is a fixed wire
    /// frame, and a counter does not belong in a frame.
    #[must_use]
    pub fn compensation_interruptions(&self) -> u64 {
        self.inner.rollback.interrupted.load(Ordering::Relaxed)
    }

    /// Lease deliveries the reaper ACKNOWLEDGED.
    ///
    /// A delivery is acknowledged with
    /// `LeaseDelivery::settle_compensated` AFTER the compensation ran.
    /// The counter is the node's own column (lock-free, exact); it is NOT
    /// part of the `stats()` snapshot: that one is a fixed wire frame,
    /// and a counter does not belong in a frame.
    #[must_use]
    pub fn compensated_deliveries(&self) -> u64 {
        self.inner.lease.compensated.load(Ordering::Relaxed)
    }

    /// Lease deliveries dropped WITHOUT an acknowledgement.
    ///
    /// The crate cannot prove the compensation ran: the reaper took the
    /// delivery and gave up on it, or the mailbox was full and that
    /// transaction will never be compensated. A non-zero value here is a
    /// transaction that is still live in the world -- the crate says so
    /// instead of assuming the best.
    #[must_use]
    pub fn uncompensated_deliveries(&self) -> u64 {
        self.inner.lease.uncompensated.load(Ordering::Relaxed)
    }

    /// Resources handed over to a node-bound resource channel whose
    /// teardown has NOT finished yet.
    ///
    /// A handed-over resource is not closed until its async teardown
    /// ended, so this gauge is what the shutdown barrier needs on the
    /// resource side. It is the node's own column (lock-free, exact) --
    /// not part of the `stats()` snapshot.
    #[must_use]
    pub fn pending_teardowns(&self) -> u64 {
        self.inner
            .resource
            .pending_teardowns
            .load(Ordering::Relaxed)
    }

    /// Resource hand-offs that could not be delivered.
    ///
    /// The mailbox was full, or the reaper was gone: the resource died on
    /// the spot. Each loss is ALSO booked as a node fault (a
    /// `BufferOverflow` or a `ChannelDisconnected`), so it shows up in
    /// the snapshot and in the telemetry.
    #[must_use]
    pub fn resource_handovers_lost(&self) -> u64 {
        self.inner.resource.lost.load(Ordering::Relaxed)
    }

    /// Resource teardowns that were NOT proven finished.
    ///
    /// The reaper died mid-teardown (a panic, a cancellation), or it
    /// never acknowledged the teardown. The crate cannot tell the two
    /// apart, and it does not assume the best: the resource may be HALF
    /// closed, exactly like a half-compensated transaction.
    ///
    /// A hand-off the mailbox could not take counts here too: the
    /// resource died on the spot and its teardown will never run.
    #[must_use]
    pub fn unfinished_teardowns(&self) -> u64 {
        self.inner.resource.unfinished.load(Ordering::Relaxed)
    }

    /// The SHUTDOWN BARRIER, in its strict form.
    ///
    /// `true` when no transaction is live, no compensation is pending and
    /// no teardown is pending: the executor may be shut down.
    ///
    /// `in_flight() == 0` alone is WEAKER: it says nothing about the
    /// resources, whose async teardown lives in a separate channel. With a
    /// node-bound resource channel, use this one.
    #[must_use]
    pub fn is_quiescent(&self) -> bool {
        self.in_flight() == 0 && self.pending_teardowns() == 0
    }

    /// Every LIVE rollback body, OLDEST first.
    ///
    /// The per-body view: [`SnubberNode::rollback_phase`] names the
    /// OLDEST live body (the one a watcher measures), this one names ALL
    /// of them, each with its own identity and its own age — so a
    /// supervisor can see every transaction that is stuck, not only the
    /// worst one. A body that settles leaves the list at once: it can
    /// never lend its age to the next one.
    ///
    /// The clock is read only when a budget armed it (a body with no
    /// stamp reports `elapsed_ms: 0`). No lock, no thread; the list is
    /// allocated only while a body actually runs.
    ///
    /// The list is COMPLETE for every body the bulkhead can hold: the
    /// registry is sized for `max_in_flight + 4` bodies. Only bodies
    /// beyond the registry's capacity are missing, and
    /// [`SnubberNode::rollback_phase`] counts them in `untracked`.
    #[must_use]
    pub fn rollback_bodies(&self) -> Vec<RollbackBody> {
        let mirror = &self.inner.rollback;
        if mirror.active.load(Ordering::Relaxed) == 0 {
            return Vec::new();
        }
        let bodies = mirror.bodies.live_bodies();
        // One clock read for the whole list, and only when some body
        // carries a stamp.
        let now = if bodies.iter().any(|body| body.start_ms != IDLE_MS) {
            now_ms()
        } else {
            0
        };
        bodies
            .into_iter()
            .map(|body| RollbackBody {
                epoch: body.epoch,
                task_id: body.task_id,
                elapsed_ms: if body.start_ms == IDLE_MS {
                    0
                } else {
                    now.saturating_sub(body.start_ms)
                },
            })
            .collect()
    }

    /// Book a re-entrant admission attempt and apply the policy.
    ///
    /// Zero cost while no body runs (one relaxed load). Only a thread that
    /// is itself inside this node's rollback body counts — concurrent
    /// bodies on other threads are invisible by construction (the marker
    /// is per-thread).
    #[inline]
    pub(super) fn note_reentry(&self) -> Option<EnterError> {
        if self.inner.rollback.active.load(Ordering::Relaxed) == 0 {
            return None;
        }
        if !self.rollback_body_is_here() {
            return None;
        }
        self.inner
            .rollback
            .reentries
            .fetch_add(1, Ordering::Relaxed);
        if self.rollback_reentrancy == RollbackReentrancy::Refuse {
            Some(EnterError::RollbackReentrant)
        } else {
            None
        }
    }

    /// Is the CURRENT thread inside this node's rollback body?
    #[cfg(feature = "std")]
    #[inline]
    pub(super) fn rollback_body_is_here(&self) -> bool {
        let me = Arc::as_ptr(&self.inner) as usize;
        ROLLBACK_BODY
            .try_with(|slot| slot.get() == me)
            .unwrap_or(false)
    }

    /// No thread identity on `no_std`: the policy is inert (see
    /// [`RollbackReentrancy`]).
    #[cfg(not(feature = "std"))]
    #[inline]
    pub(super) fn rollback_body_is_here(&self) -> bool {
        false
    }

    /// Builder-sealed pass-through law: `true` = open doors (canary mode).
    /// Immutable after `build()` — no runtime toggle.
    #[must_use]
    pub fn is_passthrough(&self) -> bool {
        self.passthrough
    }

    /// Lock-free transit count observer (`Relaxed`).
    /// Cheap enough for asserts; do not poll it in a hot loop.
    #[must_use]
    pub fn passthrough_count(&self) -> u64 {
        self.passthrough_admissions.load(Ordering::Relaxed)
    }

    /// Node name mirrored outside the mutex (sealed at build): stamps
    /// dummy arming records without locking. `NodeName::Static` is still
    /// allocation-free; an owned name costs one `Arc` increment here.
    /// Guarded paths keep using the locked read.
    pub(super) fn passthrough_name(&self) -> NodeName {
        self.name.clone()
    }

    /// Instant health snapshot — ergonomic alias of [`SnubberNode::stats`].
    /// Same cold-path contract (F10): snapshot rarely and cache.
    pub fn inspect(&self) -> SnubberStats {
        self.stats()
    }

    /// Last-N fault codes, oldest first (flight recorder dump).
    ///
    /// HONEST NOTE (F10): cold diagnostic path — `Vec` allocates under a
    /// short lock. Poll rarely (exporters, crash dumps), never per-CPS.
    pub fn dump_flight(&self) -> Vec<FlightSlot> {
        self.lock().flight.iter().copied().collect()
    }

    /// Configured flight-recorder depth.
    pub fn flight_depth(&self) -> usize {
        self.lock().flight_depth
    }

    /// Cold 512 B snapshot of this node (`Snapshot`, generation 0).
    /// For supervised lineages prefer
    /// `snapshot_v1_in(generation)`. Cold path — snapshot rarely.
    pub fn snapshot_v1(&self) -> crate::Snapshot {
        self.snapshot_v1_in(0)
    }

    /// Cold 512 B snapshot stamped with the supervisor generation.
    pub fn snapshot_v1_in(&self, generation: u64) -> crate::Snapshot {
        let stats = self.stats();
        let mut snap = crate::Snapshot::from_stats(&stats, generation);
        // The NAME rides with the counters: a post-mortem dump says which
        // node it came from, even for a runtime-named node.
        snap.node_label = self.name().label();
        snap
    }

    /// Record one missed `WorkerPulse` verdict (Front 4).
    ///
    /// Called by YOUR watcher thread when `PulseWatch::observe` returns
    /// `false`: increments `pulse_stalls`, raises `max_pulse_lag_ms`.
    /// Integers only, saturating, never trips the breaker (lag is a
    /// lag verdict, not a failure streak). The next cold snapshot
    /// carries the trace into `Snapshot` + `AnomalyKind::PulseStall`.
    pub fn note_pulse_stall(&self, lag_ms: u64) {
        let mut inner = self.lock();
        inner.pulse_stalls = inner.pulse_stalls.saturating_add(1);
        inner.max_pulse_lag_ms = inner.max_pulse_lag_ms.max(lag_ms);
        inner.stats.pulse_stalls = inner.pulse_stalls;
        inner.stats.max_pulse_lag_ms = inner.max_pulse_lag_ms;
    }

    /// Feed one external memory sample (KiB) and get its verdict.
    ///
    /// The crate never samples RSS (no `/proc`, no Win32, no token):
    /// YOUR sampler (once per second is the intended cadence) passes the
    /// resident-set size in KiB. At/above `soft` the node refuses new
    /// admissions with [`EnterError::MemoryPressure`] until a later
    /// sample falls back below the limit; at/above `hard` the verdict is
    /// [`MemoryVerdict::Hard`] and the supervisor may terminate without
    /// draining (`DeathCause::MemoryLimit`, Phase 3).
    ///
    /// Cold path: one short lock for integer bookkeeping. The pressure
    /// flag is stored INSIDE the locked block so concurrent samplers can
    /// never land out of lock order (flag true while the last locked
    /// verdict was Ok until the next sample). The store is one atomic
    /// write — admission readers of the flag take no lock. In-flight
    /// guards are never touched — drain is cooperative.
    pub fn note_memory_kb(&self, used_kb: u64) -> MemoryVerdict {
        let verdict = {
            let mut inner = self.lock();
            let verdict = inner.memory.note(used_kb);
            inner.stats.memory_used_kb = used_kb;
            inner.stats.memory_peak_kb = inner.memory.peak_kb();
            inner.stats.memory_pressure = verdict.is_pressured();
            self.memory_pressure
                .store(verdict.is_pressured(), Ordering::Release);
            verdict
        };
        verdict
    }

    /// Verdict for the last external sample (no clock, no sampling).
    #[must_use]
    pub fn memory_verdict(&self) -> MemoryVerdict {
        self.lock().memory.verdict()
    }

    /// Configured memory limits, `(soft_kb, hard_kb)` (`0` = disabled).
    #[must_use]
    pub fn memory_limits_kb(&self) -> (u64, u64) {
        let inner = self.lock();
        (inner.memory.soft_kb(), inner.memory.hard_kb())
    }

    /// Last external sample, KiB (`0` = never sampled).
    #[must_use]
    pub fn memory_used_kb(&self) -> u64 {
        self.lock().memory.used_kb()
    }

    /// Fallback strategy value for an isolated module (`None` = no fallback armed).
    /// When the breaker is OPEN, the UI calls this instead of staring at
    /// `Err(BreakerOpen)`: last-known-good value keeps painting.
    ///
    /// Open-call: the closure is cloned under the lock and invoked AFTER
    /// release — a fallback that calls `node.stats()` cannot deadlock.
    pub fn fallback_value(&self) -> Option<u64> {
        let fallback = {
            let inner = self.lock();
            if inner.admission.breaker() == BreakerState::Closed {
                return None;
            }
            inner.fallback.clone()
        };
        fallback.as_ref().map(|f| f())
    }

    /// Exporter rows for Prometheus/OpenMetrics/ETW: one
    /// [`crate::MetricSample`] per (policy tag × kind) that fired — an
    /// explicit `report()` or an automatic path alike (guard settle, queue
    /// horizon, async TTL, breaker / stale / bulkhead / evict / rate
    /// refusal), because every path books `reported[]` through
    /// `record_locked`.
    /// Iteration order = [`FaultKind::ALL`]. Zero rows when silent.
    ///
    /// HONEST NOTE (F10): cold diagnostic path — `Vec` + push allocate
    /// under this short lock. Admission (`enter_inner`/`record_locked`)
    /// stays ZERO-PANIC; poison here is counted via `lock()`.
    /// SCOPE: exporters poll rarely — fine. Per-CPS polling belongs in
    /// cached snapshots, not here.
    ///
    /// [`crate::MetricSample`] is `Copy` and `core`-only, and it carries
    /// the node NAME inline as a [`crate::NodeLabel`] — a runtime-named
    /// node (`NodeName::Owned`) exports its own name here, not a marker.
    /// [`SnubberNode::name`] carries the full, uncut name.
    pub fn metric_samples(&self) -> Vec<crate::MetricSample> {
        let inner = self.lock();
        let node = inner.name.label();
        let mut out = Vec::new();
        for kind in FaultKind::ALL {
            let policy = inner.policies[kind.index()];
            if let Some(tag) = policy.metric_tag {
                let count = inner.stats.reported[kind.index()];
                if count > 0 {
                    out.push(crate::MetricSample {
                        tag,
                        node,
                        kind: kind.index(),
                        count,
                    });
                }
            }
        }
        out
    }

    /// Watchdog touch-point hook (deliberately a no-op).
    ///
    /// The node cannot see live guards — deadlines live on the guard side
    /// (`TrackedGuard::deadline_ms` + `armed_at_ms`), and a blown deadline
    /// is settled cooperatively by [`TrackedGuard::check_timeout`], which
    /// rolls the guard back and reports `Timeout`. There is no background
    /// reaper and `stats()` declares no timeouts. The hook stays as the
    /// named touch point so a future guard registry could reap here
    /// without changing `stats()`'s signature.
    pub(super) fn reap_timeouts(&self) {}

    /// Run a foreign admission hook (friction/pressure) without letting a
    /// panic strand `half_open_probe`. The hook runs outside the node lock;
    /// if it unwinds, the probe is cleared under a fresh lock and the panic
    /// is resumed, so the caller still observes it and the breaker is not
    /// welded shut.
    pub(super) fn run_admission_hook<R>(&self, hook: impl FnOnce() -> R) -> R {
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(hook)) {
            Ok(value) => value,
            Err(payload) => {
                self.lock().half_open_probe = false;
                std::panic::resume_unwind(payload);
            }
        }
    }

    /// Publish `last_fault` WITHOUT allocating under the lock (PHASE B).
    /// Both clones happen BEFORE the second lock is taken (no lock held
    /// → a panic poisons nothing). On the steady path the only work under
    /// the lock is a pointer swap plus a preallocated flight push; the
    /// replaced `FaultRecord` (which may own `NodeName::Owned` /
    /// `FaultDetail::Owned`) is dropped AFTER the guard is released.
    pub(super) fn publish_fault(&self, outcome: &mut ReportOutcome, record: &FaultRecord) {
        outcome.snapshot.last_fault = Some(record.clone());
        // The memory-refusal column lives OUTSIDE the mutex (the refusal is
        // counted before the lock, by design), so the no-alloc snapshot
        // cannot see it. Without this line the hook would read 0 for a node
        // that refused N admissions under memory pressure -- a false number
        // in a diagnostic payload. `stats()` and the frame read the atomic
        // themselves; the hook's snapshot must say the SAME thing.
        outcome.snapshot.memory_rejections = self.memory_rejections.load(Ordering::Relaxed);
        let owned = record.clone();
        let slot = FlightSlot {
            kind: record.kind,
            epoch: record.header.epoch,
            task_id: record.header.task_id,
            file: record.file,
            line: record.line,
        };
        let old = {
            let mut inner = self.lock();
            let old = inner.stats.last_fault.replace(owned);
            push_flight_inner(&mut inner, slot);
            old
        };
        drop(old);
    }

    /// Observe one header through the node's epoch gate.
    /// Stale headers are counted + reported, never admitted.
    #[track_caller]
    pub fn observe(&self, header: &TransactionHeader) -> bool {
        let loc = core::panic::Location::caller();
        let mut inner = self.lock();
        if inner.gate.observe(header) {
            return true;
        }
        let record = FaultRecord {
            context: 0,
            kind: FaultKind::StaleEpoch,
            node: inner.name.clone(),
            file: loc.file(),
            line: loc.line(),
            header: *header,
            detail: None,
            stage: 0,
            stage_label: None,
            queue_wait_ms: 0,
            elapsed_ms: 0,
            retry_count: 0,
        };
        let mut outcome = Self::record_locked(&mut inner, FaultKind::StaleEpoch, 2);
        drop(inner);
        self.publish_fault(&mut outcome, &record);
        Self::emit(outcome, record);
        false
    }

    /// Name an explicit fault the guard alone cannot classify.
    ///
    /// The guard sees *a drop*; only the supervisor knows *why*:
    /// `catch_unwind` names [`FaultKind::Panic`], the watchdog names
    /// [`FaultKind::Timeout`], parameter validation names
    /// [`FaultKind::PoisonedPayload`], the bus names
    /// [`FaultKind::ChannelDisconnected`]. The per-kind policy fires
    /// exactly as if the node had observed the fault itself —
    /// INCLUDING the breaker streak: a supervisor-named failure is a
    /// failure, so `report(Panic)` feeds the consecutive-failure count
    /// and can trip the breaker just like an implicit drop.
    ///
    /// Coordinates are the `report` call site (`#[track_caller]`).
    #[track_caller]
    pub fn report(&self, kind: FaultKind, epoch: u64, task_id: u64) {
        let loc = core::panic::Location::caller();
        let mut inner = self.lock();
        let record = FaultRecord {
            context: 0,
            kind,
            node: inner.name.clone(),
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
        // Supervisor-named failures feed the breaker streak (Fowler/Nygard:
        // a failure is a failure whoever names it). Guard-implicit kinds
        // (ImplicitDrop) are counted by settle_implicit, not here — so
        // `report(ImplicitDrop)` never double-feeds. Single source of
        // truth: `FaultKind::is_catastrophic` (catastrophic vs shedding).
        let feeds_streak = kind.is_catastrophic() && !matches!(kind, FaultKind::ImplicitDrop);
        if feeds_streak {
            inner.admission.streak_add();
            // Same single entry point as the guard settle paths: Closed ->
            // HalfOpen counts the trip; Open re-arms the probe so a
            // report-fed streak recovers exactly like an implicit-drop
            // streak instead of welding the breaker until reset.
            streak_trip_locked(&mut inner);
        }
        // Book the mechanism column for this kind, then the common
        // `record_locked(kind, 0)` bumps `reported[kind]` exactly once — so an
        // explicit report and the automatic path of the same kind end on the
        // same books (same column, one reported).
        Self::bump_column(&mut inner, kind);
        let mut outcome = Self::record_locked(&mut inner, kind, 0);
        drop(inner);
        self.publish_fault(&mut outcome, &record);
        Self::emit(outcome, record);
    }

    /// Name an explicit fault using automatically minted sequence coordinates.
    #[track_caller]
    pub fn report_auto(&self, kind: FaultKind) {
        let seq = self.next_sequence();
        self.report(kind, seq, seq);
    }

    /// Drain the UI-alert flag set by `RollbackAndAlert` policies.
    /// Returns `true` once per pending alert (drain-once latch semantics).
    pub fn take_alert(&self) -> bool {
        let mut inner = self.lock();
        core::mem::replace(&mut inner.alert_pending, false)
    }

    /// Per-kind policy in force (dashboard rendering / tests).
    pub fn policy_of(&self, kind: FaultKind) -> FaultPolicy {
        self.lock().policies[kind.index()]
    }

    /// Per-kind recorded-fault counters, indexed by [`FaultKind::index`] —
    /// every fault that fired, explicit `report()` or automatic path alike
    /// (same slot as the `reported` field of [`SnubberStats`]).
    pub fn reported(&self) -> [u64; FaultKind::COUNT] {
        self.lock().stats.reported
    }

    /// The reaper mailbox bound to this node (`None` = no lease binding).
    ///
    /// Read-only: the node owns the sink, the caller observes the loss
    /// counters (`dropped_full` / `dropped_gone`).
    #[must_use]
    pub fn lease_sink(&self) -> Option<&crate::async_engine::LeaseSender> {
        self.inner.lease_sink.as_ref()
    }
}

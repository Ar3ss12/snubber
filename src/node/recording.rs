//! recording.rs — The recording: the locked books, the fault records, the emission.

use super::*;

use super::ledger::hard_clamp_slots;

impl SnubberNode {
    pub(super) fn lock(&self) -> std::sync::MutexGuard<'_, NodeInner> {
        // `into_inner` recovers from a poisoned mutex (foreign hook panicked
        // AFTER the lock was released — the books are intact, the guard is
        // gone). ZERO-PANIC phases A/C make this path unreachable in theory;
        // in practice count it so `poison_recoveries > 0` screams in stats.
        match self.inner.books.lock() {
            Ok(g) => g,
            Err(poison) => {
                let mut g = poison.into_inner();
                g.stats.poison_recoveries = g.stats.poison_recoveries.saturating_add(1);
                // A torn write under panic is repaired, not trusted: clamp
                // slots to the hard ceiling so the breaker never reads rot.
                hard_clamp_slots(&mut g);
                g
            }
        }
    }

    /// Poison-tolerant lock of any FOREIGN `Mutex<T>` bound to this ledger.
    ///
    /// Success path is a plain `lock()`; on poisoning recovers via
    /// `into_inner()` and ticks one `poison_recoveries` on this node.
    /// The recovered guard is the live value — the caller continues safely.
    /// NOTE: the poison flag is sticky — every `safe_lock` on an
    /// already-poisoned mutex ticks again (one tick per recovery, honest).
    ///
    /// The recovery path NEVER re-locks the ledger synchronously: this
    /// must stay callable while the caller holds the node lock (a foreign
    /// `Mutex` poisoned inside a node-locked section). The tick uses
    /// `try_lock` — when the ledger is momentarily held (including by the
    /// calling thread itself) the tick is skipped and the recovery still
    /// hands back the live guard. A skipped tick under-reports one
    /// recovery; a synchronous re-lock would deadlock instead.
    ///
    /// The `hard_clamp_slots` repair is skipped together with the tick,
    /// which is safe: a FOREIGN mutex poison cannot tear `NodeInner` (only
    /// a panic inside a node-locked section can, and that path recovers in
    /// `lock()`), and when another thread holds the ledger it finishes its
    /// own mutation before releasing.
    pub fn lock_poison_tolerant<'a, T>(
        &self,
        m: &'a std::sync::Mutex<T>,
    ) -> std::sync::MutexGuard<'a, T> {
        match m.lock() {
            Ok(g) => g,
            Err(poison) => {
                // Count the recovery WITHOUT re-locking our own ledger:
                // the caller may already hold it (a poison recovery inside
                // a node-locked section must not deadlock).
                if let Ok(mut inner) = self.inner.books.try_lock() {
                    inner.stats.poison_recoveries = inner.stats.poison_recoveries.saturating_add(1);
                    hard_clamp_slots(&mut inner);
                }
                poison.into_inner()
            }
        }
    }

    /// Snap a stats copy WITHOUT cloning the fault record (ZERO-PANIC:
    /// field-wise `Copy` moves only — no `Clone` of `Option<FaultRecord>`
    /// which may own an `alloc::String` and allocate on clone).
    /// The caller attaches `last_fault` OUTSIDE the lock from the owned
    /// record it already holds.
    pub(super) fn snapshot_stats_no_alloc(inner: &NodeInner) -> SnubberStats {
        let s = &inner.stats;
        SnubberStats {
            total_started: inner.admission.total_started(),
            committed: inner.admission.committed(),
            explicit_aborts: s.explicit_aborts,
            poisoned_rejected: s.poisoned_rejected,
            implicit_drops: s.implicit_drops,
            stale_epochs_rejected: s.stale_epochs_rejected,
            bulkhead_rejections: s.bulkhead_rejections,
            evicted: s.evicted,
            preempted: s.preempted,
            breaker_rejections: s.breaker_rejections,
            breaker_trips: s.breaker_trips,
            breaker_state: inner.admission.breaker(),
            timeouts_fired: s.timeouts_fired,
            deadlock_suspected: s.deadlock_suspected,
            pulse_stalls: s.pulse_stalls,
            max_pulse_lag_ms: s.max_pulse_lag_ms,
            rate_rejected: s.rate_rejected,
            window_outcomes: s.window_outcomes,
            window_failures: s.window_failures,
            envelope_underflows: s.envelope_underflows,
            envelope_overflows: s.envelope_overflows,
            poison_recoveries: s.poison_recoveries,
            // Pass-through column lives outside the mutex (lock-free atomic);
            // `stats()` fills it after the lock. Internal snapshots copy the
            // mirrored value (0 on guarded nodes, untouched on transit —
            // transit never emits hooks).
            passthrough_admissions: s.passthrough_admissions,
            memory_used_kb: s.memory_used_kb,
            memory_peak_kb: s.memory_peak_kb,
            memory_soft_kb: s.memory_soft_kb,
            memory_hard_kb: s.memory_hard_kb,
            memory_rejections: s.memory_rejections,
            memory_pressure: s.memory_pressure,
            queue_depth: inner.admission.waiters_pending() as u64,
            queue_capacity: inner.queue_limit as u64,
            last_fault: None,
            reported: s.reported,
        }
    }

    /// Column half of an explicit `report()`: book the MECHANISM column the
    /// automatic twin of that kind books (`record_locked` codes 1–5/7), so an
    /// explicit report and the automatic path agree on the same incident.
    ///
    /// The `reported[]` slot is NOT touched here — `record_locked` owns it, so
    /// `report()` bumps it exactly once (this runs first, then the common
    /// `record_locked(kind, 0)`).
    ///
    /// `BufferOverflow` deliberately has NO column: a `BufferOverflow` RECORD
    /// is capacity telemetry — the sync queue horizon raises it on an
    /// admission that goes on to SUCCEED — so it must never enter
    /// `bulkhead_rejections` / `shed_bulkhead()` / the admission conservation
    /// law. Folding it in here (the old behaviour) made `report(BufferOverflow)`
    /// and the automatic horizon disagree on the very same event.
    ///
    /// Integer-only, saturating, cannot panic — hard invariant, never
    /// `debug_assert` (survives `--release`).
    #[inline]
    pub(super) fn bump_column(inner: &mut NodeInner, kind: FaultKind) {
        match kind {
            FaultKind::ImplicitDrop => {
                inner.stats.implicit_drops = inner.stats.implicit_drops.saturating_add(1);
            }
            FaultKind::StaleEpoch => {
                inner.stats.stale_epochs_rejected =
                    inner.stats.stale_epochs_rejected.saturating_add(1);
            }
            FaultKind::BulkheadFull => {
                inner.stats.bulkhead_rejections = inner.stats.bulkhead_rejections.saturating_add(1);
            }
            FaultKind::EvictedOldest => {
                inner.stats.evicted = inner.stats.evicted.saturating_add(1);
            }
            FaultKind::BreakerOpen => {
                inner.stats.breaker_rejections = inner.stats.breaker_rejections.saturating_add(1);
            }
            FaultKind::PoisonedPayload => {
                inner.stats.poisoned_rejected = inner.stats.poisoned_rejected.saturating_add(1);
            }
            FaultKind::Preempted => {
                inner.stats.preempted = inner.stats.preempted.saturating_add(1);
            }
            FaultKind::RateLimited => {
                inner.stats.rate_rejected = inner.stats.rate_rejected.saturating_add(1);
            }
            _ => {}
        }
    }

    /// Store fault + bump counters + apply the per-kind policy, snapshot,
    /// clone hooks — then the CALLER must drop the lock before invoking
    /// anything. Returns the owned data the caller reports without
    /// holding the mutex.
    ///
    /// ZERO-PANIC CONTRACT (phases A/C): under the lock ONLY `Copy`
    /// moves, integer `saturating_*` math, flag flips and one `Arc`
    /// refcount bump. NO `format!`, NO `String`, NO `Vec::clone`, NO
    /// `stats.clone()` (owns `last_fault` → may allocate), NO
    /// `record.clone()` (may own `FaultDetail::Owned` → allocates),
    /// NO foreign calls (`friction_fn`, hooks, custom). Everything that
    /// can allocate or panic is computed OUTSIDE the lock from the
    /// primitive snapshot the lock hands out.
    ///
    /// `bump_kind` is a plain integer code (not a closure over caller
    /// state) so the signature itself cannot smuggle a panicking call
    /// under the lock: 0 = none, 1 = breaker_rejections,
    /// 2 = stale_epochs_rejected, 3 = bulkhead_rejections, 4 = evicted,
    /// 5 = poisoned_rejected, 6 = rate_rejected, 7 = preempted. Each is a
    /// `saturating_add(1)` on the MECHANISM column only. The `reported[]`
    /// slot is NOT part of this code: it is bumped unconditionally once per
    /// record, above. No caller can rewind a published counter.
    pub(super) fn record_locked(
        inner: &mut NodeInner,
        record_kind: FaultKind,
        bump_kind: u8,
    ) -> ReportOutcome {
        Self::record_inner_locked(inner, record_kind, bump_kind, true)
    }

    /// Telemetry-only twin of `record_locked`: same `reported[]` bump, same
    /// console budget, but NEVER executes `policy.action`. Reserved for the
    /// sync queue horizon, whose record is raised on an admission that still
    /// SUCCEEDS — a `TripBreaker`/`RollbackAndAlert`/`Custom` policy armed on
    /// `BufferOverflow` must not trip the breaker, raise the alert flag or
    /// fire a hook on a call that was not refused. The async `RejectNew`
    /// queue-full refusal is a genuine rejection and keeps using
    /// `record_locked` with its full policy.
    pub(super) fn record_telemetry_locked(
        inner: &mut NodeInner,
        record_kind: FaultKind,
    ) -> ReportOutcome {
        Self::record_inner_locked(inner, record_kind, 0, false)
    }

    pub(super) fn record_inner_locked(
        inner: &mut NodeInner,
        record_kind: FaultKind,
        bump_kind: u8,
        apply_policy: bool,
    ) -> ReportOutcome {
        let policy = inner.policies[record_kind.index()];
        // `reported[record_kind]` is the ALERT/metric counter, not a
        // conservation column: EVERY recorded fault bumps it exactly once,
        // from whichever path raised it — explicit `report()`, a guard
        // settle, or an automatic admission refusal. It lives HERE and only
        // here, so no path can forget it and no path can double it:
        // `metric_samples()` and the console alert read this slot, and the
        // old split (only bump codes 5/6/7 wrote it) left every automatic
        // fault invisible to both (`count = 0` during the incident).
        inner.stats.reported[record_kind.index()] =
            inner.stats.reported[record_kind.index()].saturating_add(1);
        match bump_kind {
            1 => {
                inner.stats.breaker_rejections = inner.stats.breaker_rejections.saturating_add(1);
            }
            2 => {
                inner.stats.stale_epochs_rejected =
                    inner.stats.stale_epochs_rejected.saturating_add(1);
            }
            3 => {
                inner.stats.bulkhead_rejections = inner.stats.bulkhead_rejections.saturating_add(1);
            }
            4 => {
                inner.stats.evicted = inner.stats.evicted.saturating_add(1);
            }
            5 => {
                inner.stats.poisoned_rejected = inner.stats.poisoned_rejected.saturating_add(1);
            }
            6 => {
                // Token bucket is its OWN column forever. Mirroring it into
                // `bulkhead_rejections` made `admission_total()` count one
                // RateLimited attempt twice and contaminated
                // `shed_bulkhead()` with rate pressure.
                inner.stats.rate_rejected = inner.stats.rate_rejected.saturating_add(1);
            }
            7 => {
                inner.stats.preempted = inner.stats.preempted.saturating_add(1);
            }
            _ => {}
        }
        // Flight ring: Copy codes only (kind + epoch/task + caller coords
        // come from the CALLER-built record, not from here — record_locked
        // only sees codes, so report()/observe() push the slot explicitly).
        // This spot stays integer-only: no push here, no alloc, no panic.
        // Policy COMMAND half (under lock, no calls out). Skipped entirely
        // for telemetry-only records (`apply_policy == false`): those paths
        // recorded an observation, not a verdict, so no policy command may
        // fire on their behalf.
        // `BlockCaller` never reaches here as a command: it is consumed at
        // admission time (enter_inner parks the caller); if a fault FIRES
        // while BlockCaller is armed, the firing itself is silent.
        let custom: Option<fn()> = if apply_policy {
            match policy.action {
                FaultAction::DiscardSilently | FaultAction::BlockCaller(_) => None,
                FaultAction::BreakerOpen => {
                    // Caller-rejection action: realized at ADMISSION — the
                    // BulkheadFull verdict sheds immediately instead of
                    // parking. Under the lock there is nothing to command:
                    // every path that reports a kind with this action is
                    // already rejecting the caller.
                    None
                }
                FaultAction::RollbackAndAlert => {
                    inner.alert_pending = true;
                    None
                }
                FaultAction::TripBreaker => {
                    // Policy trip honors the OFF switch: `trip_after_failures(0)`
                    // + `failure_window(0)` = breaker fully disabled (heavy stress /
                    // server nodes). A policy that trips while disabled would
                    // isolate a node that asked for no isolation — the "1 of
                    // 40000" trap: 416 Panic reports with default TripBreaker
                    // policy weld the breaker OPEN after the first report.
                    let streak_off = inner.trip_after_failures == 0;
                    let window_off = inner.failure_window == 0;
                    if inner.admission.breaker() != BreakerState::HalfOpen
                        && !(streak_off && window_off)
                        && inner.admission.set_breaker(BreakerState::Open)
                    {
                        inner.stats.breaker_trips = inner.stats.breaker_trips.saturating_add(1);
                    }
                    None
                }
                FaultAction::Custom(cmd) => Some(cmd),
            }
        } else {
            None
        };
        let snapshot = Self::snapshot_stats_no_alloc(inner);
        let hooks = Arc::clone(&inner.hooks);
        let frame = inner.console_frame;
        // Console budget: reserve integers under the lock, format OUTSIDE.
        // Single arm — (Some, Some) and (Some, None) differ only in text,
        // which is built in PHASE B anyway. Two arms was F9 duplication.
        let console_slot: Option<(u32, usize, usize)> = match (policy.log_level, policy.log_msg) {
            (Some(level), _) if inner.console && inner.console_used < inner.console_cap => {
                inner.console_used = inner.console_used.saturating_add(1);
                Some((level_as_u32(level), inner.console_used, inner.console_cap))
            }
            _ => None,
        };
        ReportOutcome {
            hooks,
            snapshot,
            policy,
            custom,
            console_slot,
            frame,
            line: None,
        }
    }

    pub(super) fn emit(mut outcome: ReportOutcome, record: FaultRecord) {
        // PHASE B (no lock): format console + clone record OUTSIDE.
        if let Some((level_u32, used, cap)) = outcome.console_slot {
            let level = level_from_u32(level_u32);
            if outcome.frame {
                // The business key rides the line WHEN it is set: a fault
                // that names the order is actionable, a fault without a
                // key is not. The line stays byte-identical when the key
                // is unset (0).
                let ctx = if record.context == 0 {
                    String::new()
                } else {
                    format!(" ctx={}", record.context)
                };
                outcome.line = Some(format!(
                    "[PROTECTION:ALERT] node=\"{}\" kind={:?} count={} depth={} file={} line={}{ctx}",
                    record.node,
                    record.kind,
                    outcome.snapshot.reported[record.kind.index()],
                    outcome.snapshot.in_flight_depth(),
                    record.file,
                    record.line,
                ));
            } else {
                let text = outcome.policy.log_msg.unwrap_or("fault");
                let detail_owned: Option<String> =
                    record.detail.as_ref().map(|d| d.detail().to_string());
                let detail = match &detail_owned {
                    Some(d) => format!(" — {d}"),
                    None => String::new(),
                };
                let ctx = if record.context == 0 {
                    String::new()
                } else {
                    format!(" ctx={}", record.context)
                };
                outcome.line = Some(format!(
                    "[protection:{}][{:?}] {:?}{ctx} at {}:{} ({}) — {text}{detail} [used {used}/{cap}]",
                    record.node, level, record.kind, record.file, record.line, record.header,
                ));
            }
        }
        // Policy COMMAND half, outside the lock: self-healing runs here.
        // Isolation lives in `crate::watchdog::isolate_once`: a panic in one
        // hook must not silence remaining observers (or the console
        // line after it). Under `std` each call gets its own panic
        // boundary; without `std` the contract is "hooks never panic".
        //
        // Unwind note: PHASE A/C above cannot panic (integers + Arc bump
        // only), so a panic here unwinds with the books already settled
        // and the caller's `Drop` chain (outer meta-guard) fires normally
        // during unwinding — hardware is released, no deadlock.
        if let Some(cmd) = outcome.custom {
            let _ = crate::watchdog::isolate_once(cmd);
        }
        for hook in outcome.hooks.iter() {
            let record = &record;
            let snapshot = &outcome.snapshot;
            let policy = &outcome.policy;
            let _ = crate::watchdog::isolate_once(|| {
                hook(record, snapshot, policy);
            });
        }
        if let Some(line) = outcome.line {
            eprintln!("{line}");
        }
    }
}

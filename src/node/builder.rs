//! builder.rs — The builder: the knobs of a node, and the node they build.

use super::*;

use super::bodies::rollback_body_slots;

impl SnubberNodeBuilder {
    pub(super) fn new(name: impl Into<NodeName>) -> Self {
        Self {
            name: name.into(),
            max_in_flight: 16,
            queue_limit: 32,
            admission_horizon: None,
            overflow: OverflowPolicy::RejectNew,
            trip_after_failures: 3,
            failure_window: 0,
            breaker_policy: BreakerPolicy::Automatic,
            failure_threshold_percent: 50,
            timeout_ms: 0,
            rollback_budget_ms: 0,
            rollback_reentrancy: RollbackReentrancy::Allow,
            cpu_budget_ms: 0,
            stall_ceiling_ms: 0,
            task_ttl_ms: 0,
            payload_budget_bytes: 0,
            envelope: ExecutionEnvelope::off(),
            memory_soft_kb: 0,
            memory_hard_kb: 0,
            rate_per_sec: 0,
            benign_exits: BenignExits::Strict,
            fallback: None,
            console_cap: 8,
            console: false,
            console_frame: false,
            flight_depth: 16,
            hooks: Vec::new(),
            policies: DEFAULT_POLICIES,
            backpressure_policy: BackpressurePolicy::AdviseOnly,
            friction_fn: None,
            pressure_fn: None,
            passthrough: false,
            preempt_policy: PreemptPolicy::BackgroundOnly,
            lease_sink: None,
        }
    }

    /// Max simultaneous armed guards. `0` = always full (rejects all).
    #[must_use]
    pub fn max_in_flight(mut self, n: usize) -> Self {
        self.max_in_flight = n;
        self
    }

    /// Victim set for a cooperative preempt request. Default
    /// [`PreemptPolicy::BackgroundOnly`]: only `Critical` knocks, and only
    /// against pure-`Background` occupancy. [`PreemptPolicy::StrictSenior`]
    /// lets any lane knock every strictly junior lane (`Normal` over
    /// `Background`, `Critical` over `Background` + `Normal`) — still
    /// cooperative, still zero-deadlock: the node files one request and
    /// the caller retries after the victims yield.
    #[must_use]
    pub fn preempt_policy(mut self, policy: PreemptPolicy) -> Self {
        self.preempt_policy = policy;
        self
    }

    /// Bounded event buffer size (backpressure horizon). Canonical name;
    /// [`SnubberNodeBuilder::queue_capacity`] sets the same field.
    #[must_use]
    pub fn queue_limit(mut self, n: usize) -> Self {
        self.queue_limit = n;
        self
    }

    /// Alias of [`SnubberNodeBuilder::queue_limit`] (the waker-queue
    /// ceiling); kept for discoverability, sets the same field.
    ///
    /// `0` means the ASYNC waiter queue is DISABLED: nobody may park, so
    /// an async caller that finds the bulkhead full is refused NOW with
    /// `EnterError::QueueFull`. The sync admission horizon has its own
    /// knob ([`SnubberNodeBuilder::admission_horizon`]) — the two
    /// ceilings never share a number by accident.
    #[must_use]
    pub fn queue_capacity(mut self, n: usize) -> Self {
        self.queue_limit = n;
        self
    }

    /// The SYNC admission horizon: the backpressure GAUGE.
    ///
    /// A synchronous node has no waiter queue — its "queue" is the set
    /// of live admissions. When `n` admissions are live the node records
    /// ONE `BufferOverflow` telemetry event (`buffer_overflow_total`); the
    /// admission itself still proceeds and NO policy action
    /// (`TripBreaker`, `RollbackAndAlert`, custom) runs on the gauge's
    /// behalf.
    ///
    /// `0` DISABLES the gauge (no event, ever). The default follows the
    /// queue capacity, so an unchanged builder behaves exactly as before;
    /// set it explicitly when the gauge and the async waiter queue must
    /// differ.
    #[must_use]
    pub fn admission_horizon(mut self, n: usize) -> Self {
        self.admission_horizon = Some(n);
        self
    }

    /// Task TTL: maximum allowed wait duration in the queue before admission.
    /// Tasks waiting longer than this fail fast with [`EnterError::QueueTtlExpired`].
    ///
    /// SCOPE: the clock is stamped when the future first PARKS (its first
    /// queue entry) and is NEVER re-stamped: a spurious re-poll, a re-park
    /// after the node was still full, or an eviction round-trip keeps the
    /// ORIGINAL stamp. `task_ttl` therefore bounds the TOTAL queue residence
    /// of ONE admission, not the length of a single wait: a task that parks,
    /// loses the slot and parks again has spent ONE lease, not two.
    /// Re-stamping on every re-park would let a spinning executor starve the
    /// check forever.
    ///
    /// WHAT THE EXPIRY BOOKS: a [`FaultKind::Timeout`] record (the
    /// `watchdog_timeouts_total` metric), so the triage card reads `CRIT`
    /// for a node whose queue was merely slow. The refusal itself is
    /// `EnterError::QueueTtlExpired` -- `Refusal::Ignore`: the request is
    /// DISCARDED, not retried. A refusal is NOT a settled failure: it never
    /// feeds the failure streak and never trips the breaker, so a slow queue
    /// sheds load instead of isolating the node.
    #[must_use]
    pub fn task_ttl(mut self, ttl: core::time::Duration) -> Self {
        self.task_ttl_ms = u64::try_from(ttl.as_millis()).unwrap_or(u64::MAX);
        self
    }

    /// Task TTL in milliseconds. `0` = disabled (default).
    #[must_use]
    pub fn task_ttl_ms(mut self, ms: u64) -> Self {
        self.task_ttl_ms = ms;
        self
    }

    /// Payload budget limit in bytes. Inbound objects larger than this
    /// are cut off before parsing/admission. `0` = disabled (default).
    #[must_use]
    pub fn payload_budget(mut self, bytes: usize) -> Self {
        self.payload_budget_bytes = bytes;
        self
    }

    /// Declared execution corridor for every profiled settlement.
    ///
    /// Judged in [`TrackedGuard::commit_enveloped`] against
    /// `ExecutionProfile::work_wall_us` and the caller-supplied payload
    /// byte count. Floors and ceilings are counted in their own stats
    /// columns; neither feeds the breaker. [`ExecutionEnvelope::off`]
    /// (default) disables the judgement.
    #[must_use]
    pub fn execution_envelope(mut self, envelope: ExecutionEnvelope) -> Self {
        self.envelope = envelope;
        self
    }

    /// External memory limits, KiB (`0` disables either one).
    ///
    /// The node never samples memory itself: feed one RSS reading per
    /// second through [`SnubberNode::note_memory_kb`]. At `soft_kb` new
    /// admissions are refused with [`EnterError::MemoryPressure`] while
    /// in-flight work drains; at `hard_kb` the supervisor may terminate
    /// the process without draining. `hard < soft` clamps up to `soft`.
    #[must_use]
    pub fn memory_limits(mut self, soft_kb: u64, hard_kb: u64) -> Self {
        self.memory_soft_kb = soft_kb;
        self.memory_hard_kb = hard_kb;
        self
    }

    /// What happens when the bulkhead or queue is full.
    #[must_use]
    pub fn overflow(mut self, policy: OverflowPolicy) -> Self {
        self.overflow = policy;
        self
    }

    /// Shed policy when the queue is at capacity:
    /// `RejectNew` (drop incoming task) or `EvictOldest` (drop stale tasks).
    #[must_use]
    pub fn shed_policy(mut self, policy: OverflowPolicy) -> Self {
        self.overflow = policy;
        self
    }

    /// Consecutive implicit drops that trip the breaker OPEN.
    /// `0` silences the STREAK (the guard is `trips > 0 && ...`, NOT
    /// `>=`, so `0` can never fire, including the `1 >= 0` trap;
    /// `u32::MAX` also works as "never").
    ///
    /// It silences THE STREAK and nothing else: the windowed-batch rate
    /// ([`SnubberNodeBuilder::failure_rate`]) and the fault POLICY table
    /// (a `TripBreaker` action) are separate triggers with their own
    /// switches. For a node that must NEVER isolate, the switch is
    /// [`SnubberNodeBuilder::breaker`] with [`BreakerPolicy::Off`]: under
    /// it no trigger can fire at all.
    /// Kept for desktop nodes; cloud nodes prefer
    /// [`SnubberNodeBuilder::failure_rate`] (windowed-batch failure %).
    #[must_use]
    pub fn trip_after_failures(mut self, n: u32) -> Self {
        self.trip_after_failures = n;
        self
    }

    /// The breaker's own switch: may it trip at all?
    ///
    /// `BreakerPolicy::Automatic` (the default) lets the three triggers
    /// fire as configured: the consecutive-failure streak, the
    /// windowed-batch percentage and the fault policy table.
    ///
    /// `BreakerPolicy::Off` is the ONE way to say "this node never
    /// isolates": the admission book refuses every opening transition,
    /// so the streak, the window and the policy table are physically
    /// unable to fire. Faults are still booked and rolled back -- the
    /// switch silences the BREAKER, not the telemetry.
    ///
    /// ```rust
    /// use snubber::{BreakerPolicy, SnubberNode};
    /// let node = SnubberNode::builder("health_probe")
    ///     .breaker(BreakerPolicy::Off)
    ///     .build();
    /// ```
    #[must_use]
    pub fn breaker(mut self, policy: BreakerPolicy) -> Self {
        self.breaker_policy = policy;
        self
    }

    /// Selective pass-through (canary/differential law): `true` seals this
    /// node as open doors — `enter` returns a dummy guard that never takes
    /// a slot, never touches the breaker or `EpochGate`, and never runs
    /// the rollback. Immutable perimeter law: sealed at `build()`, no
    /// runtime toggle — build two nodes (naked + guarded) for comparison.
    /// Default `false` (guarded; every existing call path byte-identical).
    #[must_use]
    pub fn passthrough(mut self, on: bool) -> Self {
        self.passthrough = on;
        self
    }

    /// Windowed-batch trip: after every `window` settled outcomes, the
    /// batch is evaluated — if `percent`% of it failed (implicit drops +
    /// supervisor failures), the breaker opens, then the counters reset
    /// for the next batch. This is a filled-batch window, NOT a
    /// continuous sliding window: the last `window` outcomes are judged
    /// as one group and a failure pattern spanning a batch boundary is
    /// judged by whichever batch it lands in. `window = 0` disables
    /// (default — streak mode governs).
    /// `percent` is clamped to `1..=100`: `0` would make the `>= 0%`
    /// comparison fire on ANY filled window (even an all-success one), so
    /// it is raised to 1 — "any failure in the window trips".
    /// Cloud-grade: `failure_rate(100, 50)` trips at "50 of the batch of
    /// 100 died", catching the intermittently failing node that streak
    /// mode misses (fail-ok-fail-ok-… never trips a consecutive counter).
    #[must_use]
    pub fn failure_rate(mut self, window: u32, percent: u8) -> Self {
        self.failure_window = window;
        self.failure_threshold_percent = percent.clamp(1, 100);
        self
    }

    /// Rollback-body budget in milliseconds. `0` = disabled (default: no
    /// OS clock read around a rollback body — two atomic writes only).
    ///
    /// When armed, every rollback body this node arms is timed and answerable
    /// from any thread via [`SnubberNode::rollback_phase`]; a body that
    /// overruns the budget lands in `RollbackPhase::stalls` and
    /// `RollbackPhase::max_ms`. The body is never cancelled — a foreign
    /// lock re-taken inside it cannot be revoked without `unsafe`, so the
    /// honest contract is detect + report, never prevent.
    #[must_use]
    pub fn rollback_budget_ms(mut self, ms: u64) -> Self {
        self.rollback_budget_ms = ms;
        self
    }

    /// What an admission attempted from this node's own rollback thread
    /// does. Default [`RollbackReentrancy::Allow`] (0.6.x behavior: the
    /// attempt competes normally and is counted in
    /// [`RollbackPhase::reentries`]); [`RollbackReentrancy::Refuse`]
    /// returns [`EnterError::RollbackReentrant`] before any lock.
    ///
    /// Thread identity lives only under `std`: on `no_std` this knob is
    /// inert (re-entry behaves as `Allow`).
    #[must_use]
    pub fn rollback_reentrancy(mut self, policy: RollbackReentrancy) -> Self {
        self.rollback_reentrancy = policy;
        self
    }

    /// Hardware deadline in milliseconds. `0` = disabled (default).
    ///
    /// Armed per guard at `enter` time (copied from this builder value): if the
    /// guard is neither committed nor aborted within the budget, the NEXT node
    /// interaction (`enter` / `report` / `stats`) declares it timed out:
    /// runs the rollback, fires the `Timeout` policy, feeds the streak.
    /// Honest limitation (documented, not hidden): a hung Win32 call
    /// cannot be preempted from outside — the watchdog reaps the guard
    /// at the next touch point instead of interrupting the thread.
    #[must_use]
    pub fn timeout_ms(mut self, ms: u64) -> Self {
        self.timeout_ms = ms;
        self
    }

    /// CPU-spin budget in milliseconds. `0` = disabled (default,
    /// wall-only mode: `classify_stall` never reports `CpuSpin`).
    ///
    /// Second signal for hot `loop {}` spins: when the wall lease blows
    /// AND the thread consumed `>= cpu_budget_ms` of CPU time, the stall
    /// classifies as `CpuSpin` instead of `SleepBlocked`. The CPU sample
    /// comes from the application's `CpuClock` backend (`GetThreadTimes`,
    /// `clock_gettime`, `DWT_CYCCNT`) — the crate never touches syscalls.
    /// A deadlocked `Mutex` wait keeps `cpu_delta == 0`, so it still
    /// reports `SleepBlocked` below the stall ceiling.
    #[must_use]
    pub fn cpu_budget_ms(mut self, ms: u64) -> Self {
        self.cpu_budget_ms = ms;
        self
    }

    /// Silence ceiling in milliseconds. `0` = disabled (default:
    /// two-circuit behavior, an eternal `SleepBlocked` never settles).
    ///
    /// Third circuit for wedged locks and dead pipes: a blown wall lease
    /// with still CPU at or above the ceiling classifies as
    /// `DeadlockStall` (`check_timeout` settles as `DeadlockSuspected`).
    /// Short OS/EDR pauses below the ceiling stay `SleepBlocked` and are
    /// tolerated. Suggested: `wall_budget * 20`, minimum 2000 ms. Works
    /// in wall-only mode (no sampler needed).
    #[must_use]
    pub fn stall_ceiling_ms(mut self, ms: u64) -> Self {
        self.stall_ceiling_ms = ms;
        self
    }

    /// Token-bucket rate limit: at most `n` admissions per second.
    /// `0` = unlimited (default). The bucket refills lazily on `enter`
    /// (no background thread, no timer wheel — one timestamp + float).
    /// Over-limit entries are rejected as `RateLimited` and counted in
    /// their own column (`rate_rejected`), never as `BulkheadFull`.
    #[must_use]
    pub fn rate_per_sec(mut self, n: u32) -> Self {
        self.rate_per_sec = n;
        self
    }

    /// Declare what an UNCOMMITTED slot-ticket exit means on this node.
    ///
    /// The DEFAULT is fail-closed: an uncommitted ticket exit is a bug,
    /// exactly like a guard's `ImplicitDrop` -- it books the fault, it feeds
    /// the failure streak, and the breaker can open. On an HTTP perimeter
    /// that is wrong: a client that hangs up is ordinary traffic, and three
    /// CONSECUTIVE disconnects would take the whole node down.
    ///
    /// [`BenignExits::ClientSide`] says exactly that: an uncommitted ticket
    /// exit there is a client-side exit. It is COUNTED (its own lock-free
    /// column) and it never touches the streak, a `FaultRecord` or the node
    /// mutex.
    ///
    /// The crate does not get more forgiving: it gets a DECLARED exit class.
    #[must_use]
    pub fn benign_exits(mut self, mode: BenignExits) -> Self {
        self.benign_exits = mode;
        self
    }

    /// Graceful degradation fallback value: when the breaker is OPEN, `enter`
    /// rejects admission — but [`SnubberNode::fallback_value`] returns this
    /// closure's value to support graceful degradation.
    #[must_use]
    pub fn fallback<F>(mut self, f: F) -> Self
    where
        F: Fn() -> u64 + Send + Sync + 'static,
    {
        self.fallback = Some(Arc::new(f));
        self
    }

    /// Cap on console error lines per node lifetime (anti-spam).
    /// `0` = console allowed but silent (hooks/stats still record).
    ///
    /// Runtime knob. For a COMPILE-TIME budget see
    /// [`SnubberNode::with_error_budget`]: `SnubberNode::with_error_budget::<8>(name)`
    /// bakes `MAX_ERRORS = 8` into the call site — the limit is visible in
    /// the source and cannot be widened without recompiling it.
    #[must_use]
    pub fn console_cap(mut self, n: usize) -> Self {
        self.console_cap = n;
        self
    }

    /// Enable immediate `eprintln!` fault reports when a console exists
    /// (desktop daemon / CLI). Respects `console_cap`. Off by default:
    /// GUI/service processes observe via hooks + `stats()`.
    #[must_use]
    pub fn console_report(mut self, on: bool) -> Self {
        self.console = on;
        self
    }

    /// Machine-parseable console frame: `[SNUB:ALERT] node="x" kind=...`.
    /// Same single arm as the human line (F9) — only the text differs,
    /// built in `emit` with no lock held. Off by default.
    #[must_use]
    pub fn console_frame(mut self, on: bool) -> Self {
        self.console_frame = on;
        self
    }

    /// Flight-recorder depth: how many last fault codes to keep.
    /// Default 16, clamped to 64. Preallocated once at `build()`.
    #[must_use]
    pub fn flight_depth(mut self, n: usize) -> Self {
        self.flight_depth = n.clamp(1, 64);
        self
    }

    /// Subscribe a passive telemetry sink (thin over [`FaultHook`]).
    ///
    /// The sink runs in `emit`, outside the lock, behind its own panic
    /// boundary. A failure in one sink never silences remaining observers.
    #[must_use]
    pub fn telemetry_sink<S>(mut self, sink: S) -> Self
    where
        S: TelemetrySink + 'static,
    {
        let owned = std::sync::Arc::new(sink);
        self.hooks.push(std::sync::Arc::new(move |r, s, p| {
            owned.on_fault(r, s, p);
        }));
        self
    }

    /// Subscribe a fault hook (may be called multiple times).
    ///
    /// The hook receives `(record, stats_snapshot, policy_in_force)` —
    /// one hook can serve a whole dashboard by reading
    /// `policy.metric_tag` / `policy.log_level`.
    #[must_use]
    pub fn on_fault<F>(mut self, hook: F) -> Self
    where
        F: Fn(&FaultRecord, &SnubberStats, &FaultPolicy) + Send + Sync + 'static,
    {
        self.hooks.push(Arc::new(hook));
        self
    }

    /// Override the policy for ONE fault kind (declarative matrix arm).
    ///
    /// ```rust
    /// use snubber::{FaultAction, FaultKind, FaultPolicy, LogLevel, SnubberNode};
    /// let node = SnubberNode::builder("worker_engine")
    ///     .policy(FaultKind::StaleEpoch, FaultPolicy::arm(
    ///         FaultAction::DiscardSilently,
    ///         LogLevel::Debug,
    ///         "UI lags, packet ignored",
    ///         "stale_packets_dropped",
    ///     ))
    ///     .build();
    /// ```
    #[must_use]
    pub fn policy(mut self, kind: FaultKind, policy: FaultPolicy) -> Self {
        self.policies[kind.index()] = policy;
        self
    }

    /// Override the policy for one kind via a closure configurator:
    /// `.policy_fn(FaultKind::Panic, |p| p.log(Critical, "..").metric(".."))`.
    /// Starts from the table default for that kind.
    #[must_use]
    pub fn policy_fn(
        mut self,
        kind: FaultKind,
        f: impl FnOnce(FaultPolicy) -> FaultPolicy,
    ) -> Self {
        self.policies[kind.index()] = f(self.policies[kind.index()]);
        self
    }

    /// Node-level policy for caller pacing under admission saturation.
    ///
    /// * `AdviseOnly` (default) — never park the caller; the `Err`
    ///   carries `Backpressure` readings, the caller paces itself.
    ///   For audio, games, realtime.
    /// * `AdaptiveBlock { max_wait_ms, shed_deeper_than }` — park the
    ///   caller on the friction-computed wait (capped), then
    ///   admit-or-reject once. For daemons, workers, scripts.
    /// * `Custom(f)` — call `f(readings)` outside the lock, then reject.
    ///   For telemetry reporters and custom shedders.
    ///
    /// ```rust
    /// use snubber::{BackpressurePolicy, SnubberNode};
    /// let node = SnubberNode::builder("game_engine")
    ///     .max_in_flight(1)
    ///     .backpressure(BackpressurePolicy::AdviseOnly)
    ///     .build();
    /// ```
    #[must_use]
    pub fn backpressure(mut self, policy: BackpressurePolicy) -> Self {
        self.backpressure_policy = policy;
        self
    }

    /// Custom friction math `(in_flight, max_in_flight) -> wait_ms`.
    ///
    /// Default (no call): soft linear spring
    /// `1 + depth * max_wait / 255`. Plug a quadratic/exponential curve,
    /// a fixed hardware cycle, or a capturing closure that reads live
    /// sensor state — the handler is stored behind `Arc` and invoked
    /// OUTSIDE the node lock. A plain `fn` still compiles unchanged.
    ///
    /// ```rust
    /// use snubber::SnubberNode;
    /// fn quadratic(in_flight: u32, max: u32) -> u64 {
    ///     let r = in_flight as f32 / max.max(1) as f32;
    ///     (10.0 + r * r * 500.0) as u64
    /// }
    /// let node = SnubberNode::builder("bus").friction_fn(quadratic).build();
    ///
    /// // Capture-capable form (0.6.0): shares state with the caller.
    /// let scale = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(500));
    /// let s = std::sync::Arc::clone(&scale);
    /// let node = SnubberNode::builder("bus")
    ///     .friction_fn(move |in_flight, max| {
    ///         let r = in_flight as f32 / max.max(1) as f32;
    ///         let k = s.load(std::sync::atomic::Ordering::Relaxed);
    ///         (10.0 + r * r * k as f32) as u64
    ///     })
    ///     .build();
    /// ```
    #[must_use]
    pub fn friction_fn<F>(mut self, f: F) -> Self
    where
        F: Fn(u32, u32) -> u64 + Send + Sync + 'static,
    {
        self.friction_fn = Some(Arc::new(f));
        self
    }

    /// Legacy explicit fn-pointer setter: wrapper over [`Self::friction_fn`].
    ///
    /// Kept for code that names [`FrictionFn`] in a signature; fn pointers
    /// satisfy the generic bound, so both forms store the same `Arc`.
    #[must_use]
    pub fn friction_fn_ptr(self, f: FrictionFn) -> Self {
        self.friction_fn(f)
    }

    /// Capture-capable backpressure reaction, invoked outside the node lock.
    ///
    /// Setting this puts the node in custom-reaction mode: saturation
    /// refuses the caller immediately (no parking) and hands the
    /// [`Backpressure`] readings to `f`. This is the closure-friendly
    /// replacement for [`BackpressurePolicy::Custom`], which only accepts
    /// a non-capturing fn pointer.
    ///
    /// ```rust
    /// use std::sync::atomic::{AtomicU64, Ordering};
    /// use std::sync::Arc;
    /// use snubber::SnubberNode;
    ///
    /// let sheds = Arc::new(AtomicU64::new(0));
    /// let seen = Arc::clone(&sheds);
    /// let node = SnubberNode::builder("api")
    ///     .max_in_flight(1)
    ///     .pressure_fn(move |bp| {
    ///         seen.fetch_add(u64::from(bp.depth) + 1, Ordering::Relaxed);
    ///     })
    ///     .build();
    /// ```
    #[must_use]
    pub fn pressure_fn<F>(mut self, f: F) -> Self
    where
        F: Fn(Backpressure) + Send + Sync + 'static,
    {
        self.pressure_fn = Some(Arc::new(f));
        self
    }

    /// Bind a bounded reaper mailbox to this node.
    ///
    /// From now on EVERY non-commit settle of a typed guard
    /// ([`TrackedGuard`]) flies one [`crate::LeaseEvent`] into `sink`:
    /// the stage reached, the business context and the fault kind the node
    /// booked. `commit()` stays silent (nothing to compensate).
    ///
    /// The caller keeps ONE source of truth -- the guard -- instead of
    /// mirroring the stage into a second object. The sink is a cheap
    /// cloneable handle (`Arc` + counters), so no closure is allocated per
    /// request and the guard grows by zero bytes.
    ///
    /// A FULL mailbox is not swallowed: the node books `BufferOverflow`, so
    /// a lost lease event is visible in the node's telemetry.
    ///
    /// # THE CAPACITY CONTRACT
    ///
    /// The mailbox must be able to hold EVERY death notice this node can
    /// produce, because a notice that does not fit is LOST FOREVER: the
    /// compensation never runs, the node books `uncompensated_deliveries`
    /// and stays CRIT. The required capacity is:
    ///
    /// | overflow policy | required capacity |
    /// |---|---|
    /// | `OverflowPolicy::RejectNew` (the default) | `max_in_flight` |
    /// | `OverflowPolicy::EvictOldest` | `max_in_flight + 1` |
    ///
    /// `EvictOldest` allows ONE extra slot, so it needs one more.
    ///
    /// [`build`](Self::build) REFUSES a mailbox that cannot hold that
    /// many notices, and it counts the promises: two nodes on ONE channel
    /// cannot overcommit it (the second `build()` panics with the
    /// numbers). The promise is released when the node's LEDGER dies -- and
    /// the queued notices HOLD that ledger (each carries the slot), so a
    /// channel is free again only after the reaper has taken the old
    /// notices.
    ///
    /// A slot-less event (a standalone [`AsyncLease`](crate::AsyncLease),
    /// or a bare [`LeaseEvent`](crate::LeaseEvent) fired into the same
    /// channel) holds NO slot, so nothing bounds it: it is the one way to
    /// still overflow a node-bound mailbox. Give it its own channel.
    ///
    /// ```rust
    /// use snubber::{LeaseChannel, SnubberNode};
    ///
    /// let (tx, rx) = LeaseChannel::pair(64);
    /// let node = SnubberNode::builder("orders").lease_sink(tx).build();
    /// drop((node, rx));
    /// ```
    #[must_use]
    pub fn lease_sink(mut self, sink: crate::async_engine::LeaseSender) -> Self {
        self.lease_sink = Some(sink);
        self
    }

    /// The number of death notices this node can produce AT ONCE.
    ///
    /// `RejectNew` bounds the occupancy by `max_in_flight`;
    /// `EvictOldest` allows ONE extra slot (`max_in_flight + 1`), so
    /// the mailbox needs one more.
    pub(super) fn lease_required_capacity(&self) -> usize {
        match self.overflow {
            OverflowPolicy::EvictOldest => self.max_in_flight.saturating_add(1),
            OverflowPolicy::RejectNew => self.max_in_flight,
        }
    }

    /// PROMISE the reaper mailbox the slots this node may fill.
    ///
    /// The mailbox is bounded, and a death notice that does not fit is
    /// LOST FOREVER: the compensation never runs, the node books
    /// `uncompensated_deliveries` and stays CRIT. So the builder
    /// REFUSES a mailbox that cannot hold every notice this node can
    /// produce -- and it refuses a channel that is already promised to
    /// other nodes (the promises are counted).
    ///
    /// The promise is released when the node's LEDGER dies, and the queued
    /// notices hold that ledger -- so a channel that is free again (the
    /// reaper has taken the old notices) can be promised to another node.
    pub(super) fn reserve_lease_capacity(&self) -> usize {
        let Some(sink) = self.lease_sink.as_ref() else {
            // No reaper bound: no notice, no promise.
            return 0;
        };
        let required = self.lease_required_capacity();
        assert!(
            sink.try_reserve(required),
            "snubber: the reaper mailbox cannot hold every death notice: \
             capacity {}, already promised {}, required {} \
             (max_in_flight {}, overflow policy {:?}). \
             Build the channel with LeaseChannel::pair(cap) where cap >= required \
             -- one mailbox per node, or a capacity that covers the SUM of the \
             nodes' requirements.",
            sink.capacity(),
            sink.reserved(),
            required,
            self.max_in_flight,
            self.overflow,
        );
        required
    }

    /// Build the node.
    #[must_use]
    pub fn build(self) -> SnubberNode {
        // THE LEASE CAPACITY CONTRACT: the reaper mailbox must be able
        // to hold EVERY death notice this node can produce. The promise
        // is taken BEFORE the node exists and comes back when the node
        // dies, so two nodes cannot overcommit one mailbox.
        let lease_reservation = self.reserve_lease_capacity();
        // Pressure flag: read lock-free on every admission, written ONLY
        // by `note_memory_kb` (one owner per knob).
        let memory_pressure = Arc::new(AtomicBool::new(false));
        // The memory-refusal counter: ONE allocation, TWO handles (the node
        // handle and the ledger). The refusal is counted BEFORE the mutex
        // (that is the whole point of the column), so the ledger's publish
        // path could not see the number -- and the snapshot a hook reads
        // said 0 for a node that had refused N admissions. One book, two
        // handles (F1): the ledger points at the same allocation.
        let memory_rejections = Arc::new(AtomicU64::new(0));
        // The lock-free admission book: ONE book, three owners (the node
        // handle, the ledger, and the books inside it). It is the single
        // source of truth for the occupancy.
        let admission = Arc::new(AdmissionBook::new(self.failure_window, self.breaker_policy));
        SnubberNode {
            admission: Arc::clone(&admission),
            // Passthrough law sealed OUTSIDE the mutex: transit never locks.
            // `name` is cloned once here for lock-free arming stamps.
            passthrough: self.passthrough,
            name: self.name.clone(),
            passthrough_admissions: Arc::new(AtomicU64::new(0)),
            memory_pressure: Arc::clone(&memory_pressure),
            memory_rejections: Arc::clone(&memory_rejections),
            auto_seq: Arc::new(AtomicU64::new(1)),
            rate_per_sec: self.rate_per_sec,
            rollback_budget_ms: self.rollback_budget_ms,
            rollback_reentrancy: self.rollback_reentrancy,
            max_in_flight: self.max_in_flight,
            overflow: self.overflow,
            timeout_ms: self.timeout_ms,
            cpu_budget_ms: self.cpu_budget_ms,
            stall_ceiling_ms: self.stall_ceiling_ms,
            admission_horizon: self.admission_horizon.unwrap_or(self.queue_limit),
            envelope: self.envelope,
            inner: Arc::new(NodeLedger {
                rollback: RollbackMirror::new(rollback_body_slots(self.max_in_flight)),
                lease: LeaseMirror::new(),
                resource: ResourceMirror::new(),
                // F39: the SAME book the books hold -- one allocation, two
                // handles. The ledger's handle exists so a guard can reach
                // the book WITHOUT the mutex (a lock-free settle).
                admission: Arc::clone(&admission),
                // The perimeter's exit law, read WITHOUT the mutex: the
                // benign ticket Drop must be lock-free, so the rule cannot
                // live under the books' lock.
                benign_exits: self.benign_exits,
                // The node name, mirrored outside the lock: the fault
                // record is built OUTSIDE it (PHASE B).
                name: self.name.clone(),
                lease_sink: self.lease_sink,
                lease_reservation,
                // The SAME counter the node handle bumps: the ledger's
                // publish path fills the snapshot a hook reads.
                memory_rejections: Arc::clone(&memory_rejections),
                books: Mutex::new(NodeInner {
                    name: self.name,
                    max_in_flight: self.max_in_flight,
                    queue_limit: self.queue_limit,
                    admission_horizon: self.admission_horizon.unwrap_or(self.queue_limit),
                    overflow: self.overflow,
                    trip_after_failures: self.trip_after_failures,
                    failure_window: self.failure_window,
                    failure_threshold_percent: self.failure_threshold_percent,
                    timeout_ms: self.timeout_ms,
                    cpu_budget_ms: self.cpu_budget_ms,
                    stall_ceiling_ms: self.stall_ceiling_ms,
                    task_ttl_ms: self.task_ttl_ms,
                    payload_budget_bytes: self.payload_budget_bytes,
                    envelope: self.envelope,
                    memory: MemoryWatch::new(self.memory_soft_kb, self.memory_hard_kb),
                    memory_pressure,
                    rate_per_sec: self.rate_per_sec,
                    rate_tokens: self.rate_per_sec as f64,
                    rate_last_ms: now_ms(),
                    fallback: self.fallback,
                    console_cap: self.console_cap,
                    console: self.console,
                    console_frame: self.console_frame,
                    flight_depth: self.flight_depth,
                    // `push_flight_inner` caps at `flight_depth.max(1)`; reserve
                    // that so the first fault never allocates under the lock.
                    flight: VecDeque::with_capacity(self.flight_depth.max(1)),
                    hooks: Arc::new(self.hooks),
                    policies: self.policies,
                    backpressure_policy: self.backpressure_policy,
                    friction_fn: self.friction_fn,
                    pressure_fn: self.pressure_fn,
                    gate: EpochGate::new(),
                    waiters: VecDeque::new(),
                    admission: Arc::clone(&admission),
                    preempt_policy: self.preempt_policy,
                    window_outcomes: 0,
                    window_failures: 0,
                    half_open_probe: false,
                    console_used: 0,
                    alert_pending: false,
                    timeouts_fired: 0,
                    deadlock_suspected: 0,
                    pulse_stalls: 0,
                    max_pulse_lag_ms: 0,
                    stats: SnubberStats {
                        memory_soft_kb: self.memory_soft_kb,
                        memory_hard_kb: self.memory_hard_kb,
                        queue_capacity: self.queue_limit as u64,
                        ..SnubberStats::default()
                    },
                }),
            }),
        }
    }
}

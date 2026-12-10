//! Bulkhead node: bounded concurrency + circuit breaker + telemetry recorder.
//!
//! The `v0.1` core ([`crate::SnubberGuard`], [`crate::EpochGate`]) handles
//! transaction rollback and generation gating without recording history.
//! This module provides the telemetry and supervision layer: every entry,
//! exit, stale epoch, and bulkhead rejection is tracked, faults carry caller
//! coordinates via `#[track_caller]`, and a tripped circuit breaker fails fast
//! to protect downstream subsystems during persistent failure states.
//!
//! `std`-gated: needs [`std::sync::Mutex`] for the shared recorder and
//! [`std::sync::Arc`] for guard ownership. The v0.1 core stays `core`-only.
//!
//! =========================================================================
//! SECTION INDEX (Quick Jump via Search)
//! =========================================================================
//! Records & Types   -> search: // [ANCHOR: RECORDS]
//! Node Builder      -> search: // [ANCHOR: BUILDER]
//! Canonical Entries -> search: // [ANCHOR: CANONICAL_ENTRY]
//! Low-Level Entries -> search: // [ANCHOR: LOW_LEVEL_ENTRY]
//! Admission Core    -> search: // [ANCHOR: ADMISSION_PHASE]
//! Breaker & Stats   -> search: // [ANCHOR: BREAKER_STATS]
//! =========================================================================
//!
//! CANONICAL ENTRIES (take one of these two, ignore the rest):
//!   1. Daemon/thread: `arm_probe_auto(rollback)` — nameable guard for
//!      a struct field (`Option<ErasedGuard>`), lives across awaits.
//!   2. Micro-transaction: `scoped(rollback, work)` /
//!      `scoped_checked(params, invariant, rollback, work)` — one call,
//!      auto-commit on `Ok`, auto-rollback on `Err`/panic.
//!
//!   The remaining `enter*` variants are thin low-level wrappers over the
//!   same `enter_inner` pipeline (explicit epoch / explicit task-id /
//!   `no_alloc` flavours) — reach for them only when shaving nanoseconds.

use super::{
    Backpressure, BackpressurePolicy, FaultAction, FaultDetail, FaultKind, FaultPolicy, FrictionFn,
    LogLevel, PreemptPolicy, Priority,
};
use super::{EpochGate, SnubberEvent, TransactionHeader};
use crate::envelope::{EnvelopeVerdict, ExecutionEnvelope, TimeVerdict};
use crate::memory::{MemoryVerdict, MemoryWatch};
use crate::NodeName;
#[cfg(feature = "std")]
use std::collections::VecDeque;
#[cfg(feature = "std")]
use std::panic::{RefUnwindSafe, UnwindSafe};
#[cfg(feature = "std")]
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
#[cfg(feature = "std")]
use std::sync::{Arc, Mutex};

/// One recorded fault: what, where, in which transaction.
///
/// `detail` carries the invariant predicate's reason (`"rate == 0"`,
/// `interval=359999640000`, …) for [`FaultKind::PoisonedPayload`] breachers
/// and is `None` for every other kind. Static fast path stays zero-cost;
/// owned text rides `alloc` (see [`FaultDetail`]).
// [ANCHOR: RECORDS] — fault records, snapshots, stats, error types.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FaultRecord {
    /// Class of the fault.
    pub kind: FaultKind,
    /// Node that observed it: static literal or `Arc`-shared runtime name.
    pub node: NodeName,
    /// File that armed the transaction (`#[track_caller]`).
    pub file: &'static str,
    /// Line that armed the transaction (`#[track_caller]`).
    pub line: u32,
    /// Header of the failed transaction.
    pub header: TransactionHeader,
    /// Breach reason (invariant gate only, else `None`).
    pub detail: Option<FaultDetail>,
    /// Pipeline stage reached (`set_stage` / `checkpoint`): survives `select!` kill so the
    /// reaper knows how far the future got (0 = no checkpoint yet).
    pub stage: u32,
    /// Human-readable checkpoint label, if any (e.g. "connected", "headers_sent").
    pub stage_label: Option<&'static str>,
    /// Milliseconds spent waiting in the queue before admission.
    pub queue_wait_ms: u64,
    /// Milliseconds elapsed between admission and failure. `0` when the
    /// guard carried no deadline (`needs_stamp` leaves it unstamped, so
    /// unarmed admissions never read the clock).
    pub elapsed_ms: u64,
    /// Number of retries already performed for this logical task (0 = first attempt).
    pub retry_count: u32,
    /// The BUSINESS correlation key of the transaction (an `order_id`,
    /// a `reservation_id`, ...): `0` = unset.
    ///
    /// It rides the record so a fault NAMES the thing that failed: a
    /// `BufferOverflow` in the reaper mailbox says WHICH order was not
    /// compensated, not merely that something was. It is a plain `u64`
    /// on purpose -- `Copy`, no allocation, and therefore safe to build
    /// under the node lock (a `String` would not be).
    pub context: u64,
}

/// Lightweight state snapshot for inspecting a running guard.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GuardSnapshot {
    /// Transaction header (generation, epoch, task_id).
    pub header: TransactionHeader,
    /// Last reached checkpoint number (0 = initial).
    pub stage: u32,
    /// Human-readable checkpoint label, if any.
    pub stage_label: Option<&'static str>,
    /// Milliseconds spent waiting in the queue before admission.
    pub queue_wait_ms: u64,
    /// Milliseconds elapsed since admission. `0` when the guard carries no
    /// deadline (`needs_stamp` leaves it unstamped).
    pub elapsed_ms: u64,
    /// Deadline in milliseconds (0 = no deadline).
    pub deadline_ms: u64,
    /// Number of retries already performed for this logical task.
    pub retry_count: u32,
}

/// Breaker position. Closed = traffic flows. Open = fail fast with
/// fallback. HalfOpen = one probe call decides: success closes,
/// failure re-opens.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
pub enum BreakerState {
    /// Traffic flows normally.
    #[default]
    Closed,
    /// Fail fast, function not called.
    Open,
    /// Single probe in flight; outcome decides Open vs Closed.
    HalfOpen,
}

/// May the breaker trip at all?
///
/// The breaker has THREE automatic trip triggers, and each one answers to
/// its OWN knob: the consecutive-failure STREAK
/// ([`SnubberNodeBuilder::trip_after_failures`]), the windowed-batch
/// PERCENTAGE ([`SnubberNodeBuilder::failure_rate`) and the fault
/// POLICY table (a `TripBreaker` action, e.g. `Panic -> TripBreaker`).
/// A `0` in one knob silences THAT knob and nothing else.
///
/// `Off` is the ONE explicit switch: under it the breaker cannot open.
/// The admission book REFUSES every opening transition, so the streak,
/// the window and the policy table are physically unable to fire -- no
/// trigger is left to consult, and no combination of knobs can reach the
/// breaker. Faults are still booked and rolled back: "off" means no
/// isolation, not no telemetry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
pub enum BreakerPolicy {
    /// The triggers fire as configured (the default): the streak, the
    /// windowed batch and the fault policy table.
    #[default]
    Automatic,
    /// The breaker NEVER opens: no streak, no window, no policy trip.
    Off,
}

/// One flight-recorder slot: fault identity as codes only.
///
/// `Copy`, no `String`, no `FaultDetail::Owned` — safe to push under the
/// lock in PHASE C (ZERO-PANIC). Full text stays in `last_fault`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FlightSlot {
    /// Class of the fault.
    pub kind: FaultKind,
    /// Epoch / task coordinates.
    pub epoch: u64,
    /// Task id coordinates.
    pub task_id: u64,
    /// `#[track_caller]` file that armed the transaction.
    pub file: &'static str,
    /// `#[track_caller]` line that armed the transaction.
    pub line: u32,
}

/// Passive telemetry sink: the node records, the outside world shouts.
///
/// Subscribe via [`SnubberNodeBuilder::telemetry_sink`]: the sink is
/// wrapped as a hook. Execution stays in `emit` (outside the lock), each
/// sink behind its own `watchdog::isolate_once` — a failure in one sink
/// never disrupts subsequent observers. The crate remains protocol-agnostic.
///
/// Implement for a struct (blanket `Fn` impl is intentionally absent:
/// higher-ranked `Fn(&_, &_, &_)` closures fail lifetime inference at
/// the call site — named types keep the API ergonomic).
pub trait TelemetrySink: Send + Sync {
    /// Fired for one recorded fault with the stats snapshot in force.
    fn on_fault(&self, record: &FaultRecord, stats: &SnubberStats, policy: &FaultPolicy);
}

/// Live telemetry counters. `Copy`-snapshot via [`SnubberNode::stats`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SnubberStats {
    /// Guards armed via `enter`.
    pub total_started: u64,
    /// `commit()` paths.
    pub committed: u64,
    /// Explicit `abort()` paths (planned cancellations).
    pub explicit_aborts: u64,
    /// Invariant-gate rejections prior to resource acquisition.
    pub poisoned_rejected: u64,
    /// Implicit `Drop` paths — **pure bugs and panics**.
    pub implicit_drops: u64,
    /// Late/duplicated epochs cut off.
    pub stale_epochs_rejected: u64,
    /// Bulkhead rejections (`RejectNew`).
    pub bulkhead_rejections: u64,
    /// Oldest-evicted events (`EvictOldest`).
    pub evicted: u64,
    /// Phase 1 preemptions: `Critical` admissions that asked a pure
    /// `Background` slot to yield (cooperative `Preempted`).
    /// Own column forever — never merged with bulkhead/evicted.
    pub preempted: u64,
    /// Breaker fast-rejections while OPEN.
    pub breaker_rejections: u64,
    /// Breaker trips (Closed -> HalfOpen transitions; the probe then
    /// decides Closed on success or Open on failure).
    pub breaker_trips: u64,
    /// Current breaker position.
    pub breaker_state: BreakerState,
    /// Watchdog timeouts fired via `check_timeout`.
    pub timeouts_fired: u64,
    /// Watchdog timeouts settled as `DeadlockSuspected`: wall silence at
    /// the stall ceiling with no CPU growth (wedged lock / dead pipe).
    pub deadlock_suspected: u64,
    /// Missed `WorkerPulse` verdicts (Front 4: watcher saw a frozen tick
    /// past the lease — engine lagged, never died).
    pub pulse_stalls: u64,
    /// Worst pulse lag observed, ms (saturating max).
    pub max_pulse_lag_ms: u64,
    /// Token-bucket rejections (`rate_per_sec` over limit).
    pub rate_rejected: u64,
    /// Windowed-batch position: settled outcomes in the open batch.
    pub window_outcomes: u64,
    /// Windowed-batch position: failures in the open batch.
    pub window_failures: u64,
    /// Settlements that fell below the execution-envelope floor
    /// (time or payload). Own column forever: a floor miss is a signal,
    /// never a failure streak — the breaker never sees it.
    pub envelope_underflows: u64,
    /// Settlements that exceeded an envelope ceiling. Counted, never
    /// merged with `timeouts_fired` / `bulkhead_rejections`.
    pub envelope_overflows: u64,
    /// How many times an poisoned mutex was recovered via `into_inner`.
    /// ZERO-PANIC design goal is 0 here. The lock guards no user code,
    /// but it is NOT allocation-free: the async queue grows a
    /// `VecDeque`, stores a freshly `Arc::new`-ed eviction flag, and the
    /// cold `stats()` snapshot clones `last_fault` (an owned detail can
    /// allocate). A non-zero value therefore means an allocation failure
    /// (abort, not poison) or a panic from crate code under the lock —
    /// investigate either way.
    pub poison_recoveries: u64,
    /// Pass-through transit admissions (builder-sealed canary law).
    /// Own column forever: counted lock-free on the transit path, never
    /// merged into `total_started` / `admission_total` / `Snapshot`
    /// (the 512 B wire frame stays untouched).
    pub passthrough_admissions: u64,
    /// Latest external memory sample, KiB (`0` = never sampled).
    pub memory_used_kb: u64,
    /// Worst external memory sample since boot, KiB (saturating max).
    pub memory_peak_kb: u64,
    /// Configured soft limit, KiB (`0` = disabled).
    pub memory_soft_kb: u64,
    /// Configured hard limit, KiB (`0` = disabled).
    pub memory_hard_kb: u64,
    /// Admissions refused because the pressure flag was set.
    /// Own column forever — an operational refusal, never a failure streak.
    pub memory_rejections: u64,
    /// `true` while the last sample sat at or above the soft limit.
    pub memory_pressure: bool,
    /// Parked async waiters right now.
    pub queue_depth: u64,
    /// Configured waiter-queue ceiling (`queue_limit`).
    pub queue_capacity: u64,
    /// Last recorded fault (any kind).
    pub last_fault: Option<FaultRecord>,
    /// Per-kind recorded-fault counters, indexed by [`FaultKind::index`]:
    /// EVERY fault of that kind, whether named by an explicit `report()` or
    /// raised by an automatic path (guard settle, queue horizon, async TTL,
    /// breaker / stale / bulkhead / evict / rate refusal). This is the slot
    /// [`SnubberNode::metric_samples`] and the console alert read, so a fault
    /// that fired always has a non-zero sample.
    ///
    /// It is NOT a conservation term: the admission law is built from the
    /// mechanism columns (`bulkhead_rejections`, `stale_epochs_rejected`, …) —
    /// see [`SnubberStats::admission_total`].
    pub reported: [u64; FaultKind::COUNT],
}

impl SnubberStats {
    /// Catastrophic fault count: unrecoverable task deaths.
    ///
    /// Sum of panics, timeouts, worker process terminations, and implicit drops.
    /// Pure snapshot math (`saturating_add`, no lock).
    /// Non-zero count indicates algorithmic defects.
    #[must_use]
    #[inline]
    pub fn catastrophic_faults(&self) -> u64 {
        self.reported[FaultKind::Panic.index()]
            .saturating_add(self.reported[FaultKind::Timeout.index()])
            .saturating_add(self.reported[FaultKind::ProcessDied.index()])
            .saturating_add(self.implicit_drops)
    }

    /// Capacity shedding: a REFUSED admission with no free bulkhead slot
    /// (`BulkheadFull`, plus the async `RejectNew` queue-full refusal, which
    /// is recorded as `BufferOverflow`). Upstream throughput exceeds worker
    /// capacity.
    ///
    /// A telemetry-only queue-horizon `BufferOverflow` record — raised on an
    /// admission that still SUCCEEDS — is never counted here: it would
    /// double-book an attempt that also appears in `total_started`.
    #[must_use]
    pub fn shed_bulkhead(&self) -> u64 {
        self.bulkhead_rejections
    }

    /// Operational shedding: token-bucket rate limit. External spam, not a bug.
    /// Kept as its own column forever — never merged with bulkhead.
    #[must_use]
    pub fn shed_rate(&self) -> u64 {
        self.rate_rejected
    }

    /// Operational shedding: stale-epoch / desync cuts.
    #[must_use]
    pub fn shed_stale(&self) -> u64 {
        self.stale_epochs_rejected
    }

    /// Total admission attempts observed (started + all admission refusals).
    /// NOTE: `preempted` is NOT an attempt — it is a side-event of one
    /// `BulkheadFull` knock (Critical over pure-Background). Adding it
    /// here would double-count; it lives in its own column.
    ///
    /// INVARIANT: `admission_total() == total_started + shed_total()`.
    /// Every refusal kind appears exactly once on the shed side; a
    /// `RateLimited` attempt is counted in `rate_rejected` ONLY (the
    /// token bucket never mirrors into `bulkhead_rejections`).
    #[must_use]
    pub fn admission_total(&self) -> u64 {
        self.total_started
            .saturating_add(self.bulkhead_rejections)
            .saturating_add(self.stale_epochs_rejected)
            .saturating_add(self.breaker_rejections)
            .saturating_add(self.rate_rejected)
            .saturating_add(self.poisoned_rejected)
            .saturating_add(self.memory_rejections)
    }

    /// Operational shedding: cooperative preemptions (own column, never merged).
    /// `Critical` admissions that asked pure-`Background` to yield.
    #[must_use]
    pub fn shed_preempted(&self) -> u64 {
        self.preempted
    }

    /// Admission first-pass shed: capacity, token, stale, breaker,
    /// poisoned-lock and memory-pressure drops at the perimeter.
    ///
    /// `evicted` and `preempted` are NOT here — both are side-events of
    /// an admission that already appears in `total_started`; adding them
    /// would break `admission_total() == total_started + shed_total()`.
    #[must_use]
    pub fn shed_total(&self) -> u64 {
        self.bulkhead_rejections
            .saturating_add(self.stale_epochs_rejected)
            .saturating_add(self.rate_rejected)
            .saturating_add(self.breaker_rejections)
            .saturating_add(self.poisoned_rejected)
            .saturating_add(self.memory_rejections)
    }

    /// Success ratio per-mille (0..1000), float-free telemetry:
    /// `committed * 1000 / total_started`. `1000` when no work started
    /// (empty nodes report healthy, never a division trap).
    #[must_use]
    pub fn success_rate_per_mille(&self) -> u64 {
        if self.total_started == 0 {
            return 1000;
        }
        self.committed.saturating_mul(1000) / self.total_started
    }

    /// Wall depth 0..=255 for console frames (in-flight pressure gauge).
    /// Needs the node ceiling — callers with only a snapshot pass `max`.
    #[must_use]
    pub fn depth_at(&self, max_in_flight: usize) -> u8 {
        let max = max_in_flight.max(1) as u64;
        let pending = self
            .total_started
            .saturating_sub(self.committed)
            .saturating_sub(self.explicit_aborts)
            .saturating_sub(self.implicit_drops);
        (pending.saturating_mul(255) / max).min(255) as u8
    }

    /// Snapshot-local depth gauge: started minus committed, explicit
    /// aborts and implicit drops (the same terms as the live gauge).
    /// The node fills the exact gauge at the call site; this keeps the
    /// frame formatter `Copy`-pure without a second lock.
    #[must_use]
    pub(crate) fn in_flight_depth(&self) -> u8 {
        let pending = self
            .total_started
            .saturating_sub(self.committed)
            .saturating_sub(self.explicit_aborts)
            .saturating_sub(self.implicit_drops);
        pending.min(255) as u8
    }
}

/// What to do when the bulkhead is full.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum OverflowPolicy {
    /// Reject the newcomer immediately (`enter` returns `Err`).
    #[default]
    RejectNew,
    /// Admit the newcomer over capacity: the newest caller gets a slot at
    /// `max + 1`; the oldest parked async waiter is marked and woken so
    /// its re-poll resolves to an honest `QueueFull` (sync admission
    /// overbooks and records `EvictedOldest` on the displaced owner).
    EvictOldest,
}
/// Read-only hook fired on every recorded fault.
///
/// Runs OUTSIDE the node lock (hook list is cloned under the lock, then
/// invoked without holding it) — a hook may call `stats()` re-entrantly.
/// Keep hooks fast and non-panicking; a panicking hook poisons nothing
/// (it runs outside `Drop`), but it will unwind into the reporting path.
/// Receives the per-kind [`FaultPolicy`] in force so one hook can serve
/// a whole dashboard (`policy.metric_tag`, `policy.log_level`, …).
pub type FaultHook = Arc<dyn Fn(&FaultRecord, &SnubberStats, &FaultPolicy) + Send + Sync>;

/// Default policy table, indexed by [`FaultKind::index`].
///
/// Philosophy: routine lag is Debug-quiet, capacity saturation is Warn,
/// any actionable failure triggering rollback is Error, a dead thread is Critical.
/// Developers override per kind with
/// [`SnubberNodeBuilder::policy`].
pub const DEFAULT_POLICIES: [FaultPolicy; FaultKind::COUNT] = [
    // ImplicitDrop — the bug detector: rollback + alert.
    FaultPolicy::arm(
        FaultAction::RollbackAndAlert,
        LogLevel::Error,
        "implicit drop: ?/return/panic path without commit",
        "implicit_drops_total",
    ),
    // Panic — isolate first, let the supervisor handle restarts.
    // TripBreaker stops fault propagation immediately.
    FaultPolicy::arm(
        FaultAction::TripBreaker,
        LogLevel::Critical,
        "thread panic inside transaction",
        "critical_panics_total",
    ),
    // Timeout — watchdog: rollback hung task, record telemetry.
    FaultPolicy::arm(
        FaultAction::RollbackAndAlert,
        LogLevel::Error,
        "watchdog timeout: task hung past heartbeat",
        "watchdog_timeouts_total",
    ),
    // ChannelDisconnected — remote endpoint disconnected: roll back, warn.
    FaultPolicy::arm(
        FaultAction::RollbackAndAlert,
        LogLevel::Warn,
        "channel broke mid-action",
        "channel_breaks_total",
    ),
    // BufferOverflow — backpressure horizon: discard newest, record metric.
    FaultPolicy::arm(
        FaultAction::DiscardSilently,
        LogLevel::Warn,
        "buffer capacity limit reached, backpressure applied",
        "buffer_overflow_total",
    ),
    // StaleEpoch — routine UI lag / reorder: debug only.
    FaultPolicy::arm(
        FaultAction::DiscardSilently,
        LogLevel::Debug,
        "UI lags, packet ignored",
        "stale_packets_dropped",
    ),
    // BulkheadFull — capacity saturation: counted, NEVER trips the
    // breaker (operational shedding is not failure). Parking is the
    // node-level BackpressurePolicy's call, so the default action stays
    // passive; an EXPLICIT `FaultAction::BreakerOpen` overrides it and
    // sheds the caller immediately.
    FaultPolicy::arm(
        FaultAction::DiscardSilently,
        LogLevel::Warn,
        "bulkhead full, newcomer rejected",
        "bulkhead_rejections_total",
    ),
    // EvictedOldest — retained freshest: debug, count.
    FaultPolicy::arm(
        FaultAction::DiscardSilently,
        LogLevel::Debug,
        "evicted oldest, kept freshest",
        "evicted_oldest_total",
    ),
    // BreakerOpen — fast rejection while circuit is open: debug, count.
    FaultPolicy::arm(
        FaultAction::DiscardSilently,
        LogLevel::Debug,
        "breaker open, fail fast",
        "breaker_fast_rejections_total",
    ),
    // PoisonedPayload — parameter validation failed at boundary: error + count.
    FaultPolicy::arm(
        FaultAction::DiscardSilently,
        LogLevel::Error,
        "invalid parameters rejected at boundary",
        "poisoned_payloads_total",
    ),
    // ProcessDied — supervised worker terminated or hung (v0.4 honest kind).
    // Infrastructure catastrophe, not a flaky wire: rollback + loud alert
    // so the supervisor restarts the lineage. Critical, never Debug.
    FaultPolicy::arm(
        FaultAction::RollbackAndAlert,
        LogLevel::Critical,
        "worker process terminated or hung",
        "process_deaths_total",
    ),
    // Preempted — cooperative yield to a Critical admission (Phase 1).
    // Capacity shedding, never catastrophic: background task yielded cooperatively.
    // Counted in its own metric column, does not trip the circuit breaker.
    FaultPolicy::arm(
        FaultAction::DiscardSilently,
        LogLevel::Debug,
        "background slot yielded to critical admission",
        "preemptions_total",
    ),
    // RateLimited — token bucket empty: spam shedding, never capacity.
    // Own kind so a `BulkheadFull` TripBreaker override cannot fire here
    // and hooks/health see the honest event.
    FaultPolicy::arm(
        FaultAction::DiscardSilently,
        LogLevel::Warn,
        "rate limit exceeded, newcomer rejected",
        "rate_limited_total",
    ),
    // RollbackStall — the body RETURNED, only late. Counted, warned,
    // never a breaker failure: the transaction already settled itself.
    // A policy that trips here would isolate a node whose compensation
    // worked, just slowly.
    FaultPolicy::arm(
        FaultAction::DiscardSilently,
        LogLevel::Warn,
        "rollback body overran its budget",
        "rollback_stalls_total",
    ),
];

/// Builder for [`SnubberNode`]. All limits are compile-time-visible
/// constants on the call site; no hidden defaults except the sane ones.
///
/// For a BUILD-TIME capacity proof see [`StaticNode`]: `StaticNode::<8,
/// 32>::build(name)` refuses `0` slots or an undersized queue before a
/// single machine byte is generated. The runtime builder stays lenient
/// on purpose (`max_in_flight(0)` is the "always full" test backdoor).
pub struct SnubberNodeBuilder {
    name: NodeName,
    max_in_flight: usize,
    queue_limit: usize,
    /// The SYNC admission horizon. `None` = follow the queue capacity
    /// (the historical coupling); `Some(n)` = an explicit gauge.
    admission_horizon: Option<usize>,
    overflow: OverflowPolicy,
    trip_after_failures: u32,
    failure_window: u32,
    /// The breaker's own switch: may it trip at all?
    breaker_policy: BreakerPolicy,
    failure_threshold_percent: u8,
    timeout_ms: u64,
    rollback_budget_ms: u64,
    rollback_reentrancy: RollbackReentrancy,
    cpu_budget_ms: u64,
    stall_ceiling_ms: u64,
    task_ttl_ms: u64,
    payload_budget_bytes: usize,
    envelope: ExecutionEnvelope,
    rate_per_sec: u32,
    /// What an UNCOMMITTED slot-ticket exit means on this node.
    ///
    /// Fail-closed by default: an uncommitted ticket exit is a bug, exactly
    /// like a guard's `ImplicitDrop`. A perimeter declares
    /// `ClientSide` to say the opposite: there the exit is the CLIENT
    /// leaving, and it is counted in its own lock-free column.
    benign_exits: BenignExits,
    fallback: Option<Arc<dyn Fn() -> u64 + Send + Sync>>,
    console_cap: usize,
    console: bool,
    console_frame: bool,
    flight_depth: usize,
    hooks: Vec<FaultHook>,
    policies: [FaultPolicy; FaultKind::COUNT],
    backpressure_policy: BackpressurePolicy,
    friction_fn: Option<Arc<dyn Fn(u32, u32) -> u64 + Send + Sync>>,
    pressure_fn: Option<Arc<dyn Fn(Backpressure) + Send + Sync>>,
    passthrough: bool,
    memory_soft_kb: u64,
    memory_hard_kb: u64,
    preempt_policy: PreemptPolicy,
    lease_sink: Option<crate::async_engine::LeaseSender>,
}

// [ANCHOR: BUILDER] — node builder, presets (desktop/embedded/server).
impl SnubberNodeBuilder {
    fn new(name: impl Into<NodeName>) -> Self {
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
    fn lease_required_capacity(&self) -> usize {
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
    fn reserve_lease_capacity(&self) -> usize {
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

/// The shared handshake between ONE parked future and the node.
///
/// Two independent verdicts on ONE identity (`Arc` pointer equality with
/// the node's `ParkedWaiter.state`):
///
/// * `granted` — the node RESERVED a slot for this future. The slot
///   stays counted in `in_flight` until the future redeems it (its
///   admission succeeds) or gives it back (the future is dropped, or its
///   admission is refused). A granted future is a RESERVATION, not a
///   hint: a fresh arrival can no longer barge in front of it.
/// * `evicted` — the node retired this future (the waiter queue
///   overflowed): its next poll resolves to an honest `QueueFull`
///   instead of hanging as a zombie.
pub(crate) struct WaiterState {
    granted: AtomicBool,
    evicted: AtomicBool,
}

impl WaiterState {
    /// A fresh, undecided handshake.
    pub(crate) fn new() -> Self {
        Self {
            granted: AtomicBool::new(false),
            evicted: AtomicBool::new(false),
        }
    }

    /// `true` when the node reserved a slot for this future.
    pub(crate) fn is_granted(&self) -> bool {
        self.granted.load(Ordering::Acquire)
    }

    /// `true` when the node retired this future (queue overflow).
    pub(crate) fn is_evicted(&self) -> bool {
        self.evicted.load(Ordering::Acquire)
    }

    /// The node reserved a slot for this future.
    fn grant(&self) {
        self.granted.store(true, Ordering::Release);
    }

    /// The reservation was consumed (admitted) or returned (dropped).
    fn revoke(&self) {
        self.granted.store(false, Ordering::Release);
    }

    /// The node retired this future.
    fn evict(&self) {
        self.evicted.store(true, Ordering::Release);
    }
}

/// One parked `enter_async` admission: the task's waker plus the future's
/// handshake state. The state gives every parked future a unique identity
/// (`Arc` pointer equality): `EvictOldest` marks it and wakes the task so
/// it re-polls into an honest `QueueFull` error instead of hanging as a
/// zombie, and a dropped future deregisters exactly its own entry.
struct ParkedWaiter {
    waker: core::task::Waker,
    state: Arc<WaiterState>,
}

/// The low half of the admission word: the live slot count.
const SLOT_MASK: u64 = u32::MAX as u64;

/// The breaker code: bits 32..33 of the admission word.
const BREAKER_SHIFT: u32 = 32;
const BREAKER_MASK: u64 = 0b11 << BREAKER_SHIFT;

/// The WAITER COUNT: bits 34..63 of the admission word.
///
/// F44: the count lives in the SAME word as the slot count, so "is
/// somebody waiting?" is answered ATOMICALLY with the release of a
/// slot. Two atomics would leave a window: the settle could read "no
/// waiters", release the slot, and a fresh arrival could take it before
/// the queue was handed over -- a barge in front of a task that had
/// already waited.
const WAITER_SHIFT: u32 = 34;
const WAITER_MASK: u64 = !0u64 << WAITER_SHIFT;
/// The waiter count saturates here: a billion parked waiters is not a
/// real number, and the field must never carry into the slot bits.
const WAITER_MAX: u64 = WAITER_MASK >> WAITER_SHIFT;

/// Breaker position as a wire code (the high half of the admission word).
#[inline]
fn breaker_code(state: BreakerState) -> u32 {
    match state {
        BreakerState::Closed => 0,
        BreakerState::Open => 1,
        BreakerState::HalfOpen => 2,
    }
}

/// Inverse of [`breaker_code`: an unknown code reads as `Closed` (the
/// permissive default — a corrupt word must not weld the node shut).
#[inline]
fn breaker_from_code(code: u32) -> BreakerState {
    match code {
        1 => BreakerState::Open,
        2 => BreakerState::HalfOpen,
        _ => BreakerState::Closed,
    }
}

/// Lock-free admission book: the ONE source of truth for the bulkhead
/// occupancy, the priority histogram and the breaker position.
///
/// WHY ONE ATOMIC WORD (F38): the admission fast path must claim a slot
/// WITHOUT the node mutex — on 64 cores a single `Mutex` is a lock convoy
/// long before the bulkhead itself bites. The slot count and the breaker
/// position share one `AtomicU64`, so the fast path can refuse an open
/// breaker AND claim a slot in the SAME compare-exchange: a breaker that
/// opens between the two steps makes the exchange fail, and the loser
/// re-reads and sees `Open`. Two separate atomics would leave a window
/// where a live admission slips in behind an open breaker.
///
/// WORD LAYOUT: low 32 bits = live slots, bits 32..33 = breaker code,
/// bits 34..63 = the WAITER COUNT (F44). The count is `u32` (four
/// billion live guards is not a real number) and the ceiling is enforced
/// BY the compare-exchange, so the count can never exceed
/// `max_in_flight + 1`. The waiter count rides in the SAME word, so the
/// release of a slot and the question "is somebody waiting?" are ONE
/// atomic step -- see [`AdmissionBook::release_or_transfer`].
///
/// ONE BOOK, THREE OWNERS: the node handle, the ledger and the books
/// inside it share this `Arc`. A SECOND book would be the "1 = 1 + 0 + 0"
/// trap (F1): two counters that must agree and a settle that updates only
/// one of them.
/// The TICKET's own ledger -- four counters, ONE cache line.
///
/// The ticket is a different primitive with a different exit taxonomy
/// (committed / failed / benign), so it keeps its OWN books: the guard's
/// columns describe guard transactions, and mixing the two would make the
/// cold frame's derived depth lie. The OCCUPANCY stays shared -- the ticket
/// claims and releases its slot in the SAME `AdmissionBook` word as the
/// guard, so `in_flight()` is exact for both and the bulkhead cannot lie.
///
/// Its own line on purpose: the ticket's counters move on EVERY ticket
/// admission, and they must not share a cache line with the guard's hot
/// counters (false sharing would tax both).
#[derive(Debug, Default)]
#[repr(align(64))]
struct SlotBook {
    /// Tickets admitted.
    started: AtomicU64,
    /// Tickets that finished successfully.
    committed: AtomicU64,
    /// Tickets that failed (the backend failed, or a fail-closed drop).
    failed: AtomicU64,
    /// Tickets that exited as a client-side exit.
    benign: AtomicU64,
}

impl SlotBook {
    /// One ticket admitted.
    fn admitted(&self) {
        self.started.fetch_add(1, Ordering::Relaxed);
    }

    /// One ticket settled as a success.
    fn committed(&self) {
        self.committed.fetch_add(1, Ordering::Relaxed);
    }

    /// One ticket settled as a failure.
    fn failed(&self) {
        self.failed.fetch_add(1, Ordering::Relaxed);
    }

    /// One ticket settled as a client-side exit.
    fn benign(&self) {
        self.benign.fetch_add(1, Ordering::Relaxed);
    }
}

struct AdmissionBook {
    /// Packed: `slots | (breaker_code << 32)`.
    word: AtomicU64,
    /// The TICKET's own ledger (its own cache line).
    tickets: SlotBook,
    /// Live priority histogram (lane 0 = Background .. 2 = Critical).
    lanes: [AtomicU32; Priority::COUNT],
    /// Guards armed: the conservation column (`total_started`).
    total_started: AtomicU64,
    /// Success settles: the `committed` column.
    ///
    /// F39: it lives HERE, not in the mutex-held stats card, so the
    /// success settle books it WITHOUT the node mutex. One book, one
    /// truth -- a second copy under the mutex would be the F1 trap (two
    /// counters that must agree).
    committed: AtomicU64,
    /// The failure streak (`consecutive_failures`).
    ///
    /// F39: the lock-free success settle RESETS the streak, so the
    /// streak has to be atomic too. A failure and a success racing on
    /// it are ordered by the atomic RMW order -- a total order, not the
    /// mutex's, and the streak is a heuristic either way.
    streak: AtomicU32,
    // The WAITER COUNT is NOT a field of its own: it rides in the packed
    // word (F44), beside the slot count. The QUEUE itself stays
    // mutex-protected: the count is the depth gauge, the deque is the
    // queue.
    /// The cooperative preempt request (Phase 1): set by a `Critical`
    /// admission that found pure-`Background` occupancy, cleared when
    /// a victim settles. A flag, not a book -- the lock-free settle
    /// clears it when the node drains.
    preempt_requested: AtomicBool,
    /// The windowed-batch breaker's window size (immutable). `0` = the
    /// window is DISARMED, and the success settle stays lock-free: an
    /// armed window has to CLOSE a batch under the mutex.
    failure_window: u32,
    /// The breaker's own switch (immutable). `BreakerPolicy::Off` makes
    /// the book REFUSE every opening transition: the switch is enforced
    /// HERE, at the one place the breaker bits are written, so no trigger
    /// can reach the breaker without passing this check.
    breaker_policy: BreakerPolicy,
}

/// Compare-exchange loop over one counter cell.
fn update_cell(cell: &AtomicU32, f: impl Fn(u32) -> Option<u32>) {
    let mut cur = cell.load(Ordering::Acquire);
    loop {
        match f(cur) {
            None => return,
            Some(next) => {
                match cell.compare_exchange_weak(cur, next, Ordering::AcqRel, Ordering::Acquire) {
                    Ok(_) => return,
                    Err(actual) => cur = actual,
                }
            }
        }
    }
}

impl AdmissionBook {
    /// A fresh book: no slots, no guards, breaker Closed.
    fn new(failure_window: u32, breaker_policy: BreakerPolicy) -> Self {
        Self {
            word: AtomicU64::new(breaker_code(BreakerState::Closed) as u64),
            tickets: SlotBook::default(),
            lanes: [AtomicU32::new(0), AtomicU32::new(0), AtomicU32::new(0)],
            total_started: AtomicU64::new(0),
            committed: AtomicU64::new(0),
            streak: AtomicU32::new(0),
            preempt_requested: AtomicBool::new(false),
            failure_window,
            breaker_policy,
        }
    }

    /// Book a SUCCESS settle: the streak reset + the committed column.
    ///
    /// Lock-free by construction (F39): two atomic RMWs, no mutex, no
    /// allocation, no `format!`. The streak reset is a `store`, not an
    /// RMW -- a success wipes the streak, whatever it was.
    ///
    /// F42: the streak reset goes FIRST, before the slot comes back. The
    /// success that freed the slot happened BEFORE any failure that lands
    /// after it, so a late `store(0)` would erase that failure and the
    /// breaker would never trip. The reset is a `Release` store and the
    /// failure is an `AcqRel` RMW, so the two are ordered: a failure
    /// that lands after the reset survives it.
    fn book_commit(&self) {
        self.streak.store(0, Ordering::Release);
        self.committed.fetch_add(1, Ordering::Relaxed);
    }

    /// The committed column (success settles).
    fn committed(&self) -> u64 {
        self.committed.load(Ordering::Relaxed)
    }

    /// The failure streak.
    fn streak(&self) -> u32 {
        self.streak.load(Ordering::Acquire)
    }

    /// Add ONE failure to the streak (saturating -- a streak that wraps
    /// would RESET it, and a reset streak forgets the failures).
    fn streak_add(&self) -> u32 {
        let mut cur = self.streak.load(Ordering::Acquire);
        loop {
            let next = cur.saturating_add(1);
            match self
                .streak
                .compare_exchange_weak(cur, next, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => return next,
                Err(actual) => cur = actual,
            }
        }
    }

    /// Wipe the streak (a success).
    fn streak_reset(&self) {
        self.streak.store(0, Ordering::Release);
    }

    /// Parked async waiters (the depth gauge).
    ///
    /// The count rides in the packed word (F44), so this read is a
    /// snapshot of the same word the slot count lives in.
    fn waiters_pending(&self) -> usize {
        ((self.word.load(Ordering::Acquire) & WAITER_MASK) >> WAITER_SHIFT) as usize
    }

    /// Announce a park intent.
    ///
    /// F39 HANDSHAKE: the settle RELEASES the slot and only THEN reads
    /// the depth, so the announce and the settle's read must be mutually
    /// visible. Otherwise a waiter can read "full", the settle can read
    /// "no waiters", and the waiter parks with a free slot -- a LOST
    /// WAKEUP. The SeqCst RMW plus the fence give the pair the store-load
    /// ordering the argument needs: either the waiter sees the release,
    /// or the settle sees the announce.
    fn park_announce(&self) {
        // ONE compare-exchange on the packed word: the announce and the
        // slot count share a word, so the settle release and this
        // announce are TOTALLY ORDERED (F44). The settle either sees
        // this waiter and transfers the slot, or this waiter sees the
        // released slot and admits ITSELF. One of the two always
        // happens -- no lost wakeup.
        self.update_word(|w| {
            let waiters = (w & WAITER_MASK) >> WAITER_SHIFT;
            if waiters >= WAITER_MAX {
                // Saturated: the depth stops here (a billion parked
                // waiters is not a real number) and the announce stays
                // visible.
                return None;
            }
            Some((w & !WAITER_MASK) | ((waiters + 1) << WAITER_SHIFT))
        });
        core::sync::atomic::fence(Ordering::SeqCst);
    }

    /// Withdraw an announced intent (the waiter admitted itself).
    fn park_withdraw(&self) {
        self.waiter_left();
    }

    /// A waiter left the queue (granted, evicted or cancelled).
    fn waiter_left(&self) {
        // A CAS loop on the packed word, not `fetch_sub`: a wrapped
        // counter would read as "billions of waiters" and every settle
        // would take the mutex. The exchange touches the waiter bits
        // ONLY -- the slot count is never disturbed (F44).
        self.update_word(|w| {
            let waiters = (w & WAITER_MASK) >> WAITER_SHIFT;
            if waiters == 0 {
                return None;
            }
            Some((w & !WAITER_MASK) | ((waiters - 1) << WAITER_SHIFT))
        });
    }

    /// The cooperative preempt request (Phase 1).
    fn preempt_requested(&self) -> bool {
        self.preempt_requested.load(Ordering::Acquire)
    }

    /// Arm / clear the cooperative preempt request.
    fn set_preempt_requested(&self, value: bool) {
        self.preempt_requested.store(value, Ordering::Release);
    }

    /// The windowed-batch breaker's window size (`0` = disarmed).
    fn failure_window(&self) -> u32 {
        self.failure_window
    }

    /// The breaker position, read lock-free.
    fn breaker(&self) -> BreakerState {
        breaker_from_code(
            ((self.word.load(Ordering::Acquire) & BREAKER_MASK) >> BREAKER_SHIFT) as u32,
        )
    }

    /// Publish a breaker transition, preserving the live slot count.
    ///
    /// The compare-exchange retries while the fast path claims slots: the
    /// count bits are re-read on every attempt, so a transition never
    /// erases an admission and never resurrects a released one.
    ///
    /// `BreakerPolicy::Off` REFUSES every opening transition: the word
    /// stays Closed and the caller learns the refusal (`false`), so a
    /// trigger cannot book a trip it did not make. Closing is always
    /// allowed -- a breaker that cannot open has nothing to close.
    fn set_breaker(&self, state: BreakerState) -> bool {
        if self.breaker_policy == BreakerPolicy::Off && state != BreakerState::Closed {
            return false;
        }
        let code = breaker_code(state) as u64;
        self.update_word(|w| {
            // REPLACE the breaker bits, KEEP the slot count. An OR would
            // blend the old position with the new one (`Open | HalfOpen`
            // reads back as `Closed`) and a cleared count would erase
            // live admissions.
            let next = (w & !BREAKER_MASK) | (code << BREAKER_SHIFT);
            if next == w {
                None
            } else {
                Some(next)
            }
        });
        true
    }

    /// Compare-exchange loop over the packed word.
    ///
    /// The closure sees the CURRENT word and returns the next one, or
    /// `None` to leave it alone. A failed exchange (the fast path claimed
    /// a slot meanwhile) re-reads and retries: the count bits are never
    /// lost, because every attempt recomputes them from the fresh value.
    fn update_word(&self, f: impl Fn(u64) -> Option<u64>) {
        let mut cur = self.word.load(Ordering::Acquire);
        loop {
            match f(cur) {
                None => return,
                Some(next) => match self.word.compare_exchange_weak(
                    cur,
                    next,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                ) {
                    Ok(_) => return,
                    Err(actual) => cur = actual,
                },
            }
        }
    }

    /// Live slots: armed guards PLUS outstanding reservations.
    fn in_flight(&self) -> usize {
        (self.word.load(Ordering::Acquire) & SLOT_MASK) as usize
    }

    /// The live priority histogram.
    fn lanes(&self) -> [usize; Priority::COUNT] {
        [
            self.lanes[0].load(Ordering::Relaxed) as usize,
            self.lanes[1].load(Ordering::Relaxed) as usize,
            self.lanes[2].load(Ordering::Relaxed) as usize,
        ]
    }

    /// Guards armed: the conservation column.
    fn total_started(&self) -> u64 {
        self.total_started.load(Ordering::Relaxed)
    }

    /// Claim ONE slot, atomically, without the node mutex.
    ///
    /// The exchange refuses an open or half-open breaker IN THE SAME STEP
    /// that claims the slot: an admission can never slip in behind a
    /// breaker that opened a moment ago.
    ///
    /// `ceiling` is the largest live count allowed. Returns `false` when
    /// the breaker is not Closed or the bulkhead is full — the caller then
    /// owns the verdict (the locked path books the refusal).
    fn try_claim(&self, ceiling: usize, lane: usize) -> bool {
        let ceiling = ceiling.min(u32::MAX as usize);
        let mut cur = self.word.load(Ordering::Acquire);
        loop {
            if breaker_from_code(((cur & BREAKER_MASK) >> BREAKER_SHIFT) as u32)
                != BreakerState::Closed
            {
                return false;
            }
            let slots = (cur & SLOT_MASK) as usize;
            if slots >= ceiling {
                return false;
            }
            // `slots < ceiling <= u32::MAX`, so the increment cannot carry
            // into the breaker bits -- and the waiter count is NOT touched
            // (F44): the fast path never reads the queue, the bulkhead
            // ceiling alone decides.
            let next = (cur & !SLOT_MASK) | (slots as u64 + 1);
            match self
                .word
                .compare_exchange_weak(cur, next, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => {
                    self.commit(lane);
                    return true;
                }
                Err(actual) => cur = actual,
            }
        }
    }

    /// Reserve ONE slot without touching the breaker.
    ///
    /// The locked path uses it: the breaker was checked under the lock
    /// already, and a reservation that is later abandoned (a stale wire
    /// epoch) is handed back with [`Self::undo_reserve`].
    fn reserve(&self, ceiling: usize) -> bool {
        let ceiling = ceiling.min(u32::MAX as usize);
        let mut cur = self.word.load(Ordering::Acquire);
        loop {
            let slots = (cur & SLOT_MASK) as usize;
            if slots >= ceiling {
                return false;
            }
            let next = (cur & !SLOT_MASK) | (slots as u64 + 1);
            match self
                .word
                .compare_exchange_weak(cur, next, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => return true,
                Err(actual) => cur = actual,
            }
        }
    }

    /// Book a reserved slot as a live admission.
    ///
    /// Called AFTER the slot is reserved: the aggregate already moved, so
    /// the histogram can never exceed it.
    fn commit(&self, lane: usize) {
        let lane = lane.min(Priority::MAX_INDEX);
        self.lanes[lane].fetch_add(1, Ordering::Relaxed);
        self.total_started.fetch_add(1, Ordering::Relaxed);
    }

    /// Book a reserved slot as a live TICKET admission.
    ///
    /// The twin of [`Self::commit`]: the lane histogram moves the same way
    /// (the ticket occupies a slot in that lane), but the STARTED column is
    /// the ticket's own -- the guard's `total_started` describes guard
    /// transactions and must not grow by a ticket.
    fn commit_ticket(&self, lane: usize) {
        let lane = lane.min(Priority::MAX_INDEX);
        self.lanes[lane].fetch_add(1, Ordering::Relaxed);
        self.tickets.admitted();
    }

    /// Claim ONE slot for a TICKET, atomically, without the node mutex.
    ///
    /// The twin of [`Self::try_claim`]: the SAME compare-exchange refuses an
    /// open breaker and claims the slot in one step, so an admission can
    /// never slip in behind a breaker that opened a moment ago.
    fn try_claim_slot(&self, ceiling: usize, lane: usize) -> bool {
        let ceiling = ceiling.min(u32::MAX as usize);
        let mut cur = self.word.load(Ordering::Acquire);
        loop {
            if breaker_from_code(((cur & BREAKER_MASK) >> BREAKER_SHIFT) as u32)
                != BreakerState::Closed
            {
                return false;
            }
            let slots = (cur & SLOT_MASK) as usize;
            if slots >= ceiling {
                return false;
            }
            let next = (cur & !SLOT_MASK) | (slots as u64 + 1);
            match self
                .word
                .compare_exchange_weak(cur, next, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => {
                    self.commit_ticket(lane);
                    return true;
                }
                Err(actual) => cur = actual,
            }
        }
    }

    /// Reset the failure streak (a success wipes it, whatever it was).
    ///
    /// The same store the guard's success settle uses; the ticket's success
    /// resets the streak WITHOUT moving the guard's committed column (the
    /// ticket keeps its own ledger).
    fn reset_streak(&self) {
        self.streak.store(0, Ordering::Release);
    }

    /// Give a reservation back: the slot never became an admission.
    fn undo_reserve(&self) {
        self.release_count();
    }

    /// Release ONE live slot, or TRANSFER it to the queue (F44).
    ///
    /// ONE compare-exchange decides both, because the waiter count rides
    /// in the SAME word as the slot count: "is somebody waiting?" is
    /// answered ATOMICALLY with the release.
    ///
    /// * a waiter is queued -> the slot is TRANSFERRED: the count does NOT
    ///   drop, the waiter inherits it, and the bulkhead stays FULL for
    ///   the whole hand-off. A fresh arrival therefore cannot take the
    ///   freed slot in the window between the release and the hand-off --
    ///   the FIFO law holds;
    /// * nobody is queued -> the slot is RELEASED as usual.
    ///
    /// ORDER: the histogram moves FIRST, then the aggregate — so the
    /// histogram can never exceed the aggregate at any instant (the
    /// `hard_clamp_slots` law, kept BY CONSTRUCTION instead of by repair).
    /// The release fence between the two keeps that order visible to a
    /// reader that samples both counters.
    ///
    /// THE HANDSHAKE: the announce of a waiter and this exchange are
    /// RMWs on the same word, so they are totally ordered. If the
    /// announce came first, this sees the waiter and transfers the slot;
    /// if this came first, the announce read the word AFTER this
    /// exchange, so the waiter sees the released slot and admits ITSELF.
    /// One of the two always happens -- no lost wakeup, and no barge.
    ///
    /// Returns `true` when the slot was TRANSFERRED: the caller MUST hand
    /// it over to the queue. `false` when it was released.
    fn release_or_transfer(&self, lane: usize) -> bool {
        let lane = lane.min(Priority::MAX_INDEX);
        self.lanes[lane].fetch_sub(1, Ordering::Relaxed);
        core::sync::atomic::fence(Ordering::Release);
        let mut cur = self.word.load(Ordering::Acquire);
        loop {
            let slots = (cur & SLOT_MASK) as usize;
            if slots == 0 {
                // Nothing to release: the aggregate cannot go below zero.
                return false;
            }
            let waiters = (cur & WAITER_MASK) >> WAITER_SHIFT;
            if waiters > 0 {
                // TRANSFER: the slot stays counted. The waiter inherits
                // it, and the count never dips -- nobody can barge.
                return true;
            }
            let next = (cur & !SLOT_MASK) | (slots as u64 - 1);
            match self
                .word
                .compare_exchange_weak(cur, next, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => return false,
                Err(actual) => cur = actual,
            }
        }
    }

    /// Drop the aggregate by one (no histogram, no gauge).
    fn release_count(&self) {
        self.update_word(|w| {
            let slots = w & SLOT_MASK;
            if slots == 0 {
                None
            } else {
                Some((w & !SLOT_MASK) | (slots - 1))
            }
        });
    }

    /// Hard slot invariant: the live count never exceeds the ceiling and
    /// the histogram never exceeds the aggregate.
    ///
    /// REPAIR, NOT GATE: the claim path enforces the ceiling BY
    /// construction (the compare-exchange refuses a full book), so this
    /// only runs on the poison-recovery path, where a torn state is
    /// repaired instead of being trusted.
    fn clamp(&self, slot_ceiling: usize) {
        let slot_ceiling = slot_ceiling.min(u32::MAX as usize);
        self.update_word(|w| {
            let slots = (w & SLOT_MASK) as usize;
            if slots > slot_ceiling {
                Some((w & !SLOT_MASK) | slot_ceiling as u64)
            } else {
                None
            }
        });
        // The histogram: cap each lane at the remaining budget, in lane
        // order — the same order the old clamp used.
        let aggregate = (self.word.load(Ordering::Acquire) & SLOT_MASK) as usize;
        let mut budget = aggregate;
        for cell in self.lanes.iter() {
            let keep = (cell.load(Ordering::Relaxed) as usize).min(budget);
            budget -= keep;
            update_cell(cell, |v| {
                if v as usize > keep {
                    Some(keep as u32)
                } else {
                    None
                }
            });
        }
    }
}

/// The park handshake (F39).
///
/// It owns the ANNOUNCED intent: the drop withdraws it, unless the waiter
/// really parks -- then the announce IS the queued depth and the guard
/// disarms. The announcement happens BEFORE the waiter re-reads the
/// occupancy, because the settle releases the slot outside the lock: the
/// settle must see an announced waiter (and hand the slot over) or the
/// waiter must see the released slot (and admit itself). One of the two
/// has to happen, or a parked waiter waits for a wake that never comes.
struct ParkAnnounce {
    book: Arc<AdmissionBook>,
    armed: bool,
}

impl ParkAnnounce {
    /// Announce the intent to park: the depth gauge moves BEFORE the
    /// occupancy re-read, with the fence the handshake needs.
    fn arm(book: Arc<AdmissionBook>) -> Self {
        book.park_announce();
        Self { book, armed: true }
    }

    /// The waiter parked: the announce is now the queued depth.
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for ParkAnnounce {
    fn drop(&mut self) {
        if self.armed {
            self.book.park_withdraw();
        }
    }
}

struct NodeInner {
    name: NodeName,
    max_in_flight: usize,
    queue_limit: usize,
    /// The SYNC admission horizon (the backpressure gauge). `0` =
    /// disabled. Its own field: the async waiter-queue ceiling and the
    /// sync gauge are different laws and never share a number by
    /// accident.
    admission_horizon: usize,
    overflow: OverflowPolicy,
    trip_after_failures: u32,
    failure_window: u32,
    failure_threshold_percent: u8,
    timeout_ms: u64,
    cpu_budget_ms: u64,
    stall_ceiling_ms: u64,
    task_ttl_ms: u64,
    payload_budget_bytes: usize,
    /// Declared corridor judged by `commit_enveloped` (`off` by default).
    envelope: ExecutionEnvelope,
    /// External memory limits + last sample (KiB). Written only by
    /// `note_memory_kb`, read cold (stats/snapshot) and flipped into
    /// `memory_pressure` so admission never touches the sampler.
    memory: MemoryWatch,
    /// Lock-free mirror of `memory.verdict().is_pressured()`. Shared with
    /// the node handle: admission reads it BEFORE taking this mutex.
    memory_pressure: Arc<AtomicBool>,
    rate_per_sec: u32,
    rate_tokens: f64,
    rate_last_ms: u64,
    fallback: Option<Arc<dyn Fn() -> u64 + Send + Sync>>,
    console_cap: usize,
    console: bool,
    console_frame: bool,
    flight_depth: usize,
    /// Last-N fault codes (Copy only). Preallocated at build, evicts
    /// oldest at cap — no realloc on the hot path, ZERO-PANIC push.
    flight: VecDeque<FlightSlot>,
    // Shared hook list: cloned as `Arc` under the lock (atomic refcount
    // bump only — ZERO-PANIC, no allocation). Immutable after `build()`.
    hooks: Arc<Vec<FaultHook>>,
    policies: [FaultPolicy; FaultKind::COUNT],
    backpressure_policy: BackpressurePolicy,
    // Immutable after `build()`: cloned as `Arc` under the lock (one
    // atomic increment), invoked OUTSIDE it — foreign code never runs
    // under the node mutex.
    friction_fn: Option<Arc<dyn Fn(u32, u32) -> u64 + Send + Sync>>,
    pressure_fn: Option<Arc<dyn Fn(Backpressure) + Send + Sync>>,
    gate: EpochGate,
    waiters: VecDeque<ParkedWaiter>,
    /// The lock-free admission book: live slots, priority histogram,
    /// breaker position and the armed-guard counter. THE single source of
    /// truth for the occupancy — the mutex keeps NO second copy (a second
    /// book is the "1 = 1 + 0 + 0" trap: two counters that must agree and
    /// a settle that updates only one of them).
    admission: Arc<AdmissionBook>,
    /// Who counts as a victim when a senior admission knocks. Immutable
    /// after `build()`; `BackgroundOnly` keeps the Phase 1 law.
    preempt_policy: PreemptPolicy,
    /// The cooperative preempt request (Phase 1) and the failure streak
    /// live in the LOCK-FREE book (F39), not here: the success settle
    /// resets the streak and clears the request without the mutex. The
    /// node never forces — victims observe the request via their own
    /// `TaskConduit` (`Directive::Preempted`) and yield themselves (R5).
    window_outcomes: u64,
    window_failures: u64,
    /// The breaker position lives in the admission book (the high half of
    /// the packed word), NOT here: the lock-free fast path must read it
    /// in the same compare-exchange that claims a slot, so a breaker that
    /// opens mid-flight can never be overtaken by an admission.
    half_open_probe: bool,
    console_used: usize,
    /// Set by `RollbackAndAlert`: notification latch polled by the UI layer.
    alert_pending: bool,
    timeouts_fired: u64,
    deadlock_suspected: u64,
    pulse_stalls: u64,
    max_pulse_lag_ms: u64,
    stats: SnubberStats,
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
fn hard_clamp_slots(inner: &mut NodeInner) {
    let slot_ceiling = inner.max_in_flight.saturating_add(1);
    inner.admission.clamp(slot_ceiling);
}

/// Monotonic millisecond clock (`std` backend for [`MonotonicMs`](crate::MonotonicMs)).
///
/// Boot-relative `Instant`: never jumps on NTP sync, DST change, or
/// manual edits — unlike `SystemTime`. Zero-size, `Copy`; safe to hold
/// in every guard checkpoint. Origin = first call (process boot tick).
#[cfg(feature = "std")]
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemClock;

#[cfg(feature = "std")]
impl crate::MonotonicMs for SystemClock {
    #[inline]
    fn now_ms(self) -> u64 {
        use std::time::Instant;
        static ONCE: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
        let boot = *ONCE.get_or_init(Instant::now);
        boot.elapsed().as_millis() as u64
    }
}

/// Process clock: `std` wall/monotonic source for node + supervisor.
///
/// Thin wrapper over [`SystemClock`]; kept as a free function so the
/// hot paths (`enter`, drain, `check_timeout`) pay one call, not a
/// trait-object dispatch. Firmware passes its own tick explicitly.
#[cfg(feature = "std")]
pub(crate) fn now_ms() -> u64 {
    crate::MonotonicMs::now_ms(SystemClock)
}

/// Entry rejection reason (returned by `enter` without arming a guard).
#[must_use = "an EnterError indicates why admission was rejected (BreakerOpen/BulkheadFull/StaleEpoch/...) — match or map it, never drop it"]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum EnterError {
    /// Breaker OPEN and this call is not the half-open probe.
    BreakerOpen,
    /// Bulkhead full under `RejectNew`.
    BulkheadFull,
    /// Token bucket empty: over `rate_per_sec`. Counted in `rate_rejected`
    /// (own column) and reported as [`FaultKind::RateLimited`] — never as
    /// `BulkheadFull`.
    RateLimited,
    /// Stale epoch (replay / reorder).
    StaleEpoch,
    /// Invariant predicate rejected the input (`PoisonedPayload` policy
    /// fired, hardware untouched). Carries the predicate's static reason.
    InvariantBreach(&'static str),
    /// Task TTL expired while waiting in the queue before admission.
    QueueTtlExpired,
    /// Wait queue at capacity under `RejectNew`.
    QueueFull,
    /// Inbound payload exceeds the configured payload budget.
    PayloadBudgetExceeded(usize),
    /// External memory sample is at/above the soft limit: the node is
    /// draining. Refused BEFORE any lock; counted in `memory_rejections`.
    /// Retry after 1 s — never counted as a failure streak.
    MemoryPressure,
    /// Admission attempted on the same thread that is inside this node's
    /// rollback body, while the node's
    /// [`RollbackReentrancy`] policy is `Refuse`. Refused BEFORE any lock;
    /// counted in [`RollbackPhase::reentries`]. Never produced by the
    /// default `Allow` policy, and never produced on `no_std` (no thread
    /// identity).
    RollbackReentrant,
}

impl core::fmt::Display for EnterError {
    /// The reason in one line, so an admission refusal can be logged, mapped
    /// into an application error or returned from a \`?\` without a manual
    /// match at every call site.
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match *self {
            Self::BreakerOpen => f.write_str("the breaker is open"),
            Self::BulkheadFull => f.write_str("the bulkhead is full"),
            Self::RateLimited => f.write_str("the rate limiter refused the admission"),
            Self::StaleEpoch => f.write_str("the epoch is stale"),
            Self::InvariantBreach(reason) => write!(f, "the invariant was breached: {reason}"),
            Self::QueueTtlExpired => f.write_str("the task TTL expired in the queue"),
            Self::QueueFull => f.write_str("the wait queue is full"),
            Self::PayloadBudgetExceeded(budget) => {
                write!(f, "the payload exceeds the budget of {budget} bytes")
            }
            Self::MemoryPressure => f.write_str("the node is draining: memory pressure"),
            Self::RollbackReentrant => {
                f.write_str("the admission came from inside this node's own rollback body")
            }
        }
    }
}

/// The refusal is an ERROR: \`?\` carries it out of a fallible function and
/// an application error type can wrap it.
impl std::error::Error for EnterError {}

impl EnterError {
    /// Backpressure readings associated with this admission rejection.
    ///
    /// `Some` for `BulkheadFull / RateLimited / BreakerOpen` (capacity saturation);
    /// `None` for `StaleEpoch / InvariantBreach / QueueTtlExpired /
    /// PayloadBudgetExceeded / MemoryPressure` (memory pressure has no
    /// `FaultKind`; its advisory wait is fixed at 1 s) and for
    /// `RollbackReentrant` (a retry from inside the same rollback body
    /// would repeat the mistake — nothing to pace).
    #[must_use]
    pub fn backpressure(&self) -> Option<Backpressure> {
        match *self {
            // Depth unknown without the node counters: report a sane
            // midpoint hint. The node fills exact depth at the call site
            // (see enter_inner) — this path is for callers who only have
            // the error value (logs, forwarded errors, tests).
            Self::BulkheadFull | Self::QueueFull => {
                Some(Backpressure::new(10, 128, FaultKind::BulkheadFull))
            }
            Self::RateLimited => Some(Backpressure::new(10, 128, FaultKind::RateLimited)),
            Self::BreakerOpen => Some(Backpressure::new(50, 255, FaultKind::BreakerOpen)),
            Self::StaleEpoch
            | Self::InvariantBreach(_)
            | Self::QueueTtlExpired
            | Self::PayloadBudgetExceeded(_)
            | Self::MemoryPressure
            | Self::RollbackReentrant => None,
        }
    }

    /// Advised wait before retry, ms. `0` = no pressure, retry immediately.
    /// [`MemoryPressure`](Self::MemoryPressure) advises 1 s: the sampler
    /// runs once per second, so a faster retry only burns CPU.
    #[inline]
    #[must_use]
    pub fn retry_after_ms(&self) -> u64 {
        match self {
            Self::MemoryPressure => 1000,
            _ => self.backpressure().map_or(0, |b| b.retry_after_ms),
        }
    }
}

/// Which epoch space an admission's coordinates live in.
///
/// The [`EpochGate`](crate::EpochGate) is the WIRE's gate: it cuts late or
/// replayed packets that carry the producer's own epoch, in the producer's
/// own sequence. A crate-MINTED ticket is not a packet -- it is fresh by
/// construction -- and putting it in the wire's epoch space made TWO
/// producers share ONE counter.
///
/// Before this split the minted ticket went through the gate, so a thread
/// that minted 100 and lost the race to a thread that minted 101 was
/// refused with [`EnterError::StaleEpoch`] for a transaction that was born
/// fresh: a live HTTP request silently discarded (the app maps the refusal
/// to `Ignore` and answers 200 OK).
///
/// The minted ticket keeps its job -- a unique, monotonic coordinate for
/// the flight tape and the fault records -- and stops pretending to be a
/// wire epoch.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum CoordSpace {
    /// The caller's coordinates: the wire's epoch space. The gate polices
    /// them (replay / reorder).
    Caller,
    /// Crate-minted coordinates: fresh by construction, so the gate is
    /// skipped entirely.
    Minted,
}

/// Unified error type for scoped transactions under a [`SnubberNode`].
///
/// Distinguishes between admission rejections at the perimeter boundary (where protected
/// resources are never touched and no rollback is needed) and domain failures inside the
/// protected work unit (where RAII rollback has already been executed).
#[must_use = "a SnubberError names the failure origin (Admission = admission rejected, Work = rollback already ran) — match it, never drop it"]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum SnubberError<E> {
    /// Node rejected admission at the perimeter gate (breaker open, bulkhead full, rate limit, invariant breach).
    /// Protected resource was never touched; no rollback executed.
    Admission(EnterError),
    /// Protected work unit returned an error `Err(E)`.
    /// Rollback was executed via RAII before returning.
    Work(E),
    /// The work failed AND the in-place compensation failed.
    ///
    /// The transaction is dead twice over: the work returned `Err(work)`
    /// and the compensation that was supposed to undo it returned
    /// `Err(error)`. Both are kept: the caller must know that the
    /// compensation did NOT happen -- a silent half-compensation is the
    /// one failure this crate refuses to hide behind a single error.
    CompensationFailed {
        /// The error the protected work returned.
        work: E,
        /// The error the in-place compensation returned.
        error: E,
    },
}

impl<E: core::fmt::Display> core::fmt::Display for SnubberError<E> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Admission(err) => write!(f, "protection admission refusal: {err:?}"),
            Self::Work(err) => write!(f, "protected work failed: {err}"),
            Self::CompensationFailed { work, error } => write!(
                f,
                "protected work failed ({work}) AND its compensation failed ({error})"
            ),
        }
    }
}

impl<E: std::error::Error + 'static> std::error::Error for SnubberError<E> {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Admission(_) => None,
            Self::Work(err) => Some(err),
            Self::CompensationFailed { error, .. } => Some(error),
        }
    }
}

impl<E> From<EnterError> for SnubberError<E> {
    #[inline]
    fn from(err: EnterError) -> Self {
        Self::Admission(err)
    }
}

/// Compile-time legal edge for [`SnubberNode::transition_checked`].
///
/// Declare one rib per allowed move in YOUR automaton:
///
/// ```rust,no_run
/// use snubber::LegalMove;
/// struct Idle; struct Running; struct Terminated;
/// impl LegalMove<Running> for Idle {
///     fn convert(_from: Self) -> Running { Running }
/// }
/// // `impl LegalMove<Running> for Terminated` MISSING: that move
/// // fails with E0277 before a single machine byte is generated.
/// ```
///
/// The rib carries BOTH the permission and the conversion: `convert`
/// consumes the old state and builds the next one. No layout guessing,
/// no `unsafe`, no second trait — one impl per edge, reading in the
/// same direction as the rib (`Idle -> Running`).
pub trait LegalMove<Next> {
    /// Consume the old state, construct the next one.
    fn convert(from: Self) -> Next;
}

/// Spawned guarded worker: thread join handle and controller task handle.
/// `JoinHandle` yields `Err(Admission(..))` when the admission layer rejected the call
/// (bulkhead/breaker) — join and inspect the error.
#[cfg(feature = "alloc")]
pub type SpawnedGuard<S, D = ()> = (
    std::thread::JoinHandle<Result<(), SnubberError<()>>>,
    crate::TaskHandle<S, D>,
);

/// Scope seal: an opt-in `!Send + !Sync` context token.
///
/// Zero-size (`PhantomData` only — zero runtime cost), where
/// `*const ()` ensures `!Send` and `&'a ()` ensures `!Sync`.
/// [`SnubberNode::scoped_sealed`] hands `&ScopeToken` to the work closure;
/// any attempt to `move` it into `thread::spawn` fails at compile time.
/// `scoped`/`scoped_checked`/`transition` remain untouched for API compatibility;
/// use `scoped_sealed` when cross-thread leakage prevention is needed.
pub struct ScopeToken<'a> {
    _marker: core::marker::PhantomData<(*const (), &'a ())>,
}

impl<'a> ScopeToken<'a> {
    #[inline]
    fn new() -> Self {
        Self {
            _marker: core::marker::PhantomData,
        }
    }
}

/// Compile-time seal check: `*const ()` is `!Send + !Sync`, so any
/// closure that captures `&ScopeToken` (or the token itself) becomes
/// `!Send` and `thread::spawn` rejects it. Negative auto-trait impls
/// (`impl !Send`) are unstable — the proof is verified by the `compile_fail`
/// doctest on [`SnubberNode::scoped_sealed`]: leaking `ctx` into a
/// detached thread fails with ``*const ()` cannot be sent between
/// threads safely``.
const _: () = {
    assert!(
        core::mem::size_of::<ScopeToken<'static>>() == 0,
        "CRITICAL: ScopeToken must stay a zero-size seal (PhantomData only)"
    );
};

/// Compile-time capacity validation wrapper for bounded concurrency.
///
/// Thin wrapper over the runtime builder: `IN_FLIGHT` slots, `QUEUE`
/// horizon. Checked at construction in `build()`:
/// `IN_FLIGHT > 0` and `QUEUE >= IN_FLIGHT`.
///
/// ```rust
/// use snubber::StaticNode;
/// let node = StaticNode::<4, 16>::build("firm");
/// assert!(node.bulkhead_has_room());
/// ```
///
/// Compile-time capacity violations are rejected at compile time:
/// ```compile_fail
/// use snubber::StaticNode;
/// // IN_FLIGHT = 0 fails compilation via const evaluation:
/// let _node = StaticNode::<0, 16>::build("zero_inflight");
/// ```
///
/// ```compile_fail
/// use snubber::StaticNode;
/// // QUEUE < IN_FLIGHT fails compilation via const evaluation:
/// let _node = StaticNode::<10, 5>::build("queue_smaller_than_inflight");
/// ```
pub struct StaticNode<const IN_FLIGHT: usize, const QUEUE: usize>;

impl<const IN_FLIGHT: usize, const QUEUE: usize> StaticNode<IN_FLIGHT, QUEUE> {
    const _CAPACITY_ASSERT: () = {
        assert!(IN_FLIGHT > 0, "StaticNode: IN_FLIGHT cannot be zero");
        assert!(
            IN_FLIGHT <= 65536,
            "StaticNode: IN_FLIGHT exceeded hard ceiling (65536)"
        );
        assert!(
            QUEUE >= IN_FLIGHT,
            "StaticNode: QUEUE must hold at least IN_FLIGHT"
        );
        assert!(
            QUEUE <= 1_048_576,
            "StaticNode: QUEUE exceeded hard ceiling (1048576)"
        );
    };

    /// Build the node, validating capacities at compile-time FIRST (before any arming).
    pub fn build(name: impl Into<NodeName>) -> SnubberNode {
        let () = Self::_CAPACITY_ASSERT;
        SnubberNode::builder(name)
            .max_in_flight(IN_FLIGHT)
            .queue_limit(QUEUE)
            .build()
    }
}

/// Live view of the rollback phase, read WITHOUT the node lock.
///
/// A rollback body armed by this node runs outside the ledger lock
/// (Invariant 6, open-call), so a supervisor, watchdog tick or `main`
/// loop can ask this question while the body is parked — including a body
/// that will never return. The bulkhead slot stays held until the body
/// returns, so `active == true` names the transaction behind refused
/// admissions (`BulkheadFull` while `in_flight` may already read 0).
///
/// The view is PER BODY, not per node: `epoch`, `task_id` and
/// `elapsed_ms` all belong to the OLDEST live body, so an observer can
/// never read one body's age next to another body's identity. With
/// `max_in_flight > 1` several bodies run at once, and each one owns its
/// own identity and its own clock stamp.
///
/// Honest limits: standalone guards built by hand (`SnubberGuard::new`,
/// `ErasedGuard::new`) carry no node handle and are therefore invisible
/// here; so is a body that re-takes a FOREIGN mutex the caller's `work()`
/// still holds — it shows as `active` forever, which is the point: the
/// clock keeps running, nothing clears it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct RollbackPhase {
    /// A rollback body is running right now.
    pub active: bool,
    /// Epoch of the OLDEST live body (`0` = no body is running).
    pub epoch: u64,
    /// Task id of the OLDEST live body (`0` = no body is running).
    pub task_id: u64,
    /// Age of the OLDEST live body, ms (`0` while no body runs).
    ///
    /// Always `0` while no budget is armed: the clock stamp is off by
    /// default (mirror of `needs_stamp`), so an abort costs one atomic
    /// counter and no OS clock read.
    ///
    /// The age and the identity belong to the SAME body: a body that
    /// settles releases its slot, so the next body starts from zero
    /// instead of inheriting a dead body's age (which would be a false
    /// `RollbackStall`), and a body that hangs keeps its own age while
    /// younger bodies come and go around it.
    pub elapsed_ms: u64,
    /// Armed budget, ms (`0` = disabled).
    pub budget_ms: u64,
    /// Worst completed body, ms (`0` until a budget arms the clock).
    pub max_ms: u64,
    /// Bodies that overran `budget_ms` (own column, never merged).
    pub stalls: u64,
    /// In-place ASYNC compensations that were INTERRUPTED (the scope
    /// was cancelled while the compensation was in flight).
    ///
    /// The transaction may be HALF-COMPENSATED: whatever the interrupted
    /// compensation had already applied stays applied. The flag rides
    /// the lease event, so the reaper knows; this counter is the node's
    /// own view of the same fact.
    pub interrupted: u64,
    /// Bodies that ran WITHOUT a registry slot — the node's registry was
    /// full (see [`ROLLBACK_BODY_SLOTS_MAX`]).
    ///
    /// The registry is sized for `max_in_flight + 4` bodies, so EVERY
    /// body the bulkhead can hold is named: this counter stays `0` for
    /// every node whose concurrency fits (up to `max_in_flight = 1020`).
    ///
    /// A body counted here is running and counted in `active`, but the
    /// view cannot name it: while this counter is non-zero the phase may
    /// UNDER-report (a stall of an unnamed body can be missed). It never
    /// over-reports — an age always belongs to the body it names.
    pub untracked: u64,
    /// Admission attempts that arrived on the very thread running a
    /// rollback body of this node (all-time, not "right now").
    ///
    /// Counted BEFORE the pipeline: under the default
    /// [`RollbackReentrancy::Allow`] the attempt still competes for a slot
    /// (and is then counted by the usual perimeter columns too), under
    /// `Refuse` it is refused as [`EnterError::RollbackReentrant`] and
    /// never reaches the perimeter — so this is the ONLY bucket for those
    /// refused attempts, and they stay outside the conservation equation
    /// (same law as `memory_rejections`).
    pub reentries: u64,
}

/// One live rollback body, as the node sees it.
///
/// The per-body counterpart of [`RollbackPhase`]: the phase view names
/// the OLDEST live body (the one a watcher measures), this one names
/// ALL of them — so a supervisor can see every transaction that is
/// stuck, each with its own identity and its own age.
///
/// A body that settles leaves the list at once: it cannot lend its age
/// to the next one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct RollbackBody {
    /// Epoch of THIS body.
    pub epoch: u64,
    /// Task id of THIS body.
    pub task_id: u64,
    /// Age of THIS body, ms (`0` while no budget is armed).
    pub elapsed_ms: u64,
}

/// What a node does when its own rollback body calls back into admission.
///
/// The crate cannot stop a body from hanging or from re-taking a foreign
/// lock (see [`RollbackPhase`]); it CAN stop the body from quietly
/// competing with itself for the node's capacity. Measured defaults:
/// re-entry does not deadlock (it is admitted, or refused by the
/// bulkhead, depending on free slots), so `Allow` keeps 0.6.x behavior
/// byte-for-byte and only counts what happened.
///
/// `Refuse` is the paranoid mode: an admission attempted on the SAME
/// thread that is inside this node's rollback body returns
/// [`EnterError::RollbackReentrant`] before touching any lock. Other
/// threads are never affected. Availability is honestly limited:
/// thread identity exists only under `std` — on `no_std` the policy is
/// inert (re-entry behaves as `Allow`), because guessing identity would
/// be worse than admitting it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
pub enum RollbackReentrancy {
    /// Admit (or refuse by the usual rules) and count in
    /// [`RollbackPhase::reentries`]. The default.
    #[default]
    Allow,
    /// Refuse with [`EnterError::RollbackReentrant`] and count in
    /// [`RollbackPhase::reentries`].
    Refuse,
}

/// "No rollback clock has been stamped on this body" sentinel — see
/// `RollbackBodySlot::start_ms`.
const IDLE_MS: u64 = u64::MAX;

/// Slot phase inside a registry slot's state word.
const SLOT_FREE: u64 = 0;
/// The slot holds a body whose data is readable.
const SLOT_LIVE: u64 = 1;
/// A body is publishing itself: the slot's data is NOT readable yet.
const SLOT_CLAIMED: u64 = 2;
/// The low two bits of a slot's state word carry the phase.
const SLOT_PHASE_MASK: u64 = 0b11;
/// The begin order lives in the high bits of the state word.
const SLOT_ORDER_MASK: u64 = (1 << 62) - 1;
/// How many times a reader re-reads a slot that moved under it.
const SLOT_READ_ATTEMPTS: usize = 4;

/// Live rollback bodies a node can name at once — the floor.
///
/// A daemon's thread count is not known to the node (the erased probe
/// path releases its slot at admission, so those bodies are not bounded
/// by `max_in_flight`), so the registry keeps room for a handful of
/// workers even on a single-flight node.
const ROLLBACK_BODY_SLOTS_MIN: usize = 16;
/// Live rollback bodies a node can name at once — the ceiling.
///
/// The registry is sized after the bulkhead: a node gets room for
/// `max_in_flight + 4` bodies (the bulkhead can hold `max_in_flight + 1`
/// holders, plus the eviction overbooking and one probe). This ceiling
/// only binds a node built with a huge `max_in_flight` (above 1020), and
/// it keeps two promises at once: the per-node footprint stays bounded
/// (32 B per slot), and the saturated claim scan stays in the
/// microsecond range.
///
/// Past the ceiling the view degrades HONESTLY: the overflow lands in
/// [`RollbackPhase::untracked`] instead of inventing an identity, and
/// the body that cannot be named is never the oldest one.
pub const ROLLBACK_BODY_SLOTS_MAX: usize = 1024;

/// How many live rollback bodies the node can name at once.
///
/// The bulkhead bounds live holders at `max_in_flight + 1` (the
/// `EvictOldest` overbooking) and a probe may run without holding a
/// slot, so the registry is sized for `max_in_flight + 4` bodies: EVERY
/// body the bulkhead can hold is named, not only the oldest one.
///
/// The ceiling (`ROLLBACK_BODY_SLOTS_MAX`) bounds the per-node
/// footprint and the saturated claim scan. A node above it sees the
/// overflow counted in `RollbackPhase::untracked`.
fn rollback_body_slots(max_in_flight: usize) -> usize {
    max_in_flight
        .saturating_add(4)
        .clamp(ROLLBACK_BODY_SLOTS_MIN, ROLLBACK_BODY_SLOTS_MAX)
}

/// One live rollback body, as the registry sees it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct LiveBody {
    /// Begin order: monotonic per node and never reused inside one
    /// node's lifetime. The oldest live body is the one with the
    /// smallest order.
    order: u64,
    /// Admission epoch of THIS body.
    epoch: u64,
    /// Admission task id of THIS body.
    task_id: u64,
    /// Clock stamp of THIS body (`IDLE_MS` = the clock was not armed).
    start_ms: u64,
}

/// One registry slot.
///
/// The state word packs the body's begin ORDER with its phase:
/// `(order << 2) | phase`. Two jobs in one word: the phase tells a
/// reader whether the slot is free, being published, or live; the
/// ORDER makes every claim a DISTINCT word, so a reader can detect
/// that the slot was recycled under it (the classic seqlock check)
/// without a second atomic.
struct RollbackBodySlot {
    state: AtomicU64,
    epoch: AtomicU64,
    task_id: AtomicU64,
    /// Clock stamp of THIS body (`IDLE_MS` = the clock was not armed).
    start_ms: AtomicU64,
}

/// Registry of the node's LIVE rollback bodies.
///
/// Why a registry and not three node-global scalars: `epoch`,
/// `task_id` and the clock stamp belong to a BODY, not to the node.
/// With `max_in_flight > 1` several bodies run at once, and the next
/// `begin` overwrote the scalars — so a watcher could read body A's
/// age next to body B's identity, and a stamp that outlived its body
/// made the NEXT body inherit a dead body's age (a false
/// `RollbackStall`).
///
/// The registry keeps one record per live body, and the phase view
/// answers with the OLDEST one: the body a watcher is actually
/// measuring, with its own identity and its own clock. A body that
/// closes releases its slot, so a settled body can never lend its age
/// to the next one.
struct RollbackBodies {
    slots: Box<[RollbackBodySlot]>,
    /// Next begin order (monotonic, never reused).
    next_order: AtomicU64,
    /// Round-robin hint: where the next claim starts looking.
    cursor: AtomicUsize,
    /// Bodies that found every slot taken.
    untracked: AtomicU64,
}

impl RollbackBodies {
    /// Build a registry for `capacity` concurrent bodies.
    fn new(capacity: usize) -> Self {
        let mut slots = Vec::with_capacity(capacity);
        for _ in 0..capacity {
            slots.push(RollbackBodySlot {
                state: AtomicU64::new(0),
                epoch: AtomicU64::new(0),
                task_id: AtomicU64::new(0),
                start_ms: AtomicU64::new(IDLE_MS),
            });
        }
        Self {
            slots: slots.into_boxed_slice(),
            next_order: AtomicU64::new(1),
            cursor: AtomicUsize::new(0),
            untracked: AtomicU64::new(0),
        }
    }

    /// Register a body and return its slot.
    ///
    /// `None` means the registry was full: the body runs, but the phase
    /// view cannot name it. The overflow is counted, never hidden.
    fn claim(&self, epoch: u64, task_id: u64, start_ms: u64) -> Option<usize> {
        let capacity = self.slots.len();
        let order = self.next_order.fetch_add(1, Ordering::Relaxed) & SLOT_ORDER_MASK;
        let cursor = self.cursor.load(Ordering::Relaxed) % capacity;
        for offset in 0..capacity {
            let index = (cursor + offset) % capacity;
            let slot = &self.slots[index];
            let current = slot.state.load(Ordering::Acquire);
            if current & SLOT_PHASE_MASK != SLOT_FREE {
                continue; // live, or being published by another body
            }
            let claimed = (order << 2) | SLOT_CLAIMED;
            // STRONG CAS on purpose. A weak compare-exchange may fail
            // SPURIOUSLY — Miri does exactly that (measured: five of nine
            // claims failed on FREE slots) — and a spurious failure here
            // would skip a free slot and shrink the registry for good:
            // the body would count as untracked and the view would
            // under-report. A strong CAS fails only when another body
            // really took the slot.
            if slot
                .state
                .compare_exchange(current, claimed, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
            {
                continue; // another body took the slot first
            }
            // The slot is OURS: publish the body, then the LIVE phase.
            // The Release store is the edge a reader's Acquire pairs with.
            slot.epoch.store(epoch, Ordering::Relaxed);
            slot.task_id.store(task_id, Ordering::Relaxed);
            slot.start_ms.store(start_ms, Ordering::Relaxed);
            slot.state
                .store((order << 2) | SLOT_LIVE, Ordering::Release);
            self.cursor.store((index + 1) % capacity, Ordering::Relaxed);
            return Some(index);
        }
        self.untracked.fetch_add(1, Ordering::Relaxed);
        None
    }

    /// Release a slot: the body is gone, the slot is free again.
    ///
    /// Only the owner of a slot releases it, so this store cannot race a
    /// claim: the slot stays `LIVE` until this exact instruction.
    fn release(&self, index: usize) {
        if let Some(slot) = self.slots.get(index) {
            slot.state.store(0, Ordering::Release);
        }
    }

    /// The OLDEST live body, or `None` when no body is registered.
    ///
    /// "Oldest" = the largest age (the smallest clock stamp); ties are
    /// broken by the begin order, so the answer is deterministic.
    ///
    /// Allocation-free by construction: the phase view answers from the
    /// scan itself, it never materializes the list.
    fn oldest(&self) -> Option<LiveBody> {
        let mut oldest: Option<LiveBody> = None;
        self.scan(|body| {
            let older = match oldest {
                None => true,
                Some(current) => {
                    body.start_ms < current.start_ms
                        || (body.start_ms == current.start_ms && body.order < current.order)
                }
            };
            if older {
                oldest = Some(body);
            }
        });
        oldest
    }

    /// Every live body, OLDEST first.
    ///
    /// The vector is allocated only when a body is actually running.
    fn live_bodies(&self) -> Vec<LiveBody> {
        let mut bodies: Vec<LiveBody> = Vec::new();
        self.scan(|body| bodies.push(body));
        // Oldest first: the smallest clock stamp wins, the begin order
        // breaks a tie (two bodies inside the same millisecond).
        bodies.sort_by(|a, b| a.start_ms.cmp(&b.start_ms).then(a.order.cmp(&b.order)));
        bodies
    }

    /// One pass over the slots.
    fn scan(&self, mut visit: impl FnMut(LiveBody)) {
        for slot in self.slots.iter() {
            if let Some(body) = read_body(slot) {
                visit(body);
            }
        }
    }
}

/// Read one slot's body.
///
/// `None` when the slot is free, or when it moved under the reader (the
/// seqlock check): a slot recycled between the two reads would
/// otherwise hand back a MIX of two bodies — the very defect this
/// registry exists to remove.
fn read_body(slot: &RollbackBodySlot) -> Option<LiveBody> {
    for _ in 0..SLOT_READ_ATTEMPTS {
        let first = slot.state.load(Ordering::Acquire);
        let phase = first & SLOT_PHASE_MASK;
        if phase == SLOT_FREE {
            return None;
        }
        if phase == SLOT_CLAIMED {
            // A body is publishing itself right now: its data is not
            // readable yet. It is also the NEWEST body, so skipping it
            // cannot hide the oldest one — spin a little and look again.
            core::hint::spin_loop();
            continue;
        }
        let order = first >> 2;
        let epoch = slot.epoch.load(Ordering::Relaxed);
        let task_id = slot.task_id.load(Ordering::Relaxed);
        let start_ms = slot.start_ms.load(Ordering::Relaxed);
        // The seqlock READ BARRIER. An `Acquire` load is a ONE-WAY
        // barrier: it stops later operations from moving UP, but it does
        // NOT stop the relaxed data loads above from moving DOWN past
        // it. A compiler (or a weak core) may therefore run them AFTER
        // `second` — and a slot recycled in that window would hand back
        // a MIX of two bodies (the old task_id with the new started_ms),
        // which is the very defect this registry exists to remove.
        // `fence(Acquire)` is the read barrier (`dmb ishld` on ARM64);
        // with it in place the second load may stay Relaxed.
        core::sync::atomic::fence(Ordering::Acquire);
        let second = slot.state.load(Ordering::Relaxed);
        if first != second {
            continue; // recycled under the reader
        }
        return Some(LiveBody {
            order,
            epoch,
            task_id,
            start_ms,
        });
    }
    None
}

/// Lock-free rollback mirror, stored NEXT TO the ledger in one allocation.
///
/// Guard handles already carry that `Arc`, so stamping a body costs no
/// extra clone and no extra allocation on the admission path. The live
/// bodies live in their own box (one slot each) — allocated once, when
/// the node is built, never on the admission path.
struct RollbackMirror {
    /// Bodies running right now (`0` = idle).
    active: AtomicU64,
    /// The live bodies, one slot each (see [`RollbackBodies`]).
    bodies: RollbackBodies,
    max_ms: AtomicU64,
    stalls: AtomicU64,
    /// Admissions attempted from this node's own rollback thread.
    reentries: AtomicU64,
    /// In-place ASYNC compensations that were INTERRUPTED: the scope was
    /// cancelled (or the compensation panicked) while the compensation was
    /// IN FLIGHT.
    ///
    /// The transaction may be HALF-COMPENSATED: whatever the compensation
    /// had already applied stays applied. The counter is the node's own
    /// column (lock-free, exact) and the flag rides the lease event, so
    /// the reaper is told instead of guessing.
    interrupted: AtomicU64,
}

/// Lock-free mirror of the LEASE side: what the reaper did with the
/// deliveries it took.
///
/// Two columns, ONE truth: the crate cannot prove that a compensation ran
/// unless the reaper SAYS SO (LeaseDelivery::settle_compensated), so the
/// delivery's outcome is booked here instead of being assumed.
#[derive(Debug)]
struct LeaseMirror {
    /// Deliveries the reaper ACKNOWLEDGED: the compensation ran.
    compensated: AtomicU64,
    /// Deliveries dropped WITHOUT an acknowledgement: the crate cannot
    /// prove the compensation ran (the reaper gave up, or the mailbox was
    /// full and that transaction will never be compensated).
    uncompensated: AtomicU64,
}

impl LeaseMirror {
    fn new() -> Self {
        Self {
            compensated: AtomicU64::new(0),
            uncompensated: AtomicU64::new(0),
        }
    }

    /// Book one delivery's outcome (lock-free, exact).
    fn book(&self, compensated: bool) {
        if compensated {
            self.compensated.fetch_add(1, Ordering::Relaxed);
        } else {
            self.uncompensated.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// Lock-free mirror of the RESOURCE side: the teardowns the node still
/// owes.
///
/// The resource half of a flow lives in its own channel, and a resource
/// that was handed over is NOT closed until its async teardown ended. The
/// node could not see that -- so the hand-off carries the gauge, and the
/// node's books tell the truth about it.
#[derive(Debug)]
struct ResourceMirror {
    /// Resources handed over to a node-bound channel whose teardown has
    /// NOT finished yet.
    pending_teardowns: AtomicU64,
    /// Hand-offs that could not be delivered (the mailbox was full, or
    /// the reaper is gone): the resource died on the spot, counted.
    lost: AtomicU64,
    /// Teardowns that were NOT proven finished: the reaper died mid
    /// teardown, or it never acknowledged the teardown.
    ///
    /// The crate cannot tell those two apart -- and it does not assume
    /// the best: a resource whose teardown was cut short may be HALF
    /// closed, exactly like a half-compensated transaction.
    unfinished: AtomicU64,
}

impl ResourceMirror {
    fn new() -> Self {
        Self {
            pending_teardowns: AtomicU64::new(0),
            lost: AtomicU64::new(0),
            unfinished: AtomicU64::new(0),
        }
    }
}

impl RollbackMirror {
    fn new(capacity: usize) -> Self {
        Self {
            active: AtomicU64::new(0),
            bodies: RollbackBodies::new(capacity),
            max_ms: AtomicU64::new(0),
            stalls: AtomicU64::new(0),
            reentries: AtomicU64::new(0),
            interrupted: AtomicU64::new(0),
        }
    }
}

/// Ledger + lock-free mirrors behind one `Arc`.
///
/// Guard handles carry this instead of a bare `Mutex<NodeInner>` so the
/// phase view is reachable without cloning another `Arc` per admission —
/// the zero-cost-by-default law on the `scoped`-abort path.
pub(crate) struct NodeLedger {
    books: Mutex<NodeInner>,
    rollback: RollbackMirror,
    /// Lock-free mirror of the LEASE side: what the reaper did with the
    /// deliveries it took (acknowledged / not acknowledged).
    lease: LeaseMirror,
    /// Lock-free mirror of the RESOURCE side: the teardowns the node
    /// still owes, and the hand-offs it lost.
    resource: ResourceMirror,
    /// The memory-refusal column, seen from the LEDGER side.
    ///
    /// The refusals are counted BEFORE the mutex (that is the point of the
    /// column: a pressured node sheds without locking), so the books cannot
    /// mirror them. This handle points at the SAME allocation the node
    /// handle bumps -- one book, two handles (F1) -- so the snapshot a hook
    /// reads can state the real number instead of a zero it cannot prove.
    memory_rejections: Arc<AtomicU64>,
    /// THE lock-free book, behind the SAME `Arc` the books hold.
    ///
    /// F39: the guard reaches the book through this handle, so a settle
    /// can book WITHOUT the node mutex -- and without growing the guard
    /// (it already carries this `Arc`). One book, TWO HANDLES -- never
    /// two books (F1): the ledger's handle and `NodeInner`'s point at
    /// the same allocation.
    admission: Arc<AdmissionBook>,
    /// The perimeter's exit law (fail-closed by default).
    ///
    /// A plain field, NOT under the books' lock: the benign ticket Drop
    /// must be lock-free, and this is the rule it reads.
    benign_exits: BenignExits,
    /// The node name, mirrored outside the lock (PHASE B builds the
    /// fault record without holding it).
    name: NodeName,
    /// Optional reaper sink: the node reports every NON-COMMIT settle of a
    /// typed guard as a `LeaseEvent` (stage + business context + fault kind).
    ///
    /// The sink lives on the LEDGER, not on the node handle: the guard
    /// already carries this `Arc`, so it reaches the sink without a lock
    /// and without growing the guard by a pointer.
    lease_sink: Option<crate::async_engine::LeaseSender>,
    /// The slots this node PROMISED to the reaper mailbox (`0` = no
    /// sink, no promise).
    ///
    /// The promise is the capacity contract: the mailbox may not hold
    /// more notices than it has room for, and a notice that does not fit
    /// is LOST FOREVER. The promise goes back when the ledger dies -- and
    /// the queued notices hold the ledger, so that is AFTER the reaper has
    /// taken them. A channel that is free again can be promised to another
    /// node.
    lease_reservation: usize,
}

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

// Ledger whose rollback body is running on THIS thread (`0` = none).
//
// Per-thread by construction: two bodies on two threads must not see
// each other, and a body that re-enters its own node must see itself.
// The stamp saves and restores the previous value, so nesting (a body
// that aborts a guard on another node and rolls THAT back) is exact.
//
// `std`-only: `no_std` has no thread identity, so
// [`RollbackReentrancy::Refuse`] is inert there (documented on the enum).
#[cfg(feature = "std")]
std::thread_local! {
    static ROLLBACK_BODY: core::cell::Cell<usize> = const { core::cell::Cell::new(0) };
}

#[cfg(feature = "std")]
fn rollback_body_enter(ledger: &NodeLedger) -> usize {
    let me = ledger as *const NodeLedger as usize;
    ROLLBACK_BODY.try_with(|slot| slot.replace(me)).unwrap_or(0)
}

#[cfg(not(feature = "std"))]
fn rollback_body_enter(_ledger: &NodeLedger) -> usize {
    0
}

#[cfg(feature = "std")]
fn rollback_body_leave(prev: usize) {
    let _ = ROLLBACK_BODY.try_with(|slot| slot.set(prev));
}

#[cfg(not(feature = "std"))]
fn rollback_body_leave(_prev: usize) {}

/// Live marker of one rollback body.
///
/// `Drop`, not a plain call at the end, because a panicking body under
/// `no_std` has no catcher: the counter must come home during the unwind,
/// or [`RollbackPhase::active`] would report a body that no longer exists.
struct RollbackStamp<'a> {
    /// Borrowed, not cloned: an `Arc` clone here would cost two extra
    /// atomic RMWs on every aborted transaction for no reach — the ledger
    /// outlives the body (the guard owns the `Arc` for the whole call).
    ledger: &'a NodeLedger,
    /// Clock stamp; meaningful only when `budget_ms > 0` (a legit stamp
    /// can be `0` inside the process's first millisecond, so the budget —
    /// not the value — decides whether the clock was armed).
    armed_at_ms: u64,
    budget_ms: u64,
    /// TLS value this body replaced (see [`RollbackStamp::close`]).
    prev_body: usize,
    /// `true` when this body owns the thread-local re-entrancy marker.
    ///
    /// `false` for an ASYNC compensation: the marker says "this thread is
    /// inside a rollback body", and a body that spans an `.await` does
    /// NOT own the thread any more -- the executor may run other tasks
    /// there. Holding the marker across an await would make those tasks
    /// look like re-entrant admissions.
    tls: bool,
    billed: bool,
    /// The registry slot THIS body owns (`None` = the registry was full,
    /// so the phase view cannot name this body).
    slot: Option<usize>,
}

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
    fn begin(ledger: &'a NodeLedger, epoch: u64, task_id: u64, budget_ms: u64) -> Self {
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
    fn begin_async(ledger: &'a NodeLedger, epoch: u64, task_id: u64, budget_ms: u64) -> Self {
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
    fn finish(&mut self) -> Option<u64> {
        if self.billed {
            return None;
        }
        self.billed = true;
        self.close()
    }

    /// Bring the counter (and the TLS marker) home exactly once, bill the
    /// duration when a budget armed the clock, and name an overrun.
    fn close(&mut self) -> Option<u64> {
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

/// Monitored node: bulkhead + breaker + telemetry recorder around v0.1 guards.
///
/// Clone is cheap (`Arc`): all handles share one recorder.
#[derive(Clone)]
pub struct SnubberNode {
    inner: Arc<NodeLedger>,
    /// The lock-free admission book (shared with the ledger): the live
    /// slots, the priority histogram, the breaker position and the armed
    /// counter. The fast path claims a slot with ONE compare-exchange and
    /// never touches the node mutex.
    admission: Arc<AdmissionBook>,
    /// Builder-sealed pass-through law (immutable after `build()`).
    /// Outside the mutex: transit reads it without locking.
    passthrough: bool,
    /// Node name mirrored outside the mutex (`NodeName`, sealed at build):
    /// stamps dummy arming records without locking.
    name: NodeName,
    /// Lock-free transit counter (`Relaxed`): every dummy admission bumps
    /// it without touching the mutex. Read via `stats()` / observer.
    passthrough_admissions: Arc<AtomicU64>,
    /// `true` while the last external memory sample was at/above soft.
    /// Read on every admission BEFORE the mutex (same law as passthrough).
    memory_pressure: Arc<AtomicBool>,
    /// Admissions refused by that flag (`Relaxed`, own column).
    memory_rejections: Arc<AtomicU64>,
    /// Monotonic sequence minter, OUTSIDE the mutex (`Relaxed`):
    /// `next_sequence` is a pure atomic bump — taking the bulkhead
    /// lock to mint a ticket would serialize admissions needlessly.
    /// `Arc`-shared so a cloned node mints from the SAME counter
    /// (clone = same node, one ticket stream).
    auto_seq: Arc<AtomicU64>,
    /// Builder-sealed rate limit, mirrored outside the mutex: the sync
    /// admission path must know whether the token bucket is armed BEFORE
    /// it locks, so a disarmed bucket (the default) reads no clock at all.
    rate_per_sec: u32,
    /// Builder-sealed rollback budget, mirrored outside the mutex (same
    /// law as `rate_per_sec`): `0` — the default — keeps the clock off
    /// around a rollback body; every guard copies the knob at admission.
    rollback_budget_ms: u64,
    /// Builder-sealed re-entrancy law (outside the mutex: the admission
    /// path must decide BEFORE locking whether to refuse).
    rollback_reentrancy: RollbackReentrancy,
    /// Builder-sealed bulkhead ceiling, mirrored outside the mutex (same
    /// law as `rate_per_sec`): the fast path must know the ceiling
    /// BEFORE it claims a slot.
    max_in_flight: usize,
    /// Builder-sealed overflow law, mirrored outside the mutex: the fast
    /// path steps aside for the overbooking policy, whose books are
    /// settled by the locked path alone.
    overflow: OverflowPolicy,
    /// Builder-sealed watchdog budget, mirrored outside the mutex: the
    /// fast path stamps the guard without locking.
    timeout_ms: u64,
    /// Builder-sealed CPU budget, mirrored outside the mutex.
    cpu_budget_ms: u64,
    /// Builder-sealed stall ceiling, mirrored outside the mutex.
    stall_ceiling_ms: u64,
    /// Builder-sealed sync admission horizon, mirrored outside the mutex:
    /// the fast path steps aside when the gauge is reached, so the
    /// telemetry is raised by the owner, exactly once.
    admission_horizon: usize,
    /// Builder-sealed corridor, mirrored outside the mutex (`Copy`).
    envelope: ExecutionEnvelope,
}

/// Single-allocation settle path for erased admissions: one node clone and
/// one box holding the user rollback, the probe bit and (supervised path)
/// the commit token. The previous shape boxed the rollback and the commit
/// hook separately and cloned the node twice per admission.
#[cfg(feature = "alloc")]
struct ErasedTransaction<F> {
    node: SnubberNode,
    was_probe: bool,
    /// `Some(lane)` for a HOLDING admission: the bulkhead slot stays booked
    /// until settle, which releases it exactly once. `None` for a probe
    /// admission (released at entry).
    held_lane: Option<usize>,
    /// Admission identity: the phase view names it while the body runs.
    epoch: u64,
    task_id: u64,
    /// Admission call site (`#[track_caller]`): a late body's
    /// `RollbackStall` record names the transaction origin, not the drop.
    loc: &'static core::panic::Location<'static>,
    rollback: Option<F>,
    token: Option<crate::ProcessToken>,
}

#[cfg(feature = "alloc")]
impl<F: FnOnce() + Send + 'static> crate::erased::ErasedSettle for ErasedTransaction<F> {
    fn rollback(mut self: Box<Self>) {
        if let Some(rollback) = self.rollback.take() {
            // No fence here: the settle below locks the node ledger, and
            // the mutex lock already provides the acquire/release edge.
            // A free-standing SeqCst fence paired with nothing was a no-op.
            // The probe settle must run even if the user's rollback panics:
            // the guard's own catch_unwind would otherwise swallow the panic
            // AFTER the hook unwound past the settle, leaving
            // `half_open_probe` set and the breaker welded shut until a
            // manual reset. The panic still reaches the caller — only the
            // books are guaranteed first.
            // Phase window covers the body AND the settle that follows:
            // the erased bulkhead slot was released at admission, but the
            // probe bit and the books still settle after the body.
            let mut rollback_stamp = RollbackStamp::begin(
                &self.node.inner,
                self.epoch,
                self.task_id,
                self.node.rollback_budget_ms,
            );
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(rollback));
            self.node
                .settle_erased_rollback(self.was_probe, self.held_lane.take());
            // Only a body that RETURNED earns a verdict: a panic resumes
            // below, and the stamp's Drop still bills the counters.
            let stalled_ms = if outcome.is_ok() {
                rollback_stamp.finish()
            } else {
                None
            };
            if let Err(payload) = outcome {
                std::panic::resume_unwind(payload);
            }
            if let Some(token) = self.token {
                crate::ProcessToken::commit(token.task).emit_if_supervised();
            }
            if let Some(elapsed_ms) = stalled_ms {
                record_rollback_stall(
                    &self.node.inner,
                    RollbackStallSite {
                        file: self.loc.file(),
                        line: self.loc.line(),
                        header: TransactionHeader::new(self.epoch, self.task_id),
                        stage: 0,
                        stage_label: None,
                        queue_wait_ms: 0,
                        elapsed_ms,
                        retry_count: 0,
                    },
                );
            }
        }
    }

    fn commit(mut self: Box<Self>) {
        let _ = self.rollback.take();
        // The node-ledger lock in `settle_erased_commit` is the ordering
        // edge; a lone SeqCst fence before it synchronized with nothing.
        self.node
            .settle_erased_commit(self.was_probe, self.held_lane.take());
        if let Some(token) = self.token {
            crate::ProcessToken::commit(token.task).emit_if_supervised();
        }
    }
}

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
    fn note_reentry(&self) -> Option<EnterError> {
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
    fn rollback_body_is_here(&self) -> bool {
        let me = Arc::as_ptr(&self.inner) as usize;
        ROLLBACK_BODY
            .try_with(|slot| slot.get() == me)
            .unwrap_or(false)
    }

    /// No thread identity on `no_std`: the policy is inert (see
    /// [`RollbackReentrancy`]).
    #[cfg(not(feature = "std"))]
    #[inline]
    fn rollback_body_is_here(&self) -> bool {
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
    fn passthrough_name(&self) -> NodeName {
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
    fn reap_timeouts(&self) {}

    /// Run a foreign admission hook (friction/pressure) without letting a
    /// panic strand `half_open_probe`. The hook runs outside the node lock;
    /// if it unwinds, the probe is cleared under a fresh lock and the panic
    /// is resumed, so the caller still observes it and the breaker is not
    /// welded shut.
    fn run_admission_hook<R>(&self, hook: impl FnOnce() -> R) -> R {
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
    fn publish_fault(&self, outcome: &mut ReportOutcome, record: &FaultRecord) {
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
    fn arm_erased<K: crate::SlotKind, F: FnOnce() + Send + 'static>(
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
    fn admit_slot_inner(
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
    fn ticket_arming(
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
    fn attach_profile<F: FnOnce()>(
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
    fn enter_checked_in<P, V, F: FnOnce()>(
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
    fn enter_inner<F: FnOnce()>(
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
    fn enter_armed<F: FnOnce()>(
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
    fn enter_armed_with_priority<F: FnOnce()>(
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
                guard: Some(super::SnubberGuard::new(epoch, task_id, rollback)),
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
            guard: Some(super::SnubberGuard::new(epoch, task_id, rollback)),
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
    fn enter_passthrough_dummy<F: FnOnce()>(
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
    fn settle_erased_commit(&self, was_probe: bool, held_lane: Option<usize>) {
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
    fn settle_erased_rollback(&self, was_probe: bool, held_lane: Option<usize>) {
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
            let guard = super::SnubberGuard::new_with_slot(epoch, task_id, rb);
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
        let guard = super::SnubberGuard::new_with_slot(epoch, task_id, rb);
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

    fn lock(&self) -> std::sync::MutexGuard<'_, NodeInner> {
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
    fn snapshot_stats_no_alloc(inner: &NodeInner) -> SnubberStats {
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
    fn bump_column(inner: &mut NodeInner, kind: FaultKind) {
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
    fn record_locked(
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
    fn record_telemetry_locked(inner: &mut NodeInner, record_kind: FaultKind) -> ReportOutcome {
        Self::record_inner_locked(inner, record_kind, 0, false)
    }

    fn record_inner_locked(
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

    fn emit(mut outcome: ReportOutcome, record: FaultRecord) {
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

/// Free helper for `TrackedGuard` paths (no `self: SnubberNode` there —
/// only `Arc<Mutex<NodeInner>>`). Same ZERO-PANIC rule: clones BEFORE
/// the second lock, pointer moves under it.
/// Poison-tolerant lock of the node ledger. Shared by every settle and
/// publish site: on poisoning, recover via `into_inner()`, tick one
/// `poison_recoveries` and clamp the slots so the breaker never reads a
/// torn write. Mirrors `SnubberNode::lock`.
fn lock_ledger(ledger: &NodeLedger) -> std::sync::MutexGuard<'_, NodeInner> {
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

/// Bundled parameters of one TICKET admission poll: the future's
/// identity and the waker bookkeeping.
///
/// The ticket carries no rollback slot: the queue's hand-off moves a
/// SLOT, and the exits stay the ticket's.
pub(crate) struct SlotAttempt<'a> {
    pub loc: &'static core::panic::Location<'static>,
    pub waker: &'a core::task::Waker,
    pub parked_out: &'a mut Option<Arc<WaiterState>>,
    pub prior_state: Option<&'a Arc<WaiterState>>,
    pub enqueued_at_ms: &'a mut Option<u64>,
}

/// Bundled parameters of one `enter_async_attempt` poll: the future's
/// identity, its rollback slot and the waker bookkeeping.
pub(crate) struct AsyncAttempt<'a, F: FnOnce()> {
    pub epoch: u64,
    pub task_id: u64,
    /// Which epoch space the coordinates live in (see [`CoordSpace`]).
    pub space: CoordSpace,
    pub loc: &'static core::panic::Location<'static>,
    pub rollback: &'a mut Option<F>,
    pub waker: &'a core::task::Waker,
    pub parked_out: &'a mut Option<Arc<WaiterState>>,
    pub prior_state: Option<&'a Arc<WaiterState>>,
    pub enqueued_at_ms: &'a mut Option<u64>,
}

/// Site data of one `RollbackStall` verdict. The node name comes from the
/// ledger under the same lock that books the record, so callers never
/// need a second lock just to label the fault.
struct RollbackStallSite {
    file: &'static str,
    line: u32,
    header: TransactionHeader,
    stage: u32,
    stage_label: Option<&'static str>,
    queue_wait_ms: u64,
    elapsed_ms: u64,
    retry_count: u32,
}

/// Record a named `RollbackStall`: the body RETURNED, only late.
///
/// Same pipeline as every other fault — `reported[]` bump, policy,
/// console budget, flight ring — so the ring entry is the observable
/// "which transaction sat inside a rollback body" signal, next to the
/// lock-free [`RollbackPhase`] view.
fn record_rollback_stall(node: &Arc<NodeLedger>, site: RollbackStallSite) {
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

fn publish_fault_arc(node: &Arc<NodeLedger>, outcome: &mut ReportOutcome, record: &FaultRecord) {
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

/// Push one flight slot with oldest-evict at cap. `VecDeque` was
/// preallocated at `build()`; at cap we `pop_front` (no realloc).
/// `Copy`-only payload — cannot panic, PHASE-C safe. Free shape (not a
/// method) so `publish_fault_arc` can use it without a node handle.
fn push_flight_inner(inner: &mut NodeInner, slot: FlightSlot) {
    if inner.flight.len() >= inner.flight_depth.max(1) {
        inner.flight.pop_front();
    }
    // At cap the deque is full but never over: push_back on a
    // with_capacity buffer reuses the freed front slot. If a poisoned
    // recovery ever shrank it, push may realloc once — cold path only
    // (publish, never admission), counted via lock() like stats().
    inner.flight.push_back(slot);
    // Hard clamp: depth knob is a promise, not a hint.
    while inner.flight.len() > inner.flight_depth.max(1) {
        inner.flight.pop_front();
    }
}

/// Victim set for a cooperative preempt request (policy-dependent).
///
/// `BackgroundOnly` keeps the Phase 1 law: only a `Critical` aggressor,
/// and only when every held slot is `Background`. `StrictSenior` widens
/// it to every STRICTLY junior lane: the `senior..COUNT` slice must be
/// empty, so an equal-or-senior occupant can never be asked to yield
/// (no inversion). `Background` is never an aggressor — the full slice
/// would have to be empty, which `in_flight > 0` forbids.
#[inline]
fn preempt_victims(inner: &NodeInner, priority: Priority) -> bool {
    let book = &inner.admission;
    // The aggregate is read BEFORE the histogram: a settle between the two
    // reads can only make the comparison FAIL (a lost preemption request),
    // never name a victim that is not there.
    let count = book.in_flight();
    if count == 0 || priority.code() == 0 {
        return false;
    }
    let lanes = book.lanes();
    match inner.preempt_policy {
        PreemptPolicy::BackgroundOnly => {
            // Every live holder must be Background: the senior lanes must
            // be EMPTY (an equal-or-senior holder never yields — no
            // inversion) and the histogram must cover the whole occupancy.
            priority.may_preempt() && lanes[0] == count && lanes[1] == 0 && lanes[2] == 0
        }
        PreemptPolicy::StrictSenior => {
            let senior = (priority.code() as usize).min(Priority::MAX_INDEX);
            lanes[senior..Priority::COUNT]
                .iter()
                .fold(0usize, |sum, &n| sum.saturating_add(n))
                == 0
        }
    }
}

/// Release one armed slot on a settle path (Phase 1 preemption books).
///
/// Integers only, cannot panic: the live occupancy comes home exactly
/// once, the guard's lane is subtracted from the live histogram, and the
/// last settling victim clears a pending cooperative `preempt_requested`
/// — the flag lives until the node fully drains, so a victim that only
/// settles late or never polls its conduit does not silently drop the
/// request. Every `commit` / `abort` / `check_timeout` /
/// `settle_implicit` funnels here — one owner, no drift, no
/// double-bookkeeping.
#[inline]
fn release_slot_inner(inner: &mut NodeInner, lane: usize) -> bool {
    // The occupancy lives in the lock-free book: the histogram moves FIRST
    // (inside `release_or_transfer`), then the aggregate — so the histogram
    // can never exceed the aggregate at any instant.
    //
    // The return value is the TRANSFER flag (F44): `true` means the slot
    // was NOT released — a waiter is queued and inherits it — so the caller
    // MUST hand it over. The count never dips, so a fresh arrival cannot
    // barge in front of the queued waiter.
    let transferred = inner.admission.release_or_transfer(lane);
    if inner.admission.in_flight() == 0 {
        inner.admission.set_preempt_requested(false);
    }
    transferred
}

/// Hand the node's free slot to the NEXT queued waiter.
///
/// The permit MOVES with the waiter: the waiter is marked granted, the
/// slot stays counted in `in_flight`, and the waiter redeems it on its
/// next poll. A fresh arrival can no longer barge in front of a task
/// that already queued — the wake is a RESERVATION, not a hint.
///
/// `transferred` says HOW the slot reached the queue (F44):
/// * `true` — the settle TRANSFERRED it: the count never dropped, so the
///   waiter inherits a slot that is ALREADY counted. Nothing is reserved
///   here, and the count must not dip: a fresh arrival must not be able
///   to take it;
/// * `false` — the slot was RELEASED: the aggregate sits one below the
///   ceiling, and the reservation books the slot for the waiter.
///
/// Without a free slot (the bulkhead is still full) the wake stays a
/// hint: the waiter re-parks, exactly as before.
///
/// Retires the OLDEST waiter WITHOUT granting it anything.
///
/// The eviction arm is NOT a hand-off: the evicted waiter gets no slot,
/// so its next poll resolves to an honest `QueueFull` instead of
/// hanging as a zombie. The guard's async arm and the ticket's async arm
/// share THIS pop, so the raw-pop count in the source stays at TWO (this
/// one and the hand-off's): a new raw pop is how a waiter gets woken as a
/// HINT, and a hint is how a queued task gets barged in front of (F34).
fn evict_oldest_waiter(inner: &mut NodeInner) -> Option<core::task::Waker> {
    let old = inner.waiters.pop_front()?;
    inner.admission.waiter_left();
    old.state.evict();
    Some(old.waker)
}
/// Returns the waker to wake OUTSIDE the lock (PHASE B).
fn hand_off_slot(inner: &mut NodeInner, transferred: bool) -> Option<core::task::Waker> {
    if !transferred {
        // NO FREE SLOT: do not pop anybody. A wake without a slot would be
        // a HINT, and a hinted waiter re-parks at the BACK of the queue —
        // that scrambles the very order the queue promises. The queue stays
        // untouched; the next settle that really frees a slot hands it over.
        if inner.admission.in_flight() >= inner.max_in_flight {
            return None;
        }
        // The permit travels WITH the waiter: the slot is RESERVED now (the
        // aggregate moves, the histogram does not — a reservation is not yet
        // an admission) and the waiter redeems it on its next poll.
        //
        // The ceiling is the bulkhead limit, NOT the overbook limit: a
        // hand-off TRANSFERS a freed slot, it never overbooks. A fast-path
        // admission that took the freed slot in between makes the reserve
        // fail, and the wake stays a hint (the waiter re-parks).
        if !inner.admission.reserve(inner.max_in_flight) {
            return None;
        }
    }
    // A TRANSFERRED slot is already counted (the settle never released
    // it): the waiter inherits it, and the count does not dip. A RELEASED
    // slot was reserved just above, so the count already moved. Either
    // way the permit travels WITH the waiter.
    let Some(waiter) = inner.waiters.pop_front() else {
        // Nobody to hand it to: the slot goes straight back. A transferred
        // slot only moves the aggregate (its histogram is already down),
        // a reserved one gives the reservation back.
        if transferred {
            inner.admission.release_count();
        } else {
            inner.admission.undo_reserve();
        }
        return None;
    };
    inner.admission.waiter_left();
    waiter.state.grant();
    Some(waiter.waker)
}
/// Owned fallout of [`SnubberNode::record_locked`]: everything the caller
/// reports WITHOUT holding the node lock (hooks, console, self-heal).
/// Named type instead of a 5-tuple (clippy `type_complexity`).
///
/// ZERO-PANIC note: `console_slot` reserves the console budget under the
/// lock as plain integers; the `String` is formatted later in
/// `finish_report` with NO lock held.
struct ReportOutcome {
    hooks: Arc<Vec<FaultHook>>,
    snapshot: SnubberStats,
    policy: FaultPolicy,
    custom: Option<fn()>,
    console_slot: Option<(u32, usize, usize)>,
    frame: bool,
    line: Option<String>,
}

/// `LogLevel` as a `Copy` integer for the lock-free handoff.
#[inline]
fn level_as_u32(level: LogLevel) -> u32 {
    match level {
        LogLevel::Debug => 0,
        LogLevel::Info => 1,
        LogLevel::Warn => 2,
        LogLevel::Error => 3,
        LogLevel::Critical => 4,
    }
}

/// Inverse of [`level_as_u32`] (PHASE B, no lock).
#[inline]
fn level_from_u32(v: u32) -> LogLevel {
    match v {
        0 => LogLevel::Debug,
        1 => LogLevel::Info,
        2 => LogLevel::Warn,
        4 => LogLevel::Critical,
        _ => LogLevel::Error,
    }
}
// [ANCHOR: PROFILE] — opt-in execution profile: four labeled stages,
// zero clock reads on the default entry paths.
/// Nanosecond monotonic clock injected by the app (or [`std_mono_ns`]).
///
/// Plain `fn() -> u64` — no closure, no alloc, no lock. Tests inject a
/// fake clock (`static NOW_NS: AtomicU64`) through
/// [`SnubberNode::enter_profiled_with_clock`].
pub type NanoClock = fn() -> u64;

/// Boot-relative nanosecond clock: the `std` default for profiling.
///
/// Same `Instant` origin as [`SystemClock`]; only the resolution differs.
#[inline]
#[must_use]
pub fn std_mono_ns() -> u64 {
    use std::time::Instant;
    static ONCE: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    let boot = *ONCE.get_or_init(Instant::now);
    boot.elapsed().as_nanos().min(u64::MAX as u128) as u64
}

/// Stage slots carried inline by [`ExecutionProfile`] (no allocation).
///
/// FORMAT CONTRACT: exactly 4 named stages; stage 5+ sets
/// [`PROFILE_STAGE_OVERFLOW`] and merges into the last slot. Changing the
/// count changes the profile frame encoding.
pub const PROFILE_STAGES: usize = 4;

const _: () = assert!(PROFILE_STAGES == 4, "profile carries 4 stage slots");

/// A CPU clock was attached: `work_cpu_us` and `cpu_utilization_pct` are real.
pub const PROFILE_HAS_CPU: u16 = 1 << 0;
/// At least one duration exceeded `u32` microseconds and was clamped.
pub const PROFILE_SATURATED: u16 = 1 << 1;
/// More than [`PROFILE_STAGES`] named stages were recorded; the rest merged.
pub const PROFILE_STAGE_OVERFLOW: u16 = 1 << 2;

/// How a timed stage spent its wall time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
#[non_exhaustive]
pub enum StageKind {
    /// On-CPU work (also the bucket for unnamed time inside the guard).
    #[default]
    Work = 0,
    /// Waiting: sleep, external event, IO wait, parked slot.
    Wait = 1,
}

impl StageKind {
    /// `Copy` code for profiles crossing an FFI or log boundary.
    #[inline]
    #[must_use]
    pub const fn code(self) -> u8 {
        match self {
            Self::Work => 0,
            Self::Wait => 1,
        }
    }

    /// Decodes a code, saturating unknown values to [`StageKind::Work`].
    #[inline]
    #[must_use]
    pub const fn from_code(code: u8) -> Self {
        if code == 1 {
            Self::Wait
        } else {
            Self::Work
        }
    }
}

/// One named stage of an [`ExecutionProfile`]: label + wall time + kind.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct StageSpan {
    /// Checkpoint label (`""` = unnamed segment, never stored).
    pub label: &'static str,
    /// Wall time attributed to this stage, microseconds.
    pub wall_us: u32,
    /// Work vs wait.
    pub kind: StageKind,
}

/// Wall/CPU split of one guarded transaction, in microseconds.
///
/// Built only by the opt-in `enter_profiled*` + [`TrackedGuard::commit_profiled`]
/// path: the default `enter`/`commit` never reads a profile clock.
///
/// Accounting is additive and non-overlapping:
/// `dwell_us` (queue wait, before admission) + `work_wall_us` (guard
/// lifetime up to the commit call) + `settle_us` (the commit call itself).
/// `work_cpu_us` needs a CPU clock; without one [`Self::has_cpu`] is false.
///
/// Every duration saturates at `u32::MAX` microseconds (≈71 min) and raises
/// [`PROFILE_SATURATED`].
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ExecutionProfile {
    /// Time spent inside the admission pipeline (`enter_*`).
    pub admit_us: u32,
    /// Pre-admission wait: sync caller parking (`queue_wait_ms`).
    pub dwell_us: u32,
    /// Guard lifetime from admission return to the commit call.
    pub work_wall_us: u32,
    /// CPU consumed inside the guard (`0` without a CPU clock).
    pub work_cpu_us: u32,
    /// The commit settlement itself (books + waker wake).
    pub settle_us: u32,
    /// Named stages recorded (at most [`PROFILE_STAGES`]).
    pub stage_count: u8,
    /// [`PROFILE_HAS_CPU`] | [`PROFILE_SATURATED`] | [`PROFILE_STAGE_OVERFLOW`].
    pub flags: u16,
    /// Recorded stages in checkpoint order; unused slots are zeroed.
    pub stages: [StageSpan; PROFILE_STAGES],
}

// COMPILE-TIME GATE (64-bit): a 24-byte header + four 24-byte labeled
// spans. Profile growth is a wire-format change for downstream loggers.
#[cfg(target_pointer_width = "64")]
const _: () = {
    assert!(core::mem::size_of::<StageSpan>() == 24);
    assert!(core::mem::size_of::<ExecutionProfile>() == 120);
};

impl ExecutionProfile {
    /// A CPU clock was attached at arming time.
    #[inline]
    #[must_use]
    pub const fn has_cpu(&self) -> bool {
        self.flags & PROFILE_HAS_CPU != 0
    }

    /// A duration was clamped at `u32::MAX` microseconds.
    #[inline]
    #[must_use]
    pub const fn saturated(&self) -> bool {
        self.flags & PROFILE_SATURATED != 0
    }

    /// More than [`PROFILE_STAGES`] named stages were recorded.
    #[inline]
    #[must_use]
    pub const fn stage_overflow(&self) -> bool {
        self.flags & PROFILE_STAGE_OVERFLOW != 0
    }

    /// CPU time as a percentage of guard wall time (0–100, saturating).
    #[inline]
    #[must_use]
    pub fn cpu_utilization_pct(&self) -> u8 {
        if self.work_wall_us == 0 {
            return 0;
        }
        let pct = self.work_cpu_us as u64 * 100 / self.work_wall_us as u64;
        pct.min(100) as u8
    }

    /// Guard spent under 20% CPU while holding a slot: IO-starved, not
    /// compute-bound. Always `false` without a CPU clock.
    #[inline]
    #[must_use]
    pub fn is_io_starved(&self) -> bool {
        self.has_cpu() && self.cpu_utilization_pct() < 20
    }

    /// Longest recorded stage (`None` when no timed checkpoint ran).
    #[must_use]
    pub fn slowest_stage(&self) -> Option<StageSpan> {
        self.stage_slice().iter().copied().max_by_key(|s| s.wall_us)
    }

    /// Recorded stages; `stage_count` is caller-settable, so it is
    /// clamped to the fixed array to keep slicing panic-free.
    fn stage_slice(&self) -> &[StageSpan] {
        let n = (self.stage_count as usize).min(self.stages.len());
        &self.stages[..n]
    }

    /// ASCII profile line + one line per stage (`fmt::Write`, no allocation).
    pub fn write_summary(&self, out: &mut impl core::fmt::Write) -> core::fmt::Result {
        writeln!(
            out,
            "profile admit={}us dwell={}us work={}us cpu={}us({}%) settle={}us stages={}{}{}",
            self.admit_us,
            self.dwell_us,
            self.work_wall_us,
            self.work_cpu_us,
            self.cpu_utilization_pct(),
            self.settle_us,
            self.stage_count,
            if self.saturated() { " sat" } else { "" },
            if self.stage_overflow() {
                " overflow"
            } else {
                ""
            },
        )?;
        for span in self.stage_slice() {
            writeln!(
                out,
                "  {} {} {}us",
                span.label,
                match span.kind {
                    StageKind::Work => "work",
                    StageKind::Wait => "wait",
                },
                span.wall_us
            )?;
        }
        Ok(())
    }
}

/// Boxed profiling state owned by one guard (opt-in only).
struct ProfileState {
    wall: NanoClock,
    cpu: Option<NanoClock>,
    last_ns: u64,
    cpu_armed_ns: u64,
    admit_ns: u64,
    dwell_ns: u64,
    work_ns: u64,
    spans: [StageSpan; PROFILE_STAGES],
    count: u8,
    overflow: bool,
    saturated: bool,
    open_label: &'static str,
    open_kind: StageKind,
}

/// Nanoseconds to saturated microseconds.
#[inline]
fn to_us(ns: u64) -> u32 {
    (ns / 1_000).min(u32::MAX as u64) as u32
}

/// Streak trip shared by the settle paths (`TrackedGuard::settle_implicit`,
/// `TrackedGuard::check_timeout`) and by `SnubberNode::report`: when the
/// consecutive-failure streak reaches `trip_after_failures`, trip from
/// Closed (fresh trip — HalfOpen with the probe scheduled on the next
/// `enter`, trip counter +1) or schedule the probe from Open. A HalfOpen
/// breaker already has its probe — re-arming here would open a SECOND
/// probe and inflate `breaker_trips`. Caller holds the node lock.
fn streak_trip_locked(inner: &mut NodeInner) {
    let trips = inner.trip_after_failures;
    if trips == 0 || inner.admission.streak() < trips {
        return;
    }
    match inner.admission.breaker() {
        BreakerState::Closed => {
            if inner.admission.set_breaker(BreakerState::HalfOpen) {
                inner.half_open_probe = false;
                inner.stats.breaker_trips = inner.stats.breaker_trips.saturating_add(1);
            }
        }
        BreakerState::Open => {
            inner.admission.set_breaker(BreakerState::HalfOpen);
            inner.half_open_probe = false;
        }
        BreakerState::HalfOpen => {}
    }
}

impl ProfileState {
    fn new(
        wall: NanoClock,
        cpu: Option<NanoClock>,
        t_enter: u64,
        t_admit: u64,
        cpu_admit: u64,
        queue_wait_ms: u64,
    ) -> Self {
        Self {
            wall,
            cpu,
            last_ns: t_admit,
            cpu_armed_ns: cpu_admit,
            admit_ns: t_admit.saturating_sub(t_enter),
            dwell_ns: queue_wait_ms.saturating_mul(1_000_000),
            work_ns: 0,
            spans: [StageSpan::default(); PROFILE_STAGES],
            count: 0,
            overflow: false,
            saturated: false,
            open_label: "",
            open_kind: StageKind::Work,
        }
    }

    fn push_span(&mut self, label: &'static str, kind: StageKind, ns: u64) {
        if label.is_empty() {
            return;
        }
        if ns / 1_000 > u32::MAX as u64 {
            self.saturated = true;
        }
        let idx = self.count as usize;
        if idx < PROFILE_STAGES {
            self.spans[idx] = StageSpan {
                label,
                wall_us: to_us(ns),
                kind,
            };
            self.count += 1;
        } else {
            self.overflow = true;
        }
    }

    fn checkpoint(&mut self, now: u64, label: &'static str, kind: StageKind) {
        let delta = now.saturating_sub(self.last_ns);
        self.work_ns = self.work_ns.saturating_add(delta);
        let (prev_label, prev_kind) = (self.open_label, self.open_kind);
        self.push_span(prev_label, prev_kind, delta);
        self.last_ns = now;
        self.open_label = label;
        self.open_kind = kind;
    }

    fn snapshot_at(&self, now: u64, cpu_now: u64) -> ExecutionProfile {
        let trailing = now.saturating_sub(self.last_ns);
        let work_ns = self.work_ns.saturating_add(trailing);
        let mut stages = self.spans;
        let mut count = self.count;
        let mut overflow = self.overflow;
        if !self.open_label.is_empty() {
            if (count as usize) < PROFILE_STAGES {
                stages[count as usize] = StageSpan {
                    label: self.open_label,
                    wall_us: to_us(trailing),
                    kind: self.open_kind,
                };
                count += 1;
            } else {
                overflow = true;
            }
        }
        let mut flags = 0u16;
        if self.cpu.is_some() {
            flags |= PROFILE_HAS_CPU;
        }
        if overflow {
            flags |= PROFILE_STAGE_OVERFLOW;
        }
        let ceiling = u32::MAX as u64 * 1_000;
        if self.saturated || work_ns > ceiling || self.admit_ns > ceiling || self.dwell_ns > ceiling
        {
            flags |= PROFILE_SATURATED;
        }
        ExecutionProfile {
            admit_us: to_us(self.admit_ns),
            dwell_us: to_us(self.dwell_ns),
            work_wall_us: to_us(work_ns),
            work_cpu_us: if self.cpu.is_some() {
                to_us(cpu_now.saturating_sub(self.cpu_armed_ns))
            } else {
                0
            },
            settle_us: 0,
            stage_count: count,
            flags,
            stages,
        }
    }
}

/// Guard armed through a [`SnubberNode`]: records telemetry on settlement.
///
/// * `commit()` → `committed` saturating_add(1), breaker failure streak reset
///   (a probe success closes the breaker).
/// * `abort(reason)` → `explicit_aborts` saturating_add(1) (planned, no breaker trip).
/// * Implicit `Drop` → `implicit_drops` saturating_add(1) + `FaultRecord` with the
///   ARMING coordinates, breaker streak saturating_add(1), trip at the threshold.
/// * `check_timeout()` → cooperative watchdog: if the per-guard deadline
///   (see [`SnubberNodeBuilder::timeout_ms`]) passed, rolls back NOW,
///   fires the `Timeout` policy and returns `Err(Timeout)`.
///
/// Honest contract on hanging: a thread blocked INSIDE a Win32 call
/// cannot be preempted — `check_timeout` fires at the points the worker
/// CAN reach (loop iterations, progress emits). The node never spawns a
/// killer thread behind your back.
#[must_use = "a TrackedGuard that is never committed rolls back on drop -- bind it to a NAME (let _guard = ...), NEVER `let _ = ...`: the underscore drops it IMMEDIATELY, so the rollback runs right there and the slot is gone before the work starts"]
pub struct TrackedGuard<F: FnOnce()> {
    node: Arc<NodeLedger>,
    guard: Option<super::SnubberGuard<F>>,
    arming: FaultRecord,
    settled: bool,
    /// Canary law: dummy transit guard — settles to no-op, never runs
    /// rollback, never touches slots/breaker/wakers.
    is_passthrough: bool,
    is_probe: bool,
    priority: Priority,
    armed_at_ms: u64,
    rollback_budget_ms: u64,
    deadline_ms: u64,
    cpu_budget_ms: u64,
    stall_ceiling_ms: u64,
    cpu_sampler: Option<fn() -> u64>,
    /// Capture-capable sampler (thread handle, worker `AtomicU64`). Wins
    /// over the plain `fn` pointer when both are attached. The auto-trait
    /// bounds are part of the type: a bare `dyn Fn` would strip
    /// `UnwindSafe`/`RefUnwindSafe` from every `TrackedGuard` user.
    cpu_sampler_shared: Option<Arc<dyn Fn() -> u64 + Send + Sync + UnwindSafe + RefUnwindSafe>>,
    armed_cpu_ms: u64,
    stage: u32,
    stage_label: Option<&'static str>,
    /// Business correlation key (an `order_id`, ...): rides the lease
    /// event so the reaper knows WHAT to compensate without an external
    /// map. `0` = unset.
    context: u64,
    /// The in-place ASYNC compensation is IN FLIGHT.
    ///
    /// Set by `scoped_async` right before it awaits the compensation and
    /// cleared the moment the compensation finishes. A guard that DIES
    /// with this flag set lost its compensation MID-FLIGHT: whatever the
    /// compensation had already applied stays applied, and the reaper
    /// has to compensate AGAIN.
    ///
    /// The flag rides the lease event, so the reaper is told "compensate,
    /// and the previous attempt may have landed HALFWAY" instead of a
    /// plain "compensate". It lives on the guard on purpose: no mirror,
    /// no lock, no allocation, and no dependence on the order in which
    /// the dropped futures are torn down.
    compensation_in_flight: bool,
    queue_wait_ms: u64,
    retry_count: u32,
    /// Opt-in execution profile state. `None` on every default entry path:
    /// no clock is read and the guard carries one pointer-sized field.
    profile: Option<Box<ProfileState>>,
    /// Execution corridor copied from the node at admission (16 B, `Copy`).
    envelope: ExecutionEnvelope,
}

/// Watchdog outcome for [`TrackedGuard::check_timeout`].
#[must_use = "a TimedOut guard already settled (rollback ran) — propagate, never keep working"]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum TimeoutCheck {
    /// Within budget (or no deadline armed) — keep working.
    WithinBudget,
    /// Deadline passed: rollback RAN, `Timeout` policy fired.
    TimedOut,
    /// Wall lease blown AND CPU budget consumed: hot spin detected.
    /// Rollback RAN exactly like `TimedOut`; the variant tells the
    /// caller the iron was spinning, not sleeping.
    SpinDetected,
    /// Wall silence at/above the stall ceiling with no CPU growth:
    /// wedged lock, dead pipe, or over-long OS suspension. Rollback
    /// RAN exactly like `TimedOut`; the variant names the silence for
    /// the post-mortem dump.
    DeadlockSuspected,
}

/// What an UNCOMMITTED slot-ticket exit means on a node.
///
/// The crate's default law is fail-closed: a transaction that ends
/// without a verdict is a BUG, and the node books it exactly like a
/// forgotten guard (a [`FaultKind::ImplicitDrop`]). On an HTTP perimeter
/// that law is wrong: a client that hangs up is ordinary traffic, and
/// three CONSECUTIVE disconnects would take the whole node down.
///
/// The crate does not get more forgiving: it gets a DECLARED exit class.
/// The node declares it, the exit is COUNTED in its own lock-free column,
/// and it never touches the failure streak, never writes a
/// [`FaultRecord`], never takes the node mutex.
///
/// The policy governs the BARE DROP only -- the exit where NO code runs
/// (the disconnect). An explicit exit
/// ([`SlotPermit::cancel`], [`SlotPermit::fail`],
/// [`SlotPermit::commit`]) is always the caller's declared verdict.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum BenignExits {
    /// Fail-closed (the default): an uncommitted ticket exit is a bug.
    Strict,
    /// The exit is the CLIENT leaving: counted, benign, never a fault.
    ClientSide,
}

/// The lifecycle state of a ticket. Private: the four exits are the API.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum TicketState {
    /// Admitted, not settled.
    Armed,
    /// The work succeeded.
    Committed,
    /// The exit was booked as a fault.
    Failed,
    /// The client left (a benign exit).
    Cancelled,
}

/// The HTTP-perimeter slot ticket: one slot, one request, four exits./// The arming coordinates of a ticket: everything the constructor needs
/// that is not the node itself.
///
/// The ticket's constructor takes the NODE plus this bundle, so the
/// arming facts travel as ONE value instead of seven positional
/// arguments -- a call site that swapped `is_probe` and `passthrough`
/// would compile, and that is exactly the bug a bundle makes impossible.
pub(crate) struct TicketArming {
    /// The minted admission coordinates (the forensics of the exit).
    pub(crate) header: TransactionHeader,
    /// The admission site (the forensics of the exit).
    pub(crate) file: &'static str,
    /// The admission line.
    pub(crate) line: u32,
    /// The priority lane the slot was counted in.
    pub(crate) lane: usize,
    /// This ticket IS the half-open probe: its settle closes (or
    /// re-opens) the breaker.
    pub(crate) is_probe: bool,
    /// A pass-through node: the ticket books nothing.
    pub(crate) passthrough: bool,
}

/// The HTTP-perimeter slot ticket: one slot, one request, four exits.
///
/// A ticket is the DUMB primitive: it owns a bulkhead slot for the length
/// of one request, and it has exactly four ways to end:
///
/// * [`commit`](Self::commit) -- the work succeeded (the lock-free
///   settle: the committed column moves, the failure streak resets, the
///   slot is released or handed to a queued waiter);
/// * [`fail`](Self::fail) -- the BACKEND failed (the normal fault path:
///   the mutex, a [`FaultRecord`], the failure streak, the policy
///   table);
/// * [`cancel`](Self::cancel) -- the CLIENT left (a known 4xx): benign
///   -- one lock-free counter, no streak, no record, no mutex;
/// * a bare Drop -- nobody declared the exit. FAIL-CLOSED by default; on
///   a node built with [`BenignExits::ClientSide`] it is a client-side
///   exit instead.
///
/// The ticket is NOT `Clone`: a clone would release the slot twice. It
/// is `#[must_use]` for the same reason the guard is -- bind it to a
/// NAME, never `let _ = ...`.
///
/// The ticket keeps its OWN ledger (four columns, node-level methods):
/// the guard's columns describe guard transactions, and the cold frame
/// derives its depth from them -- a ticket's traffic must never grow
/// that depth. The OCCUPANCY stays shared: the ticket claims and
/// releases its slot in the same admission book as the guard, so
/// [`SnubberNode::in_flight`] stays exact for both primitives and the
/// bulkhead cannot lie.
#[must_use = "a SlotPermit holds a bulkhead slot -- bind it to a NAME, never let _ = ..."]
pub struct SlotPermit {
    /// The node: the ticket reaches the books through it.
    node: Arc<NodeLedger>,
    /// The minted admission coordinates (the forensics of the exit).
    header: TransactionHeader,
    /// The admission site (the forensics of the exit).
    file: &'static str,
    /// The admission line.
    line: u32,
    /// The priority lane the slot was counted in.
    lane: usize,
    /// The lifecycle state.
    state: TicketState,
    /// This ticket IS the half-open probe: its settle closes (or
    /// re-opens) the breaker.
    is_probe: bool,
    /// A pass-through node: the ticket books nothing.
    passthrough: bool,
}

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
    fn fault_record(&self, kind: FaultKind) -> FaultRecord {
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
    fn settle_benign(&mut self) {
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
    fn settle_fail_closed(&mut self) {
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

/// The admission slot, DETACHED from its guard.
///
/// A guard owns its slot until it settles -- but a settlement is not the
/// end of the TRANSACTION: when the node is bound to a reaper mailbox,
/// the compensation still has to run, and until it does the
/// transaction's EFFECT is still live. Releasing the slot at the
/// settlement would let the next arrival walk into the perimeter while
/// the compensation is still running -- the bulkhead would stop bounding
/// the live effect (and the node would look idle while the reaper still
/// has a tail).
///
/// So the slot travels INTO the lease delivery and comes home when the
/// reaper is done with it. The permit is the proof:
///
/// * it is NOT `Clone` -- a clone would release the slot twice;
/// * its `Drop` releases it EXACTLY once, whether the reaper finished the
///   compensation, died mid-flight, or the mailbox was too full to take
///   the delivery (the undelivered permit drops inside the send).
///
/// The slot therefore lives exactly as long as the compensation needs it,
/// and never longer: it cannot leak, and it cannot be released early by
/// accident.
#[must_use = "a LeasePermit holds a bulkhead slot -- keep it until the compensation is done"]
pub struct LeasePermit {
    node: Arc<NodeLedger>,
    lane: usize,
    /// The reaper ACKNOWLEDGED the compensation.
    ///
    /// The permit is dropped in two very different worlds: the reaper
    /// compensated and SAID SO (LeaseDelivery::settle_compensated), or the
    /// delivery was dropped without an acknowledgement (the reaper gave
    /// up, or the mailbox was full and nobody will compensate that
    /// transaction). The slot comes home either way -- but the node's
    /// books must NOT look the same, so the flag rides the permit and is
    /// booked when the permit dies.
    compensated: bool,
    /// The permit is a DELIVERY ticket only when a reaper is bound.
    ///
    /// On a node WITHOUT a reaper there is no delivery: nobody was ever
    /// going to compensate, and the compensation happened IN PLACE (the
    /// sync body ran, or the caller compensated by hand). The permit
    /// exists there only to bring the slot home -- so NEITHER delivery
    /// column may move. Booking an uncompensated delivery on a node that
    /// never had a reaper would be a false alarm: the node would sit at
    /// CRIT for a transaction it compensated itself.
    counted: bool,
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

/// Feed BOTH breaker modes from one settled outcome: reset the
/// consecutive streak on success, advance it + the windowed batch
/// on failure, trip by whichever mode fires first.
fn note_outcome(inner: &mut NodeInner, failed: bool) {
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
    fn rollback_stall_site(&self, elapsed_ms: u64) -> RollbackStallSite {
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
    fn release_profile(&mut self) {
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
    fn cpu_now(&self) -> u64 {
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
    fn settle_implicit(&mut self) {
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
    fn emit_lease(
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
    fn report_lease_overflow(&self) {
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

impl<F: FnOnce()> Drop for TrackedGuard<F> {
    fn drop(&mut self) {
        if self.settled {
            return;
        }
        // v0.1 guard runs the HARDWARE rollback first (Drop order:
        // fields drop after this body — but `guard` is an Option holding
        // the v0.1 guard; take + drop it explicitly for clarity).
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
        self.settle_implicit();
        if let Some(elapsed_ms) = stalled_ms {
            record_rollback_stall(&self.node, self.rollback_stall_site(elapsed_ms));
        }
    }
}

/// One-shot check: is stderr attached to a real console?
///
/// Safe [`std::io::IsTerminal`] probe (stable since Rust 1.70, matching
/// our MSRV) — no FFI, no `unsafe`, `#![forbid(unsafe_code)]` stays.
/// Called once per `console_node` construction, never per fault.
fn console_attached() -> bool {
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
fn needs_stamp(deadline_ms: u64) -> bool {
    deadline_ms > 0
}

/// Milliseconds since an admission stamp; `0` when no stamp was taken.
///
/// A guard armed inside the first millisecond of the process also reads 0
/// here — the same value a stamped-but-just-armed guard would report, so
/// the sentinel never invents a duration.
#[inline]
fn elapsed_since_stamp(armed_at_ms: u64) -> u64 {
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
fn refill_tokens(rate_last_ms: u64, tokens: f64, now: u64, rate: u32) -> (u64, f64) {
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

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
// tests exercise the panic paths on purpose; the unwinds ARE the contract
mod admission_math_tests {
    use super::{elapsed_since_stamp, needs_stamp, refill_tokens};

    #[test]
    fn no_deadline_takes_no_stamp() {
        assert!(!needs_stamp(0), "an unarmed guard must not read the clock");
        assert!(needs_stamp(1), "a deadline needs a stamp");
        assert_eq!(
            elapsed_since_stamp(0),
            0,
            "an unstamped guard reports no duration"
        );
    }

    #[test]
    fn bucket_stamp_never_moves_backwards() {
        let (mut last, mut tokens) = (1_000u64, 0.0f64);

        // A stamp older than the last refill must neither rewind the stamp
        // nor mint tokens; the pre-fix formula did both.
        (last, tokens) = refill_tokens(last, tokens, 900, 10);
        assert_eq!(last, 1_000, "stamp rewound");
        assert_eq!(tokens, 0.0, "out-of-order stamp minted tokens");

        // An in-order stamp refills exactly the elapsed 100 ms at 10/s.
        (last, tokens) = refill_tokens(last, tokens, 1_100, 10);
        assert_eq!(last, 1_100);
        assert!((tokens - 1.0).abs() < 1e-9, "tokens={tokens}");

        // Refill saturates at the one-second burst size.
        (last, tokens) = refill_tokens(last, tokens, 10_000, 10);
        assert_eq!(last, 10_000);
        assert!((tokens - 10.0).abs() < 1e-9, "tokens={tokens}");
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
// tests exercise the panic paths on purpose; the unwinds ARE the contract
mod async_poison_tests {
    use super::*;
    use std::future::Future;
    use std::sync::Arc;
    use std::task::{Context, Poll, Wake, Waker};

    struct NoopWake;

    impl Wake for NoopWake {
        fn wake(self: Arc<Self>) {}
    }

    /// A ledger poisoned by an unwinding foreign thread must not take the
    /// async engine down: `lock()` recovers the guard, counts the recovery
    /// and clamps slots, and the admission still settles through `commit`.
    #[test]
    fn async_admission_recovers_from_a_poisoned_ledger() {
        let node = SnubberNode::builder("poison/async")
            .max_in_flight(1)
            .build();
        let poisoner = node.clone();
        let poisoned = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = poisoner.inner.books.lock().unwrap();
            panic!("poison the ledger on purpose");
        }));
        assert!(poisoned.is_err(), "the poisoner must unwind");
        assert!(
            node.inner.books.is_poisoned(),
            "the ledger is really poisoned"
        );

        let waker = Waker::from(Arc::new(NoopWake));
        let mut cx = Context::from_waker(&waker);
        let mut fut = Box::pin(node.enter_async(1, 1, || {}));
        match fut.as_mut().poll(&mut cx) {
            Poll::Ready(Ok(guard)) => {
                guard.commit();
            }
            _ => panic!("async admission must recover from a poisoned ledger"),
        }
        let s = node.stats();
        assert!(s.poison_recoveries >= 1, "each recovery is counted");
        assert_eq!(s.committed, 1);
        assert_eq!(
            s.admission_total(),
            s.total_started + s.shed_total(),
            "conservation survives recovery"
        );
    }
}

#[cfg(all(test, feature = "std"))]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
// The law is about WHO owns the rollback clock — a race no public call can
// schedule, so it is pinned on the private stamp API.
mod rollback_clock_tests {
    use super::{rollback_body_slots, RollbackStamp, SnubberNode};
    use core::sync::atomic::Ordering;
    use std::time::Duration;

    /// The view names the OLDEST live body, and the age it reports is
    /// THAT body's age: two concurrent bodies, one clock, one owner.
    ///
    /// The pre-fix mirror kept `epoch`/`task_id`/`started_ms` as three
    /// node-global scalars: every `begin` overwrote the identity, so a
    /// watcher read body A's age next to body B's task id, and a stamp
    /// that outlived its body made the next body inherit a dead body's
    /// age (a false `RollbackStall`).
    #[test]
    fn the_oldest_live_body_owns_the_view() {
        let node = SnubberNode::builder("unit/rollback/oldest-owns")
            .max_in_flight(4)
            .rollback_budget_ms(1_000)
            .build();
        let ledger = &*node.inner;
        let mut older = RollbackStamp::begin(ledger, 1, 10, node.rollback_budget_ms());
        let mut younger = RollbackStamp::begin(ledger, 2, 20, node.rollback_budget_ms());
        assert_eq!(ledger.rollback.active.load(Ordering::Relaxed), 2);

        let phase = node.rollback_phase();
        assert!(phase.active, "both bodies run: {phase:?}");
        assert_eq!(
            (phase.epoch, phase.task_id),
            (1, 10),
            "the view names the OLDEST live body, not the newest: {phase:?}"
        );

        // The older body settles: the clock follows the survivor, with the
        // survivor's own identity.
        assert_eq!(
            older.finish(),
            None,
            "an instant body cannot overrun 1000 ms"
        );
        let phase = node.rollback_phase();
        assert!(phase.active, "the younger body still runs: {phase:?}");
        assert_eq!(
            (phase.epoch, phase.task_id),
            (2, 20),
            "the clock follows the survivor: {phase:?}"
        );

        assert_eq!(younger.finish(), None);
        let phase = node.rollback_phase();
        assert!(!phase.active, "no body, no phase: {phase:?}");
        assert_eq!(
            (phase.epoch, phase.task_id),
            (0, 0),
            "no body, no identity: {phase:?}"
        );
        assert_eq!(phase.elapsed_ms, 0, "no body, no age");
    }

    /// A settled body leaves NOTHING behind: the next body starts from
    /// zero instead of inheriting the dead body's age. That inheritance
    /// was the false `RollbackStall` — a body that finished long ago
    /// kept the clock running for every body that came after it.
    #[test]
    fn a_settled_body_leaves_no_age_behind() {
        let node = SnubberNode::builder("unit/rollback/no-inherited-age")
            .max_in_flight(4)
            .rollback_budget_ms(1_000)
            .build();
        let ledger = &*node.inner;
        let mut first = RollbackStamp::begin(ledger, 7, 70, node.rollback_budget_ms());
        std::thread::sleep(Duration::from_millis(60));
        let aged = node.rollback_phase().elapsed_ms;
        assert!(aged >= 40, "the first body is measurably old: {aged} ms");
        assert_eq!(first.finish(), None, "60 ms is inside a 1000 ms budget");

        let mut second = RollbackStamp::begin(ledger, 8, 80, node.rollback_budget_ms());
        let phase = node.rollback_phase();
        assert!(
            phase.elapsed_ms < 40,
            "the second body must start from zero, not inherit {aged} ms: {phase:?}"
        );
        assert_eq!(
            (phase.epoch, phase.task_id),
            (8, 80),
            "the view names the body that is actually running: {phase:?}"
        );
        assert_eq!(second.finish(), None);
        assert_eq!(node.rollback_phase().elapsed_ms, 0, "no body, no age");
    }

    /// A body that hangs keeps its OWN identity while younger bodies come
    /// and go around it: the mixed-telemetry defect (body A's age next to
    /// body B's task id) cannot come back, and a younger closer never
    /// touches the older body's clock.
    #[test]
    fn a_hung_body_keeps_its_own_identity() {
        let node = SnubberNode::builder("unit/rollback/hung-identity")
            .max_in_flight(4)
            .rollback_budget_ms(1_000)
            .build();
        let ledger = &*node.inner;
        let mut older = RollbackStamp::begin(ledger, 5, 50, node.rollback_budget_ms());
        let mut younger = RollbackStamp::begin(ledger, 6, 60, node.rollback_budget_ms());

        assert_eq!(younger.finish(), None);
        let phase = node.rollback_phase();
        assert_eq!(
            (phase.epoch, phase.task_id),
            (5, 50),
            "a younger closer must not rename the hung body: {phase:?}"
        );
        assert!(phase.active, "the hung body is still running: {phase:?}");

        assert_eq!(older.finish(), None);
        assert!(!node.rollback_phase().active, "both bodies settled");
    }

    /// The registry is sized after the node's own bulkhead, so an ordinary
    /// node never overflows it and the view is always exact.
    #[test]
    fn a_normal_node_never_overflows_the_registry() {
        let node = SnubberNode::builder("unit/rollback/no-overflow")
            .max_in_flight(4)
            .rollback_budget_ms(1_000)
            .build();
        let ledger = &*node.inner;
        let mut stamps = Vec::new();
        for index in 0..4u64 {
            stamps.push(RollbackStamp::begin(
                ledger,
                index + 1,
                index + 1,
                node.rollback_budget_ms(),
            ));
        }
        assert_eq!(
            node.rollback_phase().untracked,
            0,
            "four bodies fit a node built for four: {:?}",
            node.rollback_phase()
        );
        for mut stamp in stamps {
            assert_eq!(stamp.finish(), None);
        }
        assert_eq!(
            node.rollback_phase().untracked,
            0,
            "the counter is all-time"
        );
    }

    /// Honest overflow: a registry that is full COUNTS the body it could
    /// not hold instead of inventing an identity for it. The oldest live
    /// body is still named — the view degrades by saying less, never by
    /// saying something false.
    #[test]
    fn a_full_registry_counts_the_overflow_instead_of_guessing() {
        let node = SnubberNode::builder("unit/rollback/overflow")
            .max_in_flight(1)
            .rollback_budget_ms(1_000)
            .build();
        let ledger = &*node.inner;
        let capacity = rollback_body_slots(1);
        let mut stamps = Vec::new();
        for index in 0..=capacity {
            stamps.push(RollbackStamp::begin(
                ledger,
                index as u64 + 1,
                index as u64 + 1,
                node.rollback_budget_ms(),
            ));
        }
        let phase = node.rollback_phase();
        assert_eq!(phase.untracked, 1, "the overflow is counted: {phase:?}");
        assert_eq!(
            (phase.epoch, phase.task_id),
            (1, 1),
            "the oldest live body is still named: {phase:?}"
        );
        for mut stamp in stamps {
            assert_eq!(stamp.finish(), None);
        }
        assert!(!node.rollback_phase().active, "every body settled");
    }
}

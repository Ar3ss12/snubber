//! node.rs — Bulkhead node: bounded concurrency + circuit breaker + telemetry recorder.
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
//! Records & Types   -> src/node.rs           (// [ANCHOR: RECORDS])
//! Node Builder      -> src/node.rs           (// [ANCHOR: BUILDER])
//! Canonical Entries -> src/node/admission.rs (// [ANCHOR: CANONICAL_ENTRY])
//! Low-Level Entries -> src/node/admission.rs (// [ANCHOR: LOW_LEVEL_ENTRY])
//! Admission Core    -> src/node/admission.rs (// [ANCHOR: ADMISSION_PHASE])
//! Breaker & Stats   -> src/node/telemetry.rs (// [ANCHOR: BREAKER_STATS])
//!
//! MODULE MAP (the node is a TREE, not a file):
//!   src/node.rs           the TYPES -- the public surface stays here
//!   src/node/admission.rs the admission pipeline (PHASE A/B/C)
//!   src/node/settle.rs    the commit / abort / rollback paths
//!   src/node/telemetry.rs supervision, reporting, stats
//!   src/node/builder.rs   the builder and its presets
//!   src/node/books.rs     the counter books
//!   src/node/recording.rs the flight tape
//!   src/node/ledger.rs    the node ledger
//!   src/node/lock.rs      poison-tolerant lock access
//!   src/node/permits.rs   the permits
//!   src/node/profile.rs   the execution profile
//!   src/node/bodies.rs    the rollback bodies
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
use ledger::record_rollback_stall;
#[cfg(feature = "std")]
use std::collections::VecDeque;
#[cfg(feature = "std")]
use std::panic::{RefUnwindSafe, UnwindSafe};
#[cfg(feature = "std")]
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
#[cfg(feature = "std")]
use std::sync::{Arc, Mutex};

mod admission;
mod bodies;
mod books;
mod builder;
mod ledger;
mod lock;
mod permits;
mod profile;
mod recording;
mod settle;
mod telemetry;

/// Poison-tolerant lock access. The trait lives with the node because it
/// needs one: it adapts `lock_poison_tolerant` for a foreign mutex.
pub use lock::SafeLockExt;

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

/// One parked `enter_async` admission: the task's waker plus the future's
/// handshake state. The state gives every parked future a unique identity
/// (`Arc` pointer equality): `EvictOldest` marks it and wakes the task so
/// it re-polls into an honest `QueueFull` error instead of hanging as a
/// zombie, and a dropped future deregisters exactly its own entry.
struct ParkedWaiter {
    waker: core::task::Waker,
    state: Arc<WaiterState>,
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

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
// tests exercise the panic paths on purpose; the unwinds ARE the contract
mod admission_math_tests {
    use super::settle::{elapsed_since_stamp, needs_stamp, refill_tokens};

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
        let mut fut = std::pin::pin!(node.enter_async(1, 1, || {}));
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
    use super::bodies::rollback_body_slots;
    use super::{RollbackStamp, SnubberNode};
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

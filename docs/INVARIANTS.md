# Mathematical Invariants & Verification Protocol

`snubber` is designed around strict deterministic guarantees. Unlike best-effort resilience wrappers, its core state machine enforces formal bounds on resource allocation, concurrency limits, and state transitions under abnormal termination (including panics, thread cancellation, and external process kills).

---

## 1. Core Invariants

The state machine of `snubber` guarantees that the following forty-six invariants hold unconditionally under Safe Rust (Invariants 1–4 are the core machine; 5–46 extend the guarantee to clocks, locks, telemetry, impedance, reclaim, parsing, API evolution, async liveness, the erased slot law, the node name, the admission book, the settle, the park handshake, the queue order, the token payload, ONE owner per failure, the resource hand-off, the slot that outlives the death and the interruption the reaper must know about, the capacity of the reaper mailbox, the declared exit class of the perimeter ticket, the queued ticket's place, the breaker's own switch, the tape's ring):

### Invariant 1: Conservation of Admissions
At any point in time, the sum of all terminal and active states equals the total number of attempted admissions:

$$\text{Attempts} = \text{Admitted} + \text{BulkheadFull} + \text{BreakerOpen} + \text{StaleEpoch} + \text{RateLimited} + \text{InvariantBreach}$$

where `BulkheadFull` folds the async `QueueFull` verdict in (the queue is part of the bulkhead), and async `QueueTtlExpired` attempts settle as `Timeout` (a timed-out attempt, not a shed one). Memory-pressure refusals are counted **before** the perimeter in their own lock-free column and are therefore not part of the perimeter equation. The same law covers re-entrant admission from a node's own rollback thread: those attempts are mirrored in `rollback_phase().reentries` before the perimeter; under `RollbackReentrancy::Refuse` they are refused there (`EnterError::RollbackReentrant`) and stay outside the equation, while under the default `Allow` they continue into the perimeter and are counted by the usual columns too. No request is silently dropped, double-counted, or lost during state transitions, even under high-concurrency races.

### Invariant 2: Strict Slot Containment (Zero Leaks)
For any `SnubberNode` configured with capacity $C$:

$$0 \le \text{in\_flight}(t) \le C \quad \forall t$$

with one deliberate, documented exception: under `OverflowPolicy::EvictOldest` a saturated node overbooks by one ($C + 1$) to admit the newest caller; the displaced owner's slot is released by its own settlement (implicit drop → `EvictedOldest` column), so the overbooking is transient and never stacks. The $C + 1$ ceiling is enforced at admission (fixed in 0.6.4): a caller arriving while the overbook slot is already taken is refused with `BulkheadFull` — a second overbook would be erased from `in_flight` by the hard slot clamp while the live guard kept its real slot, desynchronizing `lane_in_flight` from `in_flight` and permanently disabling the preemption victim predicate (policy-dependent: `lane_in_flight[0] = in_flight` under the default `BackgroundOnly`, an empty `lane_in_flight[senior..]` slice under `StrictSenior`).

When all caller threads or async tasks complete (whether through `commit()`, explicit `abort()`, implicit RAII drop, or panic unwinding), the active lease count strictly returns to zero:

$$\lim_{t \to \infty} \text{in\_flight} = 0 \quad (\text{quiescent state})$$

No orphaned slot or leaked permit can permanently reduce node capacity.

The erased path names its slot decision in the type. `arm_probe`,
`arm_probe_auto` and `arm_supervised_probe` return
`ErasedGuard<ProbeSlot>` (released at entry);
`enter_erased` / `enter_erased_auto` return
`ErasedGuard<HoldingSlot>` (booked until `commit()` / `abort()` /
`Drop`). `SlotKind` is sealed, so no third kind can claim either lifetime,
and one `arm_erased::<K>` reads `K::HOLDS_SLOT` — the returned type and the
slot decision are the same fact, not two that can drift. A signature that
needs the booked slot refuses a probe at compile time (`src/erased.rs`,
the two `compile_fail` fences).

### Invariant 3: Single-Shot Rollback Guarantee
For any acquired guard or lease:
- The registered rollback routine is invoked **at most once**.
- A successful `commit()` permanently disarms the rollback.
- An `abort()` or unwinding `Drop` triggers the rollback exactly once.
- Double-drop, nested unwinding, or re-entrant drops are mathematically unreachable.

### Invariant 4: Bounded Pipe Drain under Process Termination
In the multi-process supervisor (Layer 4), when a monitored child process terminates abnormally via `SIGKILL` or `TerminateProcess`:
- The supervisor guarantees reader termination within a strictly bounded window (`DEFAULT_EOF_GRACE_MS` = 250 ms; overridable per pool via `PoolConfig::with_eof_grace`).
- Pipe handles are closed without kernel deadlocks or thread starvation.
- The external reservation held on behalf of the child is released unconditionally.

### Invariant 5: Monotonic Hang Clock + Settled Spin Verdict
For any armed guard with a wall lease (`timeout_ms > 0`):
- The clock never moves backwards: NTP sync, DST change, or manual
  edits cannot un-expire a deadline or rewind `elapsed_ms`
  (boot-relative `Instant` on `std`, `MonotonicMs` tick on firmware —
  never `SystemTime`).
- `check_timeout` settles a blown wall lease exactly once (rollback runs
  once, `Timeout` policy fires once, slot returns once) with a verdict
  from pure `classify_stall` math: `SleepBlocked` when CPU stood still
  (syscall / `Condvar` / deadlocked `Mutex`), `CpuSpin` only when
  `cpu_delta >= cpu_budget_ms` (`0` = wall-only, never spin).

### Invariant 6: Zero-Nesting Locks (Deadlock Impossibility)
`SnubberNode`'s lock NEVER nests inside `TaskConduit`'s lock, and vice
versa. Cross-module calls happen only AFTER `drop(guard)` (open-call):
wakers fire outside the node lock, the conduit never arms guards.
Nested locks (ABBA) are the only remaining deadlock class, so the law
is enforced by `tests/lock_hierarchy.rs` as a grep-gate (doc-comments
stripped, code hits trip).
The same open-call discipline covers ROLLBACK bodies: every `rollback()`
call site runs with the ledger released, which is why re-entering the
node from a rollback returns instead of deadlocking (`scoped` refuses at
capacity with `BulkheadFull`, async parks as `Pending`, erased scopes are
granted because their slot was released at admission). The invariant is
about OUR lock; a rollback that re-takes a FOREIGN mutex the caller's
`work()` already holds hangs anyway: no counter books it, and only an
external `watchdog::poll_rollback_node` names the still-active body.
The open-call window itself is observable from any thread without the
lock: `SnubberNode::rollback_phase()` reads plain atomics (one registry
slot per live body, a clock stamp only when `rollback_budget_ms` is armed)
and names the `epoch`/`task_id` of the OLDEST live body — the body whose
slot the bulkhead is still holding. `tests/rollback_guardrails.rs` pins
the parked, overrun and unarmed cases, `tests/rollback_phase.rs` pins the
concurrent ones.
The rollback half of the law is a static gate, not a hope:
`tests/lock_hierarchy.rs::rollback_bodies_never_run_under_the_node_lock`
scans every pinned invocation site (13, across `src/lib.rs`,
`src/erased.rs`, the `node` module) and trips if any lock taken earlier in the
same function is still held when user code runs; the site inventory count
itself is asserted, so a renamed or reformatted call site fails the gate
instead of silently shrinking it.
An overrun of `rollback_budget_ms` is a named fault, not silence: the
body that RETURNED after its budget lands in
`reported[FaultKind::RollbackStall]`, `last_fault`, the flight ring and
the default `Warn` policy; a body that panics mints no verdict (an unwind
is not a measurement). Re-entrant admission is a policy, never a
deadlock: `RollbackReentrancy::Allow` (default) admits or refuses by the
usual rules and counts in `rollback_phase().reentries`, while `Refuse` returns
`EnterError::RollbackReentrant` BEFORE any lock on the per-thread marker
(thread identity exists only under `std`; the policy is inert on
`no_std`).

### Invariant 7: Pulse Lag Is Never Silent (Black-Box Trace)
Every missed `WorkerPulse` verdict recorded via
`SnubberNode::note_pulse_stall(lag_ms)` lands in the cold frame:
`Snapshot.pulse_stalls` / `max_pulse_lag_ms` (the pulse fields, 512 B kept) and
fires `AnomalyKind::PulseStall` (`pulse_stall`, ignores `min_sample`
like desync). A post-mortem dump answers "did it lag?" with
`[DIAG 0x… <node> pulse_stall <lag>%]` instead of "0 errors".

### Invariant 8: Memory Pressure Is a Refusal, Never a Fault
External RSS samples (`SnubberNode::note_memory_kb`, `MemoryPolicy::note`)
only move a `Copy` verdict; the crate never measures memory itself.
- Above `soft_kb` every new admission fails `EnterError::MemoryPressure`
  from ONE relaxed atomic load taken BEFORE the node mutex — a pressured
  node never contends with its sampler or a snapshotter, and in-flight
  guards keep running to settle (cooperative drain).
- The refusal has its own column (`memory_rejections`): it never enters
  the failure window, never moves `failure_streak`, and never trips the
  breaker. `retry_after_ms()` is a fixed 1000 ms (`Refusal::Backoff`).
- A hard kill exists only on the supervisor side, only at `used >= hard_kb`,
  and is stamped `DeathCause::MemoryLimit`; soft crossings never kill.
- `hard < soft` is clamped up to `soft`, so no configuration can skip the
  drain phase.
- `soft` is a level, not a deadline: `hard - soft` is the allocator's
  headroom, and the hard kill fires on the first sampler tick (10 ms) at or
  above `hard`. A checkpoint that allocates a second copy of the state does
  not get time to flush; it dies inside the allocation.
- `StateDigest` is a 64 B ticket, not storage. The crate guarantees one
  CRC32 over the 64 bytes and a 3-frame (24/24/16 B) transport where torn
  or mismatched frames are dropped; serialization, the fixed 64 KiB buffer,
  tmp + `sync_all` + `rename`, page-cache eviction (`posix_fadvise`) and
  validation of the file body are app-owned. A kill mid-write leaves no
  sealed file, hence no valid ticket.
- A leak is judged by its derivative, never its level: `MemoryTrend<N>::sample`
  records a sample and `MemoryTrend<N>::verdict` reports a growth only for a
  FULL ring in which nothing fell, and a sample below its predecessor clears
  the window. An EQUAL sample does not clear it: RSS moves in allocator
  steps, so a plateau is not a fall — a caller with a noisy counter arms a
  noise floor (`with_noise_kb`), and a fall of at most that much keeps the
  window alive. A rising 2 MiB step is not a leak at any
  absolute size, and an oscillation is not evidence, so neither `soft_kb` nor
  a single high sample can be dressed up as one. `N` and the trip mark are
  caller policy; `N = 0` and `trip_kb == 0` are disabled, not "zero bytes".
- One type per concept: the ring is crate-internal. The public owners are
  `MemoryTrend<N>` (bytes) and `HandleWatch<N>` (counts), and the one public
  answer is `MemoryReport { level, trend }` — a `MemoryVerdict` and a
  `LeakClassification`. Both halves are computed on every call, so the level
  can never mask the trend (0.7's single verdict reported `Soft` before it
  read the window); `is_pressured()` is the OR, `code()` picks the more
  urgent half. A leaf is `Ok`, which is the truth: the process is under both
  limits, it is only going up. Rates are computed only from a span the
  caller supplied (`interval_ms > 0`, `N >= 2`) — otherwise `None`, never
  invented.
- `LeakClassification::Sawtooth` is the honest gap in that rule: a window
  that climbs and drops never trips the mark, and the shape is
  named instead of invisible. Naming it is not a verdict — the crate says
  what the window looks like, the caller decides whether that is a fault.
- `LeakClassification::Advisory` is the early half of the same honesty and
  still not a verdict: a partial window that never fell, for at least three
  samples and at least half of `N`, whose growth projected across a full
  window would cross the trip mark. Only a full window may latch, so
  `is_rising()` / `is_leaking()` / `is_pressured()` are all blind to it by
  construction; its rate divides by the intervals it actually holds
  (`samples - 1`), never by `N - 1`.
- A leaked handle is invisible to RSS, so `HandleWatch<N>` applies the same
  derivative to an externally sampled count (handles, fds, sockets). An
  unreadable probe returns `None` and records nothing: substituting `0`
  would be a false dip that clears the window and disarms the detector on
  the one host whose probe failed. The crate never reads a count itself —
  same seam as `note_memory_kb`, one caller-supplied closure.

### Invariant 9: Impedance Is Explicit (One Slot, Two Walls)
Mismatched producer/consumer rates are handled by named primitives, never
by an accidental unbounded queue.
- `ConflateSender` retains at most ONE unsampled value. A publish into an
  occupied slot replaces it and increments `conflated`; `publish` returns
  that fact. Over any window
  `published == taken + conflated + occupied`, where `occupied` is 0 or 1.
  The counter is a monotonic relaxed load, the payload carries no `Clone`
  bound, and a producer never blocks on the consumer.
- `ExecutionEnvelope` is a 16 B `Copy` header: min/max wall µs and min/max
  payload bytes. `0` disables one bound; `max < min` raises the ceiling to
  the floor; bounds are inclusive. The wall half is judged only for
  profiled guards (`work_wall_us`); the payload half is exact for any
  guard from the caller's byte count.
- A floor or ceiling miss ticks `envelope_underflows` /
  `envelope_overflows` and nothing else: it never feeds the breaker, never
  changes `SnubberEvent`, never enters the 512 B `Snapshot` frame, and
  never turns a committed transaction into a failure.
- The harness is deterministic: the same seed produces the same payload
  sequence, and an injected clock produces exact microseconds. A burst is
  a non-overlapping run of `burst_len` consecutive samples strictly above
  the median.

### Invariant 10: Complete Resource Reclaim on Settlement (Zero-Leak Gate)

Every settlement path — `commit()`, `abort()`, `check_timeout()`, or an
implicit `Drop` — MUST deallocate every owned guard field: the
`Arc<Mutex<NodeInner>>` reference, the captured rollback closure and any
boxed profile state. Disarming the rollback by calling `mem::forget(self)`
is an architectural defect: it suppresses drop glue for the whole struct,
so the `Arc` refcount never returns to 1 and the node's backing allocation
outlives every transaction.

- Settlement state lives in an internal `settled: bool` flag plus
  `Option::take()` on single-owner fields. No settlement path may bypass
  field destruction; the guard leaves scope normally and the compiler emits
  full drop glue.
- Net heap delta per settled transaction is exactly **0 bytes**: 100,000
  `enter_auto` → `commit` cycles followed by the node's drop must restore
  the allocator baseline (`tests/guard_alloc_budget.rs`). The same gate
  covers Layer 1: 250,000 `SnubberGuard` / `ErasedGuard` settle cycles
  whose closures own a heap payload, including node erased commit and abort
  cycles, restore the thread's heap baseline.
- Reintroducing one `mem::forget(self)` shows up as a stranded
  `NodeInner` allocation (1,648 B in the reference build; measured with
  `CARGO_TARGET_DIR=target/sizecheck RUSTFLAGS="-Zprint-type-sizes"
  cargo +nightly-2026-10-09 rustc --lib --all-features` — the log also
  reads `Mutex<NodeInner>: 1,656 B`, `ArcInner<…>: 1,672 B`), not as a
  statistic drift — and gate 7/7 plus `#![deny(clippy::mem_forget)]`
  reject the call before it builds.
- Closure ownership is observable: `Arc::strong_count` on a captured
  handle must return to 1 after commit, abort, timeout and implicit drop,
  and the admission slot must be reusable (`tests/guard_settle_reclaim.rs`).
- The out-of-process harness enforces the runtime ceiling: supervisor
  private-memory growth above `--MaxGrowthMb` / `--max-growth-mb`
  (default 2.0 MB) fails the run even when every token was rescued.
- The multi-lineage harness gates per-lane handle growth
  (`-MaxHandleGrowth` / `--max-handle-growth`, default 16) alongside private
  growth; first, peak and last samples are reported so a one-off warm-up
  delta is visible. Descriptor sampling reads `/proc/<pid>/fd` on Linux and
  `lsof -nP -p <pid> -F f` on macOS, so the gate applies on both runners.
  Where neither source exists the check is reported as a skip, and a skip
  fails the verdict: reduced coverage is never a pass.
- Every reap is classified: **true ambush** (armed token left at death),
  **clean escape** (a commit was seen), or **stillborn** (no commit and no
  armed token). `-ArmedHold` / `--armed-hold` publishes the worker pid only
  after the first arm frame, so `-MinAmbushPct 70` / `--min-ambush-pct 70`
  proves the killer terminates armed workers instead of shooting during
  process startup.
- The armed TABLE is settled per entry: `OP_COMMIT` clears the entry whose
  `task` the frame names, and leaves every other entry in place while still
  counting the frame. Clearing unconditionally let one transaction's commit
  erase another transaction's rescue token, which reported a genuine ambush
  as a clean escape and skipped the emergency handler. The table holds EVERY
  un-settled transaction of that pipe (ceiling
  `snubber::ARMED_SLOTS_MAX`), so a second arm can no longer replace the
  first — a lost arm is a lost rescue, silently. `take_armed_all()` hands
  back all of them, oldest first; an arm beyond the ceiling is REFUSED and
  counted (`arm_overflow()`) — and that transaction LOSES its rescue, so
  the ceiling bounds one pipe's concurrent un-settled transactions. `task` ids
  must stay unique per un-settled transaction because the frame carries no
  generation.
  Tripwires: `a_commit_settles_only_the_arm_it_names`,
  `sequential_arms_settle_on_their_own_commit`,
  `a_lone_commit_neither_arms_nor_settles`,
  `two_arms_on_one_pipe_are_both_rescuable`,
  `a_foreign_commit_cannot_turn_an_ambush_into_an_escape`.
- The two wire formats carry DIFFERENT magics: `TOKEN_MAGIC` (`b"SNUB"`)
  for the 44 B token frame and `SNAPSHOT_MAGIC` (`b"SNAP"`) for the 512 B
  snapshot. They shared one literal once, and a snapshot landing in the
  token pipe parsed as a token — a forged commit, and (with an unknown
  opcode) a forged arm. The read side still accepts the legacy snapshot
  magic, so a snapshot written by an older crate loads. Tripwires:
  `the_snapshot_magic_is_not_the_token_magic`,
  `a_snapshot_frame_in_the_token_pipe_never_arms`.
- Every wire frame carries a SEAL: the last four payload bytes hold a CRC32
  over the rest of the body. A frame whose seal does not match is NOT a
  frame — it is dropped and counted (`crc_failures()`), so ordinary output
  that happens to carry the `SNUB` magic (a log line, the crate's own 512 B
  snapshot frame) can no longer arm a garbage emergency token. The wire
  version is learned from the FIRST frame: a sealed frame means the current
  wire (a later zero-seal frame is dropped), a zero-seal frame means an
  older child (accepted for compatibility, counted in
  `legacy_frames()`). The seal is ERROR DETECTION, not authentication: a
  producer that recomputes the CRC produces a valid frame.
  Tripwires: `a_log_line_carrying_the_magic_never_arms`,
  `a_snapshot_frame_in_the_token_pipe_never_arms`,
  `a_frame_with_a_broken_seal_is_dropped`,
  `a_legacy_frame_is_accepted_and_counted`,
  `a_sealed_stream_drops_a_later_zero_seal_frame`,
  `a_resealed_forgery_is_accepted_by_design`.
- The POSIX harness verifies process identity before `SIGKILL`: starttime
  plus image basename from `/proc/<pid>/stat` and `/proc/<pid>/exe` (Linux)
  or `ps -o lstart=,comm=` (macOS). A failed read is never cached, a killed
  pid drops its cached identity, and supervisor pids are excluded, so a
  recycled pid or a stale pid file cannot redirect a kill.
- In `WorkerPool`, every worker owns a private `PipeDrain`: a lane's
  `take_armed()` can only return a token emitted on that lane's pipe, so no
  rescue token crosses lanes.
- A lane's generation is bumped exactly once per reported death
  (`note_death` is the only bump site); no other lane's clock moves, and a
  reap hands the successor the post-bump generation.
- Pool conservation: `ambush + escape + stillborn + deadlocks == reaps` per
  lane and in the totals. `deadlocks` (no EOF inside `eof_grace_ms`) is a
  fourth honest bucket — never folded into the other three — and
  `PoolReport::healthy()` requires it to be zero.
- Restart math is per lane: one lane's crash storm (`GiveUp`) cannot stop,
  restart or delay another lane. The memory watch resets on `attach`, so a
  previous child's peak cannot euthanize its successor, and a reap or
  memory sample on an idle lane returns `NoWorkerAttached` instead of a
  silent zero.
- A lane lease (`expired(lease_ms)`) is measured from a frame's boot-relative
  timestamp; "no frame ever parsed" is tracked by a separate `seen` flag, so
  timestamp `0` (a frame parsed at process start) is not mistaken for
  silence. `hard < soft` clamps up, so the drain phase always exists.
- `WorkerPool::expired_lanes(lease_ms)` is a read-only sweep: it names a lane
  only when that lane's pipe is alive, was seen at least once, and has been
  silent past the lease. It takes each lane's state lock separately, never
  touches a child and never mutates counters, so a monitor thread can call it
  while every lane waiter is blocked in `child.wait()`.

### Invariant 11: Chunking-Independent Parsing (Feed Equivalence)
`PipeDrain::feed` is the same scanner as the reader-thread path, so frame
delivery cannot depend on how the transport sliced the stream:

- For any partition of the same byte stream, `feed` delivers the same
  sequence of `ProcessToken`s and the same `frames` / `arms` / `commits`
  counters as `drain_sync` over the whole stream.
- A partial frame is retained across calls: bytes are neither dropped nor
  duplicated at a chunk boundary. Bytes inside a 40-byte body are opaque
  (inserting garbage mutates that token, never starts a nested frame); the
  next `SNUB` magic re-synchronizes.
- `feed` returns exactly the number of frames completed by that call.
- `finish()` is the only EOF source for a manual drain: idempotent,
  thread-safe, discards a torn tail, and makes every later `feed` return
  zero without mutating state.
- The injected `ClockFn` is the only time source of a drain: `idle_ms`,
  `expired` and the pool EOF grace read the same counter, so a fake clock
  reproduces lease and deadlock verdicts without wall time.
- `ProcessToken::write_to` / `StateDigest::write_to` emit the identical
  bytes as `to_bytes()` / `to_frames()`, so a sink round-trip through
  `feed` yields the same counters and rescue classification as stdout.

### Invariant 12: Public API Extensibility Contract (0.6.0)

The public verdict surface evolves additively and honestly:

- Error/classification enums (`EnterError`, `FaultKind`, `AnomalyKind`,
  `ReapClass`, `RestartDecision`, `Directive`, `Refusal`, `GateError`,
  `MemoryVerdict`, `DeathCause`, `GatewaySendError`,
  `GatewayRecvError`, `PoolError`, `IsrPushError`, `StallKind`,
  `TimeVerdict`, `PayloadVerdict`, `SnapshotError`, `BreakerState`,
  `SnubberError`, `StageKind`, `TimeoutCheck`) are `#[non_exhaustive]`:
  a new variant is additive semver, and downstream matches must carry a
  `_` arm. Internal (defining-crate) matches stay exhaustive — the
  attribute binds only downstream crates, and a wildcard there would be
  unreachable code.
- New variants are APPENDED LAST. Declaration order is caller-visible
  through `as` casts, and `cargo-semver-checks` reports an insertion as
  `enum_no_repr_variant_discriminant_changed` (it caught
  `StallKind::RollbackStall` inserted before `DeadlockStall`, moving the
  latter from 3 to 4). `RollbackStall` is declared after `DeadlockStall`,
  and `tests/rollback_guardrails.rs` pins `[0, 1, 2, 3, 4]` locally so a
  machine without the semver tool still sees the break.
- Existing constructible structs are never extended. `SnubberStats` has
  public fields and `Default`, so downstream code can build it with a
  struct literal: an added field — public or private — is
  `constructible_struct_adds_field` (major), and `#[non_exhaustive]`
  would itself be breaking. New telemetry goes into a new
  `#[non_exhaustive]` view (`RollbackPhase`), never into an existing
  struct.
- The surface is CHECKED, not promised: `tests/api_surface.rs` diffs the
  crate's public surface (the parameter and return types, a where-clause
  bound, a type alias' target, a public field's type, an enum variant's
  type, a re-export) against the LAST RELEASE TAG, and every removed or
  changed item must be NAMED in the CHANGELOG's api-breaks block or the
  suite is RED. The semver tool has no lint for a changed return type and
  none for a type alias, so that class is the surface gate's own
  (Invariant 41).
- Foreign hooks never run under the node lock. `friction_fn` /
  `friction_fn_ptr` / `pressure_fn` handlers are stored as
  `Arc<dyn Fn + Send + Sync>`, cloned (one atomic increment) under the
  lock and invoked after it is dropped; a handler may re-enter the node
  without deadlock.
- Node identity is dynamic without touching the `Copy` telemetry frames:
  `NodeName::{Static, Owned}` clones as a fat-pointer copy or one `Arc`
  increment; `Snapshot`, `MetricSample` and `Anomaly` carry a
  `NodeLabel` — the node NAME inline (23 visible bytes + a hash of the
  full name), so a runtime-named node is visible in the export instead of
  a marker. The wire headers keep `&'static str`.
- Format ceilings are published constants, not accidents:
  `Priority::COUNT` (3), `FaultKind::COUNT` (14),
  `PROFILE_STAGES` (4), `ISR_RING_CAP` (16),
  `TOKEN_PAYLOAD_LEN` (28) / `TOKEN_BODY_LEN` (40), `SNAPSHOT_LEN`
  (512), `DEFAULT_EOF_GRACE_MS` (250). Each is compile-asserted in the
  source; changing one is a wire-format version bump. `FaultKind::COUNT`
  sizes the `Snapshot::reported` tail, so a new kind is a snapshot
  version bump (v6 grew the tail to 14 for `RollbackStall`; the frame
  stays 512 B and older frames refuse as `BadVersion`).
- The cold frame carries the flight tape: `SNAPSHOT_TAPE_CAP` (6) cells at
  `SNAPSHOT_TAPE_OFFSET` (330), `len` u8 + `next` u8 + 6 × 24 B, ending at
  476 ≤ 508 and compile-asserted against both the CRC region and the flag
  offset. The tape is the one field the app fills; a decode clamps a
  hostile `len`/`next` to the ring instead of trusting the bytes.
- `Supervisor::..._argv(&[String])` variants run the supervisor loop on
  an explicit argument vector; without `--supervisor` or with the worker
  flag present they return `false` before spawning anything.

---

### Invariant 13: Parked-Waiter and Probe Liveness (0.6.1)
Every blocking mechanism in the crate must be WOKEN or DEREGISTERED, never
silently abandoned:
- Gateway depth: every successful send adds exactly 1, every take subtracts
  exactly 1 (signed arithmetic). After a full drain the counter is exactly 0
  and the throttle latch is clear — drift is impossible by construction.
  The latch re-reads the depth after it raises the flag, so a producer that
  was descheduled between the depth bump and the store cannot leave the
  latch set on an already-drained queue.
- A parked `enter_async` waiter is woken by settlement OR removed by its
  future's `Drop`. The `EvictOldest` victim is woken and re-polls into
  `Err(EnterError::QueueFull)` — no zombie tasks, no wake/evict livelock.
- `check_timeout` on a half-open probe counts the timeout as probe failure:
  the breaker re-opens and the probe slot is released.
- `EpochGate` adopts a NEW generation unconditionally (epoch 0 included) —
  a rebooted client's first packet is never dropped.
- Conduit sync notifications (`resume`, `send_directive`) are issued while
  holding the `cancel_reason` mutex the waiter holds across its
  check-to-park window — a notification cannot land in the gap.
- A pool lane's generation bumps BEFORE its EOF grace wait: a successor
  attaching inside the window never inherits the dead child's generation.

Verification: `cargo test --test channel --test async_primitives --test circuit_breaker --test conduit --test supervisor_pool`

### Invariant 14: A Rollback Phase Is Never Silent When a Budget Is Armed

The node cannot cancel a rollback body (`#![forbid(unsafe_code)]`; no
library may kill a caller thread), so the guarantee is detect-and-report:
- While the body runs, `SnubberNode::rollback_phase()` answers from any
  thread with no lock and no allocation (`active`, `epoch`, `task_id`,
  `reentries`, `untracked`, and — when `rollback_budget_ms` is armed —
  `elapsed_ms`, `max_ms`, `stalls`).
- When the body RETURNS past its budget, the node books the overrun as
  `FaultKind::RollbackStall` (Invariant 6).
- While the body is STILL running past its budget,
  `watchdog::poll_rollback_node(node)` returns
  `RollbackStall { epoch, task_id, elapsed_ms, budget_ms }`, timed against
  the budget the node was built with (`node.rollback_budget_ms()`), so a
  watcher cannot drift from the builder. It is a pure read: it books no
  counter, appends no flight entry and mints no fault. The observer
  supplies the cadence; the node supplies the clock and the threshold.
  `poll_rollback(node, budget_ms)` keeps the 0.6 shape with the threshold
  from the caller, for an observer that outranks the builder.
- The clock has one owner: without `rollback_budget_ms` the phase reports
  `active` but `elapsed_ms == 0`, and neither form returns a verdict
  instead of inventing age. The `no_std` build keeps the same law; the
  observer itself lives under `std` (it needs no more than a thread the
  caller already has).
- The clock belongs to a BODY, not to the node. The pre-0.7.7 mirror kept
  `epoch`, `task_id` and the clock stamp as three NODE-GLOBAL scalars:
  every `begin` overwrote the identity, and the stamp was written once per
  busy period and never cleared — so with `max_in_flight > 1` the watchdog
  could read body A's age next to body B's task id, and a body that began
  while another one was alive inherited the FIRST body's start (a false
  `RollbackStall` for a body that never ran long). The mirror now holds a
  REGISTRY of live bodies: one slot each, released when the body settles.
  The view answers with the OLDEST live body, so an age and an identity
  always belong to the same transaction, and a settled body can never lend
  its age to the next one. Per-body billing (`max_ms`, `stalls`) still
  uses that body's own start. Tripwires: `the_oldest_live_body_owns_the_view`,
  `a_settled_body_leaves_no_age_behind`,
  `a_hung_body_keeps_its_own_identity` (unit, the `node` module) and
  `tests/rollback_phase.rs` from OUTSIDE the crate:
  `the_watchdog_names_the_hung_body_not_the_newest_one`,
  `a_settled_body_does_not_lend_its_age_to_the_next_one`,
  `the_identity_follows_the_survivor`,
  `many_concurrent_bodies_never_mix_their_identities`.
- The watchdog can name EVERY stuck body, not only the oldest one.
  `SnubberNode::rollback_bodies()` lists all live bodies (oldest first,
  each with its own identity and its own age), and
  `watchdog::poll_rollback_all_node(node)` turns that into one verdict per
  body that is past the node's budget. The list is empty exactly when
  `poll_rollback_node` returns `None`, and the single verdict is its
  OLDEST entry — one law, two shapes. The read books nothing; the list
  allocates only when a body is over the budget. Tripwires:
  `every_hung_body_is_named_apart`,
  `a_body_inside_the_budget_is_not_named`,
  `the_node_lists_every_live_body_itself` (`tests/rollback_phase.rs`).
- Honest limit — the registry is bounded: a node names `max_in_flight + 4`
  live bodies (at least 16), up to `ROLLBACK_BODY_SLOTS_MAX` (1024). EVERY
  body the bulkhead can hold is therefore named, and `untracked` stays `0`
  for any node with `max_in_flight <= 1020`. A body past that runs
  UNTRACKED, and `RollbackPhase::untracked` says so: the view then
  UNDER-reports (a stall of an unnamed body can be missed) and never
  over-reports, because an age always belongs to the body it names.
  Tripwire: `the_registry_covers_every_body_the_bulkhead_can_hold`
  (`tests/rollback_phase.rs`).
- The registry never shrinks: a slot claim uses a STRONG compare-exchange,
  because a weak one may fail SPURIOUSLY (Miri does) and a spurious
  failure would skip a free slot for good — the body would count as
  untracked and the view would under-report. Miri is the only oracle that
  sees this class of defect; the live-body registry runs under it.
- The registry's READ path is a seqlock, and a seqlock reader needs a
  READ BARRIER between the data loads and the second sequence load. An
  `Acquire` LOAD is a ONE-WAY barrier: it stops later operations from
  moving up, but it does NOT stop the relaxed data loads from moving DOWN
  past it — a compiler or a weak core may run them after the check, and a
  slot recycled in that window hands back a MIX of two bodies (the old
  `task_id` with the new `started_ms`). The reader therefore places
  `fence(Ordering::Acquire)` (a `dmb ishld` on ARM64) before the second
  load; with the barrier in place that load may stay Relaxed. The writer
  side mirrors it: a STRONG `compare_exchange` with `AcqRel`, relaxed data
  writes, and a Release store that publishes the LIVE phase.
- The slot is released by the RAII guard, never by a line after the body:
  `RollbackStamp::drop` calls `close()`, which frees the slot while the
  unwind is still running, so a body that PANICS cannot freeze a slot in
  `SLOT_LIVE` (it would go on naming a settled transaction forever).
  Tripwires: `a_panicking_body_releases_its_slot`,
  `the_registry_covers_every_body_the_bulkhead_can_hold`
  (`tests/rollback_phase.rs`).
- Honest limit — the guarantee is a name, not a cure: nothing here
  prevents the wedge. `tests/rollback_guardrails.rs`
  (`wedged_rollback_wedges_the_node_forever`) proves a child process can
  name its own wedge from a second thread while the wedged thread never
  returns, and that the parent still has to kill it.

Verification: `cargo test --test rollback_guardrails` (plus the ignored
subprocess lane under `-- --ignored`).

### Invariant 15: Teardown Order Is a Type, Not a Loop Accident

A stop loop is the one place where iteration order is a correctness
property, and it is the one property a test of the loop cannot see: both
orders compile and both "pass". So the order is carried by the type:
- `RankedNode<'a, RANK: u8>` pins a node's stop position with a const
  parameter. Higher `RANK` is stopped first; the rank has no setter, so no
  call site can re-decide the position of a node that already declared one.
- `RankedSet<CAP>` inserts each member at its rank position (highest
  first, equal ranks in insertion order) and iterates front to back, so
  reading the stop order costs no sort and no allocation. A tie keeps
  registration order, because a tie means "independent" and any other rule
  would make the order depend on how many members preceded it.
- A full set returns `RankedSetError::Full` and changes nothing. It never
  evicts: the member that vanished is exactly the node the loop forgets to
  stop, which is a silent step loss rather than a visible refusal.
- The rank is data once admitted (`RankedEntry::rank`), because one set
  holds entries of different `RANK` types; the const parameter exists at
  the declaration site, where the topology is known.

Verification: `cargo test --lib rank` (ordering, tie stability, refusal).

### Invariant 16: A Preventive Rotation Hands Off Verified State, Never a Hybrid

A child can be retired before the hard wall only if the successor inherits
exactly what the retired child published — no more.
- `Rotation` opens one window on the first `Soft` sample and never extends
  it: later samples of the same window report the same `deadline_ms`, so a
  steady child is rotated on schedule, not on every tick. A sample below
  soft closes the window, so a spike that recovers never rotates.
- `Hard` is not a rotation trigger. The process is already over budget and
  `MemoryPolicy::should_kill` owns that path; a hard sample closes the
  window like any other non-soft sample.
- `Rotate` is a standing order until the caller records the new generation
  (`handoff` / `restart`), so a loop that misses a tick cannot read an
  overdue child as healthy.
- `max_rotations` bounds the lineage churn (`0` = unlimited). Once spent,
  soft is telemetry again and the hard wall is the only stop. An unplanned
  death (`restart`) never spends the budget.
- `handoff` consumes the last verified digest (`PipeDrain::take_state`) and
  bumps the generation in the same call: the successor enters at
  `retired + 1`, so every packet from the retired worker is stale. A torn
  (two-chunk) digest yields `None`, and `Supervisor::spawn_successor` then
  gives the successor a NULL stdin — an immediate EOF, never a hybrid
  state and never a block on the inherited terminal.

Verification: `cargo test --test rotation` (fake clock for the window, a
real successor process re-exec for the stdin handoff).

### Invariant 17: A Frame Is a Frame Only If Its Producer Is Known

A CRC32 detects ACCIDENTS. It cannot detect a HOSTILE producer: the
checksum is public, so anyone who can write into the token pipe
recomputes it and writes a frame that verifies. A checksum is not an
identity, and a supervisor that treats one as the other executes hardware
on behalf of a stranger.

- The crate therefore has TWO wires and never mixes them. The sealed wire
  (`SNUB`, 44 B) carries a CRC32 in the payload tail; the
  authenticated wire (`SNUK`, 48 B) carries an 8-byte SipHash-2-4 tag
  under a 128-bit key. The magic alone says which body follows, so a frame
  is never parsed under the wrong layout.
- A keyed drain REFUSES a plain frame (`auth_failures()`) and a keyless drain
  REFUSES an authenticated frame: a frame nobody can verify is not a frame.
  The two failure kinds are counted apart — `seal_failures()` (the tag did
  not verify) and `auth_failures()` (the wire did not match) — because
  they are different faults: one is a forgery, the other is a
  misconfiguration.
- The tag comparison is CONSTANT TIME (`ct_eq`): a MAC must not leak how
  many leading bytes matched -- and the walk sits behind an optimizer
  barrier, because a comparison the optimizer may rewrite into an early
  exit is not constant time.
- The key is the APP's business. The crate never mints one (std has no
  CSPRNG, and a homebrew PRNG is not a key); it provides the primitive
  (`AuthKey`, `from_hex` / `write_hex`) and the honest limit: a key does
  not help against a COMPROMISED producer, and it does not replace a
  private channel.
- The key is NOT hashable, and its comparison is CONSTANT TIME: a derived
  `Hash` handed the raw secret bytes to whatever `Hasher` the map
  carries, and a derived `PartialEq` returned on the first differing
  byte. A key in a map belongs under its `fingerprint()`.
- The hasher's `Debug` prints NO state: `v0` and `v1` are the key XORed
  with a constant, so a derived `Debug` would have printed the key back.
- The length the finalization mixes in is the message length MODULO 256
  -- the spec's last block. The counter is a byte, so it cannot freeze
  at 4 GiB the way a saturating `usize` did.

Verification: `cargo test --test wire_auth` (forged frame, wrong key, wrong
wire, poisoned state digest), `cargo test --lib auth` (the reference
SipHash vectors, the length byte, the agreement with the spec past 255
bytes), `cargo test --test auth_hardening` (the source laws: no `Hash`,
no derived comparison, no state in a debug dump, core-only unit tests).

### Invariant 18: A Lane Executes Only the Tokens It Names

The hardware a rollback releases belongs to ONE lineage. A supervisor
that executes a token naming another lane's resource releases somebody
else's hardware — on the word of a child that may be broken, hijacked or
simply misconfigured.

- The namespace is the authorization: a task id packs `lane << 48 | local`,
  and a token is executed by the lane its task NAMES — the claim must
  equal the lane index. A legacy un-namespaced id claims lane 0 (the
  packing gives `task_lane` 0 for every id below 2^48), so it belongs to
  lane 0 alone; a multi-lane app namespaces its ids with
  `namespace_task`.
- A refused token is never executed, never dropped and never mixed into
  the rescue table: it is COUNTED (`foreign_tokens()`) and KEPT
  (`take_refused_tokens()`), so the app sees it and can decide.
- The refused list is BOUNDED (`REFUSED_SLOTS_MAX`, 64): the lane keeps the
  NEWEST refused tokens and COUNTS every one it dropped
  (`refused_overflow()`). A broken child that floods the pipe must not be
  able to eat the supervisor's memory.
- A reap whose tokens were all refused stays an `Ambush`: the hardware is
  still held, so the death is not a clean escape. The reap carries no
  token in that case — the bytes travel in `take_refused_tokens()`.

Verification: `cargo test --test supervisor_pool` (a foreign token, a mixed
pipe, the legacy un-namespaced form, a flooding child).

### Invariant 19: The Protocol Channel Carries Frames and Nothing Else

The channel is the trust boundary. If the protocol shares a pipe with
log output, a log line is a frame attempt and a third party with access
to the pipe is a frame author.

- The crate never writes to STDOUT. Its own diagnostics — the fault
  console and the supervisor's lifecycle lines — go to stderr, so the
  crate cannot put a line of prose into the middle of a frame stream.
  The oracle scans `src/` and fails on the first bare `println!`.
- One sink, one wire: a `ProtocolWriter` speaks the sealed wire or the
  authenticated wire, never both, so a producer cannot half-sign a
  stream and hand the supervisor a channel that verifies nothing.
- The key travels in the ENVIRONMENT, never in argv: argv is visible to
  every process on the machine. A missing or malformed value is refused
  (`AuthKey::from_env` returns `None`), never repaired into a
  predictable key.
- Separation stops INJECTION; the keyed tag stops FORGERY. A private
  channel without a key still accepts a frame from anyone who can write
  into it; a keyed frame without a private channel still lands in a pipe
  full of logs. The two are complements, not alternatives.

Verification: `cargo test --test protocol_channel` (the two ends agree,
the two ends cannot disagree silently, the child's log line never
reaches the channel, the crate never writes to stdout).

### Invariant 20: The Parent Executes Only What the Lane Was Told to Execute

The crate never runs the child's command: it hands tokens back and the
app's rollback body runs. That is the right split — but it means the
APP owns the authorization, and the crate must not make it implicit.

- A token is executed by the lane it NAMES (Invariant 18: the claim
  must equal the lane index).
- A token is executed only if its OPCODE is in the lane's declared
  vocabulary (`PoolLane::allow_rollback_opcodes`): the namespace says
  whose hardware, the opcode says what the parent would DO with it. An
  opcode outside the list is refused, counted
  (`PoolLane::unauthorized_opcodes`) and kept — never executed.
- A refused token leaves the reap an `Ambush`: the hardware is still
  held, so the death is not a clean escape.
- The digest stays OPAQUE: the crate never interprets its fields, never
  reads a generation out of it (the generation is the supervisor's own
  clock) and never writes a file from it. The app owns the layout, so
  the app bound-checks it — `StateDigest::get_u32` / `get_u64` /
  `get_bytes` return `None` for a field that does not fit.

Verification: `cargo test --test supervisor_pool` (an unauthorized
opcode is refused, an authorized one still rescues, a lane without a
declaration keeps its authority), `cargo test --test state_handoff`
(the readers bound-check every field).

### Invariant 21: A Failed Frame Never Swallows the Next Real One

The scanner reads a FIXED number of bytes after a magic. A genuine frame
whose own magic sat inside those bytes was therefore consumed and thrown
away: one line of garbage cost the supervisor a real transaction — a
denial of service on the channel.

- A frame that fails its seal (or arrives on the wrong wire) RESYNCHRONIZES
  instead of consuming the rest of the stream: the scanner looks for the
  next magic INSIDE the bytes it consumed, ONE BYTE after the false one, so
  it can never loop on the same magic and a second magic inside the same
  body is found too.
- A candidate whose body is not complete yet keeps the bytes it already
  holds and reads the rest from the stream; a candidate that fits WHOLE
  inside the consumed bytes is verified right there.
- The shift register survives the failure: a magic that STRADDLES the
  boundary (three bytes at the end of the failed frame, one from the next
  chunk) is still found.
- A LEGACY frame (zero seal — an older child that predates the seal) is
  accepted only when its body carries NO magic: a real legacy frame is
  task + opcode + payload, never a magic. A candidate that does carry one
  is refused (counted as a seal failure) and the scanner resynchronizes on
  the inner magic — garbage can no longer arm a token.

Verification: `cargo test --test wire_seal` (garbage with the magic, two
magics in the noise, the wrong wire, and a stream of nothing but magics:
it terminates and counts).

### Invariant 22: A Queued Task Keeps Its Place

The async admission queue is a QUEUE, not a hint. A wake that leaves the
freed slot visible to fresh arrivals inverts the order: under load the new
tasks take the slot and the old ones wait (or are refused) — the queue
becomes a suggestion.

- A settle hands the freed slot to ONE parked waiter as a RESERVATION: the
  slot moves WITH the waiter (it stays counted in `in_flight`) and the
  waiter redeems it on its next poll. A fresh arrival cannot take a
  reserved slot, so the queue is served in the order the tasks arrived.
- A granted waiter is never refused with `QueueFull`: the bulkhead check
  is skipped for it — the permit it holds IS the slot. Every other check
  (breaker, epoch, rate, TTL) still runs.
- A granted waiter that is CANCELLED (dropped) or REFUSED gives the slot
  back, and the node hands it to the next waiter. The baton never stops
  and a cancelled task never holds a slot hostage. A REFUSAL between the
  wake and the poll (breaker open, memory pressure, an expired lease)
  returns the reservation too: the permit never leaks.
- A wake ALWAYS carries a slot: a settle that cannot free one wakes NOBODY.
  A wake without a slot would be a hint, and the hinted waiter would
  re-park at the BACK of the queue — scrambling the order the queue
  promises. The handoff is grant-or-nothing.
- The two ceilings are separate numbers: `queue_capacity` is the ASYNC
  waiter-queue ceiling (`0` disables the queue: nobody may park) and
  `admission_horizon` is the SYNC gauge (`0` disables it). One number, one
  law.

Verification: `cargo test --test async_fairness` (the steal window, the
FIFO order, the cancelled grant, the disabled queue, the horizon split),
`cargo test --test queue_horizon` (the gauge stays telemetry-only).

### Invariant 23: `enter_*` Means You Hold the Slot

`enter_*` has ONE meaning in the bulkhead: the caller took a slot and holds
it until `commit()` / `abort()` / `Drop`. No `enter_*` releases the slot
early, so `max_in_flight(N)` bounds N LIVE transactions.

- The probe path is NOT an `enter_*`: it is `arm_probe*`, and the slot is
  RELEASED at admission — that guard owns the ROLLBACK only. The
  distinction is in the type (`ErasedGuard<ProbeSlot>` vs
  `ErasedGuard<HoldingSlot>`) and in the name.
- `spawn_guarded` holds the slot for the whole worker, so a node with
  `max_in_flight(1)` really runs one worker at a time.
- `ErasedGuard::holds_slot()` answers the question out loud, so a caller
  can never be unsure which kind it holds.

Verification: `cargo test --test erased_slots` (the kind of the guard, the
slot accounting, the spawn ceiling).

### Invariant 24: A Node Names Itself

The telemetry frames carry the node NAME, inline — never a marker.

- `Anomaly`, `MetricSample` and `Snapshot` carry a `NodeLabel`: 32 bytes
  with a 23-byte readable prefix plus the FNV-1a hash of the FULL name.
  A runtime-named node (`NodeName::Owned`) is visible in the anomaly rows,
  in the metric export and in the post-mortem dump.
- The name rides in the 512 B frame: the flight tape ends at 476 and the
  label fills 476..508 exactly. The frame did not grow.
- Two names that share the visible prefix are different nodes: the hash
  covers the full name.

Verification: `cargo test --test node_labels` (the label round-trip, the
truncation, the snapshot v8 frame).

### Invariant 25: The gate polices the WIRE; a minted ticket is fresh by construction

Two producers must not share one epoch counter.

- The `EpochGate` is the WIRE's gate: one producer, one epoch sequence.
  It cuts a late or replayed CALLER packet and refuses it HARD (no hidden
  retry in-crate).
- A crate-MINTED ticket (`enter_auto` and friends) is a coordinate, not a
  wire epoch: unique, monotonic, and FRESH BY CONSTRUCTION. It never
  enters the gate, and it never burns the wire's epoch space.

Before this split the minted ticket went through the gate, so a thread
that minted 100 and lost the race to a thread that minted 101 was refused
with `StaleEpoch` for a transaction that was born fresh. On the async
path that refusal is `Refusal::Ignore` — a live HTTP request answered
200 OK and never executed.

Verification: `tests/minted_epoch_space.rs` (minted tickets are never
stale, sync and async; a replayed CALLER epoch is still shed; a minted
ticket does not burn the wire's epoch).


### Invariant 26: One Book, One Truth (the lock-free admission)

The bulkhead occupancy, the priority histogram and the breaker position
live in ONE atomic book. The node mutex keeps NO second copy.

- The live slot count and the breaker position share ONE `AtomicU64` (low
  32 bits = slots, high 32 = the breaker code). A fast-path admission
  claims its slot with ONE compare-exchange that refuses a non-Closed
  breaker IN THE SAME STEP: an open breaker can never be overtaken by an
  admission that read it as Closed.
- The claim enforces the ceiling BY CONSTRUCTION: a full book is
  refused, so the count never passes `max_in_flight + 1`. The hard slot
  clamp remains the poison-recovery REPAIR, not the gate.
- The histogram never exceeds the aggregate: an admission moves the
  aggregate first and the lane second; a release moves the lane first and
  the aggregate second.
- The fast path books NO fault. Every refusal belongs to the locked
  pipeline: a wire epoch, a rate limit, the overbooking policy, a full
  bulkhead and an open breaker all fall through, and the refusal and its
  telemetry are booked exactly once.

Verification: `tests/lock_free_admission.rs` (conservation and the
ceiling under contention, an open breaker refusing the fast path, the
fast and the locked path booking the same books, the async fast path, and
a source gate that the fast path never takes the ledger lock).


### Invariant 27: The success settle is lock-free

A COMMITTED transaction resets the failure streak, books the `committed`
column and releases its slot in the ONE atomic book. The node mutex is
not taken.

- The settle is a handful of atomic RMWs: the histogram, the aggregate and
  the counters. No mutex, no allocation, no `format!`.
- The streak reset comes BEFORE the slot comes back. A success wipes the
  streak, and the success that freed the slot happened before any failure
  that slips into it: a late reset would erase that failure and the
  breaker would never trip. The locked arm has always reset first; the
  lock-free arm matches it.
- The mutex is reached only where a queue or a batch needs it: the
  hand-off of a freed slot to a parked waiter (a queue operation), and a
  node with an armed windowed-batch breaker (a window has to CLOSE a
  batch).
- A FAULT settle (abort, timeout, implicit drop) still books its record
  under the mutex: a `FaultRecord` owns a `String`, and an allocation
  under a lock is the poison path this crate refuses.
- The `committed` column, the failure streak, the breaker position and
  the queue depth live in the atomic book — the stats card keeps NO
  second copy.

Verification: `tests/lock_free_settle.rs` (the committed column exact
under contention, a success resetting the failure streak, an armed
window still observing the successes, a parked waiter still receiving
the freed slot, and four source gates: the success settle books in the
book BEFORE it considers the mutex, the streak reset precedes the slot
release, the lock-free settle clears the preempt request, and the waiter
re-reads the occupancy under the mutex before it parks).

### Invariant 28: A parked waiter is always woken

The slot is released OUTSIDE the node mutex, so the park decision is not
serialized against the settle by a lock. The waiter ANNOUNCES itself
before it re-reads the occupancy, and the settle's "is somebody waiting?"
and its release are ONE atomic step on the packed word: the settle reads
the word ONCE, and the release IS the compare-exchange that revalidates
that read. The two orders cannot both miss each other: the waiter either sees the freed
slot and admits ITSELF, or the settle sees the announcement and hands
the slot over.

- The announcement is ONE compare-exchange on the packed word
  (`park_announce`): the waiter count rides in the SAME word as the slot
  count, so the settle's question and its release are one atomic step.
  It is a HINT, never a second copy of the queue: the queue itself stays
  mutex-protected.
- A waiter that admits itself withdraws the announcement; a waiter that
  really parks keeps it -- the announcement IS the queued depth.
- The settled slot travels with the woken waiter as a RESERVATION
  (Invariant 12), so a woken waiter cannot claim a second slot.

Verification: `tests/lock_free_settle.rs` (a source gate that the
announcement sits between the branch's first occupancy read and the
re-read that decides to park, and that the settle decides and releases
in ONE exchange; a behavioural check that a waiter parking during a
settle is always woken; the waiter DEPTH chain — three waiters, one
slot, every hand-off pops exactly one waiter and the gauge ends at zero;
the self-admit arm — a waiter that finds the slot free admits itself and
withdraws its announcement; the breaker position read from the book;
and the fault settle booking a fault and NOT a commit).


### Invariant 29: The payload tail is the frame seal on every wire

The token payload is 28 B: 24 B of app data plus a 4 B frame seal in the
tail. The tail is NEVER app data and never a zero-filled hole: every
decoder fills it with the seal — the sealed wire with the transmitted
bytes, the authenticated wire (which carries a keyed tag instead of a
seal field) and a legacy unsealed frame with the CRC32 computed over the
same body bytes. The same transaction therefore decodes identically on
every wire, and `payload[..TOKEN_DATA_LEN]` is the only app data on any of them.

- The seal covers task (8 B) + opcode (4 B) + app data (24 B) and is
  computed in ONE place, so the encoder, the verifier and the decoder
  cannot drift apart.
- The encoder overwrites the tail: app data written there never reaches
  the wire.
- The emergency handler receives the same tail on every wire — the seal
  bytes, never app data and never a zero hole.

Verification: `tests/wire_seal.rs` (the tail on the sealed, the authenticated
and the legacy path; the wire-independent decode; the tail never carrying
app data; the armed token the emergency handler receives).


### Invariant 30: A queued task is never barged in front of

A settle that frees a slot while a waiter is QUEUED does not release the
slot into the open: it TRANSFERS it. The waiter count rides in the same
packed word as the slot count, so "is somebody waiting?" is answered
ATOMICALLY with the release, and the transfer keeps the occupancy at the
ceiling for the whole hand-off. A fresh arrival therefore finds a FULL
bulkhead and is refused or parks — it can never take the slot that
belongs to a task that has been waiting.

- The transfer is the settle's DECISION, not a step after it: a settle
  that read the depth and THEN released would open the window again, and
  the count would have to live beside the word instead of inside it.
- The transferred slot is ALREADY counted: the hand-off grants it
  without a second exchange, and the waiter redeems it on its next poll
  (Invariant 12).
- A hand-off that finds no waiter (the announcement was withdrawn in
  between) gives the slot straight back: the occupancy never leaks.
- The boundary that remains: a waiter that has NOT announced yet is not
  in the queue, so an arrival in that window may still take the slot. The
  announcement IS the queue membership.

Verification: `tests/async_fairness.rs` (a fresh arrival cannot barge in
front of a queued waiter: a racer hammers the node while the holder
settles and is NEVER admitted) and `tests/lock_free_settle.rs` (source
gates: the waiter count lives in the packed word, the release and the
decision are ONE atomic step on that word, and the settle reaches the mutex
only through the transfer flag).


### Invariant 31: The reaper learns the death from the guard, and a lost event is never silent

The guard owns the stage and the business context, and it fires the lease
event ITSELF on every NON-COMMIT exit. There is no second object that
mirrors the stage, so there is no second truth to drift: an early
`return`, a `?`, a panic unwind, a planned abort and a watchdog timeout
all reach the reaper with the stage the transaction actually reached.

- `commit()` is SILENT: a successful transaction needs no compensation.
- The event carries the FAULT the node booked (`Some(ImplicitDrop)`,
  `Some(Timeout)`) or `None` for a planned abort, which books no fault
  kind -- only the `explicit_aborts` column -- yet still needs
  compensating.
- The send happens AFTER the settle and with NO lock held: the books are
  consistent, the slot is home, and only then does the business side hear
  about the death.
- A FULL mailbox is NOT a silent loss: the node books `BufferOverflow`
  (operational: no breaker trip, no rollback), so the missing compensation
  is visible in the node's telemetry. The sender counts the loss too.
- The sink is a `LeaseSender` (one `Arc` plus two counters), never an
  `Arc<dyn Fn>` closure: no allocation per request, and the guard grows
  by 8 bytes -- the `context: u64` -- and by zero for the sink itself.

Verification: `tests/lease_binding.rs` (the stage and the context ride
every non-commit exit, `commit()` is silent, and a full mailbox is booked
as `BufferOverflow`) and the local `tokio::select!` lab (the reaper
sees the stage without the author mirroring it, sees it on the planned
abort too, and the overflow lands in the node's books). The lab is a
scratch crate: it lives under `experiments/` (gitignored) and is excluded
from `cargo package`, so the shipped evidence for this invariant is the
test suite, not the lab.

### Invariant 32: The reaper parks on a WAKER, never on a clock

A reaper that waits for a death must not burn CPU and must not guess.

- `LeaseReceiver::recv_async()` parks the TASK on a `core::task::Waker`:
  the sender wakes it, the executor re-polls it, and while it waits it
  burns ZERO CPU -- no spin, no `sleep`, no poll interval, no
  `spawn_blocking`, no `tokio::sync::mpsc`.
- The waker is cloned BEFORE the mailbox lock (cloning runs foreign
  vtable code) and the retired waker is dropped AFTER the lock (dropping
  one runs executor code): no executor code ever runs under the mailbox
  lock.
- The removal is IDENTITY-MATCHED through an `Arc<AtomicBool>`: a wait
  dropped mid-flight (the timeout branch of a `select!`) retires exactly
  its own entry, so a later event never wakes a dead task and never
  erases a sibling's waker.
- The mailbox is BOUNDED: its ceiling is the queue length, and an
  overflow is counted (`dropped_full()` / `dropped_gone()`) and booked in
  the node as `BufferOverflow`.
- The channel ENDS when the last sender is gone: the reaper's wait
  resolves with `None` instead of parking forever.

Verification: `tests/lease_receiver.rs` (the task parks, the sender wakes
it, a dropped wait retires its waker, the channel ends) and the local
`tokio::select!` lab (the Tokio reaper polled the mailbox THREE times for
one death and ended on its own). The lab is a scratch crate under
`experiments/` (gitignored, excluded from `cargo package`); the shipped
evidence for this invariant is `tests/lease_receiver.rs`.

### Invariant 33: ONE owner per failure

A failure has exactly ONE compensation owner. Two owners for one dead
transaction is a double spend.

- The honest `Err` -- the work returned an error and the STACK IS STILL
  ALIVE -- is compensated IN PLACE: `SnubberNode::scoped_async` awaits
  the compensation right there, with the slot still held (backpressure)
  and no lock held. The sync rollback body is DISARMED, never run
  (`TrackedGuard::settle_compensated`).
- A dead stack (a `select!` kill, a panic unwind) has no `.await` left:
  the lease event fires and the reaper compensates.
- A planned abort and a watchdog timeout keep the event: there was no
  live stack to await on.

The rule the event obeys: **the lease event flies when the compensation
did NOT happen in place.** The event is a DEATH NOTICE, not a duplicate
compensation order.

The compensation MUST be idempotent: a scope cancelled DURING the
compensation leaves the reaper to compensate too (the crate's rollback
contract -- `send-money-twice` is not idempotent, so a refund does not
belong in a sync rollback body).

Verification: `tests/scoped_async.rs` (the compensation runs in place,
the sync body is disarmed, the event flies only for the cancelled scope,
the slot is held until the compensation ends, a failed compensation
carries BOTH errors).

### Invariant 34: the guard owns the TRANSACTION, not the RESOURCE

`TrackedGuard` bounds the life of a transaction: a slot, a stage, a
rollback. It does not own your resources, and a resource that needs an
ASYNC teardown cannot be closed on a dead stack -- there is no `.await`
there.

- `AsyncResource<T>` holds the resource in an `Option<T>`: the owner can
  TAKE it back (`into_inner` -- which hands back an `Option<T>` too: the
  crate does not hand out a value it cannot prove), and on `Drop` the
  resource is MOVED into a bounded typed mailbox that the reaper task
  owns.
- The hand-off never blocks. A full mailbox COUNTS the loss
  (`dropped_full()`); the resource that could not be handed over dies
  HERE, on the dead stack -- counted, not silent.
- The reaper waits on a `core::task::Waker` and burns ZERO CPU while it
  waits; the channel ENDS when the last sender is gone.
- The lease events and the resource mailbox are TWO channels with TWO
  kinds of truth: a DEATH NOTICE (stage + business key) and a RESOURCE
  (the object to close). Each has exactly one owner.

Verification: `tests/resource_reaper.rs` (the hand-off moves the resource,
the committed resource never reaches the reaper, a full mailbox counts
the loss, the channel ends, the receiver parks and is woken, and a
cancelled scope hands the resource over while the lease event names the
dead transaction).

### Invariant 35: the slot outlives the death

A guard settling is NOT the end of the transaction. When the node is bound
to a reaper mailbox, the compensation runs AFTER the settle, and until it
does the transaction's EFFECT is still live. The slot therefore travels
into the lease delivery (`LeaseDelivery.permit`) and comes home when the
DELIVERY is dropped -- not when the guard died.

- The bulkhead bounds the LIVE EFFECT, not the guard's lifetime: a fresh
  arrival is refused while a compensation is pending.
- THE CASCADE: a SLOW reaper is a REFUSAL POINT, not a slow path. While the
  compensations pile up, the slots they hold ARE the bulkhead, and every
  newcomer is refused with `BulkheadFull` -- promptly (the caller is shed,
  not parked) and counted (`bulkhead_rejections`). The node admits
  `max_in_flight` concurrent transactions, so a reaper that cannot keep up
  turns that many slots into a queue. The backlog is visible (`pending()`,
  `in_flight()`), and the alternative -- releasing the slot at the settle --
  would let the bulkhead admit more work than the compensation can undo.
- `in_flight() == 0` is a SHUTDOWN BARRIER: no live transaction AND no
  pending compensation. An executor may stop the world only now.
- The permit is not `Clone` and has no TTL: its `Drop` releases the slot
  EXACTLY once (the reaper finished, the reaper died mid-flight, or the
  mailbox was full), so the slot can neither leak nor come back early.
- A node WITHOUT a reaper keeps the old shape: nobody will compensate, so
  the slot comes home at the settle.
- A full mailbox loses the DELIVERY (and with it the permit, which comes
  home), and the node books `BufferOverflow` with the business key of the
  lost transaction: the loss is named, not silent.

The reaper must not re-enter its OWN node: the compensation would wait for
a slot the reaper itself holds (the sync arm is refused with
`BulkheadFull`, the async arm would park forever).

Verification: `tests/lease_slot_law.rs` (the slot stays with the dead
transaction until the compensation is done, the node looks busy until the
reaper drains its tail, the overflow names the transaction it lost, the
re-entrant compensation is refused, a commit releases the slot at once,
and a node without a reaper releases it at the settle), plus
`tests/misuse_lease_cascade.rs` (the cascade itself: a reaper that does not
acknowledge fills the bulkhead with dead transactions, a newcomer is refused
with `BulkheadFull`, the refusal is prompt, and the acknowledged delivery
gives the slot back).

### Invariant 36: an INTERRUPTED compensation is never silent

The in-place compensation (`scoped_async`) runs on a LIVE stack, but the
stack can die under it: a `select!` kill above the compensation, a
timeout, or a panic inside it. The interrupted attempt is NOT resumed --
whatever it had already applied stays applied -- so the transaction may
be HALF-COMPENSATED and the reaper has to compensate AGAIN.

- The guard carries the fact: the in-place compensation marks itself IN
  FLIGHT before the await and clears the mark when it finishes. A guard
  that DIES with the mark set lost its compensation mid-flight.
- The mark rides the lease event (`LeaseEvent.compensation_interrupted`):
  the reaper is told "compensate, and the last attempt may have landed
  halfway" instead of a plain "compensate".
- The node counts the interruptions in its own column
  (`SnubberNode::compensation_interruptions()`, and
  `rollback_phase().interrupted`). The counter is NOT in the `stats()`
  snapshot: that one is a fixed wire frame.
- The guard is NOT disarmed before the compensation:
  `settle_compensated()` means "the compensation already ran". Disarming
  early stops the lease event from flying, and the compensation is lost
  with nobody to redo it -- the API documents the order, the crate's own
  `scoped_async` keeps it.
- `TrackedGuard::compensate(fut)` makes that order STRUCTURAL: it
  CONSUMES the guard, awaits the compensation and disarms it after. The
  early-disarm footgun has no door there -- the guard is inside the
  method. The manual path therefore gets the same law as
  `scoped_async`: the in-place compensation, the slot held across it,
  the stall verdict, and the `compensation_interrupted` flag if the
  scope dies under the compensation.
- The compensation MUST be idempotent: an interruption means the
  business operation may be applied TWICE (half by the interrupted
  attempt, once by the reaper). That is the crate's rollback contract,
  and the flag is what makes the requirement VISIBLE.

Verification: `tests/lease_slot_law.rs` (a cancelled compensation tells
the reaper it may be half-applied and the node counts it, a FINISHED
compensation is not an interruption, a plain death is not an
interruption).

### Invariant 37: a compensation the reaper did not PROVE is never silent

A lease delivery carries the slot of a dead transaction, and the slot
comes home when the delivery dies. That made two very different worlds
look identical: the reaper that compensated, and the reaper that gave up
(or the mailbox that was too full to take the delivery). The crate could
not tell them apart, so it assumed the best.

- The reaper ACKNOWLEDGES: `LeaseDelivery::settle_compensated()` is
  called AFTER the compensation ran. The permit carries the flag, and its
  `Drop` books the outcome.
- The node keeps TWO columns: `compensated_deliveries()` (the reaper
  acknowledged) and `uncompensated_deliveries()` (nobody proved the
  compensation ran). A delivery lost to a FULL mailbox lands in the
  second one: that transaction will never be compensated.
- The backlog is visible from the SENDER side too:
  `LeaseSender::pending()` is the number of death notices still queued.
  A number that only grows is a STUCK reaper -- and the slots those
  deliveries hold stay held, so the shutdown barrier never opens.
- The counters are the node's OWN columns: they are NOT in the
  `stats()` snapshot (a fixed wire frame).
- A node WITHOUT a reaper books NEITHER column: there was no delivery
  to acknowledge, and the compensation happened IN PLACE (the sync body
  ran at the drop, or the caller compensated by hand). The permit that
  brings the slot home is not a delivery ticket -- booking it as an
  uncompensated delivery would cry wolf on a healthy node.

Verification: `tests/visibility.rs` (the sender sees the backlog, an
acknowledged delivery is booked as compensated, a dropped delivery is
booked as uncompensated, a delivery lost to a full mailbox is
uncompensated and booked as `BufferOverflow`, a node without a reaper
books no delivery at all -- and the SAME exit with a reaper IS
booked).

### Invariant 38: a resource is not closed until its teardown ENDED

The guard owns the TRANSACTION, not the RESOURCE. A resource that needs
an async teardown is handed over to the reaper -- and it stays OPEN until
that teardown returns. A node that cannot see this lies in its shutdown
barrier: `in_flight() == 0` while the neighbouring channel is still
closing sockets.

- The hand-off carries the PROOF: the reaper receives a
  `ResourceHandover` (the resource AND a `TeardownToken`), and the
  token reports the END of the teardown when it dies. The token lives
  INSIDE the handover, so it cannot die before the teardown did.
- A NODE-BOUND channel (`ResourceChannel::pair_bound`) keeps the gauge:
  `pending_teardowns()` counts the resources the node still owes a
  teardown, and `is_quiescent()` is the STRICT barrier (no live
  transaction AND no pending teardown).
- A hand-off the mailbox could not take is booked in the NODE:
  `BufferOverflow` (the mailbox was full) or `ChannelDisconnected` (the
  reaper is gone). Before this, the loss existed only in the sender's
  counter -- invisible to the snapshot and to the telemetry.
- A PLAIN channel (`ResourceChannel::pair`) stays invisible to every
  node: the binding is the opt-in, and the loss is still counted by the
  sender (`dropped_full()` / `dropped_gone()`).

Verification: `tests/visibility.rs` (the bound channel counts the
pending teardown, the barrier waits for the resource side, a lost
hand-off is booked in the node, a dead reaper is booked as a
disconnected channel, and a plain channel stays invisible).

### Invariant 39: what the node cannot SEE, the node says so

The snapshot is a FIXED wire frame: the counters that live in the node's
mirror (an unacknowledged compensation, an unfinished teardown) cannot ride
in it. So the cold scan (`find_anomalies_for_snapshot`) reads clean on a
node whose compensation broke -- and a gate that reads clean is a gate
that does not gate.

- The NODE-level scan (`find_anomalies_for_node`) runs the snapshot
  verdict PLUS the node's own columns, and `assert_no_anomalies!` uses
  it. The CI gate now sees a broken compensation.
- Two new verdicts: `Uncompensated` (a delivery whose compensation
  nobody proved) and `UnfinishedTeardown` (a teardown nobody proved
  finished). Both ignore `min_sample`: ONE broken compensation is a
  verdict, not a statistic.
- The triage card for a LIVE node (`write_triage_node`) adds a `live`
  line with the four columns, and its verdict is `CRIT` when the
  protection broke -- the fixed-frame card (`write_triage`) keeps its
  old shape for the shipped artifact.
- The RESOURCE side has the SAME acknowledgement as the lease side:
  `ResourceHandover::settle_teardown()` says "the teardown ran to the
  end". Without it the node books `unfinished_teardowns()`: a reaper
  that died inside the teardown and a reaper that forgot to acknowledge
  look the same to the crate, and the resource may be HALF closed.
- The crate does not assume the best: a number it cannot prove is booked
  as NOT PROVEN and said so.
- **The hole is a FORMAT DECISION of v8, not a principle.** The frame of v8
  is frozen inside 0.10.x, so those two MONOTONIC failure counters do not
  ride it -- while `total_aborted` and `memory_rejections`, the same kind of
  counter, DO. They are the FIRST candidates for the next frame version
  (v9 / 0.11): a broken compensation must be visible in the DISK snapshot,
  because after the process dies the cold scan has no live node left to
  read. The GAUGES (`in_flight()`, `pending_teardowns()`) are node state and
  stay out by nature: they rise and fall.

Verification: `tests/visibility.rs` (the wire frame cannot see it, the
node gate can, the triage card says CRIT, an acknowledged teardown is
booked as finished and an unacknowledged one as unfinished).

### Invariant 40: a replay is a FACT the crate states, not a verdict it guesses

The keyed wire carries no nonce and no sequence, so a CAPTURED frame
verifies again when it is re-sent. The crate cannot PREVENT that without
a field the 44/48 B frame does not carry -- but it can make the re-arm
VISIBLE and leave the MEANING to the app.

- Every drain keeps a bounded RING of the task ids it SETTLED (the last
  `SETTLED_RING_MAX` = 64). An arm that names one of them is a RE-ARM of
  a settled id: it is COUNTED (`replayed_arms()`), KEPT for forensics
  (`take_replayed_tokens()`) and MARKED on the rescued token
  (`RescuedToken::replayed`).
- Only a commit that REALLY settled an arm enters the ring: a commit for
  an unknown task must not poison the detector.
- The ring is a WINDOW, and the window IS the scope of the detector: it
  sees the last `SETTLED_RING_MAX` (64) settled ids of THIS drain and
  nothing older. An id that has fallen out of the window is not detected
  at all -- a captured frame replayed after 65 newer settlements arms
  normally, uncounted and unmarked, and `ReplayPolicy::Refuse` cannot
  refuse what it cannot see. It is a NEIGHBOURHOOD detector (an immediate
  repeat inside the last 64 commits), NOT a lineage-lifetime guarantee:
  the long tail belongs to the app's own id discipline.
- The crate states the FACT and never the MEANING. An app that REUSES
  task ids (a fixed id in a loop) sees a legitimate re-arm flagged, so the
  strict reaction (`ReplayPolicy::Refuse`) is OPT-IN. The default
  (`ReplayPolicy::Arm`) keeps the rescue and marks it -- a lost rescue is
  worse than a duplicate compensation, and the compensation is idempotent
  by contract.
- The mark cannot ride inside the token: `ProcessToken` is pinned to 40 B
  by the wire contract, so the mark lives in the WRAPPER
  (`RescuedToken`), whose `Deref` keeps the old field access
  (`token.task`) working.

Verification: `tests/misuse_replay.rs` (the fact is counted and marked,
the strict policy refuses WITHOUT losing the fact, a reused id keeps its
rescue by default, an unknown commit does not poison the ring, the window
is bounded, a replay OUTSIDE the window is not detected at all, a captured
authenticated frame re-arms the transaction, the pool lane forwards the
fact and the policy).

### Invariant 41: a public-surface break is DECLARED, not promised

The semver gate has a hole, and the hole is where a break hides. There is
no lint for an inherent method's RETURN TYPE and none for a TYPE ALIAS, so
a diff that changes only those passes every check the tool makes, and the
gate calls that "no breaking change". The declaration channel (the
CHANGELOG's api-breaks block) is where such a break is argued -- but a
hand-written list is a CLAIM, not a proof.

- The crate's public SURFACE is scanned from the source: a function's
  parameter and return types, a where-clause bound, a type alias' target,
  a public field's type, an enum variant's type, a re-export.
- The baseline is the LAST RELEASE TAG, not a committed fingerprint: the
  artifact cannot drift from the published API, and nobody has to remember
  to refresh it.
- Every item that was REMOVED or CHANGED since that tag must be NAMED in
  the declaration block. An undeclared break is RED.
- The scanner does NOT decide whether a change is breaking -- the
  declaration channel argues that, exactly as it does for every other
  break. It only refuses to let a break pass UNDECLARED.
- A CONSTANT'S VALUE is a wire, and the scanner could not see it: it
  records a constant's NAME and TYPE, never its VALUE. So the frame size
  (`SNAPSHOT_LEN: usize = 512`) becoming `544` looked untouched to the gate -- while
  `encode()` returns `[u8; SNAPSHOT_LEN]` and the size is IN the type, so a
  frame persisted under the old size does not even fit the new decoder.
  The wire-sized constants (the snapshot's six, the token frame's six,
  `SETTLED_RING_MAX`) are therefore compared against the baseline tag BY
  VALUE, and a change the api-breaks block does not NAME is RED.
- A parameter NAME is not a break: the signature carries the TYPES, so a
  renamed parameter does not move the surface. A scanner that cries wolf is
  a scanner that gets switched off.

Verification: `tests/api_surface.rs` (the gate; the scanner sees the class
the semver tool cannot, on synthetic sources that change one thing at a
time; the scanner finds the crate's public items; the scanner ignores
parameter names; the wire-sized constants are compared BY VALUE against the
baseline tag). PROOF: `SNUBBER_API_BASELINE=v0.9.0 cargo test --test
api_surface` runs the gate against the tag BEFORE the release that
introduced the breaks and names all fifteen.
### Invariant 42: the reaper mailbox holds every death notice

A death notice that the mailbox cannot take is LOST FOREVER: the
compensation never runs, the node books `uncompensated_deliveries()` and
the node-level gate says CRIT (Invariant 39). The builder therefore
REFUSES a mailbox that cannot hold every notice the node can produce:

$$\text{cap} \ge \text{required} = \begin{cases} \text{max\_in\_flight} & \text{under RejectNew} \\ \text{max\_in\_flight} + 1 & \text{under EvictOldest} \end{cases}$$

The proof is structural, not statistical: every queued delivery RIDES a
`SlotPermit`, so the pending notices never outnumber the occupied slots
(`pending <= in_flight <= required`). A send is refused only when
`queue.len() >= cap`, which would need `in_flight >= cap + 1 > required` --
impossible. The mailbox cannot overflow, whatever the reaper does.

The promises are COUNTED: two nodes on ONE channel cannot overcommit it
(the second `build()` panics with `already promised`), and a promise is
released when the node's LEDGER dies -- and the queued notices HOLD that
ledger (each carries the slot), so the promise outlives the node's handle:
a channel is free again only after the reaper has taken the old notices.

The one exception is EXPLICIT: a slot-less event (a standalone
`AsyncLease`, or a bare `LeaseEvent` fired into the same channel) holds no
slot, so nothing bounds it -- it is the only way to still overflow a
node-bound mailbox. The loss is booked, never silent (Invariant 39).

## 2. Verification Protocol

The continuous integration suite validates these invariants under sustained chaos testing:

```bash
# Verify admission conservation under heavy concurrency (8 threads x 5,000 cycles)
cargo test --test concurrency_stress

# Verify process death handling and supervisor pipe recovery
cargo test --test supervisor

# Verify the liveness witness rules (death outranks silence, None != dead, strict grace)
cargo test --test sentinel
cargo test --no-default-features --lib sentinel

# Verify bulkhead pushback and rate limits
cargo test --test bulkhead_capacity
cargo test --test circuit_breaker

# Verify the lock-free admission: one book, one truth (no mutex on the
# fast path, the ceiling and the conservation under contention)
cargo test --test lock_free_admission

# Verify the lock-free settle: the success settle books in the book,
# the fault settle under the lock
cargo test --test lock_free_settle

# Verify monotonic hang layer (SPIN vs SLEEP + pulse)
cargo test --test clock_pulse

# Verify ISR bridge SPSC ring (no unsafe, M0-safe)
cargo test --lib isr

# Verify zero-nesting lock law (deadlock impossibility)
cargo test --test lock_hierarchy

# Verify the rollback phase, budget verdict, re-entrancy policy and outside watchdog
cargo test --test rollback_guardrails

# Verify pulse black-box (stall verdicts in the current-version snapshot + anomaly)
cargo test --test diagnostics pulse_stall

# Verify extensibility contract (hooks outside the lock, names, ceilings, argv)
cargo test --test extensibility

# Verify memory refusal + snapshot v7 gauges (soft refuses, hard verdicts)
cargo test --test memory_pressure
cargo test --test diagnostics the_flight_tape_survives

# Verify the tape's ring: one live region, whatever the cursor says
cargo test --lib tape
cargo test --test diagnostics tape

# Verify supervisor euthanasia decisions and the real soft-drain loop
cargo test --test supervisor_memory
cargo test --test supervisor_memory_loop

# Verify worker pool lanes (isolation, generation, conservation, deadlock grace)
cargo test --test supervisor_pool

# Verify the pool storm gate (4 lanes x 8 hard kills; ignored by default)
# --release, because the owner's local evidence is release-profile.
cargo test --release --test supervisor_pool_stress -- --ignored --nocapture

# Verify all four reap classes in one run (armed/clean/silent/orphan; ignored)
cargo test --release --test supervisor_pool_stress_mixed -- --ignored --nocapture

# Verify lease euthanasia of heartbeat-then-hang workers with a live observer
cargo test --release --test supervisor_pool_stress_lease -- --ignored --nocapture

# Verify chunked parsing equivalence, injected clocks and token sinks (invariant 11)
cargo test --test drain_feed

# Verify bench hygiene (setup outside the hot loop, pure overhead only)
cargo test --test bench_hygiene

# Verify one-slot conflation (latest wins, exact coalescing, payload drops)
cargo test --test conflation

# Verify envelope laws (zero disables, clamp, underflow/overflow own columns)
cargo test --test execution_envelope

# Verify harness determinism (scripted clock matrix, payload range, PRNG)
cargo test --test harness

# Verify zero-leak settlement: Arc/closure reclaim + byte-neutral 100k cycles
cargo test --test guard_settle_reclaim
cargo test --test guard_alloc_budget

# Verify out-of-process kill path under armed-hold (true ambush >= 70%)
# Windows (PowerShell); POSIX equivalents: scripts/stress_harness.sh --launch --aggressive
# and scripts/stress_multi_lineage.py
powershell -ExecutionPolicy Bypass -File scripts/stress_harness.ps1 -Kills 1000 -Launch -RawKill -Aggressive -ArmedHold

# Verify N independent lineages under a parallel death storm (Windows, 4 x 2,500 kills)
# -LaneRoot gives each lane its own working directory, so the worker's
# relative pid file cannot be read by another lineage; -ReportPath /
# -StatsPath / -LogPath name the three artifacts one run writes.
powershell -ExecutionPolicy Bypass -File scripts/stress_multi_lineage.ps1 -Lines 4 -KillsPerLine 2500 -Aggressive -ArmedHold

# The same 10,000 kills spread over 8 lineages — the saturation run
powershell -ExecutionPolicy Bypass -File scripts/stress_multi_lineage.ps1 -Lines 8 -KillsPerLine 1250 -Aggressive -ArmedHold

# Same storm on Linux/macOS (SIGKILL path, run by .github/workflows/stress.yml)
python3 scripts/stress_multi_lineage.py --lines 4 --kills-per-line 2500 --aggressive --armed-hold \
    --report target/multi_lineage_report.json --stats target/multi_lineage_stats.json \
    --log target/multi_lineage_run.log
```

### Gate taxonomy: semantic oracles vs drift tripwires

Two mechanisms protect this crate and they are not interchangeable:

- **Oracle** — a compiler, a real build, a real run or a committed
  measurement decides the guarantee (clippy lint, bare-metal compile,
  semver diff, `cargo test`, artifact comparison). Deleting the check's
  text does not weaken the guarantee; injecting the defect cannot pass.
- **Drift tripwire** — a text scan stands where no stable-Rust oracle
  mechanism exists. It is loud on drift (FAIL names the site) and
  guards *consistency*, not semantics.

`scripts/check_compile_gates.sh` / `.ps1` (7 gates, one `PARITY:` line per
flavor) and `tests/doc_sync.rs` classify as follows:

| Check | Guarantee | Class | Why this mechanism |
|---|---|---|---|
| Gate 1 — `#![forbid(unsafe_code)]` presence + `unsafe{` scan of src | No unsafe anywhere in the library | Tripwire around the real enforcement | Nothing at compile level tests an attribute's *absence*; the attribute IS the enforcement (any `unsafe` block fails the build) and the scan is the second contour that notices the attribute itself being removed |
| Gate 2 — arithmetic scan over the counter ledger | Stats counters never wrap | Tripwire with run-time-derived scope | A type-level oracle (newtyped counters) breaks the public `SnubberStats` API — rejected. The scan scope derives from `pub struct SnubberStats` fields + `in_flight` at run time, so a new ledger bucket is covered without editing either script (0.6.11) |
| Gate 3 — `format!`/`print*` scan of the three lock-path bodies | No allocation-for-formatting under the node mutex | Tripwire | No stable lint names "allocates while a lock is held"; bodies are extracted by function name and extraction failure FAILs the gate rather than skipping silently |
| Clippy denies in `src/lib.rs` (`unwrap_used`, `expect_used`, `panic`, `mem_forget`) | Panic-free library (Invariants 3 and 6 rest on it) and no forgettable guard | Oracle | Compiler-checked crate-wide since 0.6.11; every `#[allow]` is a reviewed site carrying its reason |
| Gate 4 — forbidden-metaphors grep (src, benches, examples, tests) | AGENTS.md §14 documentation register | Tripwire | Style policy — there is no semantic oracle for "what reads as marketing" |
| Gate 5 — core-only unit tests on the host + `thumbv7em-none-eabihf` compile + feature-shape anchors | The `no_std` layer, tests included, builds and passes without default features, and the library builds on bare metal | Oracle (the run and the compile) with tripwire anchors | The bare-metal build IS the gate; the host half runs the `#[cfg(test)]` blocks on both core shapes (`--no-default-features` and `--features alloc`), because those blocks compile against std in every default-feature run and a `Vec` in them failed only CI in 0.7.1. Missing toolchain = SKIP, and on CI SKIP = FAIL |
| Gate 6 — `cargo-semver-checks` against the last release | Public API honors semver | Oracle | Real API diff against the published baseline; on CI SKIP = FAIL |
| Gate 6b -- `tests/api_surface.rs` (the public SURFACE gate) | Every break of the class the semver tool cannot see is DECLARED | Oracle (the diff against the release tag) + declaration channel | `cargo-semver-checks` has no lint for an inherent method's return type and none for a type alias, so a diff that changes only those passes its 202 checks and the gate calls that "no breaking change" -- a hand-written list is a claim, not a proof. The scanner reads the crate's public surface (parameter and return types, where-clause bounds, alias targets, public field types, variant types, re-exports) and diffs it against the LAST RELEASE TAG; every removed or changed item must be named in the CHANGELOG's api-breaks block or the suite is RED. The baseline is the release, not a committed fingerprint, so the artifact cannot drift from the published API. A parameter name is not a break: the signature carries the TYPES, so a renamed parameter does not move the surface |

| Gate 7 — `mem::forget` text scan | Guards are never leaked by `mem::forget` | Tripwire around the oracle (deny) | The clippy deny is the enforcement; the grep is redundancy for the lint's restrict-group blind spots |
| `doc_sync` — headings, taglines, layer column, module paths, anchors | Public docs agree with each other and with the source layout | Tripwire | Text policy of prose docs; no oracle outside the text exists. Fails per doc, per heading |
| `doc_sync` — bench numbers | Measured latencies live in exactly one doc and equal the owner's local Criterion snapshot | Oracle against artifact (SKIPS loudly where the artifact is absent) | `test_bench_numbers_match_evidence_artifact` checks every `~<number>` citation in BENCHMARKS.md against the owner's local artifact `2026-12-09_bench_snapshot_spread_rows.md` (round-or-truncate), and README.md / docs/USER_GUIDE.md fail the suite if they quote any latency figure — they link instead of copying numbers; the guide's API & cost quick reference is a signature/footprint dictionary whose measured cost cells were replaced with structural costs (0.6.11). `test_bench_rows_quote_their_own_measurement` pairs each BENCHMARKS.md row with the snapshot row it names and requires the number to come from THAT measurement: an existence check alone let `pool.expired_lanes` publish another row's 5.4 ns while its own sweep measured 516 ns (2026-10-30). `test_the_spread_rows_quote_their_own_measurement` pairs the DISTRIBUTION rows (median, p90, p99, worst batch) with the same artifact's spread table, one number per column -- the mean and the spread live in DIFFERENT tables precisely so that a p99 can never be checked against a mean. `test_the_comparison_rows_quote_their_own_measurement` does the same for the cross-library table against ITS OWN artifact (`2026-12-09_comparison_same_host.md`), whose labels are spelled differently on purpose: a comparison row is not a bench row. The evidence is LOCAL-ONLY (2026-12-09): it is not in the git tree and not in the published crate, so where the file is absent these oracles SKIP with a visible message instead of pretending to have checked the numbers, and where it IS present (the owner's tree) every check runs in full. A gate that cannot see its evidence must not claim it checked it. The numbers themselves are floored by the ALGORITHM: a CRC32 frame row cannot read below 20 ns (see the CRC32 frame row below) |
| `doc_sync` — the prose under a table quotes THAT table | A paragraph next to a table tells the same story | Tripwire on the prose | `test_the_spread_prose_quotes_the_spread_table` reads the owner's local spread artifact and the prose block DIRECTLY under BENCHMARKS.md's Spread table: every figure the paragraph quotes must be a figure of the artifact's spread table, and every (p99 against median) pair must be the p99 and the median of ONE row, with the percentage the prose claims. Measured 2026-12-09: the table carried the fresh run (p99 102.0 ns) while the paragraph below it still quoted an older one (99.7 ns against 91.7 ns) -- the table CELLS were pinned to the artifact, the PROSE carried no `~` and no oracle could see it. The artifact is LOCAL-ONLY, so the oracle SKIPS with a visible message where it is absent |
| `doc_sync` — a quoted figure is a figure of a RECORDED run | The prose never publishes a number no run produced | Tripwire on the prose | `test_the_contended_prose_figures_come_from_a_recorded_run` requires every bare latency figure in the Contended and Compared-with-other-libraries sections to be a figure of SOME artifact under `docs/evidence/` (the local-only tree). The drifted paragraph quoted 195.6 ns and the comparison paragraph 177 ns -- figures of NO run -- while the table above them said 160.6 ns: a reader saw four numbers for one entity. The evidence is LOCAL-ONLY, so the oracle SKIPS with a visible message where the tree is absent |
| `doc_sync` — no stale wire-version claim | The published docs name the CURRENT frame version | Tripwire on the published docs | `test_the_published_docs_carry_no_stale_snapshot_version` rejects a stale `frame is vN` claim (v5, v6, v7) and the v3-era tail in BENCHMARKS.md, README.md, docs/USER_GUIDE.md and docs/INVARIANTS.md (CHANGELOG.md is exempt -- it IS the history). The stale tail lived in the API row of BENCHMARKS.md, not in the guide the scanner covered |
| `doc_sync` — a planned abort still owes its compensation | "Planned" names the FAULT KIND, not the work | Tripwire on the guide | `test_a_planned_abort_still_owes_its_compensation` requires the guide's LeaseEvent table to tell the reaper what a planned abort needs (an undo up to the stage), forbids the "nothing to compensate" wording on that row, and requires the guide to say IN WORDS that the compensation is still owed. Only a commit() and a scoped_async that compensated IN PLACE leave the reaper idle -- there the compensation already ran |
| `doc_sync` — the CRC32 frame rows cannot be FAST | A published frame row is above the algorithm's floor | Tripwire on the published number |
`test_the_crc_frame_rows_cannot_be_below_the_algorithm_floor` asks whether the number in
BENCHMARKS.md COULD be true: the frame seal is a BITWISE CRC-32 over 36 bytes (task 8 +
opcode 4 + payload data 24) at 8 iterations per byte, so a real frame costs ~52 ns. The
2026-12-09 artifact published 7.6 ns for `process_token.to_bytes()` and 2.0 ns for
`ProcessToken::write_to` — rustc 1.100 hoisted the loop-invariant frame out of the timed
window, and a broken reading is FASTER than the truth, so no ceiling could catch it. The
floor is the ALGORITHM, not a measurement, so the gate needs no artifact and runs everywhere |
| `doc_sync` — release history | The User Guide describes the current state; release history lives only in CHANGELOG.md | Tripwire | `test_guide_has_no_release_history` rejects the history constructs in the guide — `Fixed in …` / `Fixed after …` headings, a version-labelled Extensibility heading, `v0.…` header teasers — because a guide that narrates past releases reads stale the day after release; the audit tables live in the CHANGELOG appendix (0.6.11) |
| `doc_sync` — storm numbers | The BENCHMARKS.md termination-storm tables equal the owner's local harness reports | Oracle against artifact (SKIPS loudly where the artifact is absent) | `test_storm_tables_match_committed_reports` rebuilds, for each of the three 2026-10-31 reports (armed-hold, free-running, 8-lane saturation), the mode row, the per-lane bullet, the histogram-band line, the killer-counter line, the machine caption and the rescue-accounting fragment, and requires an exact line match against the owner's local `2026-10-31_multi_lineage_*_report.json`. Before quoting anything it checks each artifact against itself: `verdict: PASS`, `report_schema: 2`, release profile, `checks == lanes × 11/10 + 4/3` (11 per lane under `-ArmedHold`, 10 without the ambush-rate gate) with none red, one `armed_hold matches flag` gate per lane, one `resource window readable` gate per lane, kills/bands/killer counters/`tokens_rescued` conserved across lanes, `final_generation == kills + 1`, zero stale pids, `tokens_rescued == true_ambush` and `tokens_rescued + clean_settles == kills_completed`. The reader is scoped (one key inside one object) because `dispatch_us`, `samples` and `final_generation` appear once in the aggregate and once per lane — a first-occurrence reader answers an aggregate question with lane 0's number. The citation is pinned in both directions: BENCHMARKS.md must not name the superseded 2026-10-27 or 2026-10-30 set as current evidence (both stay in the local evidence set as the record of their tree). The CI-runner rows cite one named workflow run and are read from its workflow annotations — a runner's report is not a repository artifact, and the table says so in its own caption. The reports are LOCAL-ONLY (2026-12-09): the oracle SKIPS with a visible message where they are absent, and the doc publishes the FIGURES and the COMMANDS, never a link to a file no reader can fetch |
| `doc_sync` — pool storm numbers | The three `supervisor_pool_stress*` rows equal the owner's local reports | Oracle against artifact (SKIPS loudly where the artifact is absent) | `test_pool_storm_tables_match_committed_reports` derives every pool row from the owner's local `2026-10-30_pool_*_stress_report.json` and re-checks the report's own accounting first: `ambush + escape + stillborn + deadlocks == reaped`, `rescued == ambush == tokens_seen`, `final_generation == reaped/lanes + 1` per lane, 0 `token_lane_mismatch`, 0 conservation breaks — plus the per-mode extras (lease: `lease_kills == reaped` and a monitor that actually ran, whose `monitor_checks` the prose quotes; mixed: `deadlock: true` with `deadlocks == reaped/lanes`, because an orphan leg is named rather than counted as a rescue). It then reads `docs/USER_GUIDE.md`: the guide must NOT carry `wall_ms` or `monitor_checks` at all — a clock column copied into prose goes stale on the next run and nothing re-derives it — and it must NOT name the pool artifacts either, because the evidence is local-only: the guide names the RUN and the HARNESS, never a file no reader can fetch. The reports are LOCAL-ONLY (2026-12-09): the oracle SKIPS with a visible message where they are absent |
| `doc_sync` — the guide points at no unpublished evidence | A published doc that NAMES an evidence-backed oracle also says where the evidence lives | Tripwire on the prose | `test_the_guide_points_at_no_unpublished_evidence` takes the PARAGRAPH around every oracle name the guide quotes (`test_bench_numbers_match_evidence_artifact`, `test_pool_storm_tables_match_committed_reports`, `test_storm_tables_match_committed_reports`) and requires that same paragraph to carry the local-only law (`local to the repository owner` AND `skips loudly`) -- an oracle that reads the evidence tree SKIPS on a fresh checkout, so a doc that names it without the SKIP points a reader at a "committed report" that is not in the tree. It also rejects the stale phrasings outright (`from the artifact`, `committed reports`). The guide names the RUN and the HARNESS, never a file no reader can fetch |
| `doc_sync` — the published docs carry no lone carriage return | No published doc holds a CR that is not part of a CRLF | Tripwire on the bytes | `test_the_published_docs_carry_no_lone_carriage_return` reads README.md, BENCHMARKS.md, CHANGELOG.md, docs/USER_GUIDE.md and docs/INVARIANTS.md as BYTES and names every offending offset. One stray CR makes git treat the file as binary: the EOL normalization is skipped and a 30-line edit lands in the tree as a 3600-line rewrite, which reads as a full-file replacement and hides the real change -- the symptom is invisible in the diff summary and expensive to undo |
| `guard_sampler` — the published guard size equals the measured one | The guide's guard footprint is the MEASURED size, not a stale pair | Tripwire on the prose + the type | `the_documented_guard_size_matches_the_measured_size` reads `docs/USER_GUIDE.md` and requires the size stated next to `TrackedGuard<fn()>` to be the one `size_of` reports (336 B), and rejects the pre-0.9.0 pair (304 → 320 B) outright: one published document told two stories about the same struct, and a reader sizes a stack frame by it. The companion `track_guard_stays_within_the_size_ceiling` keeps the CEILING (a budget); this one keeps the TRUTH |
| `guard_sampler` — a guard held across an await rides in the future | The published async footprint claim has teeth | Tripwire on the relation | `a_guard_held_across_an_await_rides_in_the_future` measures a future that holds the guard across an await and requires it to be at least as large as the guard (336 B is a little over five 64-byte cache lines, so every concurrent async task pays it) and strictly larger than a guard-free future. The byte count of a future is the COMPILER's business, so the gate pins the RELATION, not a number -- and the published claim rests on the relation |
| `doc_sync` — published docs link no unpublished artifact | The public docs never point at a file the reader cannot fetch | Tripwire on the text + the tree | `test_the_published_docs_link_no_unpublished_artifact` runs on EVERY tree, published or local, because it is about the PUBLIC DOCS and not about the artifact: no published doc may contain a markdown link into `docs/evidence/` or to `docs/RISK_AUDIT.md`; the reader-facing docs (BENCHMARKS.md, docs/USER_GUIDE.md) may not NAME an artifact file either, so the published prose carries the FIGURES and the COMMANDS that reproduce them; `Cargo.toml` must exclude both paths so the published crate cannot ship a doc that names a file it does not have; and the git tree must not track them. It fires hardest exactly where the artifact is missing — a fresh CI checkout — which is the point: the artifact-backed oracles SKIP there (a gate that cannot see its evidence must not pretend to have checked it), so this tripwire is what keeps the policy honest in CI. The CHANGELOG and this catalogue are exempt from the NAME rule: they are the history and the gate register |
| `doc_sync` — one report schema for two harnesses | The PowerShell and Python storms emit the same keys, so one oracle reads a Windows and a POSIX artifact | Tripwire on the harness sources | `test_storm_harnesses_publish_one_report_schema` parses both report payloads indentation-scoped (nested lane blocks cannot join), requires ≥ 25 keys each, compares the shared prefix name by name, and pins the Python-only tail to exactly `platform,kills_dispatched,fd_sampling`; it also fails if either harness drifts back from the disjoint `band_*` histogram keys to a running-total `le_*` name. `test_both_storm_harnesses_gate_the_armed_hold_shape` requires one emission site of the `armed_hold matches flag` gate in each source: two sites emit two numbers and no oracle reads the extra, and a missing site lets `-ArmedHold` reach no supervisor while every other gate stays green |
| `doc_sync` — PowerShell sources are ASCII | Every `scripts/*.ps1` byte is ASCII, because the Windows runner decodes a BOM-less UTF-8 file as cp1252 | Tripwire on the bytes | `test_powershell_scripts_are_pure_ascii` reads each file as raw bytes instead of decoding, names file, count and first offending offset, and requires at least four files so a reflowed glob cannot pass vacuously; a local `Parser::ParseFile` decodes as UTF-8 and cannot see what the runner gets: an em dash's three bytes are read as cp1252 and end in U+201D, a quote character PowerShell honours |
| `doc_sync` — README advertises no blindness page | The README states what the crate does, never a list of what it cannot see | Tripwire on the text | `test_readme_does_not_advertise_what_the_crate_cannot_see` fails on `platform boundary`, `what the crate cannot see`, `platform monitor`, `blind spot`, `OpenInputDesktop`, `SetWindowsHookEx`, `SendInput` or `mouse_event`, and first proves it read the real README (a length floor plus the `## When to use / when not` section), so a truncated file cannot pass by having nothing to find. The page removed in 0.7.7 enumerated a secure desktop, a removed hook, a held button and unsampled counters; the absence of an OS call is not a guarantee to sell |
| `scripts/check_test_count.sh` | The suite that ran is green, its COUNTED tests clear the floor, and README.md publishes no test count | Oracle | Counts the REGISTERED tests through `cargo test -- --list` -- never through the captured `test result:` lines, which a repeated suite summary can inflate (measured: `tests/rotation.rs` printed its 13 tests three times in one run, so the parsed sum overcounted the suite by 26); the ignored lanes come from the same list with `--ignored`. Fails on any failure, on a suspiciously low count, or on a `tests-N passed` badge / "N passing tests" claim returning to the README (0.6.11: the vanity badge was deleted, so the gate guards its absence) |
| `scripts/release.{sh,ps1}` — one fingerprint, two flavors | The release battery runs the SAME steps on POSIX and Windows | Tripwire on the sources + Oracle on the printed lines | The release host is Windows and has no WSL, so a POSIX-only release path is a path that cannot be run where the release happens. Both flavors publish `PARITY: steps=fmt,clippy,doc,suite,count,gates,lanes,identity,dryrun lanes=3`; `tests/doc_sync.rs::test_the_release_path_has_two_flavors_that_agree` compares the two SOURCES (the twin pairs exist, the fingerprints are equal, the two suite-count floors are equal) and the CI job `Release Path Flavor Parity (.sh vs .ps1)` compares the printed lines. Hand-porting the battery to PowerShell found two defects the POSIX flavor never had: a UTF-16 log from a PowerShell redirect (the verdict read it as an empty file) and a case-insensitive `FAIL` scan that read the semver summary as a gate failure |
| `scripts/check_release_tag.{sh,ps1}` | The version in `Cargo.toml` matches the latest tag and is documented in CHANGELOG.md | Oracle (git + text) | A cut without a bump, a bump without a CHANGELOG entry and a manifest behind the tag all fail. Tags are never created here — reporting the drift is the gate's job. In CI a missing baseline is exit 2 (misconfiguration), not exit 1 (drift), so the two flavors answer the same way |
| README snippets compile | Every runnable Rust block in README.md type-checks against the real API, so a pasted quick start cannot be stale | Oracle (the compile) with tripwire anchors | `cargo test --doc` compiles the fences through the `#[cfg(doctest)] #[doc = include_str!("../README.md")]` hook in `src/lib.rs` — the compiler is the oracle, so no assertion text is needed (0.6.11, after doc-bug H5: a README snippet carried a wrong arity). Two tripwires keep the mechanism itself from vanishing: `test_readme_is_wired_into_doctests` (a deleted hook would silently drop the README out of the doctest run) and `test_readme_fences_have_a_compile_verdict` (3 `rust,no_run` fences, `rust,ignore` capped at the one registered WITHOUT block, no modifier-free fence at all) |
| README assets resolve off-GitHub | The README renders identically on crates.io / docs.rs, not only on GitHub | Tripwire | `cargo package` excludes `assets/` and the registry pages have no repository tree behind them, so a relative `src="assets/…"` is a broken picture there; `test_readme_assets_are_absolute` requires an `https://` href and checks that a raw.githubusercontent.com path still exists in the tree at the named branch (0.6.11) |
| `rollback_guardrails` wedge canary | A rollback body that never returns is nameable from outside and never finishes | Oracle (real subprocess run) | The child arms `rollback_budget_ms`; a second thread of the child calls `watchdog::poll_rollback_node`; the parent requires the `RollbackStall` verdict BEFORE it kills the process. A child that only hangs fails the gate, so the assertion got stronger when the verdict arrived (0.6.12) |
| `lock_hierarchy::rollback_bodies_never_run_under_the_node_lock` | Rollback bodies never run under the node ledger lock | Tripwire (static scan, doc-comments stripped) | No stable lint names "a lock is held across this user callback"; the scan asserts its own site inventory (13), so a renamed or reformatted call site fails the gate instead of silently shrinking it (0.6.12) |
| `rollback_guardrails` phase tests | A running rollback is observable from any thread without the lock | Oracle (real run) | Real threads park a body; a second thread reads `epoch`/`task_id`/`elapsed_ms` and `watchdog::poll_rollback_node`, including the unarmed-clock refusal (0.6.12) |
| `rollback_guardrails::rollback_reentrancy_policy_refuse_returns_error` | Re-entrant admission is a per-thread policy: `Allow` counts, `Refuse` fails before any lock | Oracle (real run) | Sync arms a real bulkhead and async polls a real future; `classify()`/`backpressure()` pin the refusal class, and another thread is asserted unaffected (0.6.12) |

Two rules follow for the next refactor: do not add a hand-maintained list of
names or numbers to a tripwire when the list can be derived at run time
(Gate 2's counter scope, doc_sync's artifact rule are the precedents); and do
not delete a tripwire because it "only matches text" — where no oracle
exists for the guarantee, a loud drift alarm IS the protection.

### Test threshold convention: determinism, not percentages

Every volume assertion in a test must be tied to the mechanism the test
exercises, never to a share of total attempts:

```rust
// Right: each trip must be backed by real admitted work, and the refusal
// path the lane exists to prove must have fired.
assert!(admitted >= stats.breaker_trips.max(1));
assert!(stats.breaker_rejections > 0);

// Wrong: once a breaker trips, HalfOpen admits exactly one probe and
// refuses the rest, so admission volume is bounded by probes per trip.
// A percentage floor measures scheduler speed, not correctness:
// 0.6.9 shipped `admitted >= attempts / 10`, passed in debug, and failed
// in release CI (301 admitted of 12000, 75 trips, 11698 refusals).
```

Two corollaries:

- Release-mode lanes belong to the release gate. `bash scripts/release.sh`
  (or `powershell -File scripts/release.ps1` — the two flavors publish the
  same fingerprint and CI compares them) runs the `#[ignore]` pool storms,
  breaker churn and termination storm in `--release`;
  `.github/workflows/ci.yml` runs them on every push/PR, so a tag is never the
  first place they execute.
- Do not assert best-effort standard-library behavior that depends on
  backend codegen. `Waker::will_wake` compares vtable pointers; std relies
  on LLVM merging two identical const-promoted `RawWakerVTable`s, which
  Miri never does, so a cloned std `Arc` waker compares unequal under Miri
  only. Gate such asserts with `cfg(not(miri))` and say why.

### Invariant 43: an undeclared exit is a FAULT until the perimeter declares it

A guard has ONE exit law: it either commits or it rolls back, and an
uncommitted guard is a bug. A traffic perimeter has a second kind of
death -- the CLIENT leaving -- and on that perimeter a disconnect is
ordinary traffic, not a server fault. The crate does not get more
forgiving: it gets a DECLARED exit class.

- The ticket (`SlotPermit`) has FOUR exits: `commit()` (the work
  succeeded), `fail(kind)` (the BACKEND failed -- the normal fault
  path), `cancel()` (the CLIENT left -- benign) and the bare Drop (the
  exit where NO code runs).
- The DEFAULT is fail-closed: a bare ticket Drop is booked exactly like
  a forgotten guard (`FaultKind::ImplicitDrop`), it feeds the failure
  streak, and the policy table decides what the trip does. A guard's law
  and a ticket's law are the SAME law until the node says otherwise.
- The node says otherwise with `benign_exits(BenignExits::ClientSide)`:
  on such a node a bare ticket Drop is a client-side exit -- COUNTED in
  its own lock-free column, and it never touches the streak, never
  writes a `FaultRecord`, never takes the mutex. Three consecutive
  client disconnects can no longer take the node down.
- The policy lives on the NODE because a bare Drop cannot call a method,
  and in the disconnect case no code runs at all. `permit.cancel()`
  covers the case where the code DOES run and knows the exit was
  client-side.
- The ticket keeps its OWN four-column ledger (`slot_started()` /
  `slot_committed()` / `slot_failed()` / `slot_benign_releases()`),
  because the cold frame derives its depth from the GUARD's books: a
  ticket's traffic must never grow that depth. The OCCUPANCY stays
  shared -- one admission book, two primitives -- so `in_flight()` stays
  exact for both and the bulkhead cannot lie.
- A benign exit is not a failure, so it never feeds the streak: the
  breaker's law is unchanged, and only the DECLARED class is exempt.
- A cancel storm is a VERDICT, not a fault: `AnomalyKind::CancelStorm`
  fires when the benign share of the settled ticket exits crosses the
  flood threshold. It is node-level -- the cold frame is a fixed wire
  contract and cannot carry the ticket's ledger.

Verification: `tests/misuse_slot_ticket.rs` (the happy path, the
refusals, the fail-closed default, the declared benign class, the
forgotten ticket, the underscore permit, the ticket that outlives the
node handle, the mixed-script equation, the guard's untouched books) and
`tests/conservation_model.rs` (the ticket's own equation).

### Invariant 44: a queued ticket keeps its place

The ticket's async entry is a WAITER, not a refusal: when the bulkhead is
full the future parks its waker in the node queue (0 % CPU) and is woken
when a slot comes home. A queue that lost its order would turn backpressure
into a lottery, so the hand-off is a RESERVATION and the baton never
stops.

- The hand-off is a RESERVATION: the slot travels WITH the waiter, so a
  fresh arrival cannot barge in front of a ticket that already queued.
  The count never dips while the queue is not empty.
- A cancelled ticket gives the permit BACK: a dropped task must not hold a
  slot hostage, and the next waiter inherits the slot (a transfer, not a
  release and a re-reserve).
- A full QUEUE refuses with `EnterError::QueueFull` (the ceiling is
  `queue_limit`; `0` disables the queue and the ticket refuses fast), and
  an evicted waiter is WOKEN, never left hanging: its next poll resolves
  to the honest verdict.
- The ticket carries NO rollback: the queue's hand-off is guard-shaped,
  but a hand-off only moves a SLOT -- the four exits (commit / fail /
  cancel / the declared bare Drop) stay the ticket's.
- A ticket that outlived its lease in the queue is refused with
  `EnterError::QueueTtlExpired`, and the refusal is NOT an admission.

Verification: `tests/slot_ticket_queue.rs` (the hand-off, the
reservation nobody may steal, the cancelled ticket that gives the permit
back, the baton that passes, the full queue, the disabled queue, the
eviction, the expired lease and the ticket's own equation through the
queue).

### Invariant 45: the breaker's own switch is the only way to say OFF

The breaker has THREE automatic trip triggers, and each one answers to its
OWN knob: the consecutive-failure STREAK (`trip_after_failures(n)`, off at
`n == 0`), the windowed-batch PERCENTAGE (`failure_rate(window, percent)`,
off at `window == 0`) and the fault POLICY table (a `TripBreaker` action,
e.g. `Panic -> TripBreaker`). A `0` in one knob silences THAT knob and
nothing else, so a caller who needs "never isolate" needs ONE switch that
no trigger can reach.

- `BreakerPolicy::Off` is that switch, and it is enforced where the
  breaker bits are WRITTEN: the admission book refuses every opening
  transition, so the streak, the window and the policy table are
  physically unable to fire, in any combination of knobs.
- A refused trip books NOTHING: the trip counter does not move, so a node
  that never trips never claims a trip.
- "Off" silences the BREAKER, not the node: faults are still booked, the
  rollback still runs, and the telemetry still counts. A node that cannot
  isolate is not a node that cannot see.
- The legacy combination (the streak off AND no window armed) still
  silences the policy trip: the stress and server nodes rely on it.

Verification: `tests/breaker_policy.rs` (the switch with every trigger
armed, the same scenario without it, the switch is not a no-op, the
rollback still runs, the legacy node, the windowed batch and the failed
probe).

### Invariant 46: the tape's ring is ONE region, whatever the cursor says

`FlightTape<N>` is a fixed ring of `N` cells with a write cursor and a
live length. While the tape is not full the live cells are `0..len` and
the cursor is `len`; once it is full the cursor IS the oldest live cell
and the cells wrap. Two views read that ring — `iter()`/`at()`/
`oldest()` from the oldest, `newest()`/`last_with_code()` from the
newest — and both must see the SAME cells.

- The invariant that makes them agree is `len < N => next == len`. A
  tape that breaks it names cells it does not own: `iter()` reports
  `0..len` while `newest()` reads a cell OUTSIDE that region — a dead
  cell, or a neighbour's event, presented as the newest one.
- The boundary restores it. `FlightTape::from_raw` clamps `len` to
  `N` and, while the tape is not full, sets the cursor to `len`; a
  frame whose cursor byte disagrees with its length byte therefore
  cannot produce a tape that disagrees with itself.
- `Snapshot::decode` reads both bytes from the frame, so a crafted
  frame is exactly that input — and the cursor is otherwise WRAPPED, so
  no frame indexes outside the ring: the decode is total. `N == 0`
  records nothing and divides by nothing.

Verification: `src/tape.rs::tests::a_hostile_next_cannot_disagree_with_the_live_region` (a crooked cursor must not make the two views disagree), `tests/diagnostics.rs::a_hostile_tape_cursor_stays_inside_the_ring` (a CRC-valid frame with an out-of-range length and cursor: the length is clamped, the cursor wrapped, the ring still records) and `tests/diagnostics.rs::the_flight_tape_survives_the_frame_round_trip` (an honest frame restores the tape byte-for-byte).

### Invariant 47: the pulse is ONE atomic, on every target

`WorkerPulse` is a single atomic counter: 8 B where 64-bit CAS exists
(`AtomicU64`), 4 B where it does not (`AtomicU32` -- ARMv6-M / ARMv7-M).
The width is a property of the TARGET, not a contract of the crate; what
the contract IS is that the pulse stays ONE atomic, so the worker
advances it with a single release store and the watcher reads it with a
single acquire load.

- The width law is checked at BUILD time, in `src/clock.rs`, with the
  expectation derived from the target's `target_has_atomic`: 8 B with a
  64-bit CAS, 4 B without.
- A runtime test could not carry it. Bare metal has no test harness and
  every std target has 64-bit CAS, so the 32-bit branch is COMPILED (CI:
  `thumbv7em-none-eabihf`) but never RUN -- the build-time check is the
  only place that branch can be proven, which is why it is the only
  carrier.

Verification: the build-time check in `src/clock.rs` fires on every
target the crate is compiled for -- the host and `thumbv7em-none-eabihf`
in CI alike.

### Test synchronization convention: handshake, not sleep margins

A test that needs another thread to free a resource must synchronize on an
observable event, never on "sleeping long enough":

```rust
// Wrong: bets that the commit lands inside the park window. A loaded
// runner can deschedule the committing thread for longer than the margin,
// after which the parked caller legally reports BulkheadFull (this is
// exactly how `block_caller_parks_then_admits_freed_slot` flaked).
std::thread::sleep(Duration::from_millis(10));
probe.commit();

// Right: the admission hook runs only when the bulkhead is full, so it
// proves the caller reached the park branch; blocking it until the holder
// commits makes the freed slot a certainty before the re-check.
reached_rx.recv_timeout(Duration::from_secs(5)).expect("parked");
probe.commit();
release_tx.send(()).expect("hook still waiting");
```

Bounded waits (`recv_timeout`, not `recv`) so a broken handshake fails the
gate instead of hanging the runner.

---

## 3. Reporting a Discrepancy

If you identify a scenario where any of the forty-six invariants above fails using purely Safe Rust:

1. **Minimal Reproduction:** Construct an isolated integration test demonstrating the violation (failing an explicit `assert!`).
2. **Deterministic Trigger:** The test must run and fail within 30 seconds without requiring external infrastructure.
3. **Submission:** Open an issue or Pull Request titled `invariant-violation: <invariant_name>` containing the test case in `tests/`.

Confirmed defects will be patched immediately with a dedicated regression test named after the reporter or organization.
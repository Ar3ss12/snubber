# Risk audit: the User Guide, read against the source

Scope: `docs/USER_GUIDE.md` (3 139 lines) read in full and checked against
`src/`. Five questions, one section each:

1. can the crate CRASH the program, or can a caller crash it;
2. can the API be used CARELESSLY, or misread;
3. what does an ADVERSARY get -- from the app side and from the local side;
4. where is the behaviour UNDEFINED or ambiguous;
5. when does the user NOT SEE the error.

Every finding carries its evidence and its verdict:

| verdict | meaning |
|---|---|
| COVERED | a test or a type already pins it |
| DOCUMENTED | the guide states it; nothing to fix |
| FIXED | a real defect, fixed in this batch |
| NAMED | a real limit that cannot be closed in-crate; now stated |

The five classes below end with the batch's changes. The machine-checked
half of every finding lives in `tests/misuse_*.rs` and in
`tests/doc_sync.rs`.

---

## 1. Crashes: can the crate crash the program?

### 1.1 There is no user-reachable panic -- COVERED

The crate is `#![forbid(unsafe_code)]` (no UB, no raw pointers, no
`transmute`), and every `expect`/`unwrap` in `src/` is either in a
`#[cfg(test)]` block or STRUCTURALLY unreachable:

| site | why it cannot fire |
|---|---|
| `src/protect.rs:77,90,105,122` | `Protected::new` fills both slots; only `commit`/`abort`/`Drop` take them, and all three consume `self` |
| `src/async_engine/resource.rs:517` | `AsyncResource::into_inner` consumes `self`; `new` fills the slot |
| `src/node.rs:6029,6091,6530` | the rollback slot on admission: `new` puts it there, only the settle takes it |
| `src/node.rs:8320,8552,8732` | the SINGLE-SETTLE invariant: `commit`/`abort`/`check_timeout` consume the guard by value, so a double settle is a compile error, not a panic |

The one way a caller could reach a `panic!` -- settling the same guard
twice -- is rejected by the type system: `commit(self)` moves the guard.

### 1.2 A panic inside the user's rollback body -- COVERED

`src/node.rs:3158` and `src/lib.rs:736,766` wrap the body in
`catch_unwind`: the panic is swallowed, the books still settle, the mutex
is never poisoned (`poison_recoveries` stays 0). The erased PROBE path is
the documented exception: the settle runs FIRST and the panic is re-raised
afterwards (`resume_unwind`), so the books are settled and the caller still
sees the panic.

### 1.3 A panic inside a foreign hook -- COVERED

`run_admission_hook` (`src/node.rs:3944`) catches a panicking
`friction_fn`/`pressure_fn`/custom reaction, clears `half_open_probe` under
a fresh lock (the breaker is never welded shut) and RE-RAISES the panic.
The hook runs OUTSIDE the node lock, so it cannot deadlock either.

### 1.4 Overflow and truncation -- COVERED

Every counter is `saturating_*`; the one documented exception is the atomic
admission book (its counters are bounded by the bulkhead ceiling). Every
`as u8` in `src/` is guarded by `.min(255)` / `.min(100)` -- no silent
truncation.

### 1.5 The failure mode that is NOT a panic -- DOCUMENTED

A hang: the reaper must not re-enter its OWN node. The sync arm is refused
(`BulkheadFull`), the async arm would park forever. The guide states it
(§7c) and the crate refuses the sync arm.

---

## 2. Careless use: the API can be misread

### 2.1 `let _ = node.enter_auto(..)` -- COVERED

The guard drops at the end of the statement: the rollback runs before the
work starts. The lint that sees it (`let_underscore_drop`) is
allow-by-default, so the `#[must_use]` message is the guard -- and it now
names the shape. Tripwire:
`test_the_guard_must_use_names_the_let_underscore_footgun`.

### 2.2 The `task_ttl` scope said the OPPOSITE of the code -- FIXED

The builder's rustdoc claimed: "a re-park starts a fresh clock ... 
`task_ttl` bounds ONE queue wait". The code stamps the origin at the
FIRST park and NEVER re-stamps it (`src/node.rs:6367`; the re-park path
keeps the stamp on purpose -- a re-stamp would let a spinning executor
starve the check forever). The lease therefore bounds the TOTAL queue
RESIDENCE of one admission.

The guide already said the truth; the API doc was the odd one out. A
developer who trusts the rustdoc sets `task_ttl(50ms)` expecting "at most
50 ms per wait" and gets "give up after 50 ms TOTAL" -- and the refusal
is `Refusal::Ignore`: the request is DISCARDED, not retried.

Fixed: the rustdoc rewritten, the guide's bullet extended with what the
expiry books, and a tripwire pins both homes:
`test_the_task_ttl_scope_is_stated_the_same_way_everywhere`.

### 2.3 The erased PROBE does not hold the bulkhead -- DOCUMENTED

`arm_probe*` releases the slot at ADMISSION: `max_in_flight` bounds
ADMISSIONS, not live probe guards. A daemon that arms a probe in a loop
is not bounded by the ceiling. The type split (`ProbeSlot` /
`HoldingSlot`) makes the mistake a compile error where it can be, and the
guide's "Scope correction" states it where it cannot.
Tripwire: `test_erased_probe_bulkhead_scope_stays_documented`.

### 2.4 The node HANDLE is not a node -- COVERED

`SnubberNode::clone()` shares the bulkhead, the breaker and the books.
`tests/misuse_node_handle.rs`.

### 2.5 The refusal MAP -- COVERED

Every refusal names its cause and the cause names the ONLY correct
reaction; a wrong reaction is a storm (`RateLimited` sleeps for nothing, a
stale epoch retries forever). `tests/misuse_admission_map.rs` pins the
map, the counters and the conservation.

### 2.6 The `0` knobs -- DOCUMENTED (each one)

`max_in_flight(0)` = always full (a deliberate test backdoor),
`queue_capacity(0)` = the async queue is DISABLED, `trip_after_failures(0)`
= the streak is OFF but a POLICY trip still fires (the "1 of 40000"
trap), `timeout_ms`/`task_ttl`/`payload_budget`/`rate_per_sec` = `0`
disables the knob. The breaker OFF trap has its own misuse suite.

### 2.7 `check_timeout()` consumes the guard -- COVERED

`Result<Self, TimeoutCheck>` moves the guard, so the Err variant cannot be
followed by a `commit()` -- the "settled twice" mistake is a compile
error. The guide states the duty: the Err variant means the transaction is
ALREADY settled, so the caller must stop working.

### 2.8 The scope trap -- COVERED

`scoped` + `spawn` moves the work out of the slot it was given.
`tests/misuse_scope_traps.rs` measures it.

---

## 3. The adversary: the app side and the local side

### 3.1 The wire can be forged -- COVERED (the keyed wire)

The CRC32 seal is PUBLIC: anyone who can write into the pipe can recompute
it and forge an arm frame. The keyed wire (`SNUK`, 48 B, SipHash-2-4 under
a 128-bit key, constant-time compare) closes that: a plain frame on a
keyed drain is refused (`auth_failures`), and an authenticated frame on a
keyless drain is refused too (`seal_failures`).

### 3.2 The keyed wire gives AUTHENTICITY, not FRESHNESS -- NAMED

The tag covers the body (task + opcode + payload data). It carries NO
nonce and NO sequence, so a CAPTURED frame verifies again when it is
replayed: the scanner delivers it, and the drain re-arms the token (the
armed table replaces the entry of the same task id; a task id that was
already committed is armed again). On the child's death the supervisor
then executes the app's rollback for a transaction that had already
settled.

The guide's threat table said what the keyed wire catches and what it does
NOT catch -- but the replay was in NEITHER column, so a reader concluded
the keyed wire closed the forgery hole completely. It closes forgery, not
replay.

The crate cannot add freshness without a nonce the 44/48 B wire does not
carry. So the limit is NAMED instead: the guide's threat table and the
rustdoc of `to_bytes_authenticated` now say it, and the mitigation is the
app's (private pipe, monotonic task ids per lineage). Tripwire:
`test_the_threat_model_names_the_replay_limit`.

FOLLOW-UP (the replay batch, B+D): the crate cannot PREVENT a replay, but
it can STATE it. Every drain remembers the last `SETTLED_RING_MAX` (64)
settled task ids, so an arm that names one of them is a RE-ARM of a
settled id -- counted (`replayed_arms()`), kept for forensics
(`take_replayed_tokens()`) and MARKED on the rescued token
(`RescuedToken::replayed`). The app judges the fact:
`ReplayPolicy::Arm` (the default) keeps the rescue and marks it;
`ReplayPolicy::Refuse` schedules NO rescue for it (opt-in -- it asserts
the app's task ids are used once per lineage). The "settled task id"
memory does NOT break the legitimate task-id-reuse pattern
(`ProcessToken::simple(0, ..)` in a loop): it is a FACT, not a refusal.
Verification: `tests/misuse_replay.rs`, Invariant 40.

### 3.3 The lane namespace and the opcode allowlist -- COVERED

A child that names another lane's hardware is REFUSED, counted and kept
(`foreign_tokens`, `take_refused_tokens`); the opcode allowlist is the
second half (`unauthorized_opcodes`). The default is permissive on
purpose: the crate does not guess the app's vocabulary.

### 3.4 The digest is OPAQUE -- COVERED

The crate never interprets the 64 B and never writes a file from it. The
app bound-checks it: `get_u32`/`get_u64`/`get_bytes` return `None` for a
field that does not fit, never a wrapped value.

### 3.5 The key -- COVERED

`AuthKey::from_env` reads the ENVIRONMENT, never argv (argv is visible to
every process on the machine); a missing or malformed value is refused,
never repaired; `AuthKey`'s `Debug` prints a FINGERPRINT, never the key
bytes (unit-tested).

### 3.6 The hostile INPUT (app side) -- COVERED

The payload budget refuses before the hardware is armed; the epoch gate
cuts replays and reorders; the rate limiter sheds spam in its OWN column;
the memory sampler refuses admissions lock-free above the soft mark. No
input can reach the rollback body without an admission.

### 3.7 The dead child -- COVERED

The broken pipe on the 68 B handoff digest is absorbed ON PURPOSE: the
replacement that never read its digest is a replacement that DIED, so the
supervisor reports a death, not a crash. `tests/misuse_dead_child.rs`.

---

## 4. Undefined or ambiguous behaviour

### 4.1 No UB -- COVERED

`#![forbid(unsafe_code)]`; no `transmute`, no raw-pointer casts; the
checkpoint packing is explicit (`to_le_bytes` into a zeroed buffer).

### 4.2 The clock -- COVERED

Every deadline, lease and pulse is MONOTONIC. The wall clock is banned at
the SOURCE level: `test_the_crate_never_reads_the_wall_clock` scans `src/`
for `SystemTime::` and `UNIX_EPOCH`.

### 4.3 The poisoned mutex -- DOCUMENTED

`SafeLockExt` recovers and COUNTS (`poison_recoveries`), and the tick is
best-effort: it is skipped when the ledger is held, so the counter can
UNDER-report by design. The guide says so.

### 4.4 The order is an event, never a duration -- DOCUMENTED

Under Miri (and on a slow host) a DURATION is not an ORDER: a waiter must
be released BY an event, never by a sleep. The ordering tests use
handshakes; the wall-clock-margin tests (the TTL) are ignored under Miri.

### 4.5 The queue TTL expiry is booked as a CATASTROPHIC kind -- NAMED

`src/node.rs:6148` books the expiry as `FaultKind::Timeout`. That kind is
catastrophic in every other respect: `catastrophic_faults()` counts it,
so the triage card reads `CRIT` and the CI gate reads a `Catastrophic`
anomaly -- for a node whose ASYNC QUEUE was merely slow. The metric it
bumps is `watchdog_timeouts_total` ("task hung past heartbeat"), which is
the wrong story for a queue wait. The guide's contour table classified
neither the expiry nor the streak rule.

The SAFETY property holds and is now pinned: a refusal is not a settled
failure -- it never feeds the failure streak (`note_outcome` runs on a
SETTLE) and it never trips the breaker. Four expired waits leave the
breaker CLOSED (`tests/misuse_slow_queue.rs`).

Fixed: the guide names the hybrid (the table plus two rules: a SETTLED
failure feeds the streak, a REFUSAL never does), the rustdoc says what
the expiry books, and the tripwire
`test_the_contours_classify_the_queue_ttl_expiry` pins the wording.

---

## 5. The blind spots: when the user does NOT see the error

### 5.1 The snapshot is a FIXED frame -- FIXED (the card now admits it)

Two of the node's columns do not fit in the 512 B frame: an
UNACKNOWLEDGED compensation and an UNFINISHED teardown. Every
snapshot-based surface therefore reads `OK` on a node whose compensation
broke:

| surface | sees the live columns? |
|---|---|
| `find_anomalies_for_snapshot` (the cold scan, the `app.snub` boot path) | NO |
| `write_triage` (the snapshot card) | NO |
| `print_health` / `write_health` (the pulse console) | NO |
| `find_anomalies_for_node` | YES |
| `write_triage_node` | YES |
| `assert_no_anomalies!` (the CI gate) | YES |

Fixed: the snapshot card now PRINTS that it never looked --
`live     unavailable (snapshot-only card -- use write_triage_node)`. A
card that reads `OK` while it never looked at an uncompensated delivery is
a card that lies by omission. The hole itself is honest and cannot be
closed (the frame is full: 508/508 payload bytes used), so it is named
and the node-level tools are the ones that carry the truth.

Pinned by `tests/misuse_diagnostics_blindspot.rs`: the hole is real (the
snapshot card says `OK`, the pulse console says `CRITICAL: 0 breaches`),
and the node-level card says `CRIT` / `uncompensated=1`.

### 5.2 The post-mortem artifact inherits the hole -- DOCUMENTED

`app.snub` is the same fixed frame, so a shipped file can never show an
uncompensated delivery. The guide (§7e) says so; the honest answer is a
node-level scan while the node is alive.

### 5.3 The false CRIT -- NAMED

The mirror image of 5.1: a slow queue reads `CRIT` (see 4.5). Named, not
hidden.

### 5.4 `min_sample` -- DOCUMENTED

The rate-based verdicts (bottleneck, flood, preempt storm) need
`min_sample` admissions (100 by default), so a young node reads `OK`.
The catastrophic verdicts and the two mirror verdicts IGNORE `min_sample`:
ONE broken compensation is a verdict, not a statistic.

### 5.5 `stats()` in a hot loop -- DOCUMENTED

`stats()` clones `last_fault`; the profiler shows it at 160 CPS. The guide
says "snapshot rarely and cache".

### 5.6 The silent discards -- DOCUMENTED

`Refusal::Ignore` (a stale epoch, an expired lease) drops the request --
the HTTP mapper answers `200`. The counters are visible
(`stale_epochs_rejected`), but the CALLER sees nothing. The guide's
`AsyncGate` section states it and warns that only a CALLER's epoch can
land there (`admit_auto` mints a fresh ticket).

### 5.7 A dead reaper is a STUCK state, not a clean one -- DOCUMENTED

The queued permits stay held: the barrier never opens and `in_flight()`
never reaches 0. `LeaseSender::pending()` is the visible backlog; the
guide gives the two moves (K reapers on cloned receivers, one spare
clone).

---

### 5.8 The release gate cannot see a changed RETURN TYPE -- FIXED (the surface gate)

`cargo-semver-checks` has NO lint for an inherent method's return type and
none for a type alias: a diff that changes only those passes its 202
checks, and the gate calls that "no breaking change". A break published
that way reaches the user as a source-level surprise -- no major bump, no
migration note -- which is the one error a semver contract must never make.

The class is now CHECKED, not remembered: `tests/api_surface.rs` scans the
crate's public surface (the parameter and return types, a where-clause
bound, a type alias' target, a public field's type, an enum variant's
type, a re-export) and diffs it against the LAST RELEASE TAG. Every item
that was removed or changed must be NAMED in the CHANGELOG's declaration
block, or the suite is RED. The baseline is the release itself, so the
check cannot drift from the published API.

What it does NOT do: it does not decide whether a change is breaking --
the declaration channel argues that, as it does for every other break. It
only refuses to let a break pass undeclared. And a parameter NAME is not a
break: the signature carries the types, so a renamed parameter does not
move the surface.

---
## What this batch changed

| file | change |
|---|---|
| `src/node.rs` | the `task_ttl` rustdoc now states the scope the code implements, and says what the expiry books |
| `src/diagnostics.rs` | the snapshot triage card prints `live     unavailable` instead of silently omitting the live columns |
| `src/drain.rs` | the keyed wire's rustdoc names the replay limit |
| `docs/USER_GUIDE.md` | the contour table names the queue TTL expiry and the streak rule; the TTL bullet says what the expiry books; the threat table names the replay; the card example shows the `live` line |
| `tests/misuse_slow_queue.rs` | NEW: a slow queue sheds the caller and never isolates the node |
| `tests/misuse_diagnostics_blindspot.rs` | NEW: the snapshot blind spot, and the node-level gate that closes it |
| `tests/doc_sync.rs` | THREE new tripwires: the TTL scope, the replay limit, the contour classification |
| `src/drain.rs` | `ReplayPolicy`, `RescuedToken` (the mark rides in the WRAPPER -- the token stays 40 B) and `SETTLED_RING_MAX` |
| `src/supervisor.rs` | the drain keeps the bounded ring of settled task ids, counts the re-arms and marks the rescued token |
| `src/pool/lane.rs` | the lane forwards the replay fact and carries the policy |
| `tests/misuse_replay.rs` | NEW: the replay fact, the strict policy, the bounded window, the captured frame |
| `docs/INVARIANTS.md` | Invariant 40: a replay is a FACT the crate states, not a verdict it guesses |
| `tests/api_surface.rs` | NEW: the public surface gate -- the class the semver tool cannot see, checked against the last release tag |
| `docs/INVARIANTS.md` | Invariant 41: a public-surface break is DECLARED, not promised |


The rules the batch follows: a number the crate CANNOT prove is not
assumed -- it is booked as not-proven and said so; a limit that cannot be
closed in-crate is NAMED, not hidden; and a doc that contradicts the code
is a defect with the same weight as a code defect.

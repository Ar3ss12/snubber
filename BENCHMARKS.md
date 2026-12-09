# Benchmarks

The single home for measured latency figures in the public docs. This file
carries the full operation matrix, the contended group and the
termination-storm tables; README.md and docs/USER_GUIDE.md link here and
quote no numbers. The API & cost
quick reference — signatures, layers and footprints, no measurements —
lives at the end of docs/USER_GUIDE.md. `tests/doc_sync.rs::test_bench_numbers_match_evidence_artifact`
checks every `~<number>` citation below against the frozen snapshot. The
artifact itself is NOT published — the evidence folder is local to the
repository owner — so the oracle runs where the file exists and SKIPS,
loudly, where it does not. The docs never carry a second copy of a
measurement, and the command that reproduces every figure is published
below.
`tests/doc_sync.rs::test_bench_rows_quote_their_own_measurement` is the
second half: it pairs each row with the snapshot row it names and requires
every citation there to round or truncate from THAT measurement. An
existence check alone is not enough — it let
`pool.expired_lanes(lease) (4 lanes)` publish 5.4 ns (another row's
number) for four days while its own sweep measured 516 ns.

Measured on AMD Ryzen 5 4600H release build
(`cargo bench --bench admission_bench`, Criterion: 800 ms warmup,
2 s measurement, 50 samples, isolated node per bench). The tables hold
81 rows EACH -- the mean and the spread -- and they are TWO runs of
the same harness on the same host. 78 rows are the RELEASED 0.10.0
tree (tag `v0.10.0`): the crate code is exactly the released code, and
the HARNESS grew six rows since the 0.8.5 line: the four rows 0.8 introduced
and left unmeasured are measured here too -- the live occupancy gauge
(`SnubberNode::in_flight`), the telemetry name (`NodeLabel::new`), the
multi-node board (`NodeSet::snapshots`) and the one-line verdict
(`diagnostic_line`) -- and the six rows the 0.9.0 lease law and the 0.10.0
replay FACT introduced are measured here too: the lease death notice, the
resource hand-off, the node-level anomaly gate, the live triage card, the
ARMED rate limiter and the price of the replay fact. The tree that carries the
LOCK-FREE SETTLE and the ANTI-BARGE TRANSFER: a successful `commit()`
resets the failure streak, books the committed column and releases its
slot with atomic RMWs and never takes the node mutex. The occupancy, the
committed column, the failure streak, the parked-waiter depth and the
breaker position live in ONE atomic book — the mutex keeps no second copy
of any of them. Since the transfer the waiter depth rides INSIDE that
book, so "is somebody waiting?" is answered ATOMICALLY with the release,
and a settle that finds a queued waiter hands the slot over instead of
freeing it.
The October re-runs exist because the 2026-10-24 table was not
reproducible: a full run at that commit today matched every lock-free
row and read 30–40% higher on the guarded admission rows, which exposed
the clock regression described under Provenance.

**Provenance.** Both tables are snapshots from full 50-sample runs on
the listed machine — they are not re-derived on every release and move
with hardware, compiler and load. The 2026-10-26 re-run caught a real
regression: `7481e9a` had hoisted an unconditional `now_ms()` out of
the node mutex, so every sync admission paid an OS clock read even when
the token bucket was disarmed (the default). Bench: `node.enter +
commit` 126 → 166 ns; the bucket's arming is now mirrored outside the
mutex and the stamp is taken only when a token is actually checked,
restoring 124 ns. The 2026-10-27 pass went further: a guard with no
deadline armed takes no stamp at all (`needs_stamp`), which also removed
the clock read from the passthrough canary — `node.enter + commit`
124 → 91 ns, `node_passthrough.enter + commit` 96.5 → 55 ns. The
2026-10-30 pass measured what had been published as structure only: two
new bench groups, `layer2_watchdogs` (`MemoryTrend::sample`,
`MemoryTrend::verdict`, `HandleWatch::sample`, `jitter_ms`, `AimdLimit`)
and `layer5_cold_evidence` (`FlightTape`, `snapshot_v1.decode`,
`snapshot_v1.diff`, `write_triage`, `RankedSet::insert`), which took the
exporter label map from 52 keys to 64 and the table from 53 rows to 64.
Five rows also moved enough to be more than noise against the 2026-10-26
artifact: `arm_probe_auto + commit` 205.4 → 168.2 ns (the admission
kind moved into the guard's type in `79c396e`, so the probe path no
longer branches on it), `static_node.enter + commit` 125.1 → 89.8 ns,
`guard.commit_enveloped(64 B)` 142.5 → 116.6 ns, `enter_async_auto`
park/wake 542.2 → 474.0 ns and the ready poll 156.0 → 151.4 ns. Only the
erased row has an attributed cause; the other four are re-measurements
across the 0.7.1 → 0.7.6 span and no single commit is claimed for them.
The 2026-12-04 pass measured the lock-free admission and re-measured
everything else on the same tree. Two things moved. The CONTENDED GROUP
is the headline: `node.enter + commit` under six threads 1.03 µs →
254.8 ns, `node.scoped` 1.04 µs → 248.4 ns, the erased holding path
1.25 µs → 340.9 ns. The node mutex convoy is gone from the admission
path; what is left is one atomic word handing its cache line between the
six threads. The uncontended Layer 2 rows paid for the new book:
`node.enter + commit` 90.9 → 116.3 ns, because the slot claim is now a
compare-exchange on the packed word and the explicit-epoch entry still
takes the ledger lock on top of it. The Layer 4/5 rows moved for a
DIFFERENT reason — the 0.8.0 wire carries a CRC32 seal on every frame,
so `process_token.to_bytes()` 7.6 → 56.8 ns, `ProcessToken::write_to`
2.0 → 57.3 ns and `PipeDrain::feed (one frame)` 97.3 → 193 ns now pay
for the seal. That is wire work, not admission work. Rows this change
cannot touch at all (`RankedSet::insert` is a pure data structure) read
10–50 % above the October artifact because the host carried a background
load through both December runs; the two runs agree with each other to
1.61 %, which is the number that says these are reproducible readings of
THIS tree on THIS host, and the level of the cold rows is not a floor.
The 2026-12-04 settle pass re-measured the tree on an IDLE host — the two
earlier December runs carried a background process that held a core — so
the LEVEL of every row moved down, including rows this change cannot
touch (`RankedSet::insert` is a pure data structure). What the SETTLE
bought is the A/B: the stage-1 tree (`e1295be`) re-measured on the SAME
idle host reads 304.2 ns for `node.enter + commit` under six threads
against this tree's 232.2 ns, `node.scoped` 295.3 ns against 171.2 ns,
and the erased holding path 335.4 ns against 264.0 ns. The two rows the
change cannot touch — the gateway channel (182.0 → 185.4 ns) and the ISR
bridge (36.7 → 39.9 ns) — are the noise floor of the pair: +1.9 % and
+8.7 %. The async park row paid +3.2 % (538.5 → 555.5 ns): that is the
PARK HANDSHAKE, the fenced announcement a waiter makes before it re-reads
the occupancy. The 2026-12-05 pass measured the ANTI-BARGE TRANSFER: the
waiter count moved INSIDE the packed admission word, so the settle's
release and its "is somebody queued?" decision are one atomic step, and a
settle that finds a queued waiter TRANSFERS the slot instead of releasing
it. That change adds NO atomic RMW and no lock, and the A/B says so: the
uncontended settle row reads 95.4 ns against the previous tree's 100.1 ns
(−4.7 %) and the async park row 547.1 ns against 574.1 ns (−4.7 %), while
the rows the change cannot touch moved just as much in the same pair of
runs — the gateway channel −5.1 %, the ISR bridge +12.8 %,
`RankedSet::insert` (a pure data structure) −17.1 % and `write_triage`
+10.2 %. That spread is the noise floor of this host, and the contended
rows sit inside it. The transfer is a CORRECTNESS fix (F44), not a
performance claim. A second 2026-12-05 pass added the four observer rows and
re-measured everything else on the SAME code: every delta there is the
HOST's noise floor, neither a win nor a regression — the rows no code change
could touch moved as much as the contended ones (`RankedSet::insert`, a pure
data structure, +51.3 %; the worker-pool rescue +31.5 %). Read the contended
group as a group — its rows swap places between runs, so the range and the
control columns are the evidence, not one row.
The 2026-12-09 pass re-measured the RELEASED 0.10.0 tree on the same host, with
the HARNESS unchanged since the 0.8.5 line: every row below was measured by
the same code that measured the December artifact, so the deltas are the
HOST's, not the crate's. Two of them are worth naming, because they are the
ones a reader would misread as a performance claim. The COLD VERDICT LINE
(`diagnostic_line` -- the FNV-1a hash a user pastes into a bug report) reads
325 ns against the December artifact's 2.24 us, and Criterion's own baseline
agrees (-85.5 %): the bench closure and the crate function are byte-identical
between the two runs, so the December figure is NOT reproducible and this
crate does not claim it. A cold row nobody re-measured for five months can
drift by an order of magnitude without a byte changing -- a number nobody
re-measured is a CLAIM, not a measurement. The CONTENDED group moved the other
way (+12 % on the enter row, +16 % on the scoped row, +8 % on the erased row)
while the two control rows it cannot touch -- the gateway channel (-5.2 %) and
the ISR bridge (-8.1 %) -- moved by as much, and the pure data structure
`RankedSet::insert` moved -25.3 %. Read the group, never a single row.

The 2026-12-09 SECOND pass re-measured the same tree with ONE HARNESS FIX,
and the fix is the lesson: three rows measured a PURE function of a
loop-invariant input, and rustc 1.100 hoisted the whole call out of the
timed window. `process_token.to_bytes()` read 7.6 ns and
`ProcessToken::write_to` 2.0 ns for a 44-byte frame whose BITWISE CRC32
seal costs ~52 ns -- and `ProcessToken::from_bytes` read 7.7 ns in the
2026-12-04 artifact for the same reason: a constant input makes the frame a
loop-invariant expression, and `black_box` on the OUTPUT is not a barrier.
The harness now varies the task id per iteration, and the three rows read
53.0 ns, 52.4 ns and 52.6 ns -- the same band, because all three pay the
same seal. The published table carried the HOISTED numbers while this
Provenance carried the honest ones (56.8 ns and 57.3 ns, measured on
2026-12-04): the document contradicted itself and no oracle could see it,
because the artifact faithfully recorded a broken measurement. The gate was
blind by construction too: `bench_gate` carries CEILINGS, and a hoisted
reading is FASTER than the truth. Three tripwires now close that class --
the harness rule (a bench that measures a pure function must vary its
input), the gate FLOORS (a CRC frame row below 30 ns means the work was
hoisted), and a DOC floor (a published frame row cannot read below the
algorithm's floor). Every number in this file was re-measured in this pass;
the deltas against the first 2026-12-09 artifact are the HOST's, except for
the three rows the harness fix repaired.

`cargo bench` regenerates the whole table into
`target/criterion/*/new/estimates.json`. The scheduled `bench-full` CI
lane runs `cargo bench --locked --bench admission_bench`, then
`bash scripts/bench.sh --skip-run --github` to render
`target/bench/snapshot.md` — generated output inside the gitignored
`target/` tree, not a file in this repository — and archives that file
plus the raw Criterion trees as artifact `bench-criterion-<run_id>`. To re-print the table from an
existing `target/criterion` without running benches again, use
`bash scripts/bench.sh --skip-run`. Both exporters (`bench.sh`,
`bench.ps1`) carry the same 81-entry label map, so every published row
reads as an operation rather than a Criterion key. Differences below
2 ns are inside run-to-run noise and are not claimed as wins.

## Full operation matrix

| Operation | Architecture Layer | Average Latency | Notes |
|---|---|---|---|
| `SnubberGuard::new` + `commit` | Layer 1 (`core`) | **~5.4 ns** | Stack move + owned-field drop, zero heap allocation |
| `EpochGate::observe` | Layer 1 (`core`) | **~2.6 ns** | 2-D generation + monotonic epoch filter |
| `classify_stall_ceiling` (bench; `classify_stall` is the 4-arg wrapper that delegates here) | Layer 1 (`core`) | **~2.0 ns** (const math) | `CpuSpin` / `SleepBlocked` / `DeadlockStall` from one sample pair (the settle verdicts `SpinDetected` / `DeadlockSuspected` come from `guard.check_timeout`) |
| `WorkerPulse::kick` + `PulseWatch::observe` | Layer 1.5 (`core`) | **~5.8 ns** | One-word heartbeat store + observe fold; no lock, no allocation |
| `IsrBridge::try_push` + `try_pop` | Layer 1.5 (`core`) | **~7.1 ns** | 80 B SPSC ring, lock-free; malformed cells drained on pop |
| `IsrBridge::trip` + `take_trips` | Layer 1.5 (`core`) | **~9.3 ns** | 32-bit latch swap; trip bypasses a full ring |
| `node.enter + commit` | Layer 2 (`std`) | **~102 ns** | Full bulkhead, circuit breaker, auto-commit; no clock read when neither the token bucket nor a deadline is armed (unstamped guard). Explicit-epoch entry — a wire epoch must pass the epoch gate — so the ENTRY stays on the LOCKED path and pays one compare-exchange for the slot on top of the ledger lock; the SUCCESS settle is lock-free |
| `node.enter_auto + commit` | Layer 2 (`std`) | **~92 ns** | + atomic sequence minting; the LOCK-FREE fast path (minted coordinates, no rate limiter, `RejectNew`) claims the slot with one compare-exchange and never takes the node mutex — and neither does the SUCCESS settle |
| `rate limiter ARMED (node.enter_auto + commit)` | Layer 2 (`std`) | **~157 ns** | The ARMED token bucket: the minting fast path falls through to PHASE A, so the admission pays the rate check ON TOP of the slot claim -- the price of the reflex that is OFF by default (a disarmed bucket takes no clock read at all) |
| `slot ticket admit + commit` | Layer 2 (`std`) | **~54.3 ns** | The ticket's success settle: ONE compare-exchange claims the slot and the settle is lock-free -- no mutex, no allocation, no rollback body. The occupancy is SHARED with the guard's book, so `in_flight()` stays exact for both primitives |
| `slot ticket admit + benign drop (client left)` | Layer 2 (`std`) | **~53.5 ns** | The DECLARED exit class: the perimeter declares client-side exits (`BenignExits::ClientSide`), so an uncommitted ticket is ONE lock-free counter -- no streak, no `FaultRecord`, no mutex. The default stays fail-closed |
| `node.scoped (work + auto-commit)` | Layer 2 (`std`) | **~88 ns** | Canonical closure entry: admission + work + auto-commit in one call |
| `node.enter_with_priority(Critical)` | Layer 2 (`std`) | **~104 ns** | Priority lane; same band as plain enter (0.2 ns apart, inside noise) |
| `node.transition` | Layer 2 (`std`) | **~90 ns** | ONE-enum state machine, zero flag drift |
| `node.transition_checked` + `LegalMove` | Layer 2 (`std`) | same path, no extra work | Compile-time only: the `LegalMove` proof erases to the same `transition` call; illegal moves fail at compile (E0277) |
| `arm_probe_auto` + `commit` | Layer 2 (`alloc`) | **~198 ns** | ONE boxed transaction (rollback + commit hook + node clone in a single allocation; 0.6.8 moved the breaker outcome onto the guard's real `commit`). The admission kind is in the guard's type since `79c396e`, so the probe path no longer branches on it: 301.6 ns (0.6.8) → 205.4 ns (2026-10-26 artifact) → 168.2 ns (2026-10-30 artifact) → 231.8 ns (2026-12-04 admission artifact) → 213.3 ns (2026-12-04 settle artifact) → 216.7 ns (2026-12-05 transfer artifact) → 201.6 ns (2026-12-09 artifact; no single commit is claimed for it) |
| `node_passthrough.enter + commit` | Layer 2 (`std` canary) | **~43 ns** | Open-doors transit: lock-free count + unstamped dummy guard, no slots/breaker/`EpochGate`/clock |
| `node_passthrough.scoped + commit` | Layer 2 (`std` canary) | **~44 ns** | Same transit through `scoped()` — work runs, books stay clean |
| `ConflateSender::publish + take_latest` | Layer 2 (`std`) | **~21.5 ns** | One-slot latest wins, no allocation, no `Clone` bound |
| `ConflateSender::publish` (occupied slot) | Layer 2 (`std`) | **~15.6 ns** | Replaced value counted, never queued |
| `guard.commit_enveloped(64 B)` | Layer 2 (`std`) | **~116 ns** | Payload corridor exact; wall corridor only for profiled guards |
| `TaskConduit::check_directive` | Layer 2 (`std`) | **~1.3 ns** | One atomic load per poll, no lock |
| `gateway send -> recv roundtrip` | Layer 2 (`std`) | **~50 ns** | Bounded MPSC send plus receiver wake |
| `gateway send` (HWM/LWM throttled) | Layer 2 (`std`) | **~16.9 ns** | Latch fast path while inside the high/low horizon |
| `node.next_sequence (auto ticket)` | Layer 2 (`std`) | **~4.9 ns** | One atomic `fetch_add` ticket, shared across clones |
| `SnubberNode::in_flight` (live occupancy read) | Layer 2 (`std`) | **~0.5 ns** | One atomic load on the admission book, no mutex, no allocation: the live occupancy (armed guards plus outstanding reservations) a dashboard reads — and the SAME counter the fast path claims slots in, so the gauge cannot disagree with the bulkhead |
| `node.stats()` snapshot | Layer 2 (`std`) | **~60 ns** | One short lock, fold into `SnubberStats` |
| `SnubberStats::shed_total + success_rate_per_mille` | Layer 2 (`std`, cold) | **~31 ns** | One fold over the stats card: shed totals and the success permille |
| `MemoryTrend<10>::sample` | Layer 2 (`std`, cold) | **~9.7 ns** | One push into the RSS ring per 30 s sample: shift, subtract, overwrite; no lock, no allocation |
| `MemoryTrend<10>::verdict` | Layer 2 (`std`, cold) | **~13.9 ns** | The full fold: level, gradient over 10 slots, rate — `MemoryReport` answers both halves in one call |
| `HandleWatch<10>::sample (probe)` | Layer 2 (`std`, cold) | **~17.8 ns** | Caller's probe runs inside: one `FnMut() -> Option<u64>` call plus the ring push; a `None` probe records nothing and leaves the verdict alone |
| `jitter_ms (20 % spread)` | Layer 2 (`std`) | **~10.5 ns** | Deterministic ±20 % spread from a caller salt: two multiplies, no RNG, no clock |
| `AimdLimit::on_success + on_pressure` | Layer 2 (`std`) | **~3.7 ns** | One ceiling pair: additive increase, multiplicative decrease, both clamped; a cycle, not a single call |
| `enter_async_auto` | Layer 3 (`std`) | **0% CPU** | Pure `core::task::Waker` parking, no runtime deps |
| `enter_async_auto_profiled` | Layer 3 (`std`, opt-in) | structural: 1 `Box` + 2 clock reads | Same waker parking, profile arms on the admitting poll |
| `enter_async_auto` (ready poll) | Layer 3 (`std`) | **~146 ns** | Full admission through the future; the ready path allocates nothing |
| `enter_async_auto` park/wake/admit roundtrip | Layer 3 (`std`) | **~575 ns** | Same-thread park (queue push + identity flag) -> slot release wake -> admitting re-poll; no executor, not a cross-core roundtrip |
| `admit_slot_async` park/wake/admit | Layer 3 (`std`) | **~388.4 ns** | The ticket's parking hand-off: a full bulkhead parks the waiter (0 % CPU) and the hand-off is a RESERVATION, so a fresh arrival cannot barge in front of a queued ticket |
| `LeaseChannel::send + try_recv (death notice)` | Layer 3 (`std`) | **~43 ns** | The DEATH NOTICE: the guard fires the event ITSELF on a non-commit exit, after the settle and with no lock held; a full mailbox is booked as `BufferOverflow`, never a silent loss |
| `AsyncResource drop -> mailbox hand-off` | Layer 3 (`std`) | **~62 ns** | The hand-off a cancelled scope cannot do: the resource MOVES into a bounded typed mailbox on `Drop` and the reaper owns it from there -- the hand-off never blocks, and a full mailbox COUNTS the loss |
| `static_node.enter + commit` | Layer 2 (`std`) | **~99 ns** | Compile-time capacity assert + bulkhead + auto-commit; the same band as `node.enter`, so the const check costs nothing at run time |
| `node.note_pulse_stall(lag_ms)` | Layer 2 (`std`) | structural: 1 atomic max | Missed heartbeat lands in `SnapshotV1` (the pulse fields) + `AnomalyKind::PulseStall` |
| `node.note_memory_kb(used)` | Layer 2 (`std`, cold) | structural: 1 lock + 1 atomic store | External memory sample → soft/hard verdict; admissions refuse lock-free above soft |
| `process_token.to_bytes()` | Layer 4 (`core`) | **~53.0 ns** | 44-byte framed wire serialization (`to_le_bytes`) |
| `ProcessToken::from_bytes()` | Layer 4 (`core`) | **~52.4 ns** | 40-byte body parse, no allocation |
| `state_digest.crc()` | Layer 4 (`core`) | **~112 ns** | 64-byte hardware cache line digest verification |
| `PipeDrain::drain_sync (256 frames)` | Layer 4 (`std`) | **~37 µs/frame** | 256 frames: 36.70 µs, 6.98M frames/s; the per-sample `PipeDrain` construction is included, so this is a pipeline cost, not a steady-state frame cost (see `feed` below). The 0.8.0 frame seal is verified per frame |
| `PipeDrain::feed (one frame)` | Layer 4 (`std`) | **~196 ns** | Caller-pushed chunk (one 44 B frame): scanner + lock + dispatch, no reader thread |
| `PipeDrain::feed (replayed arm, fact stated)` | Layer 4 (`std`) | **~207 ns** | The price of the REPLAY FACT: a re-armed settled task id is COUNTED and MARKED (the rescued token carries the flag) and the drain still admits the frame -- 8.6 % above the plain one-frame feed, and that difference is the settled-ring lookup plus the forensics buffer |
| `PipeDrain::feed (256 frames)` | Layer 4 (`std`) | **~36.8 µs** (143.6 ns/frame) | Same scanner: one ingest lock per chunk + one short state lock per token (0.6.8 took the clock read outside the lock); the 0.8.0 frame seal is verified per frame |
| `ProcessToken::write_to(&mut sink)` | Layer 4 (`std`) | **~52.6 ns** | 44 B `write_all` into any real `Write` (copy included): no env, no stdout lock |
| `StateDigest::write_to(&mut sink)` | Layer 4 (`std`) | **~270 ns** | Three `OP_STATE` frames + CRC32 seals |
| `namespace_task::pack` | Layer 4 (`std`) | **~1.0 ns** | `task = lane << 48 \| local`; two shifts + mask, no branch |
| `namespace_task::unpack (task_lane + task_local)` | Layer 4 (`std`) | **~1.0 ns** | The reverse: two masks, no branch |
| `lane.attach` + `note_death` (ambush) → `PoolReap` | Layer 4 (`std`) | **~337 ns** | Full rescue path: drain EOF, token take, generation bump, restart math, per-class counters (drain built in setup; the shared idle lane is re-attached each sample) |
| `lane.attach` + `note_death` (escape) → `PoolReap` | Layer 4 (`std`) | **~284 ns** | Same path when the child settled (commit parsed, no token) |
| `pool.report()` (4 lanes) | Layer 4 (`std`) | **~108 ns** | Rows (`LaneSnapshot`) + `PoolTotals::of`: four short lane locks, totals fold, one `Vec<LaneSnapshot>` allocation (`lanes.len()` rows) included in the number |
| `LaneSnapshot` / `PoolTotals` | Layer 4 (`std`) | `Clone` row / `Copy` totals | `conserved()` = `ambush+escape+stillborn+deadlocks == reaps`; no guessed fifth bucket |
| `run_supervised_guard_with_grace(..)` | Layer 4 (`std`) | one reaped child process | Supervised guard with a configurable terminal EOF grace for slow-flushing children |
| `DEFAULT_EOF_GRACE_MS` (250 ms) | Layer 4 (`std`) | published const | Default terminal EOF grace; `run_supervised_guard_with_grace` and the pool builder override it |
| `lane.note_memory_kb` | Layer 4 (`std`, cold) | **~12 ns** | Per-lane watch: one lock + integer compares |
| `pool.expired_lanes(lease)` (4 lanes) | Layer 4 (`std`, cold) | **~515 ns** | One sweep over four silent pipes: `expired()` and `idle_ms()` each take the lane state lock, so an expired lane costs two locks and two clock reads, and four pushes grow the result `Vec` through three allocations — 128 ns per lane. No child process is touched. This row read 5.4 ns until 2026-10-30: that was `SnubberGuard::new` + `commit`'s number, borrowed by a doc that only checked the value existed somewhere |
| `run_supervised_guard_with_memory` | Layer 4 (`std`) | structural: 1 sampler call / 10 ms tick | Soft logs `MEMORY_DRAIN`; hard `kill()` without draining (`DeathCause::MemoryLimit`) |
| `enter_auto_profiled` + `checkpoint_timed` + `commit_profiled` | Layer 2 (`std`, opt-in) | structural: 1 `Box` + 1 clock/stage | Stage wall/CPU breakdown; default `enter*` reads no profile clock |
| `snapshot_v1.encode()` | Layer 5 (`core`) | **~1.12 µs** | 512-byte zero-allocation snapshot CRC32 codec |
| `snapshot_v1.decode()` | Layer 5 (`core`) | **~1.10 µs** | The cold read back: frame parse plus the CRC32 re-check over the same 512 B; encode and decode cost the same because one CRC pass dominates both |
| `snapshot_v1.diff (counter deltas)` | Layer 5 (`core`) | **~23.3 ns** | `before.diff(&after)` over a full snapshot pair: pure `Copy` integer subtract-and-saturate, no allocation |
| `write_triage(card)` | Layer 5 (`std`, cold) | **~661 ns** | One ASCII verdict card into a `String` (`fmt::Write`), the same call the exit triage file makes |
| `write_triage_node(card + live columns)` | Layer 5 (`std`, cold) | **~827 ns** | The live triage card: the ASCII verdict card PLUS the node's own columns (compensated / uncompensated deliveries, unfinished teardowns) -- CRIT when the protection broke |
| `find_anomalies_for_node (the node-level gate)` | Layer 5 (`std`, cold) | **~77 ns** | The NODE-level scan: the snapshot verdict PLUS the node's own live columns -- the gate that can SEE what the fixed 512-byte wire frame cannot carry |
| `NodeSet::snapshots` (4 registered nodes) | Layer 5 (`std`, cold) | **~373.4 ns** | The multi-node board: one cold `SnapshotV1` per registered node. The board hands out a fresh vector per call, so the allocation IS the measured API |
| `diagnostic_line` (FNV-1a verdict hash) | Layer 5 (`std`, cold) | **~310 ns** | The one-line verdict a user pastes into a bug report: an FNV-1a hash over the counters plus the anomaly, carrying the node NAME. The line is built per call, so its allocation IS the measured API |
| `FlightTape<6>::record_code + newest` | Layer 5 (`core`) | **~5.1 ns** | Cold-edge event: one slot write plus the generation stamp, read back with `newest()`; no allocation, no lock |
| `FlightTape<6>::last_with_code` | Layer 5 (`core`) | **~3.3 ns** | The scan a triage card does per event class: walk the ring backwards looking for one code |
| `RankedSet::insert (teardown order)` | Layer 5 (`std`) | **~26.0 ns** | `RankedNode<3>` into an 8-slot set: rank compare + shift into place. Criterion calls the batched setup outside the timed window, so the fresh set's construction is not in the number — the insert and the set's drop are |
| `friction_fn` handler call (`Arc<dyn Fn>`) | Layer 2 (`std`) | **~1.8 ns** | Capture-capable friction: one dynamic dispatch outside the node lock |
| `friction_wait_ms` (adaptive, Arc handler) | Layer 2 (`std`) | **~22.4 ns** | Lock + `Arc` clone + handler; the same band as the legacy fn-pointer path below |
| `friction_wait_ms (adaptive, fn)` | Layer 2 (`std`) | **~22 ns** | Same wait through a plain `fn` pointer: no clone, same band |
| `NodeName::Static` clone | Layer 2 (`alloc`) | **~1.6 ns** | Fat-pointer copy, no allocation |
| `NodeName::Owned` clone | Layer 2 (`alloc`) | **~10 ns** | One `Arc<str>` increment |
| `NodeName::as_str` | Layer 2 (`alloc`) | **~1.0 ns** | Deref to the borrowed str; no copy, no allocation |
| `NodeLabel::new` (visible prefix + FNV-1a of the full name) | Layer 5 (`core`) | **~33.0 ns** | The 0.8 telemetry name: the visible prefix (23 bytes, cut on a char boundary) plus an FNV-1a of the FULL name, so a long runtime name stays readable AND unique. Fixed size, no allocation |
| `snapshot_v1()` + `find_anomalies()` | Layer 5 (cold) | structural: 512 B, CRC32 | Zero-allocation telemetry; `assert_no_anomalies!()` CI gate. The frame codec itself is the `encode`/`decode` rows above |
| `memory_limits(soft, hard)` + admission | Layer 2 (`std`) | structural: 1 relaxed load | Over soft → `EnterError::MemoryPressure` without taking the mutex |

**Why the shape, not just the numbers.** The User Guide argues the four
ratios this table depends on: the per-layer split is a
[level budget, not a time budget](docs/USER_GUIDE.md#46c-checkpoint-physics-64-b-is-a-ticket-not-storage)
(`hard - soft` is allocator headroom, not a countdown); the 512 B snapshot
is a
[deliberate lossy checkpoint](docs/USER_GUIDE.md#why-a-naive-serialization-dies-50-mb-state)
because cloning 50 MB of state crosses the hard limit before the first
`write_all`; a pre-fork RSS number is not a container number because
[cgroup v2 counts page cache](docs/USER_GUIDE.md#cgroup-v2-page-cache-counts-against-the-limit);
and `EvictOldest` admits exactly one transient
[`max + 1`](docs/USER_GUIDE.md#layer-2-concurrency-bulkhead-bounded-queues--backpressure)
slot — beyond that it sheds like every other caller.

## THE SPREAD

The mean above is the number that HIDES a slow core: one batch that ran on a
loaded core moves the mean and nothing else. The table below is the
distribution of the SAME run -- the median, the p90, the p99 and the worst
batch -- over the 50 criterion BATCHES (each one an average over many
iterations), not over raw single iterations. That is the honest limit of
what a criterion run can say about a tail, and it is still the difference
between 96 ns and 96 ns, and 180 ns on the bad core.

The rows are the ones whose TAIL matters: the admission paths, the
contended group, the async park, the lease hand-off and the cold
evidence. Read the p99 against the median -- that ratio is the host's
noise floor, named.

| Layer | Operation | Median | p90 | p99 | Worst batch |
|---|---|---|---|---|---|
| Layer 2 (`std`) | `node.enter_auto + commit` |~91.3 ns|~94.6 ns|~102.0 ns|~102.0 ns|
| Layer 2 (`std`) | `node.enter + commit` |~101.1 ns|~103.7 ns|~108.4 ns|~108.4 ns|
| Layer 2 (`std`) | `node.scoped (work + auto-commit)` |~88.2 ns|~89.7 ns|~92.6 ns|~92.6 ns|
| Layer 2 (`std`) | `rate limiter ARMED (node.enter_auto + commit)` |~150.3 ns|~165.3 ns|~304.9 ns|~304.9 ns|
| Layer 2 (`std`) | `slot ticket admit + commit` |~53.8 ns|~55.3 ns|~61.9 ns|~61.9 ns|
| Layer 2 (`std`) | `slot ticket admit + benign drop (client left)` |~53.0 ns|~55.8 ns|~58.2 ns|~58.2 ns|
| Layer 2 (`alloc`) | `arm_probe_auto + commit` |~197.6 ns|~200.7 ns|~210.0 ns|~210.0 ns|
| Layer 2 (`std`, contended) | `node.enter + commit (6 threads)` |~162.3 ns|~170.2 ns|~185.0 ns|~185.0 ns|
| Layer 2 (`std`, contended) | `node.scoped (6 threads)` |~158.1 ns|~167.8 ns|~180.3 ns|~180.3 ns|
| Layer 2 (`alloc`, contended) | `enter_erased_auto + commit (6 threads)` |~252.3 ns|~264.1 ns|~332.2 ns|~332.2 ns|
| Layer 2 (`std`, contended) | `gateway send (6 threads)` |~172.7 ns|~204.2 ns|~253.0 ns|~253.0 ns|
| Layer 2 (`std`, fault settle) | `node.enter_auto + abort (uncontended)` |~148.6 ns|~151.2 ns|~156.8 ns|~156.8 ns|
| Layer 2 (`std`, fault settle) | `node.enter_auto + implicit drop (uncontended)` |~198.7 ns|~208.9 ns|~221.9 ns|~221.9 ns|
| Layer 2 (`std`, fault storm) | `node.enter_auto + abort (6 threads)` |~328.1 ns|~354.4 ns|~378.0 ns|~378.0 ns|
| Layer 2 (`std`, fault storm) | `node.enter_auto + implicit drop (6 threads)` |~553.2 ns|~579.5 ns|~700.2 ns|~700.2 ns|
| Layer 1.5 (`core`, contended) | `IsrBridge::try_push + try_pop (2 threads)` |~32.0 ns|~40.0 ns|~48.6 ns|~48.6 ns|
| Layer 3 (`std`) | `enter_async_auto (ready poll)` |~145.5 ns|~147.0 ns|~156.8 ns|~156.8 ns|
| Layer 3 (`std`) | `enter_async_auto park/wake/admit` |~572.7 ns|~584.4 ns|~597.5 ns|~597.5 ns|
| Layer 3 (`std`) | `admit_slot_async park/wake/admit` |~382.7 ns|~404.9 ns|~456.6 ns|~456.6 ns|
| Layer 2 (`std`) | `node.stats() snapshot` |~59.7 ns|~61.2 ns|~68.9 ns|~68.9 ns|
| Layer 3 (`std`) | `LeaseChannel::send + try_recv (death notice)` |~42.5 ns|~45.7 ns|~49.0 ns|~49.0 ns|
| Layer 3 (`std`) | `AsyncResource drop -> mailbox hand-off` |~61.1 ns|~63.2 ns|~67.0 ns|~67.0 ns|
| Layer 4 (`std`) | `PipeDrain::feed (one frame)` |~194.0 ns|~205.4 ns|~216.4 ns|~216.4 ns|
| Layer 4 (`std`) | `PipeDrain::feed (replayed arm, fact stated)` |~204.9 ns|~212.7 ns|~228.1 ns|~228.1 ns|
| Layer 5 (`std`, cold) | `write_triage(card)` |~658.2 ns|~681.6 ns|~713.9 ns|~713.9 ns|
| Layer 5 (`std`, cold) | `write_triage_node(card + live columns)` |~818.0 ns|~844.9 ns|~991.5 ns|~991.5 ns|
| Layer 5 (`std`, cold) | `diagnostic_line (FNV-1a verdict hash)` |~307.9 ns|~315.4 ns|~343.4 ns|~343.4 ns|
| Layer 5 (`std`, cold) | `find_anomalies_for_node (the node-level gate)` |~76.1 ns|~78.1 ns|~83.1 ns|~83.1 ns|
| Layer 5 (`core`) | `snapshot_v1.encode()` |~1.12 µs|~1.13 µs|~1.16 µs|~1.16 µs|

Read the group, never a single row: the lock-free fast path's p99 sits
11.7 % above its median (102.0 ns against 91.3 ns), while the contended
enter row's p99 sits 14.0 % above its (185.0 ns against 162.3 ns). The
row that BLOWS UP is the ARMED rate limiter: its p99 sits 102.9 % above
its median (304.9 ns against 150.3 ns) -- a slow core is 2.0x the median,
and the MEAN alone would never say so. The rows no code change can touch
(a pure data structure, the ISR bridge) moved by as much between the two
December runs as the admission rows did, so a single row's delta is a
CLAIM about the host until the group agrees.
The ticket rows sit BELOW the guard's own admission: the slot ticket's commit
settles in 53.8 ns at the median with a p99 of 61.9 ns, and the DECLARED
client-side exit reads 58.2 ns against 53.0 ns (9.8 % above its median) --
the benign path never books a fault kind, so the mutex is never touched.
The ticket's PARKING hand-off is the expensive one: 382.7 ns at the median,
456.6 ns at p99 -- that is the QUEUE, and the queue is the guard's.
## Contended Multi-Threaded Latencies (Real Thread Saturation)
Measured with 6 concurrent OS threads under contention (no CPU affinity pinning), AMD Ryzen 5 4600H, full 50-sample runs of 2026-12-09 (`cargo bench --locked --bench admission_bench contended_multithreaded`; archived as `target/bench/snapshot.md` — generated by `scripts/bench.sh`, not a repository file — together with the raw Criterion trees in the CI `bench-criterion` artifact, and frozen in the artifact linked at the head of this file):

| Contended Operation | Concurrency | Measured Latency | Physical Phenomenon |
|---|---|---|---|
| `contended_node_enter_threads_6` | 6 threads | **~160.6 ns** | No mutex on the admission: the atomic admission word passes its cache line between the six threads |
| `contended_node_scoped_threads_6` | 6 threads | **~159.0 ns** | Full transactional cycle under contention (lock-free entry + work + auto-commit; the settle is lock-free too) |
| `enter_erased_auto + commit (6 threads)` | 6 threads | **~249.6 ns** | Holding erased admission: the slot is claimed through the same atomic book and stays booked until `commit`, so each iteration pays admission + boxed transaction + release; the probe path beside it frees at entry and never shows this cost |
| `contended_gateway_mpsc_threads_6` | 6 threads | **~180.2 ns** | Bounded multi-producer channel write under parallel thread load |
| `cross_thread_isr_bridge_push_pop` | 2 threads | **~32.9 ns** | Lock-free SPSC ring: cache-line handoff between threads |

The table above IS the 2026-12-09 run; the contended group moves between runs by design (the 2026-12-04 settle pass read 304.2 / 295.3 / 335.4 / 182.0 / 36.7 ns for the same five rows on the same host), so quote full-run artifacts, not smoke checks. A saturated node admits 6.23M admissions/sec under 6-thread contention (one contended admission every 160.6 ns); the uncontended fast-path admission row above is 1.74 times cheaper (160.6 ns against 92.3 ns), and the remaining gap is the cache line the six threads share, not a lock: the admission AND the successful settle are both lock-free now.

## THE FAULT STORM

The contended group above COMMITS. A storm does not: an abort, a watchdog
timeout or an implicit drop books a FAULT, and the booking takes the node
mutex -- the one lock the lock-free fast path never touches. These rows
are the degradation ceiling the happy path cannot show: the ADMISSION is
the same, the SETTLE is what changes.

| Operation | Mean | Against the happy path |
|---|---|---|
| `node.enter_auto + abort (uncontended)` | **~149.4 ns** | 1.62x the uncontended commit (92.3 ns): a fault settle, not a commit |
| `node.enter_auto + implicit drop (uncontended)` | **~201.1 ns** | 2.18x the uncontended commit: the drop books a fault KIND, the abort books none |
| `node.enter_auto + abort (6 threads)` | **~325.4 ns** | 2.03x the contended commit (160.6 ns) -- the rest is the convoy on the node mutex |
| `node.enter_auto + implicit drop (6 threads)` | **~550.8 ns** | 3.43x the contended commit; p99 700.2 ns against the happy path's 185.0 ns |

The shape of the curve: the uncontended fault settle is 1.62x a commit, and
the SAME work under six threads is 2.03x a CONTENDED commit. The settle
does not get slower by itself -- it gets slower because every failure in
the storm books its fault under the SAME mutex. The tail says it louder
than the mean: the implicit-drop storm reads p99 700.2 ns against the
happy path's 185.0 ns, and the MEAN alone would never say so.

**Why the abort is cheaper than the drop.** A planned abort books NO fault
kind: it takes the node mutex ONCE (the `explicit_aborts` column) and
writes no fault record. An implicit drop books a fault KIND: it takes the
mutex TWICE (the columns, then the record and the flight slot) and clones
the fault record twice. That is the whole gap between the two rows -- and
it is the price of the ZERO-PANIC law, paid in the right place: the record
is built and cloned OUTSIDE the lock, so the mutex stays unpoisonable and
the ALLOCATION never happens under it.

**What an operator should do with this.** A node that fails often wants
its OWN node: the success path and the failure path do not share a lock,
but they DO share a mutex. Under a storm the failure path is the one that
queues. A node that fails in BURSTS is the case the bulkhead exists for --
and the burst is exactly when the storm rows are the honest number.

Measured on the same host and the same criterion profile as the tables
above: `cargo bench --locked --bench admission_bench fault_storm`.

## COMPARED WITH OTHER LIBRARIES

Same host, same criterion profile, one harness: `scripts/bench_compare/` is a
SEPARATE crate -- the library stays zero-dependency, and the published
.crate must not carry parking_lot, tokio, crossbeam or flume. These are
ANALOGUES, not twins: a mutex SERIALIZES, a semaphore COUNTS, a bulkhead
bounds the LIVE work and the slot travels WITH the transaction, a channel
MOVES BYTES. Read the table as what does this primitive cost, never as
these are the same thing.

| Primitive | Average Latency | Notes |
|---|---|---|
| `AtomicUsize fetch_add + fetch_sub` | **~9.2 ns** | The floor: one compare-exchange on a shared cache line. No guard, no policy, no rollback, no telemetry |
| `std::sync::Mutex lock + unlock` | **~9.8 ns** | The mutex everyone reaches for first -- it SERIALIZES: one holder at a time |
| `parking_lot::Mutex lock + unlock` | **~10.0 ns** | The same mutex without the poisoning bookkeeping |
| `snubber node.enter_auto + commit` | **~91.1 ns** | The lock-free fast path: a minted ticket, the claim compare-exchange, a guard that must be committed or rolled back, and the settle's atomic writes -- about 10x the atomic floor, and that gap IS the contract |
| `snubber node.enter (wire epoch)` | **~101.7 ns** | The explicit-epoch entry (a wire epoch must pass the epoch gate): the locked path plus the gate, 11.6 % above the fast path |
| `snubber slot ticket admit + commit` | **~53.0 ns** | The HTTP perimeter's ticket: ONE compare-exchange claims the slot and the success settle is lock-free -- no mutex, no allocation, no rollback body. The occupancy is SHARED with the guard's book, so `in_flight()` stays exact for both primitives |
| `snubber slot ticket admit + benign drop (client left)` | **~52.6 ns** | The DECLARED exit class: the perimeter declares client-side exits, so an uncommitted ticket is ONE lock-free counter -- no streak, no fault record, no mutex. The default stays fail-closed |
| `tokio::sync::Semaphore acquire (async)` | **~182.1 ns** | The number INCLUDES the future and the executor hop -- what the API costs an application: 2.0x snubber's auto path |
| `crossbeam-channel bounded send + try_recv` | **~19.4 ns** | A bounded MPSC channel: send plus a try_recv, no reader thread |
| `std::sync::mpsc::sync_channel send + try_recv` | **~20.7 ns** | The same roundtrip through the standard library's channel |
| `flume bounded send + try_recv` | **~28.0 ns** | The same roundtrip through flume |
| `snubber gateway send + try_recv` | **~48.9 ns** | The gateway carries the bounded horizon (HWM/LWM) and the receiver wake: 2.5x crossbeam -- and the horizon is what makes the offer refusable |
| `AtomicUsize fetch_add + fetch_sub (6 threads)` | **~22.0 ns** | Six threads on one cache line: the contended floor |
| `parking_lot::Mutex lock + unlock (6 threads)` | **~44.2 ns** | 4.4x its own uncontended cost -- that gap IS serialization: every operation waits for the others |
| `crossbeam-channel bounded send (6 threads)` | **~92.2 ns** | Six producers into one bounded queue, drained by a reader thread |
| `snubber node.enter_auto + commit (6 threads)` | **~158.7 ns** | Six transactions at once, each holding its own slot until it commits or rolls back: 1.74x its own uncontended cost, against the mutex's 4.4x -- a bulkhead DEGRADES GRACEFULLY because it admits instead of serializing |

Read the two halves together. The ATOMIC COUNTER (9.2 ns) is the floor:
no guard, no policy, no rollback, no telemetry -- and snubber's lock-free
fast path costs 91.1 ns, about 10x that. The gap IS the contract: a minted
ticket, one compare-exchange to claim the slot, a guard that must be
committed or rolled back, and the settle's atomic writes. The contended
half says the same thing from the other side: the mutex degrades 4.4x
under six threads because it SERIALIZES them, while snubber degrades
1.74x because it ADMITS them -- six live transactions, each holding its
own slot until it commits or rolls back. A bulkhead is not a faster lock;
it is a different contract, and the receipt is the refusal.

The two harnesses agree on the contended admission. The crate's own bench
reads 160.6 ns for the EXPLICIT-EPOCH entry under six threads (median
162.3 ns); this harness reads 158.7 ns for the FAST PATH under six threads
(median 157.5 ns) -- 1.2 % apart, the rest being the host's noise between
two runs. The epoch rows in the table above are the UNCONTENDED ones this
harness measured (101.7 ns against 91.1 ns, 11.6 % above the fast path).

THE TICKET ROWS ARE A SECOND RUN. The slot ticket did not exist when the
other rows were measured, so its two rows come from a LATER run of the
SAME harness on the SAME host, with the same criterion profile, in the
same process. The other rows keep the numbers they were published with --
a published number does not move -- and no delta is claimed between the
two runs. The rows BOTH runs measured are the noise band a reader carries
across the two: the parking_lot mutex under six threads read 44.2 ns in
the first run and 41.1 ns in the second (7.0 % below), the crossbeam
channel under six threads 92.2 ns and 88.7 ns (3.8 % below), and
snubber's own fast path 91.1 ns and 91.5 ns (0.4 % above). The ticket's
two rows are read against their neighbours as a SHAPE, not as a ratio:
the DECLARED client-side exit reads 52.6 ns where the admit reads 53.0 ns
-- the benign exit is NOT the more expensive one, because it books no
fault kind, no record and no streak -- and both sit BELOW the guard's own
admission.
## Multi-Lineage Termination Storm (out-of-process rescue)

`scripts/stress_multi_lineage.ps1` runs N supervisors in parallel, each with its own worker, pid file, pipe and raw Win32 killer. One supervisor = one lineage: isolation needs no library changes, because each lane runs in its own working directory (`-LaneRoot`) and the worker publishes the RELATIVE path `target/supervised_worker.pid`, so the pid file is private to the lane. `-ArmedHold` parks the worker armed and publishes its pid only after the arm frame, so an ambush-rate gate cannot be satisfied by shooting processes that never armed. `scripts/stress_multi_lineage.py` is the same harness for Linux and macOS: `SIGKILL` instead of `TerminateProcess`, process identity from `/proc/<pid>/stat` starttime (Linux) or `ps -o lstart` (macOS), so a recycled pid is never mistaken for the live worker. Python 3 standard library only, no dependencies. Both harnesses emit one report schema — `report_schema: 2`, same keys in the same order — and `test_storm_harnesses_publish_one_report_schema` pins that parity, because one oracle has to read a Windows artifact and a POSIX artifact without branching on which harness wrote it.

Each lane samples its supervisor's working set, private bytes, handle count and thread count once per poll, and a poll that returns an incoherent tuple is dropped and counted (`sample_drops`) instead of recorded. The reason is a concrete failure: .NET answers `HandleCount` with 0 for a process that exited between the refresh and the read, while the cached memory fields still report the last live values, and that fabricated 0 lands in the growth arithmetic as a −68-handle drop. A lane therefore fails the `resource window readable` gate unless it can show a first and last reading on both counters. Histogram keys are disjoint band counts (`band_200` = kills whose dispatch landed in `(100, 200]` µs), so the nine bands sum to `kills_completed`; seven percentiles cannot show whether a 14 ms max was one kill or a thousand, and this is the field that tells.

The three runs below are the 2026-10-31 Win32 storms, release profile, 10,000 `TerminateProcess` dispatches each, quoted from the committed reports — verdict `PASS` on all 48 / 43 / 92 gates (11 per lane under `-ArmedHold`, 10 without it, plus 4 or 3 aggregates), with the console transcript of each run committed beside it:

| Mode | Shape | Wall | Kills/s (avg / peak) | Dispatch p50 / p99 / max | Ambush | Escape | Stillborn |
|---|---|---|---|---|---|---|---|
| `-ArmedHold` | 4 × 2,500 | 25.82 s | 387.2 / 453.3 | 374.7 / 1,360.6 / 16,214 µs | 10,000 (100.0%) | 0 | 0 |
| `-Aggressive` (free-running) | 4 × 2,500 | 14.13 s | 707.6 / 826.8 | 413.6 / 1,839.6 / 30,937 µs | 1,999 (20.0%) | 77 (0.8%) | 7,924 (79.2%) |
| `-ArmedHold` at 8 lanes | 8 × 1,250 | 17.43 s | 573.6 / 726.5 | 318.4 / 5,024.2 / 44,112 µs | 10,000 (100.0%) | 0 | 0 |

- **armed-hold** (4 lineages × 2,500 kills, wall 25.82 s) — per-lane dispatch p50 365.2…382.6 µs, p99 1,209.7…1,537.5 µs; private-memory growth +0.72…+0.97 MB; handle growth -1…+2; samples 200…202 per lane with 0 dropped reads; `final_generation` 2,501 = kills + 1; `supervisor_exit` 0.
  Bands (µs, disjoint, sum 10,000): 0-50: 0 | 50-100: 0 | 100-200: 988 | 200-500: 7,370 | 500-1000: 1,489 | 1000-2000: 107 | 2000-5000: 41 | 5000-10000: 0 | >10000: 5.
  Killer counters: 0 stale pids, 4,043 duplicate pid-file reads, 20,600 retries, 531 pid-miss polls across 4 lineages.

- **free-running** (4 lineages × 2,500 kills, wall 14.13 s) — per-lane dispatch p50 404.1…417.8 µs, p99 1,648.3…1,917.1 µs; private-memory growth +0.76…+1.03 MB; handle growth -1…+5; samples 107…108 per lane with 0 dropped reads; `final_generation` 2,501 = kills + 1; `supervisor_exit` 0.
  Bands (µs, disjoint, sum 10,000): 0-50: 0 | 50-100: 0 | 100-200: 664 | 200-500: 6,500 | 500-1000: 2,637 | 1000-2000: 127 | 2000-5000: 61 | 5000-10000: 2 | >10000: 9.
  Killer counters: 0 stale pids, 1,506 duplicate pid-file reads, 7,560 retries, 596 pid-miss polls across 4 lineages.

- **saturated** (8 lineages × 1,250 kills, wall 17.43 s) — per-lane dispatch p50 299.7…334.0 µs, p99 4,018.0…5,894.0 µs; private-memory growth +0.23…+0.47 MB; handle growth -1…+4; samples 96…100 per lane with 0…1 dropped reads; `final_generation` 1,251 = kills + 1; `supervisor_exit` 0.
  Bands (µs, disjoint, sum 10,000): 0-50: 0 | 50-100: 0 | 100-200: 498 | 200-500: 7,016 | 500-1000: 1,727 | 1000-2000: 227 | 2000-5000: 431 | 5000-10000: 89 | >10000: 12.
  Killer counters: 0 stale pids, 6,637 duplicate pid-file reads, 12,831 retries, 416 pid-miss polls across 8 lineages.


The 8-lane run is what the extra lineages cost a 6-core host: the same 10,000 kills, twice as many supervisors, pipes and killers, and the dispatch p99 goes from 1,360.6 µs to 5,024.2 µs while the average rate goes up (387.2 to 573.6 kills/s) — contention shows in the tail, not in the mean. The free-running run shows what the rate buys back: at 707.6 kills/s most shots land while the process is still starting, so 7,924 kills never reached an armed window and `stillborn` is the honest bucket rather than a lost token. `wall`, `kills/s`, dispatch percentiles and handle growth are wall-clock observations that move between runs; the band counts, generations, stale-pid totals and the conservation gates are deterministic. Machine, taken from the `system` block every report carries: AMD Ryzen 5 4600H with Radeon Graphics, 6 physical / 12 logical cores, Microsoft Windows 10 Pro Education build 10.0.19043.0, rustc 1.99.1 (58cf8f9c3 2026-10-13), PowerShell 5.1.19041.906, release profile.

Rescue accounting, per report: armed-hold reads `tokens_rescued` 10,000 of 10,000 kills, `clean_settles` 0; the saturated run reads `tokens_rescued` 10,000 of 10,000 kills, `clean_settles` 0; the free-running run reads `tokens_rescued` 1,999 of 10,000 kills, `clean_settles` 8,001. `tokens_rescued` equals `true_ambush` in every report and `clean_settles` equals `clean_escape` + `stillborn`, so the two counters partition `kills_completed` — that is what the harness gate `aggregate rescue + clean == reaped` checks, and it is the reason a high ambush rate cannot be manufactured by dropping tokens: an unsettled kill shows up as a missing rescue, not as silence.

Provenance: the raw reports and the console transcripts of these runs are NOT published — the evidence folder is local to the repository owner, so a link here would resolve for nobody. The figures above are quoted from the 2026-10-31 runs of the commands in this section, and `test_storm_tables_match_committed_reports` re-derives every cell from those reports wherever the evidence exists. The 2026-10-30 storm set ran the battery before the `armed_hold matches flag` shape gate existed; it stays in the local evidence set as the record of that 44 / 39 / 84-gate tree, and the oracle refuses a doc that cites it as current evidence. The 2026-10-27 pair is the record of its tree. The per-lane raw dispatch series of these runs (`_stats.json`) is not kept: 10,000 wall-clock samples per report, and this file quotes no number the report does not already carry — the 2026-10-27 `_stats.json` pair, by contrast, is a byte-identical duplicate of its report, because that harness wrote one payload to two paths.

The same gates run in CI (`.github/workflows/stress.yml`, `--aggressive`, dispatch latency = `SIGKILL` call only; runner-local figures read from the workflow annotations `scripts/ci_storm_summary.py` publishes, which is the only channel an anonymous request can reach — the step log and the artifact zip of a public repository are not. Every cell below is from Stress run #149, commit `7fc5aeb`, the first run whose annotations carry the dispatch percentiles):

| Runner | Mode | Lanes × kills | Kills | Wall | Kills/s (avg / peak) | Ambush | Escape | Stillborn | p50 / p99 / max |
|---|---|---|---|---|---|---|---|---|---|
| ubuntu-latest | armed-hold | 4 × 250 | 1,000 | 0.481 s | 2,078.4 / 2,075.7 | 1,000 (100.0%) | 0 | 0 | 5.3 / 21.6 / 95.2 µs |
| ubuntu-latest | saturation | 8 × 125 | 1,000 | 0.465 s | 2,152.0 / 2,191.2 | 1,000 (100.0%) | 0 | 0 | 4.8 / 86.1 / 240.5 µs |
| ubuntu-latest | free-running | 4 × 500 | 2,000 | 1.147 s | 1,744.0 / 1,803.7 | 1,895 (94.8%) | 45 | 60 | 4.6 / 13.7 / 1,013.5 µs |
| macos-latest (arm64) | armed-hold | 4 × 250 | 1,000 | 5.07 s | 197.1 / 224.7 | 1,000 (100.0%) | 0 | 0 | 20.1 / 388.5 / 517.5 µs |
| macos-latest (arm64) | saturation | 8 × 125 | 1,000 | 4.65 s | 214.8 / 226.7 | 1,000 (100.0%) | 0 | 0 | 54.2 / 553.2 / 1,147.8 µs |
| macos-latest (arm64) | free-running | 4 × 500 | 2,000 | 29.93 s | 66.8 / 76.8 | 1,275 (63.8%) | 725 | 0 | 11.9 / 64.3 / 842.7 µs |

All six verdicts are `PASS` on `report_schema: 2`. #148 (`8bcb0d6`) is the first POSIX completion of that schema — the two runs before it (`#146`, `#147`) died in the harness, before any report was written — and the two runs disagree on the clock, which is the point of naming the run: macOS armed-hold read 84.9 kills/s in #148 and 197.1 in #149, and the Linux column moved from 2,232.8 to 2,078.4 on the same shape. In #149 the macOS rows are 10–26 times slower than the Linux ones (armed-hold 197.1 against 2,078.4, free-running 66.8 against 1,744.0); nothing in the annotation says why, and these are runner observations on a shared hosted image, not library measurements. The bucket counts and the conservation identities hold in every run.

On POSIX every push runs all three shapes; the Windows multi-lineage job (armed-hold and saturation) and the single-process PS harness are scheduled and manual-dispatch only, which is why the Windows figures above come from the runs kept in the local evidence set rather than from a runner. The percentiles are the `SIGKILL` call only, so the macOS `max` of 1,147.8 µs is scheduler noise on a shared host, not a snubber path; the Win32 storms in the table above use the same column for `OpenProcess` + `TerminateProcess` and are not comparable to this one. The average is `kills_completed` over wall, the peak is the largest 250 ms window of `rate_window_per_sec` — two different measurements, not one number printed twice: the ubuntu armed-hold run lasts 0.48 s, about two windows, and its 2,075.7 peak sits just below the 2,078.4 mean. No cell was rounded toward the other, and a peak above the mean on a longer run (free-running, 1.15 s) is the same two quantities diverging the other way.

```powershell
# Single-lineage release gate (10,000 kills)
powershell -ExecutionPolicy Bypass -File scripts/stress_harness.ps1 -Kills 10000 -Launch -RawKill -Aggressive
# Armed-hold rescue proof (true ambush >= 70%)
powershell -ExecutionPolicy Bypass -File scripts/stress_harness.ps1 -Kills 1000 -Launch -RawKill -Aggressive -ArmedHold
# 4 independent lineages, 2,500 kills each
powershell -ExecutionPolicy Bypass -File scripts/stress_multi_lineage.ps1 -Lines 4 -KillsPerLine 2500 -Aggressive -ArmedHold
# 8 lineages x 1,250 kills on the same host — the saturation run
powershell -ExecutionPolicy Bypass -File scripts/stress_multi_lineage.ps1 -Lines 8 -KillsPerLine 1250 -Aggressive -ArmedHold
```

```bash
# Linux / macOS: same storm, SIGKILL path, JSON gates
python3 scripts/stress_multi_lineage.py --lines 4 --kills-per-line 2500 --aggressive --armed-hold \
    --report target/multi_lineage_report.json --stats target/multi_lineage_stats.json \
    --log target/multi_lineage_run.log
```

## Worker-Pool Storm (one pool process, four lanes)

`examples/19_worker_pool` runs the same four-bucket storm with the pool process itself owning `spawn` / `kill` / respawn for every lane: one process, N lanes, N independent pipes, and a monitor thread calling `pool.report()` + `WorkerPool::expired_lanes()` throughout, so a torn accounting window is observed during the storm rather than inferred from the final card. Three `#[ignore]`d gates drive it — `tests/supervisor_pool_stress.rs`, `_lease.rs`, `_mixed.rs` — and each writes the one-line JSON committed here. Values are counts, not wall-clock observations, so `wall_ms` is the only column that moves between runs:

| Harness | Lanes | Reaped | Rescued | Ambush / escape / stillborn | Deadlocks | Conservation | Wall |
|---|---|---|---|---|---|---|---|
| `supervisor_pool_stress` | 4 | 32 | 32 | 32 / 0 / 0 | 0 | `conserved: true`, 0 breaks | 52 ms |
| `supervisor_pool_stress_lease` | 4 | 24 | 0 | 0 / 0 / 24 | 0 | `conserved: true`, 0 breaks | 195 ms |
| `supervisor_pool_stress_mixed` | 4 | 32 | 8 | 8 / 8 / 8 | 8 | `conserved: true`, 0 breaks | 471 ms |

The lease run is the one that measures the observer: 24 children send exactly one heartbeat and go silent, so every reap is `Stillborn` (a heartbeat proves the pipe, not a settlement), `lease_kills` = 24 and the monitor completed 102,471 `report()` + `expired_lanes()` checks with 0 conservation breaks and 0 `token_lane_mismatch`. The mixed run cycles each lane through `armed → clean → silent → orphan`, which is the only shape that produces all four buckets in one process; the `orphan` leg leaves a grandchild holding the pipe open, and the run reporting `deadlock: true` with 8 deadlocks is the honest bucket — a lane that never settles is named, not counted as a rescue. Tokens: `tokens_seen` 32 / 0 / 8 across the three runs, `token_lane_mismatch` 0 everywhere; `final_generation` is `[9, 9, 9, 9]`, `[7, 7, 7, 7]` and `[9, 9, 9, 9]` — one bump per death per lane.

Provenance: the three pool reports are NOT published — the evidence folder is local to the repository owner — and the same three commands run on every push in CI (`.github/workflows/ci.yml`, the `Release ignored lanes (ubuntu)` job, `cargo test --release --locked --test supervisor_pool_stress{,_lease,_mixed} -- --ignored`); that job reports its own verdict and never rewrites the committed rows, so a CI-green pool lane and a doc row can disagree only on `wall_ms`.

```bash
cargo test --release --test supervisor_pool_stress -- --ignored --nocapture
cargo test --release --test supervisor_pool_stress_lease -- --ignored --nocapture
cargo test --release --test supervisor_pool_stress_mixed -- --ignored --nocapture
```

# Changelog

All notable changes to `snubber`. Benchmarks live in [BENCHMARKS.md](BENCHMARKS.md);
the audit-batch fix tables live at the bottom of this file, and the
current-state contracts live in [docs/USER_GUIDE.md](docs/USER_GUIDE.md).

## Unreleased

The release gate had a hole, and it was the kind that looks like a pass.
`cargo-semver-checks` has NO lint for an inherent method's RETURN TYPE and
none for a TYPE ALIAS: a diff that changes only those passes its 202
checks, and the gate calls that "no breaking change". The last release
declared its eight breaks BY HAND for exactly that reason -- a hand-written
list is a CLAIM, not a proof.

### Added

- **THE LEAK DETECTOR GETS THE CALLER'S TWO KNOBS.** `MemoryTrend` and
  `HandleWatch` now take the trip mark as a RATE and the noise floor as a
  number, so the caller writes the policy it thinks in:
  - `MemoryTrend::with_rate_trip(soft, hard, rate_kb_sec, interval_ms)` and
    `HandleWatch::with_rate_trip(rate_per_sec, interval_ms)` take the mark as
    KiB per second; the crate converts it into the growth the window has to
    show (the window spans `N - 1` intervals) and rounds UP, so the trip is
    never below the rate asked for. A `0` rate, a `0` interval or a window
    too narrow to span time leaves the verdict disabled.
  - `.with_noise_kb(kib)` is the noise floor: a fall of at most that much
    inside the window is noise and keeps the run alive. `0` (the default)
    keeps every fall breaking it -- the right default for a handle count,
    where a fall means a handle was closed.
  - Both are ADDITIVE: `MemoryTrend::new` and `HandleWatch::new` keep their
    signature and their meaning.
- **THE TEMPLATES HAD NO TESTS, AND NO CI LANE EITHER.** The two
  production templates are SEPARATE crates (the library stays
  dependency-free), so the crate's own suite never compiled them: a
  template that drifted away from its own documentation was invisible to
  every gate. The axum template's `Retry-After` header carried
  MILLISECONDS in a field RFC 9110 defines in seconds, and the lease
  template's `AsyncResource` was created after the `match` and taken
  back on the next line -- dead code, with a closer that never ran. Both
  templates now carry a suite that pins the contract they TEACH (12
  tests between them), and a new CI lane runs them on Linux and Windows.
  - `templates/axum_gate/`: the header units (`Retry-After` in seconds,
    `x-retry-after-ms` beside it), the rounding UP, the verdict per
    refusal class, the handler's three answers (200 / 502 / 400), and the
    DECLARED benign class -- three client-side exits must NOT open the
    breaker.
  - `templates/tokio_lease/`: the transaction moved into a testable
    function, and the suite pins the three exits: the success commits and
    the resource comes back, the honest error compensates IN PLACE and
    fires NO death notice, and the dead stack hands the slot to the
    reaper and the resource to the closer -- with the slot still HELD
    until the compensation is acknowledged.

- **THE PERIMETER'S THIRD EXIT WAS NEVER MEASURED.** The ticket's FAIL
  path (the backend died) is the one exit that takes the node mutex --
  the success settle and the DECLARED client-side exit are both
  lock-free -- and the HTTP template now takes it, so it carries a row:
  `slot ticket admit + fail (backend failed)`, measured at 144.5 ns in
  one run of the `layer2_slot_ticket` group (the commit read 54.2 ns and
  the benign drop 52.4 ns IN THE SAME RUN -- roughly 2.7x the success
  settle). The row switches the breaker OFF (`BreakerPolicy::Off`): it
  measures the fault path, not the trip that follows it.

- **THE BREAKER'S OWN SWITCH: `BreakerPolicy::Off`, the ONE way to say
  "never isolate".** The breaker has THREE trip triggers, and each one
  answers to its OWN knob: the consecutive-failure STREAK
  (`trip_after_failures(n)`, off at `n == 0`), the windowed-batch
  PERCENTAGE (`failure_rate(window, percent)`, off at `window == 0`) and
  the fault POLICY table (a `TripBreaker` action, e.g.
  `Panic -> TripBreaker`). A `0` in one knob silences THAT knob and
  nothing else -- so a node built with `trip_after_failures(0)` and an
  armed window still isolated itself on the FIRST panic report. That is
  the "1 of 40000" trap, and it was held together by a bold paragraph
  in the guide and a test that pinned the accident.
  - `SnubberNodeBuilder::breaker(BreakerPolicy::Off)` is the explicit
    switch, and it is enforced where the breaker bits are WRITTEN: the
    admission book REFUSES every opening transition, so the streak, the
    window and the policy table are physically unable to fire, in any
    combination of knobs. No trigger is left to consult.
  - A refused trip books NOTHING: the trip counter does not move, so a
    node that never trips never claims a trip.
  - "Off" silences the BREAKER, not the node: faults are still booked,
    the rollback still runs, and the telemetry still counts. A node that
    cannot isolate is not a node that cannot see.
  - `BreakerPolicy::Automatic` is the default and keeps every armed
    trigger exactly as it was. The legacy combination (the streak off
    AND no window armed) still silences the policy trip -- the stress
    and server nodes rely on it.
  - The guide's bold warning is GONE: the contract lives in the type
    now. `tests/misuse_breaker_off.rs` is replaced by
    `tests/breaker_policy.rs` (7 tests), which pins the switch with
    every trigger armed AND the same scenario without it -- so the
    switch has teeth and cannot be silently ignored.

- **THE SLOT TICKET: a bulkhead slot for the HTTP perimeter, with a
  DECLARED exit class.** The perimeter's mine was MEASURED, not assumed:
  with the default `trip_after_failures = 3`, three CONSECUTIVE
  uncommitted drops (a client that hung up) opened the breaker for the
  whole node, and the async shape behaved identically -- on a traffic
  perimeter a client disconnect is ORDINARY traffic, not a server fault.
  The crate does not get more forgiving: it gets a DECLARED exit class.
  - `SnubberNode::admit_slot()` returns the new public `SlotPermit`:
    ONE compare-exchange claims the slot -- no mutex, no allocation.
    The refusals (`BulkheadFull`, `BreakerOpen`, `RateLimited`,
    `MemoryPressure`) are the guard's, each booked exactly once.
  - FOUR exits: `commit()` (the lock-free settle: the committed column
    moves, the failure streak resets, the slot is released or handed to
    a queued waiter), `fail(kind)` (the BACKEND failed -- the normal
    fault path: the mutex, a `FaultRecord`, the streak, the policy
    table), `cancel()` (the CLIENT left -- one lock-free counter, no
    streak, no record, no mutex) and the bare Drop (the exit where NO
    code runs).
  - The bare Drop follows the NODE's policy
    (`SnubberNodeBuilder::benign_exits(BenignExits::ClientSide)`): the
    default stays fail-closed (an uncommitted exit is a bug, booked
    exactly like a forgotten guard), and a perimeter that DECLARES the
    benign class gets a counted, streak-free client-side exit.
  - The ticket keeps its OWN four-column ledger (`slot_started()` /
    `slot_committed()` / `slot_failed()` / `slot_benign_releases()`,
    plus `slot_live()`): the guard's books describe guard transactions,
    and the cold frame derives its depth from them -- a ticket's traffic
    must never grow that depth. The OCCUPANCY stays shared (one
    admission book, two primitives), so `in_flight()` stays exact for
    both and the bulkhead cannot lie.
  - `AnomalyKind::CancelStorm` fires when the benign share of the
    settled ticket exits crosses the flood threshold ("70 % of the
    clients left before the answer"), and the node-level triage card
    prints the ratio. It is node-level: the v8 frame is frozen and
    cannot carry the ticket's ledger.
  - `AsyncGate::admit_slot_async()` is the async entry: the same
    contract, refusing fast (a full bulkhead is an error, not a queue
    wait -- the parking variant is a separate step).
  - The misuse family ships with it: `tests/misuse_slot_ticket.rs` pins
    the happy path, the refusals, the fail-closed default, the declared
    benign class, the forgotten ticket, the `let _ = ...` permit, the
    ticket that outlives the node handle, the mixed-script equation and
    the guard's untouched books.

- **A CONSTANT'S VALUE IS A WIRE, AND THE SURFACE GATE WAS BLIND TO IT.**
  The gate scans the crate's public items, but it records a constant's NAME
  and TYPE, never its VALUE -- so `SNAPSHOT_LEN: usize = 512` becoming `544`
  looked untouched to it. It is not untouched: `encode()` returns
  `[u8; SNAPSHOT_LEN]` and the size is IN the type, so a frame persisted
  under the old size does not fit the new decoder. Measured on this host:
  the frame was grown to 544 B (four live delivery counters inserted before
  the node label) and the gate stayed GREEN -- a silent wire break in the
  very gate whose job is to make a break DECLARED. The 14 wire-sized
  constants are now compared against the baseline TAG BY VALUE, and a change
  the api-breaks block does not NAME is RED
  (`tests/api_surface.rs::the_wire_sized_constants_are_declared_when_they_change`).

- **THE COLD FRAME IS FULL (508/508), and the growth was MEASURED, not
  guessed.** The 512 B frame has no spare byte: the flight tape ends at
  476, the node label fills 476..508, the CRC32 seal takes 508..512, and the
  layout is compile-asserted. A new field in the cold frame is therefore a
  VERSION BUMP (`SNAPSHOT_VERSION` 8 -> 9 rejects every older frame as
  `BadVersion` -- the crate never half-parses), and the CRC32 seal -- ~97 %
  of the encode cost, ~2.0 ns per byte -- is what a bigger frame costs:
  512 B -> 544 B measured +5.2 % on encode and +7.1 % on decode. The live
  The reaper's counters split by KIND: `pending_teardowns()` and `in_flight()`
  are GAUGES (the node-level scan `find_anomalies_for_node` reads them live),
  while `uncompensated_deliveries()` and `unfinished_teardowns()` are
  MONOTONIC failure counters -- like `total_aborted`, which DO ride in the
  frame -- and a broken compensation must survive the restart. They stay out
  of v8 only because the format of v8 is frozen inside 0.10.x; they are the
  first candidates for the next frame version (v9 / 0.11). The contract is
  in the User Guide's "Format ceilings are a contract".

- **THE FAULT STORM: the degradation ceiling of the failure path, measured.**
  The contended bench COMMITS; a storm does not. An abort, a watchdog
  timeout or an implicit drop books a FAULT, and the booking takes the node
  mutex -- the one lock the lock-free fast path never touches. The new
  `fault_storm` group in `benches/admission_bench.rs` measures it on six
  threads:
  - `node.enter_auto + abort`: 149.4 ns uncontended (1.62x the 92.3 ns
    commit), 325.4 ns under six threads (2.03x the contended commit).
  - `node.enter_auto + implicit drop`: 201.1 ns uncontended, 550.8 ns under
    six threads (3.43x the contended commit; p99 700.2 ns against the happy
    path's 185.0 ns).
  - WHY the abort is cheaper than the drop: a planned abort books NO fault
    kind (one mutex acquisition, the `explicit_aborts` column, and no fault
    record), while an implicit drop books a fault KIND (two acquisitions,
    and the record is cloned twice). The ~52 ns between the rows is that
    difference -- and it is the ZERO-PANIC law paid in the right place: the
    record is built and cloned OUTSIDE the lock.
  - The rows are published in BENCHMARKS.md (the Spread and the new Fault
    storm sections), mapped in both exporters, and gated in both
    bench-gate flavors.

- **THE LEASE CAPACITY CONTRACT: the reaper mailbox must hold every death
  notice.** A notice that does not fit is LOST FOREVER -- the compensation
  never runs, the node books `uncompensated_deliveries()` and stays CRIT --
  and `SnubberNodeBuilder::build()` accepted a mailbox that was too small.
  The law, now enforced AND documented: `cap >= max_in_flight` under
  `OverflowPolicy::RejectNew`, and `cap >= max_in_flight + 1` under
  `OverflowPolicy::EvictOldest` (the overbooking policy lets one newcomer in
  over the ceiling, so it needs one more slot). The builder REFUSES a
  mailbox that cannot hold that many notices, and it NAMES the numbers in
  the refusal (`capacity 64, already promised 0, required 16`).
  - The promises are COUNTED: two nodes on ONE channel cannot overcommit
    it (the second `build()` panics with `already promised`), and a promise
    is released when the node dies, so a channel can be reused by the next
    node. The reservation lives INSIDE the mailbox, so NO public signature
    changed.
  - The proof is structural: every queued delivery RIDES a `SlotPermit`, so
    `pending <= in_flight <= required` -- a mailbox sized to the requirement
    cannot overflow, whatever the reaper does.
  - The one exception is EXPLICIT: a slot-less event (a standalone
    `AsyncLease`, or a bare `LeaseEvent` fired into the same channel) holds
    no slot, so nothing bounds it. It is the only way to still overflow a
    node-bound mailbox, and the loss is booked, never silent.
  - `tests/lease_capacity.rs` (10 tests) pins the contract: the refusal
    fires one slot short and names the numbers; `cap == required` never
    overflows (the whole bulkhead dies at once, no reaper draining); the
    `EvictOldest` policy needs (and gets) its extra slot; two nodes cannot
    overcommit one mailbox; the promise goes home with the node.

- `tests/api_surface.rs` (4) -- the public SURFACE gate: the class
  `cargo-semver-checks` cannot see. The scanner reads the crate's public
  surface -- a function's PARAMETER and RETURN types, a where-clause BOUND,
  a type alias' target, a public field's type, an enum variant's type, a
  re-export -- and compares the working tree with the LAST RELEASE TAG (the
  same baseline the semver gate uses). Every item that was REMOVED or
  CHANGED must be NAMED in the declaration block of this file; an
  undeclared break of this class is RED. The baseline is the RELEASE, not a
  committed fingerprint, so the artifact cannot drift from the published
  API and nobody has to remember to refresh it.
  - `the_public_surface_break_since_the_last_release_is_declared` -- the
    gate itself.
  - `the_scanner_sees_the_class_the_semver_gate_cannot` -- the scanner is
    pinned against synthetic sources that change ONE thing at a time (a
    field type, a return type, an alias target) and must NOT see a renamed
    PARAMETER: a parameter name is not a break, and a scanner that flags it
    cries wolf.
  - `the_surface_scanner_finds_the_public_items` -- a scanner that finds
    nothing gates nothing (it must see more than 500 public items).
  - `the_surface_scanner_ignores_parameter_names` -- the signature carries
    the TYPES, not the names.
  - PROOF: `SNUBBER_API_BASELINE=v0.9.0 cargo test --test api_surface`
    runs the gate against the tag BEFORE the release that introduced the
    breaks -- the diff the semver gate called "no breaking change" -- and
    it names all fifteen of them.
  - THE GATE FOUND A REAL OMISSION: run against `v0.9.0` the gate names
    fifteen breaks, and one of them was NOT in the declaration block that
    shipped -- `Supervisor::run_satellite_guard`, the SATELLITE twin of the
    supervised guard, whose callback bound changed with the others. The
    block above now names it and the prose names it: a break the machine
    cannot see is a break a human must publish, and this one had slipped
    through. The 0.10.0 release did ship the break -- the declaration is
    corrected here, not rewritten.

- THE BENCH HARNESS grew six rows for the contracts nobody had measured:
  the 0.9.0 lease law and the 0.10.0 replay FACT shipped without a single
  latency figure. The new rows are the DEATH NOTICE (`LeaseChannel::send +
  try_recv`), the resource hand-off (`AsyncResource drop -> mailbox
  hand-off`), the NODE-level anomaly gate (`find_anomalies_for_node`), the
  LIVE triage card (`write_triage_node`), the ARMED rate limiter
  (`rate limiter ARMED (node.enter_auto + commit)`) and the price of the
  replay fact (`PipeDrain::feed (replayed arm, fact stated)`).
  Two of them caught the harness, not the crate: the replay row was
  measured against a HEARTBEAT frame (not an arm), so it priced the wrong
  path -- the bench now arms a settled id, asserts that the re-arm is
  COUNTED and that the frame is still parsed, and the row reads 211 ns
  against the plain 194 ns feed. The armed rate limiter reads 148 ns
  against the fast path's 93 ns: an armed reflex leaves the lock-free
  path and pays the rate check on top of the slot claim -- the price of
  the reflex that is OFF by default.

- THE SPREAD: both exporters (`scripts/bench.sh`, `scripts/bench.ps1`)
  now publish the DISTRIBUTION of every run beside its mean -- the median,
  the p90, the p99 and the worst batch -- and BENCHMARKS.md carries it as
  its own section (`## THE SPREAD`). The mean is the number that HIDES a
  slow core: one batch that ran on a loaded core moves the mean and
  nothing else. The percentiles are over the 50 criterion BATCHES (each
  an average over many iterations), not over raw single iterations, and
  the artifact says so. The two tables live apart on purpose: a mean row
  and a spread row must never be checked against each other.

- `scripts/bench_compare/` -- the SAME-HOST comparison harness: snubber's
  admission and gateway next to the primitives an application would
  otherwise reach for (`std::sync::Mutex`, `parking_lot::Mutex`,
  `tokio::sync::Semaphore`, `AtomicUsize`, `crossbeam-channel`, `flume`,
  `std::sync::mpsc`). It is a SEPARATE crate because the library stays
  zero-dependency and the published .crate must not carry those
  dependencies. Its numbers land in a SECOND, LOCAL-ONLY artifact
  (`2026-12-09_comparison_same_host.md`, in the owner's evidence folder) --
  a second artifact on purpose: they were measured by another process, so
  two truths cannot live in one file. The evidence folder is NOT published
(see "Removed" below), so the published doc carries the FIGURES and the
COMMAND that reproduces them, never a link to a file no reader can fetch.
  The honest reading: the atomic counter (9.2 ns) is the floor -- no
  guard, no policy, no rollback -- and snubber's lock-free fast path
  costs 91 ns, about 10x that. The gap IS the contract. Under six threads
  the mutex degrades 4.4x because it SERIALIZES, while snubber degrades
  1.74x because it ADMITS.

### Fixed

- **THE MEMORY VERDICTS PROMISED WHAT THE CRATE CANNOT DO.** `MemoryVerdict::Hard`
  said "refuse new admissions and terminate now -- no drain": the enum is a
  STATE, and the crate's `core` half terminates nothing -- the kill belongs to
  the supervisor's `MemoryPolicy`. The docstring now names who does what, and
  the module header no longer says a node "lets the supervisor restart them":
  the crate never restarts anything.
  - The ring's docstring carried the same shape in CAPS ("a leak is a
    DERIVATIVE, not a level") and a paragraph on why the ring is
    crate-internal; the CAPS are gone and the coupling is one line. The
    "why three samples" moved where a law belongs -- the test that pins it.
  - `docs/USER_GUIDE.md` named `ADVISORY_MIN_SAMPLES`, a `pub(crate)`
    constant a user cannot import; the guide now says "3 samples".
- **THE PULSE'S WIDTH HAD A CARRIER THAT COULD ONLY CHECK ONE SIDE.** The
  law "the pulse is one atomic" was pinned twice: by a build-time check in
  `src/clock.rs` (every target) AND by a runtime test that asserted 8
  bytes. The runtime copy could only ever run on a HOST -- bare metal has
  no test harness, and every std target has 64-bit CAS -- and it asserted
  the width of the OTHER side: where there is no 64-bit CAS the pulse is
  4 B, so the runtime copy was FALSE there. The host is the one target
  that can run it, so the false claim stayed invisible. The runtime copy
  is gone; the build-time check is now the only carrier, and it derives
  the expectation from the TARGET's `target_has_atomic`, so the 32-bit
  branch is proven where it is compiled (CI: `thumbv7em-none-eabihf`).
  - The CI comment on the `i686` lane claimed it covered the
    `AtomicU32` split. It does not: x86 has `cmpxchg8b`, so
    `target_has_atomic = "64"` is TRUE on i686 and the split never
    activates there. That lane is the POINTER-width gate; the
    atomics-width class belongs to the bare-metal lane. Both comments
    now say which class each lane covers.
- **THE PULSE'S WIDTH WAS A FALSE CLAIM ON EVERY TARGET WITHOUT 64-BIT
  ATOMICS.** `WorkerPulse` is one `AtomicU64` (8 B) where 64-bit CAS
  exists and one `AtomicU32` (4 B) where it does not -- the crate's own
  compile-time assert says so -- but the unit test hardcoded 8, so on
  `thumbv6m`/`thumbv7em` (ARMv6-M / ARMv7-M carry no 64-bit CAS) the
  assertion is FALSE. MEASURED on the crate's own bare-metal CI target:
  `cargo check --no-default-features --target thumbv7em-none-eabihf`
  with the old expectation asserted ->
  `error[E0080]: evaluation panicked` (the width there is 4). MEASURED
  as a runtime failure with the 32-bit pulse substituted on the host:
  `pulse_stays_eight_bytes ... FAILED ... left: 4, right: 8`. The test
  now follows the target's atomics, and the width is no longer claimed
  as a contract.
  - The `i686` 32-bit lane did NOT catch it: x86 has `cmpxchg8b`, so
    `target_has_atomic = "64"` is TRUE there and the pulse is 8 B. The
    4 B branch is compile-checked on `thumbv7em` by CI, but its tests
    never RUN there (bare metal has no test harness) -- the defect was
    invisible to every gate.
  - The `WorkerPulse` docstring claimed an "8-byte worker heartbeat" on
    every target; it now names the width the target gives.
- **THE CLOCK MODULE POINTED AT A FILE THAT SAYS SOMETHING ELSE.**
  `src/clock.rs` claimed "the application provides the tick source and
  the CPU-time source (see the `contract.rs` boundary)" -- and
  `src/contract.rs` owns the ROLLBACK contract test helpers, not the
  clock boundary. The pointer is gone.
  - The `RollbackStall` variant carried the diary entry "Declared last
    on purpose: appending keeps every pre-existing discriminant ...".
    The LAW it carries (the discriminant order is append-only, so the
    `as` value of every existing variant stays where it was) now sits
    ONCE, on the enum that defines it.
  - The `IdlePark` docstring held nine lines of ARM lecture
    (`SCB.SCR.SEVONPEND`, the Event register, `is_empty()` -> `wfe`).
    The trap survives in three lines: a firmware `wfe` park needs
    `SEVONPEND` or an explicit `SEV`, or it can lose the wakeup.

- **THE API GATE DECLARED THE WRONG DIFF.** Gate 6 diffs the working tree
  against the last release TAG, but it read the api-breaks declaration from
  the section NAMED BY THE MANIFEST -- and the manifest still carries the
  RELEASED version. So it compared the 0.9.0 -> 0.10.0 declaration against
  the 0.10.0 -> working tree diff: every PENDING break read as undeclared,
  every PUBLISHED break read as stale, and the gate was RED on a tree that
  broke nothing since the last release. The gate now reads the declaration
  of the diff it MEASURES -- the CHANGELOG section NEWER than the baseline
  tag, i.e. the section under development -- in BOTH flavors, and the stale
  rule no longer fires on a name the verifier CANNOT report
  (`cargo-semver-checks` has no lint for a changed return type, and a RENAME
  is declared on BOTH sides): a declared name that is still IN THE SOURCE
  is a live declaration. A tripwire pins the rule in both scripts.
- **THE STREAMING CHECKPOINT SEALED ONLY THE LAST CHUNK.** The §4.6c
  recipe sealed a body chunk by chunk with the ONE-SHOT `crc32_ieee`,
  which RESETS the checksum on every call: a checkpoint over one chunk
  stored the LAST chunk's CRC, while the restore side compares the CRC of
  the WHOLE body -- so every checkpoint over 64 KiB was rejected as a
  "torn checkpoint". The crate now carries the streaming twin
  (`crc32_ieee_update(crc, data)`: the seed 0 is "no checksum yet", and
  the update CARRIES the running value, so the chunked seal equals the
  one-shot seal of the whole body), the recipe uses it, and the restore
  side compares with the crate's own `crc32_ieee` instead of an undefined
  `crc32`. A tripwire now reads the guide and fails if the recipe goes
  back to the one-shot.
- **THE ISR-BRIDGE SNIPPET DID NOT COMPILE.** `static bridge: IsrBridge`
  is a lowercase static: under `-D warnings` that is
  `non_upper_case_globals`, and this snippet is what a reader pastes
  into a firmware crate. It is `static BRIDGE` now.
- **THE README COUNTED A MATRIX THAT NO LONGER EXISTS.** The Performance
  section still said "Full 68-operation Criterion matrix"; the matrix
  holds 86 rows now.

- **THE COMPARISON TABLE PUT A SYNC PRIMITIVE BESIDE AN ASYNC ONE.** The
  comparison against tokio and tower published a SYNCHRONOUS ticket
  admit (53.0 ns) in the row next to tokio's ASYNCHRONOUS semaphore
  acquire (182.1 ns) -- not a fight, a category error -- while the main
  matrix carried only the ticket's PARKING shape (park / wake / admit).
  Two rows are now missing no more.
  - `snubber_slot_ticket_admit_async` (the READY poll through a
    runtime: the future plus the executor hop, exactly what tokio's row
    measures) and `snubber_slot_ticket_threads_6` (the ticket under six
    threads) are rows of the comparison harness now.
  - `slot_ticket_admit_async_ready_poll` joins the crate's own harness:
    the ticket's ready admission through the future, the twin of the
    guard's 146 ns ready poll, without the rollback body and without the
    boxed transaction.
  - WHAT THE RUN SAYS (one run of the comparison harness): the async
    ticket reads 261.6 ns against tokio's 179.0 ns -- the ticket LOSES
    that row, because both pay the same executor hop and the ticket's own
    ready poll (118.2 ns) is already close to tokio's whole acquire. The
    async admission is NOT where the perimeter wins; the DECLARED exit
    is (the success settle and the client-side exit read the same ~53
    ns). Under six threads the ticket reads 135.3 ns against the guard's
    own contended commit (164.2 ns in the same run): the ticket is
    CHEAPER. The published rows did not move -- every new row quotes its
    neighbour from the SAME run.
- **THE CONTENDED PROSE COMPARED TWO DIFFERENT ADMISSION SHAPES.** The
  160.6 ns contended row is the EXPLICIT-EPOCH entry; the 92.3 ns
  uncontended row is the FAST PATH. Their ratio (1.74x) was a number
  about nothing. The epoch's own twin is the ~102 ns epoch row (1.57x),
  and the fast path's own pair is 158.7 ns against 91.1 ns (1.74x). The
  fault-storm rows (which ARE `enter_auto` rows) now name the fast
  path's contended cycle (159.0 ns), not the epoch row.
- **THE HTTP PERIMETER TEMPLATE WAS A GUARD, NOT A TICKET.** The axum
  template admitted with `admit_auto` and a rollback body -- the exact
  shape the crate's own perimeter doctrine rejects: on an HTTP edge the
  client is the one who leaves, and a client that hangs up is ordinary
  traffic, not a server fault. The template and the guide's section now
  admit a SLOT TICKET with `BenignExits::ClientSide` declared on the
  node, so a cancelled request is counted in the ticket's own column
  (no fault, no streak, no mutex) instead of opening the breaker.
- **THE TEMPLATE'S `Retry-After` HEADER WAS IN MILLISECONDS.** The
  header is in SECONDS (RFC 9110), so a 1000 ms advice was published as
  "1000" -- a thousand seconds, not one. The value is converted now,
  rounding UP (a client that comes back too early is a client that comes
  back too early), and the exact millisecond advice rides NEXT to it in
  `x-retry-after-ms`, so a client that can act on milliseconds does not
  have to guess. MEASURED over a real connection against the template: a
  refused admission answers `retry-after: 1` and `x-retry-after-ms: 10`.

- **THE AXUM TEMPLATE HAD NO WORK IN IT.** The handler admitted a ticket
  and committed it on the next line -- the shape a developer copies, then
  fills with `db.query().await`, and the copied shape had never shown
  what happens when the AWAIT is where the request dies. The template now
  runs a cancellable downstream call between the admission and the settle,
  and names the BACKEND exits: `ticket.commit()` when the work succeeded,
  `ticket.fail(FaultKind::Timeout)` when the downstream failed (the node
  books the fault, so a downstream that stays broken opens the breaker and
  the next request gets a 503 instead of a slow answer). The client-side
  exit is the one the node's declared benign class already covers.

- **THE LEASE TEMPLATE'S RESOURCE NEVER EXISTED.** `AsyncResource::new`
  sat AFTER the `match outcome` and the next line took it back with
  `into_inner()`: the closer's mailbox stayed empty for the whole run,
  and the "a resource with an async teardown moves to the reaper" contract
  -- the one the crate spends a channel and a gauge on -- was never shown.
  The resource is armed INSIDE the work now, before the first `.await`, so
  the frame that dies hands it to the closer and the frame that survives
  takes it back.

- **THE LEASE TEMPLATE HAD TWO OWNERS FOR ONE FAILURE.** The sync
  rollback body refunded the order AND the reaper refunded it: two refunds
  for one dead transaction, the exact shape the crate's lease law
  forbids. The template now shows the law, and its reaper and closer
  actually run: the work that fails on a LIVE stack is compensated IN
  PLACE (the guard is disarmed AFTER the compensation, so no death notice
  flies), and the work the deadline KILLS is compensated by the reaper.

- **THE LEASE TEMPLATE IGNORED ITS OWN SHUTDOWN BARRIER.** It slept 50 ms
  and dropped the tasks: a sleep is a GUESS, and `is_quiescent()` is the
  barrier the crate documents for exactly this. The shutdown waits for the
  barrier (no live transaction AND no pending teardown), reads the books,
  then drops the senders -- so both mailboxes close and the background
  tasks end on their own.
- **THE STREAMING RECIPE DID NOT COMPILE.** The 4.6c snippet declared
  `const buf: usize` and then reused `buf` for the mutable array, so
  `state.chunks(buf)` passed the ARRAY where the chunk size belongs.
  The constant is `CHUNK` now, the snippet uses the crate's own
  `crc32_ieee`, and it was compiled and run before it was published.

- **THE HOOK'S SNAPSHOT SAID "0 REJECTIONS" ON A NODE THAT HAD REFUSED
  EVERY ADMISSION.** The memory-refusal column is counted BEFORE the
  mutex -- that is the whole point of the column: a pressured node sheds
  without locking -- so the books hold no copy of it. The no-alloc
  snapshot the publish path builds read that (dead) mirror, and a hook
  (or any observer reading the snapshot it is handed) saw "no memory
  refusals" on a node under pressure.
  - `stats()`, the wire frame and the triage card always read the real
    counter, so the node's own views were right; only the snapshot a
    hook receives carried the zero.
  - The fix is the law the crate already uses elsewhere: ONE book, TWO
    handles. The ledger holds a handle to the counter the node handle
    bumps, so the snapshot states the truth -- and the ledger can no
    longer be blind to a column the node counts.
  - The oracle has teeth (`tests/memory_pressure.rs`): the hook must
    see the real count. With the fix reverted the test fails with
    `left: 0, right: 1`.

- **A HEALTHY NODE WITHOUT A REAPER WAS SITTING AT CRIT.** The delivery
  columns count DELIVERIES -- a death notice a reaper was supposed to
  acknowledge. A node with no reaper has no deliveries: it compensates
  IN PLACE (the sync rollback body runs at the drop, or the caller
  compensates by hand), the slot comes home at the settle, and nobody
  was ever going to hear about the death.
  - The permit that carries the slot home was nevertheless booked as an
    UNCOMPENSATED delivery, so every non-commit exit on such a node --
    an early `?`, a planned abort, a watchdog timeout -- pushed the
    node's own counter up and fired the `Uncompensated` verdict. The
    triage card said `verdict=CRIT` for a transaction the node had
    compensated itself, with a `live uncompensated=1` line that named
    a hole nobody owed. A phantom incident, on the crate's own
    diagnostics, for the most ordinary exit there is.
  - The permit is now a delivery ticket only when a reaper is bound. On
    the no-reaper path it exists solely to bring the slot home, and
    NEITHER column moves: there was no delivery, so there is nothing to
    acknowledge and nothing unproven.
  - The fault is still booked where it belongs: an uncommitted exit is
    a bug in the caller's code and the crate says so
    (`implicit_drops`, the catastrophic kind). What it must not say is
    that a compensation nobody owed went unproven.
  - Three oracles in `tests/visibility.rs`: a planned abort on a
    reaper-less node books no delivery and the card says OK; the SAME
    exit WITH a reaper is booked (the teeth -- the difference is the
    reaper, not the exit); an implicit drop books the fault and not a
    delivery.

- **THE GATEWAY HAD A MUTEX IT DID NOT NEED, an EMA THAT COULD NOT COME
  DOWN, and a latch that could lie.** The `gateway` module was audited
  line by line; four independent defects, all real, all in the
  code rather than in the intent.
  - **THE SHARED LOCK: four counters, one mutex, every call.** `sent`,
    `admitted`, `shed` and `throttled` are four independent `+1`
    counters, and all four sat under ONE `Arc<Mutex<GatewayBooks>>` --
    so every `send()`, every `recv()` and every throttled rejection
    paid for the same lock. The books are now four `AtomicU64` behind
    a plain `Arc`: the module holds NO mutex at all, and the counters
    stay SATURATING (the crate's counting law) via a `compare_exchange`
    bump instead of a wrapping `fetch_add`. The public API is
    unchanged; the counters are the same counters.
  - **THE EMA: an unconditional round-up made the estimate a one-way
    ratchet.** The service-time estimate was `(3*old + sample + 3) / 4`,
    so the `+3` biased EVERY update upward and the estimate could never
    fall below 3 ms once it had been there -- a single slow sample
    pinned `retry_after_ms` at the 3x multiplier forever, even after
    the queue went fast again. The estimate now rounds TOWARD THE
    SAMPLE: an upswing rounds up, a downswing rounds down, so it
    follows the queue in BOTH directions and converges on the sample.
  - **THE LATCH: `throttled = true` could outlive the queue it was
    raised for.** The producer raised the latch at the high watermark
    and the consumer cleared it at the low watermark, but nothing
    re-checked the depth in between: a producer that was descheduled
    between the depth bump and the latch store could set the latch on
    an ALREADY-DRAINED queue. `throttled()` then reported `true` at
    depth zero, and the next wave was paced from the low watermark
    instead of the high one. The latch arming now re-reads the depth
    after it raises the flag and disarms itself if the queue has
    already drained.
  - **THE COMMENTS: three of them were wrong.** The header carried a
    stale latency figure, an internal marker and a "no lock" claim
    that the code contradicted; the constant `DEFAULT_SERVICE_MS` was
    documented with a "divide by zero" that never happened (the
    computation MULTIPLIES). All of it is now true.
  - **Four new oracles**: two unit tests inside the module (the latch
    disarms when the queue drains under it; the estimate follows the
    sample DOWN) and two public ones (the advised wait follows the
    queue back down; every attempt is accounted for exactly once under
    four concurrent producers). The public API did not change, so
    there is no api-break to declare.

- **THE CASCADE WAS NOT NAMED: a slow reaper is a REFUSAL POINT.** The slot
  law (0.9.0) says the slot travels into the delivery and comes home when
  the delivery dies -- because the effect of the transaction is still live
  until the compensation is done. That is mathematically honest, and the User
  Guide named the DEAD reaper (a stuck state, visible in `pending()`) but
  never the SLOW one: a reaper slower than the traffic FILLS the bulkhead
  with dead transactions, and every newcomer is refused with `BulkheadFull`.
  The refusal is prompt (the caller is shed, not parked) and counted; the
  backlog is visible. The guide says so now, Invariant 35 carries the
  cascade as a bullet, and `tests/misuse_lease_cascade.rs` pins the shape:
  the bulkhead fills, the newcomer is refused, the refusal is prompt, and the
  acknowledged delivery gives the slot back.
  - The herd was measured too, and the prose corrected: an arrival wakes
    EVERY parked waiter (K wakes for one event) but RETIRES them -- the send
    drains the waiter list -- so a woken waiter that has not re-parked is not
    woken again. It is already awake, which is the other half of the
    no-lost-wakeup guarantee. `tests/lease_wakers.rs` counts it.
  - The replay window was quantified the same way: 64 settlements is 64/R
    seconds of history (64 ms at 1000 tx/s, 6.4 s at 10 tx/s), so the
    detector's reach depends on the load -- it is a fast duplicate check,
    not a security control. The guide says it in those words now.

- **THE PUBLISHED NUMBERS TOLD TWO STORIES, and the prose was the part no
  oracle could see.** Four divergences, all in the docs a reader opens
  first.
  - **THE SPREAD: the paragraph under the table quoted an OLDER run.** The
    table carried the fresh 2026-12-09 run (median 91.3 ns, p99 102.0 ns
    for the lock-free fast path; median 162.3 ns, p99 185.0 ns for the
    contended `node.enter + commit`), while the paragraph right below it
    still said 99.7 ns against 91.7 ns and 309.0 ns against 192.9 ns. The
    paragraph now quotes the table (11.7 % and 14.0 % above its median)
    and names the row that really blows up: the ARMED rate limiter, whose
    p99 reads 304.9 ns against a 150.3 ns median (102.9 %).
  - **THE CONTENDED NUMBERS: four figures for one entity.** The table said
    0.16 µs, the prose said 160.6 ns, another sentence said 195.6 ns and
    the comparison section said 158.7 ns -- and the comparison harness has
    NO contended epoch row, so the 177 ns behind the 195.6 ns was a figure
    of NO run. Now: the contended table carries the artifact own figures
    (160.6 / 159.0 / 249.6 / 180.2 / 32.9 ns), the prose states the
    aggregate they imply (6.23M admissions/sec, one contended admission
    every 160.6 ns), and the comparison section names the two HARNESSES
    instead of mixing them (160.6 ns for the crate own contended epoch row
    against 158.7 ns for the comparison harness contended fast path --
    1.2 % apart).
  - **THE FRAME VERSION: the stale tail was not in the guide.** The User
    Guide says v8 everywhere; the API row of BENCHMARKS.md still said
    "pulse fields since v3; frame is v5", and docs/INVARIANTS.md still
    said "since v3". The version archaeology is gone from every published
    doc; the CHANGELOG keeps the history.
  - **`abort(reason)` read like a no-op.** The LeaseEvent table said the
    planned abort books no fault kind -- next to "undo up to `stage`" --
    and the NAME told a newcomer that nothing was owed. Only a `commit()`
    and a `scoped_async` that compensated IN PLACE leave the reaper idle; a
    planned abort still OWES its compensation. The guide now says so in as
    many words (the table row, a new paragraph, the `scoped_async` table,
    the `LeaseEvent::kind` rustdoc and the rustdoc of `TrackedGuard::abort`),
    and `examples/24_diagnostics_triage.rs` says it in its comment.
  - **Four new oracles**, because the class was invisible: the table cells
    were pinned to the artifact, the PROSE was not.
    `test_the_spread_prose_quotes_the_spread_table`,
    `test_the_contended_prose_figures_come_from_a_recorded_run`,
    `test_the_published_docs_carry_no_stale_snapshot_version` and
    `test_a_planned_abort_still_owes_its_compensation` in
    `tests/doc_sync.rs`. All four were checked against the OLD text first:
    they go RED on it and GREEN on the new one.

- **THE REPLAY DETECTOR IS A WINDOW, not a lineage-lifetime guarantee --
  and the published text now says so.** `ReplayPolicy::Refuse` was
  documented as a LIFETIME guarantee for the app's task ids. The
  ring behind it holds the last `SETTLED_RING_MAX` (64) settled ids of
  ONE drain: an id that has fallen out of that window is not a re-arm the
  crate can SEE. A captured frame replayed after 65 newer settlements arms
  normally -- no count, no mark, no refusal. The CODE was always honest
  (`tests/misuse_replay.rs::only_the_last_settlements_are_remembered`
  pinned the window); the PROSE was not. The guide (the threat model and
  the API table), the `ReplayPolicy` rustdoc, the pool lane's rustdoc, the
  example and this file now name the scope: a NEIGHBOURHOOD check over
  the last 64 commits, and the long tail belongs to the app's own id
  discipline.
  - The hole is now a TEST as well:
    `tests/misuse_replay.rs::a_replay_outside_the_window_is_not_detected_at_all`
    drives the exact scenario -- under `ReplayPolicy::Refuse`, a frame
    captured before the window opened arms normally, uncounted and
    unmarked.
  - `tests/doc_sync.rs::test_the_replay_detector_is_published_as_a_window_not_a_lifetime`
    is the tripwire: no published doc and no rustdoc may promise "used
    once per lineage" again.

- **THE USER GUIDE CARRIED RELEASE HISTORY, and now it does not.** The
  manual is the CURRENT contract; the version archaeology ("keeps 0.6.x
  behavior", "the 0.7 verdict that reported one half is gone", "The law,
  restated (0.8)", "pulse fields since v3; the frame is now v8", "the 0.6
  shape") belonged to the CHANGELOG, where a reader can find it. Fifteen
  places in `docs/USER_GUIDE.md` now state the CURRENT fact and nothing
  else -- the same sentences, without the version.
  - `tests/doc_sync.rs::test_guide_has_no_release_history` grew teeth: a
    curated phrase list (the exact archaeology that was there) AND a
    scanner for MINOR VERSIONS in the prose -- "0.7", "0.6.x", "0.10.0" --
    with a DURATION ("0.1 ms") and a technology name ("cgroup v2")
    carved out, because those are not history.

- **THE GUIDE CARRIES NO VERSION-SHAPED TOKEN ANYMORE -- and no invented
  latency.** Three leftovers survived the archaeology sweep: the thread
  passage quoted a sub-millisecond cost for `thread::spawn` (a number
  nobody measured -- and a manual quotes no latency figure at all; that is
  BENCHMARKS.md's job), and the wire version was named in three places
  ("Snapshot v8", "the frame is v8", "frame is v8"). The passage now
  describes the spawn QUALITATIVELY, and the frame version is named ONCE.
  - The tripwire lost its last excuse: the scanner no longer skips a
    number followed by "ms" (a DURATION), and a NEW scanner rejects every
    version-shaped token that is not on a NAMED allowlist -- the Linux
    feature ("cgroup v2") and the crate's own current wire version. An
    API name that merely CONTAINS a digit (`snapshot_v1()`, the name this
    release removes) is a token, not a claim.
  - The snapshot version is now named exactly ONCE in the guide: one
    current number, everywhere.

- **THE PROMISE OUTLIVES THE NODE'S HANDLE, and the guide now says so.**
  The lease capacity contract promises that "a promise goes back when the
  node dies -- so a channel can be reused by the next node". The boundary
  case was checked and MEASURED: the node's handle is dropped while its
  death notices still sit in the mailbox, untouched by the reaper. The
  promise must NOT come back then -- a second node on the same channel
  would put eight more notices into a queue that already holds eight.
  - It does not come back, and the reason is structural: every queued
    notice carries a `SlotPermit`, and the permit holds the whole
    `Arc<NodeLedger>` -- not just the atomic book. The ledger stays alive,
    so the reservation it took stays taken, and the second `build()` is
    refused with `already promised 8`. The promise comes back only when
    the LAST notice is gone.
  - `tests/lease_capacity.rs::the_promise_outlives_the_node_that_took_it`
    pins the scenario end to end: the node's handle dropped, the notices
    queued, the second node refused, then the reaper drains and the
    channel is free again.
  - The wording is now exact everywhere it appeared (the guide's section 7,
    the `lease_sink` rustdoc, the mailbox's reservation docs, Invariant 42
    and the `NodeLedger` field): LEDGER, not node -- and the queued notices
    HOLD it.

- **THE GUARD'S SIZE IS STATED ONCE, WITHOUT A SECOND STORY.** The sampler
  section said "`TrackedGuard<fn()>` stays 336 B (320 B plus the 8-byte
  business context ... and the 8 bytes the fault record spends on the
  same key)" while the quick-reference table said "+16 B inside the 336 B
  guard (the `Arc<dyn Fn>` fat pointer)". Both said 336 -- but they told
  DIFFERENT stories about the same 16 bytes, and NEITHER decomposition is
  the code's: the guard always carries BOTH sampler fields (the plain `fn`
  pointer AND the 16 B `Arc<dyn Fn>` fat pointer), so attaching the shared
  sampler costs no extra bytes at all. The section now states the fact and
  nothing else: `TrackedGuard<fn()>` is 336 B.
  - The tripwire follows the wording:
    `tests/guard_sampler.rs::the_documented_guard_size_matches_the_measured_size`
    now pins "is {measured} B" next to the type.

- THE BENCH MEASURED NOTHING in two rows, and the document contradicted
  itself because of it. `process_token.to_bytes()` published 7.6 ns and
  `ProcessToken::write_to` 2.0 ns for a 44-byte frame whose BITWISE CRC32
  seal costs ~52 ns: the measured expression was a PURE function of a
  loop-invariant input, so rustc 1.100 hoisted the whole frame out of the
  timed window -- and `black_box` on the OUTPUT is not a barrier. The
  2026-12-04 artifact shows the same defect in the other row
  (`ProcessToken::from_bytes` read 7.7 ns for a seal that costs ~52 ns).
  The harness now varies the task id per iteration; the three rows read
  53.0 ns, 52.4 ns and 52.6 ns -- one band, because all three pay the same
  seal -- and BENCHMARKS.md now carries those numbers.
  - The table carried the HOISTED numbers while BENCHMARKS.md's own
    Provenance carried the honest ones (56.8 ns and 57.3 ns, measured on
    2026-12-04): the document disagreed with itself, and no oracle could
    see it, because the artifact faithfully recorded a broken measurement.
    A gate that pins a number to an artifact only proves the ARTIFACT
    says it.
  - The gate was blind by construction too: `bench_gate` carries
    CEILINGS, and a hoisted reading is FASTER than the truth -- no
    ceiling can catch that. Three tripwires now close the class:
    `tests/bench_hygiene.rs::VARYING_INPUT` (source level: a bench that
    measures a pure function must vary its input), the bench_gate FLOORS
    (a CRC frame row below 30 ns means the work was hoisted; both flavors
    must carry the same keys and floors), and
    `tests/doc_sync.rs::test_the_crc_frame_rows_cannot_be_below_the_algorithm_floor`
    (doc level: a published frame row cannot read below the algorithm's
    floor -- the seal is a bitwise CRC-32 over 36 bytes at 8 iterations per
    byte).
  - Every published number was re-measured in one full 74-row run and the
    evidence artifact was refreshed; the deltas against the first
    2026-12-09 artifact are the HOST's, except for the three rows the
    harness fix repaired.
  - The SLOT TICKET has its own bench rows, and they are PUBLISHED:
    `slot ticket admit + commit`, `slot ticket admit + benign drop
    (client left)` and `admit_slot_async park/wake/admit` now sit in
    the matrix and in the spread table of BENCHMARKS.md. The ticket's
    success settle reads 54.3 ns and the DECLARED client-side exit
    53.5 ns -- both BELOW the guard's own admission -- while the
    parked hand-off reads 388.4 ns: the ticket's admit is cheap, the
    QUEUE is the guard's price. The three rows come from a LATER run
    of the same harness on the same host (the ticket tree), so the
    other 78 rows keep the numbers the released 0.10.0 tree measured:
    a published number does not move, and no delta is claimed between
    two different trees.
  - The ticket's rows are published in the SECOND framing too: the
    same-host comparison harness (`scripts/bench_compare/`) measures the
    ticket next to the primitives an application would otherwise reach
    for, and its two rows now sit in the COMPARISON table of
    BENCHMARKS.md. The admit reads 53.0 ns and the DECLARED client-side
    exit 52.6 ns -- both BELOW the guard's own admission (91.1 ns) --
    and the benign exit is NOT the more expensive one: it books no fault
    kind, no record and no streak. Those two rows come from a LATER run
    of the same harness, so the other rows keep the numbers they were
    published with, and the evidence artifact records the run-to-run
    drift a reader carries across the two runs: up to 7.0 % on the
    contended parking_lot mutex.

### Changed

- **THE LEAK DETECTOR REQUIRED A PERFECTLY SMOOTH LEAK.** The window only
  decided when every one of its samples beat the one before it: an EQUAL
  sample cleared the window, exactly like a fall did. RSS moves in allocator
  steps (2-4 MiB arenas), so a real slow leak -- 100, 102, 102, 104 MiB --
  read as `Sawtooth` forever and `is_leaking()` stayed false. The crate
  PUBLISHED the opposite rule in three places ("one sample below its
  predecessor clears the window"), so the code contradicted its own contract.
  The window now clears on a FALL, not on a plateau:
  - a plateau keeps the run: the verdict is decided by the net growth
    (`newest - oldest`) against the trip mark, and the trip mark IS the
    noise threshold -- below it nothing is a leak, at or above it the window
    is one;
  - a fall still clears the window, and a fall inside the caller's noise
    floor does not (`with_noise_kb`);
  - the growth never goes negative: a net fall inside the noise floor reads
    as zero.
  - The MEANING of two published variants changed with it: `Stable` is now
    "full, nothing fell, growth under the mark" (a flat working set is
    Stable, not a Sawtooth) and `Sawtooth` is now "full and something fell
    inside it". The variant SET did not change, and no field was added to an
    existing variant.
  - `LeakClassification`, `MemoryTrend` and `HandleWatch` shipped in
    `v0.10.0`, so this is a behaviour change to a released API: it lands in
    `0.11.0` and is announced here. The tripwire is
    `tests/memory_trend.rs` (the plateau, the fall, the flat window, the
    noise floor, the rate mark).
- **THE MONOLIT WAS A FILE, NOT A DESIGN.** `src/node.rs` had grown to
  10,753 lines: every type, every `impl` block and every free function of
  the bulkhead node in ONE file, so a one-line change to the admission
  pipeline produced a ten-thousand-line diff. The node is now a MODULE
  TREE -- `src/node.rs` keeps the TYPES (the public surface stays where
  it was) and ten submodules carry the implementations.
  - `src/node/admission.rs` (3,184) -- the admission pipeline: the
    canonical entries, the low-level wrappers and the PHASE A/B/C core.
  - `src/node/settle.rs` (1,167) -- the commit / abort / rollback paths.
  - `src/node/telemetry.rs` (909) -- supervision, reporting and stats.
  - `src/node/builder.rs` (805) -- the node builder and its presets.
  - `src/node/books.rs` (591), `src/node/recording.rs` (393),
    `src/node/ledger.rs` (331), `src/node/permits.rs` (324),
    `src/node/profile.rs` (251), `src/node/bodies.rs` (228) -- the
    counter books, the flight tape, the node ledger, the permits, the
    execution profile and the rollback bodies.
  - NOTHING moved in the PUBLIC API: the types keep their names, their
    paths and their docs, and no new item is exposed.
  - **THE SURFACE GATE READ THE FILE, NOT THE SURFACE.** `api_surface`
    diffed the crate's public items against the last release TAG by
    walking one file and slicing it by line numbers. The scanner is now
    ORDER-INDEPENDENT and layout-independent: an item is the block that
    starts at column 0 and ends at the line that closes it, the API path
    comes from the TYPE that declares it, and a private type is skipped.
    A file that moves is not a change of the surface -- and a changed
    RETURN TYPE is still a break (that class is the one
    `cargo-semver-checks` has no lint for).
  - **THE GATES THAT READ THE CODE READ THE TREE NOW.** Four of them
    (`lock_hierarchy`, `lock_free_settle`, `lock_free_admission`,
    `doc_sync`) parsed `src/node.rs` for the mutex discipline and the
    zero-panic rules. After the split they would have read a FRACTION of
    the code and passed on it -- a gate that cannot see is not a gate.
    They read the tree now, and the two compile-gate scripts walk
    `src/node/*.rs` as well.

- **THE TICKET PARKS (phase 2): the async entry waits instead of refusing.**
  `node.admit_slot_async()` (and `AsyncGate::admit_slot_async()`) now
  returns the named future `SlotPermitFuture`: when the bulkhead is full
  the ticket WAITS -- it parks its waker in the node queue (0 % CPU) and
  is woken when a slot comes home. The hand-off is a RESERVATION (the slot
  travels WITH the waiter), so a fresh arrival cannot barge in front of a
  queued ticket, and a cancelled ticket gives the permit back so the baton
  never stops. A full QUEUE refuses with `EnterError::QueueFull` (the
  ceiling is `queue_limit`; `0` disables the queue), an evicted waiter
  is woken with the honest verdict, and a ticket that outlived its lease
  is refused with `QueueTtlExpired`.
  The ticket carries NO rollback: the queue's hand-off is guard-shaped,
  but a hand-off only moves a SLOT -- the four exits stay the ticket's.
  Verification: `tests/slot_ticket_queue.rs` (9 tests), and
  `examples/26_http_perimeter_ticket.rs` runs the whole law live.

- **The lease permit is now `LeasePermit`; the name `SlotPermit` belongs
  to the new ticket.** The two contracts are different -- the lease permit
  carries a slot INTO a reaper delivery and books the delivery's outcome,
  the ticket owns a slot for the length of one request -- and one name
  cannot carry both. `LeaseDelivery::permit` changes its type
  accordingly (a DECLARED break, see the api-breaks block below).

- **`SnubberNodeBuilder::build()` now REFUSES a reaper mailbox that cannot
  hold every death notice the node can produce.** The panic names the
  numbers (`capacity 7, already promised 0, required 8`), so the fix is one
  number. This is a BEHAVIOUR change: a configuration that used to accept a
  guaranteed loss of compensations (at most `M - cap` per burst of `M`
  simultaneous deaths) is now refused at build time. No public signature
  changed -- the check lives in the builder and in the mailbox's internal
  reservation budget.

- The bench snapshot is refreshed: `2026-12-09_bench_snapshot_spread_rows.md`
  (the owner's LOCAL evidence folder) is now the artifact BENCHMARKS.md
  quotes (the `BENCH_ARTIFACT` constant in `tests/doc_sync.rs`), and every
  `~<number>` in BENCHMARKS.md comes from it again. The run measured the RELEASED tree -- the crate code did not change, so
  the deltas are the HOST's, not the crate's -- and one of them is the
  lesson of the batch: the cold verdict line (`diagnostic_line`, the FNV-1a
  hash a user pastes into a bug report) read 2.24 us in the December
  artifact and 325 ns now, with a byte-identical bench closure and a
  byte-identical crate function. Criterion's own baseline agrees (-85.5 %),
  so the December figure was NOT reproducible and is not claimed: a number
  nobody re-measured is a CLAIM, not a measurement. The December artifact
  stays committed as the record of that tree.

- The exporter label of the armed rate limiter changed from
  `node.enter_auto + commit (rate limiter ARMED)` to `rate limiter ARMED
  (node.enter_auto + commit)`. The row-pairing oracle binds a doc row to
  the FIRST artifact label that is a prefix of it, and the old spelling was
  a superstring of `node.enter_auto + commit` -- the armed row would have
  been checked against the UNARMED measurement.

### Removed

- `docs/RISK_AUDIT.md` and the whole `docs/evidence/` tree are no longer
  published. They leave the git index (`git rm -r --cached`), leave the
  crates.io package (`Cargo.toml`'s `exclude`), and are ignored on disk --
  the owner's working copy keeps them; a fresh checkout and a reader do
  not. The reason is the LINK: a published doc that cites a file the reader
  cannot fetch is a citation to nothing, and the figures those artifacts
  carry are already published as NUMBERS plus the COMMANDS that reproduce
  them.
  - The oracles that pin the published numbers to those artifacts now SKIP
    LOUDLY where the artifact is absent (`SKIP: ... is not published (the
    evidence is local-only)`) instead of failing or passing vacuously: a
    gate that cannot see its evidence must not pretend to have checked it.
    On the owner's tree, where the evidence lives, every one of them runs
    in full.
  - The POLICY gets its own gate that ALWAYS runs:
    `test_the_published_docs_link_no_unpublished_artifact` -- no published
    doc may link an unpublished artifact, the reader-facing docs may not
    NAME one either, `Cargo.toml` must exclude both paths, and the git
    tree must not track them. It is the check that fires hardest exactly
    where the artifact is missing: a fresh CI checkout. The CHANGELOG and
    the INVARIANTS catalogue are exempt from the NAME rule -- they are the
    history and the gate register, and they say so where they mention it.

- **The published guard footprint is now ONE number, and it is the measured
  one.** `TrackedGuard<fn()>` is 336 B
  (`tests/guard_sampler.rs::track_guard_stays_within_the_size_ceiling` measures
  it on every run). The User Guide's sampler section published 336 B while
  the API quick-reference row still carried the pre-0.9.0 footprint
  (304 → 320 B), so one published document told two stories about the same
  struct. The row now quotes the measured size, and
  `tests/guard_sampler.rs::the_documented_guard_size_matches_the_measured_size`
  pins the doc to the code.
- **The async footprint is now stated where the async paths live.** A guard
  held across an `.await` rides in the caller's future, so every concurrent
  task pays the guard's 336 B (a little over five 64-byte cache lines).
  The byte count of a future is compiler-dependent, so
  `tests/guard_sampler.rs::a_guard_held_across_an_await_rides_in_the_future`
  pins the RELATIONSHIP (a future holding a guard is never smaller than the
  guard) rather than a frozen number.
- **The published docs point at no evidence a reader cannot fetch.** The
  User Guide named an oracle that "rebuilds every one of them from the
  artifact" and a table cell "pinned by" a snapshot — both read as files in
  the published tree. The guide now names the RUN and the HARNESS and says
  where the evidence lives (local to the repository owner, and the oracle
  skips loudly where it is absent), pinned by
  `tests/doc_sync.rs::test_the_guide_points_at_no_unpublished_evidence`.
- The `spawn_guarded` example in the User Guide's worker-daemon section had
  two comment lines at column 0; the code block is indented again.
- **A lone carriage return in a published doc is now RED.** One stray CR
  makes git treat the file as binary, skip the EOL normalization, and land
  a 30-line edit as a 3600-line rewrite -- a full-file replacement that
  hides the real change. `tests/doc_sync.rs::test_the_published_docs_carry_no_lone_carriage_return`
  reads the five published docs as BYTES and names every offending offset.

### Changed

- **The User Guide and the benchmarks now read for an outside engineer.**
  The guide was written as an audit report rather than as an instruction:
  internal shorthand in the public prose (`(debt 2)`, `(F44)`, the
  "1 of 40000" trap), references to evidence files that are not published,
  and shouting capitals in every other sentence. `BENCHMARKS.md` carried the
  same war diary instead of a table. The evidence base, the run chronology
  and the reasoning about the traps that make a measurement lie now live in
  `PROVENANCE.md`; the guide keeps only symptom → code → contract.
  - The guide's voice is plain now: the shouted constants and the tracker
    shorthand are gone.
  - `PROVENANCE.md` is new and published: how a number is produced, what
    can make a measurement lie (a hoisted constant, an unbounded clock, a
    cold row), when each run happened, and what is not claimed.
  - `BENCHMARKS.md` is a table with a method and a host again. The published
    numbers did not move; the run-to-run drift is recorded as what it is.
  - The API & Cost Quick Reference is an index again — one line per
    operation, its cost and its chapter — instead of a second copy of the
    prose. The internal `PulseTick` alias is gone from it.
  - A "Vocabulary" section names the four admission verbs (`scoped*`,
    `arm_*`, `enter_*`, `admit_*`) and says which one to reach for, so the
    verb zoo has a map.

- **Three complete production templates, and the finished example.**
  - `examples/27_supervisor_worker.rs` runs a parent and its worker in one
    file: the drain parses the child's framed stdout and rescues the armed
    transaction the dead child left behind.
  - `templates/axum_gate/` is a minimal Axum handler on `AsyncGate`: 429
    with a `Retry-After` when the bulkhead is full, 503 when the breaker is
    open, 400 when the input is rejected.
  - `templates/tokio_lease/` is a `select!` over a live transaction, a lease
    channel and a resource channel in one program: the slot is held across
    the await, the death notice goes to the reaper, and the resource with an
    async teardown moves to the closer.
  - The library stays dependency-free: the two templates that need a
    runtime or a web framework are separate crates, like
    `scripts/bench_compare`.

- **`EnterError` is a `std::error::Error` now.** It carries a `Display` text
  per variant, so `?` works in a `Box<dyn Error>` and a handler can print
  the refusal it got.

### Fixed

- **THE LAST AUTOCLICKER: TWELVE lint suppressions, and ELEVEN of them
  were real.** The crate denies `unwrap`, `expect` and `panic!`
  crate-wide, so every production site that needed one carried an
  `#[allow]` -- a suppression the compiler cannot check. Twelve sites
  carried one, and ELEVEN of them hid something:
  - the settle arms took the guard out of an `Option` and unwrapped it,
    so a DOUBLE SETTLE panicked in the caller's hands; they now HANDLE
    the "already settled" case (an event, not a panic);
  - the admission paths built the same guard by hand and unwrapped a
    rollback slot that was never filled; the guard now takes its
    rollback body "as it is";
  - `Protected` kept its guard and its resource behind two `Option`s
    that the type system already proved; both are plain fields now, and
    the drop order (rollback, then the resource) is the FIELD order --
    the invariant is in the type, not in a runtime check that has to
    panic when it fails;
  - the perimeter ticket's arming was seven positional arguments wide, so
    a probe flag and a passthrough flag could be swapped by accident; it
    is one bundle now (`TicketArming`).
  - The TWELFTH was `AsyncResource::into_inner`, and it could not be
    cut without changing the public shape. The resource lives in an
    `Option<T>` because the hand-off on `Drop` has to MOVE it out, and
    a move out of a type that has a `Drop` impl is only possible
    through an `Option`; a method that returns `T` therefore has to
    unwrap, and the crate denies unwrapping. So the crate stopped
    pretending and the method returns an `Option<T>` -- see the
    breaking change below.

- **THE COUNT GATE COUNTED A CAPTURED RUN, AND A CAPTURED RUN REPEATS
  ITSELF.** `scripts/check_test_count.{sh,ps1}` parsed the `test result:`
  lines of a captured `cargo test` run -- but a captured run can print a
  suite's tests more than once: `tests/rotation.rs` printed its 13 tests
  THREE times in one run, so the parsed sum read 965 tests where the suite
  had 953. The gate now counts the REGISTERED tests through
  `cargo test -- --list` (the ignored lanes through the same list with
  `--ignored`), so the number is enumerated once instead of summed out of a
  log. The floor moved 700 -> 900: the crate carries 963 registered tests
  (93 unit + 819 integration in 106 files + 51 doc-tests), 956 of them green
  and 7 ignored, so a `cfg` slip that drops more than 56 green tests fails here.

- **AND THE PUBLISHED NUMBER COUNTED THE DOC-TESTS TWICE.** The documented
  figure was the `--list` total PLUS the doc-test total -- but
  `cargo test -- --list` already lists the doc-tests, under their own
  `Doc-tests` header. The suite has 963 registered tests, 956 green and 7
  ignored; the count below now says so. The 0.10.0 section keeps the figure
  it published (849), which carries the same double-count (801 real + 48
  doc-tests): it is the record of that release, and the method that produced
  it is fixed here.

- **THE SENTINEL DOCSTRINGS SAID WHAT THE CODE DOES NOT DO.** `NoWitness`
  promised it "reports `Alive` forever instead of inventing a `Dead`
  verdict" -- but with `idle_grace_ms > 0` and a late token,
  `classify_liveness` returns `Silent`, not `Alive` (the law is pinned by
  `tests/sentinel.rs::cannot_observe_never_mints_dead`). The docstring says
  what the code does: without an OS adapter, liveness checks never invent a
  `Dead` verdict, and silence still yields `Silent` when the grace is
  armed. `SentinelConfig` justified its privacy ("the field is private so a
  later knob is not a breaking change") -- the type says what it is. And
  `SentinelConfig::new` pointed at `stall_ceiling_ms = 0`, a name from
  `src/clock.rs`: a core module must not be tied to another module's
  internal knob.

- **THE RANK MODULE SAID FOUR WORDS WHERE IT IS TWO.** `RankedEntry`'s
  docstring called it "four words wide" (32 B); the struct is a `u8` and a
  reference -- 16 B, two words on a 64-bit target -- and `Option<RankedEntry>`
  is 16 B too, because the reference's null niche carries the tag. The size
  now lives in a compile-time assertion (MEASURED: the build goes RED with
  "RankedEntry is two words wide" the moment the expectation is wrong), so
  the prose cannot rot: the docstring keeps the law (`Copy`, so iteration
  borrows) and the build keeps the measurement. Two `#[cfg(feature =
  "std")]` attributes on the module's imports are gone -- the module is
  `std`-only in `lib.rs`, and `core::fmt` exists in `no_std` anyway -- and
  the test module's `#[allow]` now names only the lint it suppresses
  (`clippy::unwrap_used`; the tests call `unwrap()` and nothing else).

- **`snapshot_v1()` IS RENAMED, AND THE BREAK IS DECLARED.** The type is
  `Snapshot` again (the `SnapshotV1` rename is declared in this section), but
  four public methods still carried the old token -- the last of them. They do
  not any more: `SnubberNode::snapshot_v1` is now `snapshot()`,
  `SnubberNode::snapshot_v1_in` is now `snapshot_in(generation)`, and the two
  forwarders on `RankedNode` and `RankedEntry` are `snapshot()` too. A rename
  of a public method is a BREAK, so this section's api-breaks block names the
  four old methods -- the surface gate compares the working tree against the
  last release tag, and an undeclared rename is RED. The bench LABELS travel
  with the rename: the published rows in BENCHMARKS.md now name the method
  that exists. The criterion KEYS do not move -- a key is the measurement
  identity, and the saved estimates under `target/criterion/` still carry
  them, exactly like the erased API's `contended_erased_holding_threads_6`
  key carries a name that is gone.

### Fixed

- **THE DOCS PUBLISHED ROW COUNTS THAT NOBODY COUNTED.** `BENCHMARKS.md`
  said "The tables hold 82 rows EACH -- the mean and the spread"; the
  matrix holds 86 rows and the spread table 30, and the two tables were
  NEVER the same size -- the spread table publishes the rows whose tail
  matters. The claim was born wrong: the commit that added the spread
  table wrote "74 rows in EACH" over an 81-row matrix and a 22-row spread.
  `PROVENANCE.md` called the exporters' label map "81-entry" over an
  83-entry map, and this file repeated "82 rows". The numbers are the
  counted ones now, and `doc_sync` counts both tables and both maps: a
  row added without the prose following is RED.
- **THE USER GUIDE QUOTED MEASURED FIGURES WHILE THE BENCH FILE SAID IT
  QUOTED NONE.** The guide published the CRC32 split ("~97 % of the
  encode cost", "two nanoseconds per byte") and two more spelled-out
  costs; the oracle beside it could only see a TILDE latency, so a
  percentage, a cost in words and a bare "5 µs" all walked through it.
  The guide links to BENCHMARKS.md instead, and the oracle now sees the
  three shapes it could not.
- **THE SPREAD INTRO SAID "96 ns AND 96 ns".** Two identical numbers,
  born with the spread table and never fixed -- the oracle read only the
  prose UNDER the table. The intro quotes the fast path's median and its
  p99 (91.3 ns against 102.0 ns) and the contended row's p99 (185.0 ns),
  and the intro is read by the same oracle as the table.
- **THE BARE-METAL PROMISE WAS WIDER THAN THE BUILD.** The README promised
  "core-only bare metal" and the guide named only the ISR bridge as the
  CAS-bound part. MEASURED: `cargo check --no-default-features --target
  thumbv6m-none-eabi` fails with three E0599 -- `src/clock.rs` (the
  pulse's `fetch_add`) and `src/isr.rs` (`fetch_or`, `swap`) -- so
  the WHOLE crate needs a 32-bit CAS, not just the bridge. The crate now
  says so at build time (`compile_error!`), and both docs name the
  target that cannot build and the shim that makes it build.
- **THE ARMED TABLE'S CEILING HAD NO CONSEQUENCE IN THE DOCS.** The 65th
  concurrent un-settled transaction on ONE pipe is REFUSED, counted
  (`arm_overflow()`) and LOSES its rescue -- the code said it, the guide
  and the invariants did not. Both say it now, and a tripwire keeps them
  saying it.

- **THE POLICY MODULE SPOKE AT LENGTH WHERE A CONTRACT BELONGS.** The
  rustdoc for `RateLimited`, `RollbackStall`, `PreemptPolicy`, `AimdLimit`
  and `jitter_ms` read like a User Guide section -- capitals, essays, and a
  doc-comment that listed all fourteen `FaultKind` variants in prose while
  the match sat right below it. The WHY stayed where it belongs: the ICF note
  on `FaultAction::Custom`, the SplitMix64 finalizer and its "no entropy
  source" caveat, the `std::thread::sleep` / Tokio warning on `BlockCaller`,
  why a returned `RollbackStall` is not catastrophic, and the AIMD clamp
  and the one-outcome-per-window rule. The named blocks lost 38 % of their
  lines; the module's comment lines went 196 -> 172.
- **THE JITTER BAND BROKE ITSELF ABOVE 100 %.** `jitter_ms(base_ms,
  spread_percent, salt)` computed the spread as `base_ms·p/100` and then
  subtracted it from the base, so a spread over 100 % made the band go
  NEGATIVE and `base_ms - spread` panicked with "attempt to subtract with
  overflow" in a debug build (a wrapped number in a release one). A spread
  over 100 % is FULL JITTER now, `[0, 2·base]`, and the band never goes
  negative. MEASURED: `jitter_ms(1_000, 200, 7)` panicked before the fix; it
  now returns a value inside `[0, 2_000]` and equals
  `jitter_ms(1_000, 100, 7)` -- the same salt, the same value.
- **THE LENGTH BYTE WAS A COUNTER, NOT THE SPEC'S BYTE.** The
  finalization mixes the message length into the last block as ONE BYTE
  -- the length modulo 256, the SipHash rule. The crate kept the length
  in a `usize` and saturated it: on a 32-bit target a stream past 4 GiB
  froze the counter at `u32::MAX`, and the FROZEN byte was mixed in
  instead of the length modulo 256. The counter is a `u8` now -- a byte
  cannot freeze at 4 GiB -- and `SipHasher` shrinks 56 -> 48 bytes.
  MEASURED by mutation: with the counter back in a `usize` the tripwire
  is RED ("256 bytes is a full turn: zero, left: 256, right: 0"), and
  the agreement with the spec still holds for every length up to 600 --
  the shift `<< 56` did the modulo BY ACCIDENT, so the old code was not
  wrong on a 64-bit target. The law is now STRUCTURAL, not accidental.
- **THE HASHER'S DEBUG DUMP PRINTED THE KEY.** `SipHasher` derived
  `Debug`, and its state words are the key XORed with a CONSTANT: a
  debug dump of a hasher handed the key to whoever read it. The `Debug`
  impl prints no state now, and the key's own `Debug` keeps printing only
  a fingerprint.
- **THE KEY'S COMPARISON RETURNED ON THE FIRST DIFFERENCE.** The derived
  `PartialEq` compares the array byte by byte and stops at the first
  mismatch, so it leaked how many leading bytes matched -- the law
  `ct_eq` obeys for the tag. The comparison is manual now and walks
  every byte behind an optimizer barrier.
- **THE TAG COMPARISON HAD NO OPTIMIZER BARRIER.** `ct_eq` walked all
  eight bytes, but nothing stopped the optimizer from rewriting the walk
  into an early exit -- and a comparison that may exit early is not
  constant time. `core::hint::black_box` closes the door.
- **THE DEBUG TEST CHECKED A TWO-CHARACTER FRAGMENT.** The tripwire
  asserted that the dump does not contain "ab" -- but the fingerprint is
  EIGHT hex digits of a hash, and a fragment of it can be anything: the
  test passed or failed on the fingerprint's CONTENT, not on the law. It
  checks the WHOLE key in hex now (in the unit test and in
  `tests/wire_auth.rs`).
- **THE CORE-ONLY CLAIM WAS NOT PROVABLE.** The auth unit tests were
  written to build without std and without alloc (the `FixedBuf` sink),
  but two of them reached for `std::slice::from_ref` and `str::repeat` --
  and the crate's test harness links std under `cfg(test)`, so nothing
  noticed. The tests are core-only now, and a source tripwire
  (`tests/auth_hardening.rs`) keeps them there: the class the bare-metal
  lane cannot SEE is the class a source gate has to read.

### Breaking changes

- `AsyncResource::into_inner` returns `Option<T>` instead of `T`.
  The empty arm is unreachable by construction (`new` fills the slot,
  and only `into_inner` and `Drop` take it -- both consume `self`),
  but the crate does not hand out a value it cannot prove. The
  migration is mechanical: `let x = armed.into_inner();` becomes
  `let Some(x) = armed.into_inner() else { ... };`, and the empty arm
  is a branch the caller writes once, in the code that decides what an
  empty slot means.

- The cold snapshot type is RENAMED: `SnapshotV1` is now `Snapshot`. The `V1`
  was the type's first name, not the frame's version -- the frame has been at
  version 8 for several releases, and a type called `V1` standing next to
  `SNAPSHOT_VERSION = 8` sent readers looking for a frame that does not
  exist. The migration is mechanical (a rename at the use site); the layout,
  the fields and the methods are unchanged.

- The lease permit was RENAMED: `SlotPermit` is now `LeasePermit`, and
  `LeaseDelivery::permit` is an `Option<LeasePermit>`. The migration is
  mechanical (a rename at the use site). The name `SlotPermit` now belongs
  to the NEW perimeter ticket -- a different contract with different exits.

- **`AuthKey` NO LONGER IMPLEMENTS `Hash`.** The derived `Hash` handed
  the raw secret bytes to whatever `Hasher` the map carries: a key in a
  `HashMap` is one leak away from the log. Use the key's `fingerprint()`
  as the map key -- two keys with the same fingerprint are the same key.
  `PartialEq` stays (and is now constant time), so `assert_eq!` and the
  `Option<AuthKey>` comparisons keep working.

### Changed

- **`SafeLockExt` MOVED to the node module, and every path still
  resolves.** The trait is an adapter over
  `SnubberNode::lock_poison_tolerant`, so it now lives with the node
  (`snubber::node::SafeLockExt`) instead of inside the core-only
  `protect` module -- the core module keeps no `std` item of its own.
  `snubber::SafeLockExt` and `snubber::protect::SafeLockExt` both still
  resolve (the old path is a re-export), so no caller changes; the
  declaration below names the trait because the surface gate measures the
  module that DECLARES an item, and the declaration moved.

- **`check_idempotent` NOW CHECKS.** The helper took a body, ran it
  twice and returned a CONSTANT `true` — a "check" that could not fail, so
  a caller who trusted the verdict got a false green. It takes the witness
  now: the body runs twice, the witness reads the state after each run, and
  the verdict is whether the two reads MATCH. A body that moves the state —
  the double spend — is now detected. The migration is one argument:
  `check_idempotent(body)` -> `check_idempotent(body, witness)`.

- **`Protected`'s DOCSTRING NOW STATES THE PROMISE, AND THE ORDER RULE
  MOVED INSIDE.** The public doc described the DECLARATION order of the
  two fields ("the guard is declared FIRST") — a fact a caller cannot
  see, since both fields are private. It states the guarantee the caller
  can rely on now: the rollback runs BEFORE the resource is released, so
  the resource's own teardown sees the state the rollback left behind.
  The declaration order itself is a one-line internal note above the
  `guard` field that points at the tripwire test, which pins it: swap
  the two fields (a field sort for alignment would do it) and
  `tests/guard.rs` goes RED — the rollback would see a dead resource.

- **`watchdog`'s DOCSTRINGS NOW STATE WHAT THE CODE DOES.** Two of them
  were wrong. `RollbackStall`'s `epoch`/`task_id` were documented as
  "the oldest live rollback body" — but `poll_rollback_all` names EVERY
  overdue body, not only the oldest. And `poll_rollback_all` claimed it
  allocates "only when a body is over the threshold" — while
  `node.rollback_bodies()` allocates a `Vec` whenever ANY body is
  active, even if none is over the threshold. The module is also a third
  of its former size (166 -> 102 lines; the same laws, each stated once).

- **THE STALL OBSERVER NO LONGER WALKS THE REGISTRY ON AN UNARMED NODE.**
  `poll_rollback_all` asked `node.rollback_bodies()` on every call, and
  that call allocates a `Vec` whenever ANY rollback body is active. But a
  node built WITHOUT `rollback_budget_ms` carries no clock stamp, so
  every body's `elapsed_ms` is `0` and none can ever be over the
  threshold -- the list was empty by construction, and the observer
  allocated a `Vec` to prove it. It now returns empty up front when the
  node's clock is unarmed, exactly like `poll_rollback` does. The
  RESULT is unchanged (the list was empty either way); the walk and the
  allocation are gone. Pinned by `tests/rollback_observer.rs`, which
  counts allocations: MEASURED, with the guard removed the observer
  allocates twice on an unarmed node (`left: 2, right: 0`).

- **`contract.rs` NO LONGER CARRIES A SECOND COPY OF THE ROLLBACK
  CONTRACT — AND THE COPY WAS WRONG.** The module header restated the
  four MUSTs above a twelve-line helper, and three of the claims were
  false: a re-entrant `enter` from a rollback was called a "deadlock
  hazard" (it is governed by `RollbackReentrancy::{Allow, Refuse}` and
  does not deadlock); the `SeqCst` fence was called "free on x86/x64"
  (it is an `mfence` — tens of cycles); and the header said the
  watchdog "will still fire your rollback twice", contradicting the
  Single-Shot Rollback Guarantee it cites in the same breath. The module
  now points at `docs/INVARIANTS.md`, where the invariants live, and
  says only what the helper does.

- **THE COLD FRAME COULD NAME A DEAD TAPE CELL.** `FlightTape::from_raw`
  bounded `next` and `len` SEPARATELY, so a frame whose cursor
  disagreed with its length produced a tape that disagreed with ITSELF:
  `iter()` and `oldest()` read the live region `0..len`, while
  `newest()` and `last_with_code()` walked from the cursor into cells
  the tape never owned. The ring invariant is restored at the boundary -- a
  tape that is not full holds its cells at `0..len`, so `next` MUST be
  `len` -- and a decoded frame now names only live cells. Pinned by a
  test that feeds `from_raw` a crooked cursor. The law is published as
  invariant 46 (`docs/INVARIANTS.md`).

- **THE ISR RING NEEDS NO CAS, AND `pending()` NO LONGER UNDERFLOWS.**
  The `shed` counter was incremented through a `compare_exchange_weak`
  loop that defended against TWO producers -- which the SPSC contract
  forbids anyway: the producer owns `head` and `shed` alone, so a plain
  saturating load-then-store is enough and the ring needs no CAS at all.
  `pending()` read `head` BEFORE `tail`, so a monitor thread could see
  a head the consumer had already passed: the modular difference
  underflowed and `.min(16)` reported a FULL ring on an empty one. It
  now reads the tail first and the foreign index with `Acquire`. The
  opcode `0` reserve is documented where a user packs the opcode, and
  the guide's "M0-safe" claim is scoped to what is really M0-safe: the
  trip latch's `fetch_or`/`swap` need a CAS, so the bridge needs
  `thumbv7em` (Cortex-M4/M7) or a `portable-atomic` shim.

- **THE SOURCE GATE READ PROSE, AND THE PROSE WAS ONE EDIT AWAY FROM
  WINNING.** The tripwire that keeps the ISR ring CAS-free scanned the
  RAW source for the string `compare_exchange`, so a COMMENT that named
  the call would have raised it -- and the module's own comment explains
  WHY there is no CAS ("A CAS loop defended against two producers"), so
  the next wording change to that sentence could have turned the gate
  RED for a punctuation edit. The gate reads CODE now: comments and
  string literals are stripped before the scan, and it looks for the
  CALL spellings -- `compare_exchange` (which covers
  `compare_exchange_weak`) and `fetch_update` -- never for the word
  "CAS". The `pending()` order check reads the stripped source too, so
  a comment cannot fake the read order either. Both directions are
  pinned: a comment that names `compare_exchange` leaves the gate GREEN,
  and a real call turns it RED and names the spelling it found.

- **A STALE "one atomic op".** The `shed` saturation test's doc comment
  still described the increment as ONE atomic operation; it has been a
  load and a store since the CAS loop came out. It states the law now:
  the counter never wraps.

<!-- api-breaks
SafeLockExt
check_idempotent
SnapshotV1
SlotPermit
LeasePermit
LeaseDelivery::permit
AsyncResource::into_inner
SnubberNode::snapshot_v1
SnubberNode::snapshot_v1_in
RankedNode::snapshot_v1
RankedEntry::snapshot_v1
AuthKey
-->

### Test count

The suite is now **956 passed / 0 failed / 7 ignored** (93 unit + 819
integration in 106 files + 51 doc-tests).

## 0.10.0 — 2026-12-09

The release path now exists in TWO flavors, and the two are held together by
one machine-checkable fingerprint.

`scripts/release.sh` and `scripts/release.ps1` run the same battery (fmt,
clippy, `cargo doc -D warnings`, the full suite + the count gate, the
architectural compile gates + the gate verdict, the three ignored release
lanes, the release identity gate, `cargo publish --dry-run`) and publish the
SAME line:

    PARITY: steps=fmt,clippy,doc,suite,count,gates,lanes,identity,dryrun lanes=3

CI compares the two fingerprints, and `tests/doc_sync.rs` compares the two
SOURCES — so a step added to one flavor only turns the lane red BEFORE the
release, not after it. The release-path scripts that had no PowerShell twin
now have one: `check_release_tag.ps1`, `check_test_count.ps1`,
`release_gate_verdict.ps1`, `bench_gate.ps1` and `release.ps1`.

The Windows host that cut 0.9.0 has no WSL, so the release battery ran there
in a hand-ported PowerShell copy. That copy earned its keep immediately: it
found two defects the POSIX flavor never had — a UTF-16 log from a
PowerShell redirect (the gate verdict read it as an empty file) and a
case-insensitive `FAIL` scan that read the semver summary (`2 major and 0
minor checks failed`) as a gate failure. Both are fixed in the twins.

### Added

- `scripts/release.ps1` — the Windows release battery, with the same
  fingerprint as the POSIX flavor.
- `scripts/check_release_tag.ps1`, `scripts/check_test_count.ps1`,
  `release_gate_verdict.ps1`, `scripts/bench_gate.ps1` — the PowerShell
  twins of the four release-path gates.
- `scripts/README.md` — what each script gates, which twin it has, and the
  one fingerprint the two flavors must agree on.
- CI: a `Release Path Gate (PowerShell 5.1 flavor)` step (the identity gate,
  the count gate and the gate verdict, on Windows) and a
  `Release Path Flavor Parity (.sh vs .ps1)` step (the two fingerprints
  compared).
- `tests/doc_sync.rs::test_the_release_path_has_two_flavors_that_agree` —
  the twin pairs exist, the two fingerprints are identical, the two
  suite-count floors are identical, and CI runs the parity lane.

### Examples

- `examples/22_lease_reaper.rs` — the lease law on ONE node: one owner per
  failure (the honest `Err` compensates in place, a dead stack flies ONE
  event), the slot held until the reaper acknowledges, and the UNCOMPENSATED
  verdict for a delivery nobody proved.
- `examples/23_async_resource.rs` — the resource half: the hand-off at the
  dead stack, the async teardown in place, the acknowledgement, and the
  node-bound columns (`pending_teardowns()` / `unfinished_teardowns()` /
  `is_quiescent()`).
- `examples/24_diagnostics_triage.rs` — the node-level gate: a planned abort
  whose delivery nobody acknowledged reads `verdict=CRIT` with an ALL-ZERO
  faults line, plus the multi-node set, the ordered teardown and the flight
  recorder.
- `examples/_shared/executor.rs` — a tiny std-only `block_on` (no Tokio, no
  dependency): the crate ships no executor, so an example that awaits a crate
  future brings its own.

### Tests (the misuse family)

Five new suites that assert the WRONG USE, not only the right one — the
carelessness a caller makes ONCE, and the reaction that follows it:

- `tests/misuse_admission_map.rs` (7) — the refusal MAP: a rate limit is not
  a bulkhead full (own column, no mirroring), a replayed packet is IGNORED
  (not retried, `retry_after_ms == 0`), an oversized payload never reaches
  the hardware (no slot burned), a dead backend fails FAST (never sleeps),
  every refusal maps to exactly one reaction, and the books conserve
  (`admission_total == total_started + shed_total`).
- `tests/misuse_guard_lifecycle.rs` (8) — the guard settles EXACTLY ONCE: a
  FORGOTTEN guard still holds its slot (a visible stuck state, never a silent
  free slot), a commit runs no rollback, an implicit drop runs it once, a
  timeout settles it once (and is not counted as a drop), the flight recorder
  keeps the newest events and survives a zero size, the UNDERSCORE
  (`let _ =`) drops the guard at the end of the statement -- the rollback
  runs before the work starts -- and every started transaction is accounted
  for exactly once.
- `tests/misuse_scope_traps.rs` (6) — WHO DOES THE WORK TAKES THE SLOT: the
  `scoped` + `thread::spawn` trap is MEASURED (the bulkhead says one free slot
  while the worker still runs), and the three honest shapes are pinned (the
  probe releases its slot at admission, the holding entry books it until the
  settle, `spawn_guarded` holds it for the whole worker).
- `tests/misuse_breaker_off.rs` (4) — the breaker OFF trap: `0` means OFF
  only when EVERY trigger is off. A fully disabled breaker never trips (the
  policy trip honors the switch) and still books its faults; a disabled
  STREAK with an armed WINDOW still isolates the node on the first panic —
  the "1 of 40000" trap, pinned.
- `tests/misuse_rollback_contract.rs` (3) — the rollback contract's first MUST
  (`check_idempotent` was shipped but never used): an idempotent body leaves
  the same state twice, a non-idempotent one applies twice — the shape of
  the double spend.

### Added

- `tests/misuse_node_handle.rs` (3) — a node HANDLE is not a node:
  `SnubberNode::clone()` shares the bulkhead, the breaker and the books; a
  second perimeter comes from a second `build()`. The handle also keeps the
  node alive after the original is dropped.
- `tests/misuse_dead_child.rs` (2) — a dead child is a normal event: the
  68 B digest write into a closed pipe is an ERROR, and the supervisor
  absorbs it on purpose. `expect()` there would panic the parent over a
  child that died on purpose -- and lose the rescue.
- `tests/doc_sync.rs::test_the_crate_never_reads_the_wall_clock` — every
  deadline, lease and pulse is measured on a MONOTONIC clock. A single
  `SystemTime::now()` in a hot path would be invisible in every runtime
  test, so the ban is pinned at the source level.
- `tests/doc_sync.rs::test_the_guard_must_use_names_the_let_underscore_footgun`
  — the guard's `#[must_use]` message must NAME the `let _ =` shape: the
  underscore drops the guard at the end of the statement, the rollback runs
  right there, and the lint that sees it (`let_underscore_drop`) is
  allow-by-default.
- `LeaseSend` and `ResourceSend` are now `#[must_use]`: a dropped "Full" is a
  lost compensation / a lost teardown, and the compiler is the only guard
  that never sleeps. The attribute found a REAL dropped verdict in the
  existing `tests/lease_receiver.rs` on the day it landed.
- `tests/doc_sync.rs::test_the_verdict_types_stay_must_use` — the verdict
  types (`EnterError`, `SnubberError`, `Refusal`, `TimeoutCheck`, `LeaseSend`,
  `ResourceSend`, `ErasedGuard`) must keep their `#[must_use]`: remove one and
  the whole class of silent mistakes comes back.

### Fixed

- `scripts/check_test_count.sh` floor 450 -> 700 (it still tracked a suite
  from the 0.6.12 audit); the PowerShell twin carried 700 already, so the
  two flavors disagreed about what counts as a broken parse.
- `scripts/check_release_tag.sh` exit code for `no tag reachable in CI` 1 ->
  2, matching the PowerShell twin (2 = gate misconfiguration, not drift).
- The CI release-path step passed a hard-coded `0` as the compile-gate exit
  code to the verdict script, so a reduced-coverage run (a SKIP) read as a
  pass — exactly what the verdict script exists to catch. It now reads the
  REAL exit code of the PowerShell gate run.
- `scripts/release.ps1` step counter said 4 for the fast mode (the mode runs
  5 steps) and ignored `TEST_JOBS`, so the small-RAM box could not cap the
  cargo parallelism on Windows.

### Documentation

- `docs/USER_GUIDE.md` — the lease law (§7, §7b, §7e) and the triage card
  (Layer 5) now name their runnable examples, so every contract in the
  guide has a program that proves it.
- `README.md` — the example table carries the three new rows.

### Risk audit: the User Guide, read against the source

The whole `docs/USER_GUIDE.md` (3 139 lines) was read and checked against
`src/` in five classes: crashes, careless use, the adversary (app side and
local side), undefined behaviour, and the diagnostic blind spots. The full
findings live in `docs/RISK_AUDIT.md`; this is what the batch changed.

#### Fixed

- **`task_ttl` said the OPPOSITE of the code.** The builder's rustdoc
  claimed the lease restarts on every re-park ("bounds ONE queue wait").
  The code stamps the origin at the FIRST park and NEVER re-stamps it (a
  re-stamp would let a spinning executor starve the check), so the lease
  bounds the TOTAL queue residence. The guide already said the truth; the
  API doc was the odd one out. A developer who trusts the rustdoc expects
  a per-wait budget and gets a total one -- and the refusal is
  `Refusal::Ignore`: the request is DISCARDED, not retried.
- **The snapshot triage card lied by omission.** The 512 B frame cannot
  carry the node's live columns (an unacknowledged compensation, an
  unfinished teardown), so `write_triage` read `OK` on a node whose
  compensation broke. The card now PRINTS that it never looked:
  `live     unavailable (snapshot-only card -- use write_triage_node)`.

#### Named (a limit that cannot be closed in-crate)

- **The keyed wire gives AUTHENTICITY, not FRESHNESS.** The tag covers the
  body and carries no nonce and no sequence, so a CAPTURED frame verifies
  again when it is replayed -- and the drain re-arms it. The guide's
  threat table did not name it, so a reader concluded the keyed wire
  closed the forgery hole completely. The crate cannot add freshness
  without a nonce the 44/48 B wire does not carry, so the limit is
  NAMED: the threat table, the `to_bytes_authenticated` rustdoc and the
  guide now say it, and the mitigation is the app's (private pipe,
  monotonic task ids per lineage). The re-arm is VISIBLE as well now --
  `ReplayPolicy` and `RescuedToken::replayed` make the FACT visible to
  the app (see the replay section below): the crate states it, the app
  judges it.
- **The queue TTL expiry is booked as a CATASTROPHIC kind.** It is
  recorded as `FaultKind::Timeout`, so it lands in the catastrophic
  contour (the card reads `CRIT`, the CI gate reads a `Catastrophic`
  anomaly) and it inflates `watchdog_timeouts_total` with a queue event.
  The SAFETY property holds and is now pinned: a refusal is not a settled
  failure, so an expired wait never feeds the failure streak and never
  trips the breaker. The guide's contour table now classifies the expiry
  and states the rule: a SETTLED failure feeds the streak, a REFUSAL never
  does.

### Tests (the audit batch)

- `tests/misuse_slow_queue.rs` (2) — a slow queue SHEDS the caller and
  never isolates the node: four expired waits leave the breaker CLOSED
  (the default `trip_after_failures` is 3, so a fed streak would have
  tripped it), and the refusal classifies as `Refusal::Ignore` -- the
  request is discarded, not retried. The recipe keeps ONE holder and
  COMMITS it: a dropped holder books an implicit drop and would feed the
  streak by itself.
- `tests/misuse_diagnostics_blindspot.rs` (4) — the snapshot blind spot,
  pinned from BOTH sides: the snapshot card reads `OK` and SAYS it never
  looked at the live columns, the pulse console reads `CRITICAL: 0
  breaches`, and the node-level card reads `CRIT` / `uncompensated=1`.
  The CI gate's input (`find_anomalies_for_node`) carries the
  `Uncompensated` verdict.
- `tests/doc_sync.rs` — three new tripwires: the `task_ttl` scope is
  stated the same way in the API doc and in the guide; the threat model
  names the replay limit; the contours classify the queue TTL expiry.

### Documentation

- `docs/RISK_AUDIT.md` — the audit itself: five classes, every finding with
  its evidence and its verdict (COVERED / DOCUMENTED / FIXED / NAMED).
- `docs/USER_GUIDE.md` — the contour table names the queue TTL expiry and
  the streak rule, the `task_ttl` bullet says what the expiry books, the
  Layer 4 threat table names the replay limit, and the triage card example
  carries the `live` line.

### Replay: the wire cannot PREVENT it, the crate can STATE it

The keyed wire carries no nonce and no sequence, so a CAPTURED frame
verifies again when it is re-sent -- and the drain re-armed it, silently.
The crate cannot add freshness without a field the 44/48 B frame does not
carry, so the REPLAY became a FACT the app can see and judge.

- `ReplayPolicy` -- what a drain does with an arm that names an ALREADY
  SETTLED task id: `Arm` (the default) keeps the rescue and MARKS it,
  `Refuse` schedules NO rescue for it (opt-in: it ASSERTS that the app's
  task ids are not reused inside the last `SETTLED_RING_MAX` settlements of
  that drain -- the window, not the lineage, is the scope).
- `RescuedToken` -- the rescued token plus the mark `replayed`. The token
  itself stays 40 B (the wire contract pins it), so the mark rides in the
  WRAPPER; its `Deref` keeps the old field access (`token.task`) working.
- `PipeDrain::replayed_arms()` / `take_replayed_tokens()` /
  `set_replay_policy()`, and the same three on `PoolLane`.
- `SETTLED_RING_MAX` (64) -- the bounded ring of settled task ids ONE
  drain remembers. Bounded on purpose: the crate proves a fact it can
  prove, and a drain that remembered everything would grow without limit.

The crate states the FACT and never the MEANING: an app that REUSES task
ids (a fixed id in a loop) sees a legitimate re-arm flagged, so the
STRICT reaction is opt-in. The default keeps the rescue and marks it -- a
lost rescue is worse than a duplicate compensation, and the compensation
is idempotent by contract.

### Tests (the replay family)

- `tests/misuse_replay.rs` (7) -- the fact is counted and marked; the
  strict policy refuses WITHOUT losing the fact; a reused task id keeps
  its rescue by default; a commit for an UNKNOWN task does not poison the
  ring; the window is bounded; a CAPTURED authenticated frame re-arms the
  transaction; the pool lane forwards the fact and the policy.

### Breaking changes

The rescue now carries what the drain KNOWS, so the rescue paths hand back
a `RescuedToken` instead of a bare `ProcessToken`. The field access
(`token.task`, `token.opcode`) still works through `Deref`, so the migration
is mechanical:

- `TokenRollback` is now `fn(RescuedToken)` instead of
  `fn(u32, [u8; TOKEN_PAYLOAD_LEN])`.
- `PipeDrain::take_armed` and `PipeDrain::take_armed_all` hand back a
  `RescuedToken`.
- `await_post_mortem` and `await_post_mortem_all` hand back a
  `RescuedToken`.
- `PoolReap::token` is a `RescuedToken`, and
  `PoolLane::take_rescued_tokens` hands back a `Vec<RescuedToken>`.
- The `on_dead_token` callback of `Supervisor::run_supervised_guard` (and
  its lease/argv/memory siblings, and the SATELLITE twin
  `Supervisor::run_satellite_guard`) takes a `RescuedToken`.

The release gate cannot see these breaks by itself: `cargo-semver-checks`
has NO lint for an inherent method's return type and none for a type alias,
so a diff that changes ONLY those passes its 202 checks. They are declared
BY HAND in the `<!-- api-breaks -->` block above, and the prose names every
one of them -- a break the machine cannot see is a break a human must
publish.

<!-- api-breaks
TokenRollback
PipeDrain::take_armed
PipeDrain::take_armed_all
await_post_mortem
await_post_mortem_all
PoolReap::token
PoolLane::take_rescued_tokens
Supervisor::run_supervised_guard
Supervisor::run_satellite_guard
-->

### Fixed: the release lanes never ran on Windows

The PowerShell release driver named its lane-argument parameter `$args` -- the AUTOMATIC variable of a PowerShell function. The splat expanded to nothing, so `cargo test --release` ran with NO target filter: the lane log said "executed 874 tests" because the WHOLE suite ran, and the three ignored stress lanes (pool storms, termination storm, rollback canary) never ran at all. The gate was green because the suite was green -- a green gate that gates nothing.

- `scripts/release.ps1` -- the parameter is `$laneArgs` now, and every lane must NAME the target it ran (`never ran` -> the release stops).
- `scripts/release.sh` -- the POSIX twin carries the same rule (`require_lane_targets`).
- `tests/doc_sync.rs::test_the_release_lanes_must_name_their_targets` -- the tripwire pins the rule in BOTH flavors and names the same three lanes.

Found while cutting the 0.10.0 release, by reading the lane LOG instead of its exit code.

### Removed

- `docs/RISK_AUDIT.md` and the whole `docs/evidence/` tree are no longer
  published. They leave the git index (`git rm -r --cached`), leave the
  crates.io package (`Cargo.toml`'s `exclude`), and are ignored on disk --
  the owner's working copy keeps them; a fresh checkout and a reader do
  not. The reason is the LINK: a published doc that cites a file the reader
  cannot fetch is a citation to nothing, and the figures those artifacts
  carry are already published as NUMBERS plus the COMMANDS that reproduce
  them.
  - The oracles that pin the published numbers to those artifacts now SKIP
    LOUDLY where the artifact is absent (`SKIP: ... is not published (the
    evidence is local-only)`) instead of failing or passing vacuously: a
    gate that cannot see its evidence must not pretend to have checked it.
    On the owner's tree, where the evidence lives, every one of them runs
    in full.
  - The POLICY gets its own gate that ALWAYS runs:
    `test_the_published_docs_link_no_unpublished_artifact` -- no published
    doc may link an unpublished artifact, the reader-facing docs may not
    NAME one either, `Cargo.toml` must exclude both paths, and the git
    tree must not track them. It is the check that fires hardest exactly
    where the artifact is missing: a fresh CI checkout. The CHANGELOG and
    the INVARIANTS catalogue are exempt from the NAME rule -- they are the
    history and the gate register, and they say so where they mention it.

### Test count

The suite is now **849 passed / 0 failed / 7 ignored** (83 unit + 718
integration in 97 files + 48 doc-tests).
## 0.9.0 — 2026-12-06

The 0.8.5 line was never tagged and never published, so the whole line
ships as 0.9.0: inside 0.x the MINOR bump is the breaking-capable unit,
and the declared breaks below ride it. The number names the LINE, not a
new feature -- the content is the 0.8.5 line as it stood.

The guard and the reaper finally share ONE source of truth. A node bound to
a bounded reaper mailbox now reports EVERY non-commit settle of a typed
guard as a `LeaseEvent` -- the stage reached, the business context and the
fault kind the node booked -- and `commit()` stays silent. The caller stops
mirroring the stage into a second object: the stage lives in the guard, and
the guard tells the reaper.

The slot travels WITH the death notice. A guard settling is not the end of
the transaction: the compensation still has to run, and until it does the
effect is still live. The admission slot now rides inside the delivery
(`LeaseDelivery.permit`) and comes home when the reaper drops the
delivery -- after its `.await`. So the bulkhead bounds the LIVE effect
rather than the guard's lifetime, and `in_flight() == 0` is a real
shutdown barrier: no live transaction AND no pending compensation. A lost
compensation is NAMED too: the `BufferOverflow` record carries the
business key of the transaction that did not make it.

<!-- api-breaks
LeaseChannel::fire
LeaseEvent.context
LeaseEvent.compensation_interrupted
FaultRecord.context
-->

### Breaking changes

- `LeaseEvent` gained the `context` field -- the business correlation key (an
  `order_id`) that rides the event, so the reaper knows WHAT to compensate
  without an external map. The added field is the reported break:
  `LeaseEvent.context`.
- `LeaseEvent::kind` is now an `Option<FaultKind>`: `Some(ImplicitDrop)` and
  `Some(Timeout)` name the fault the node booked, `None` means a PLANNED
  abort (the node books no fault kind for it, only the `explicit_aborts`
  column) -- and the event still flies, because the transaction still has to
  be compensated.
- `LeaseChannel::fire` takes the sender and the event and returns whether
  the reaper will see it; the two `&mut` counter out-params are gone (the
  counters live on the sender now). The reported break:
  `LeaseChannel::fire`.
- `LeaseChannel::pair` returns a `LeaseSender` and a `LeaseReceiver` (not a
  raw `SyncSender` / `std::sync::mpsc::Receiver`): the mailbox is ours, so
  it can carry wakers. `AsyncLease::new` takes a `LeaseSender`.
- The reaper's payload is now a `LeaseDelivery` (the notice plus the slot
  it holds), so the receiving half returns `Option<LeaseDelivery>` instead
  of `Option<LeaseEvent>`, and `RecvFuture::Output` changed with it. The
  notice itself is unchanged: `LeaseEvent` stays a `Copy` struct with the
  same fields, so the payload a user reads (`event.stage`, `event.context`,
  `event.kind`) is the same -- only the envelope moved.
- `FaultRecord` gained the `context` field: the business correlation key
  of the transaction the record is about. A fault now NAMES the order it
  failed on, so a lost reaper event is an answer ("order 4711") instead of
  a shrug ("something"). The added field is the reported break:
  `FaultRecord.context`.
- `LeaseEvent` gained the `compensation_interrupted` field: the event now
  says that the in-place compensation was CUT SHORT (the scope was
  cancelled while it was in flight), so the transaction may be
  half-compensated and the reaper has to compensate AGAIN. The added
  field is the reported break: `LeaseEvent.compensation_interrupted`.
  `LeaseEvent::new` keeps its four arguments; the new builder
  `with_interrupted_compensation` sets the flag.
- The RESOURCE receiver hands out a `ResourceHandover<T>`, not a bare
  `T`: the handover carries the resource AND the `TeardownToken` that
  reports the end of its async teardown. `ResourceReceiver::try_recv()`,
  `ResourceReceiver::recv()`, `ResourceReceiver::recv_async()` and
  `ResourceRecvFuture::Output` changed their type accordingly -- the
  reaper tears the resource down IN PLACE (`hand.value_mut()`) and lets
  the handover die when the teardown is over. The reason is the barrier:
  a resource that was handed over is still OPEN until its teardown
  returned, and a node that cannot see that lies when it says clean.

### Added

- `SnubberNodeBuilder::lease_sink` binds a bounded reaper mailbox to the
  node. From then on every non-commit settle of a `TrackedGuard` fires one
  `LeaseEvent`: `Some(ImplicitDrop)` for an early return / `?` / panic
  unwind, `Some(Timeout)` for the watchdog, `None` for a planned abort.
- `TrackedGuard::set_context` attaches the business correlation key AFTER the
  admission (the id often only exists once step 1 of the flow has run), and
  `TrackedGuard::checkpoint_ctx` sets stage, label and key in one call.
- `LeaseSender`: the cheap cloneable handle to a bounded mailbox (one `Arc`
  plus two counters) -- no `Arc<dyn Fn>` closure is built per request and the
  guard grows by zero bytes. `LeaseSend` is the send verdict (`Sent` /
  `Full` / `Disconnected`).
- `LeaseReceiver`: the receiving half of the SAME mailbox, and it is OURS --
  it carries `core::task::Waker`s, so a reaper can WAIT for a death without a
  spin, without a sleep and without a foreign runtime. `try_recv()` never
  blocks, `recv()` blocks the CALLING thread, and `recv_async()` is a plain
  `std` future that PARKS the task: zero CPU while it waits, woken by the
  sender, cancel-safe (a dropped wait retires its waker), and the channel
  ENDS when the last sender is gone.
- `LeaseDelivery`: what the reaper receives -- the `LeaseEvent` notice plus
  the admission slot the dead transaction still holds. Hold the delivery
  across the compensation and the slot comes home when the delivery drops.
- `SlotPermit`: the slot itself, detached from its guard. It is NOT
  `Clone` (a clone would release the slot twice) and it has no TTL: its
  `Drop` releases the slot exactly once.
- `SnubberNode::compensation_interruptions()`: how many in-place
  compensations were interrupted on this node. The counter is the node's
  own column (lock-free, exact) and the live phase view shows the same
  number in `rollback_phase().interrupted` -- deliberately NOT in the
  `stats()` snapshot, which is a fixed wire frame.
- `TrackedGuard::compensate(fut)`: the MANUAL in-place compensation. The
  caller owns the work, the crate owns the ORDER -- the method consumes
  the guard, awaits the compensation and disarms it afterwards, so
  "disarm before the compensation" is impossible by construction (the
  early-disarm footgun loses a compensation with nobody to redo it). The
  manual path gets the same law as `scoped_async`: the slot is held
  across the compensation, the stall verdict is minted, and a
  cancellation under the compensation reaches the reaper with
  `compensation_interrupted`. Additive: no existing signature changed,
  and the compensation may still borrow the caller's data (no
  `'static`, no `Send`).
- The User Guide documents the shape that needs no type erasure: ONE
  reaper for MANY resource types through a user-side `enum`
  (USER_GUIDE 7d). One channel, one reaper, zero allocations -- and a
  `!Send` resource stays on its own thread, because the payload makes
  the channel `!Send`.

### Fixed

- The CI gate could not see a BROKEN compensation. The new counters live
  in the node's mirror, and the snapshot is a fixed wire frame: so
  `SnapshotV1`, the cold anomaly scan and the triage card read OK on a
  node whose reaper gave up. `assert_no_anomalies!` now runs the
  NODE-level scan, which sees the node's own columns, and the triage
  card of a live node says CRIT.
- An INTERRUPTED in-place compensation is no longer silent. The scope can
  die UNDER the compensation (a `select!` kill above it, a timeout, a
  panic inside it): the interrupted attempt is not resumed, whatever it
  had applied stays applied, and the transaction may be
  half-compensated. The lease event now carries
  `compensation_interrupted`, so the reaper is told "compensate again,
  and the last attempt may have landed halfway" instead of a plain
  "compensate", and `SnubberNode::compensation_interruptions()` counts
  them. The guard is NOT disarmed before the compensation: the disarm
  happens AFTER the await, so a cancellation in between still reaches the
  reaper.
- The bulkhead no longer counts a DEAD transaction as done. The guard used
  to release its slot at the settle, so a cancelled task let the next
  arrival into the perimeter while the reaper had not even picked the
  death notice up -- the compensation ran behind an open door. The slot now
  travels with the delivery and is released when the reaper is done, so the
  bulkhead bounds the live EFFECT, and `in_flight() == 0` means "nothing
  live and nothing pending" -- a shutdown barrier the executor can trust.
- A full reaper mailbox is no longer a SILENT loss: the node books
  `BufferOverflow` for it, so a missing compensation shows up in the node's
  telemetry instead of vanishing quietly -- and the record carries the
  business key, so the loss is NAMED.
- `AsyncLease::drop` counts the `Full` / `Disconnected` legs instead of
  discarding them.
- A derived `Clone` on the sender closed the mailbox UNDER the clone: a
  derived `Clone` never runs the constructor, so the live-sender counter
  did not count the clone and the first `drop` closed the channel. `Clone`
  is hand-written now, and the test pins it.

- The reaper recipe in the User Guide dropped the delivery WITHOUT the
  acknowledgement. The slot still came home (the permit drops either way),
  but the node booked the delivery as UNCOMPENSATED -- so a correctly
  compensated transaction would have tripped the node-level gate with an
  `Uncompensated` anomaly. The recipe now acknowledges the compensation,
  and the guide says why a missing acknowledgement is a VERDICT, not a
  detail. The printed line also discarded a `#[must_use]` value: it now
  binds it, so the recipe compiles clean in the user's crate.

### Tests

- The Miri lane got a law and a tripwire: a sleep is a WALL-CLOCK BUDGET,
  never an ORDER. The CI Miri lane failed
  `tests/backpressure.rs::adaptive_block_parks_on_friction_then_admits` with
  "admitted after friction park: BulkheadFull" -- the library was right (the
  node parks the caller for the whole friction window, re-checks the bulkhead
  and refuses if the slot is still full), the TEST was wrong: it ordered two
  threads with a `sleep(10ms)` and hoped the commit landed before the parked
  caller woke. The friction curve runs in PHASE B (outside the node lock) and
  is the exact moment the caller commits to the park, so it is now the
  announcement point -- and it is a TWO-PHASE barrier: the curve announces,
  then waits for the slot to be free, and only then returns the park length,
  so the park runs with the slot already free and the post-park re-check
  cannot miss it whatever the virtual clock does. The new tripwire
  (`tests/doc_sync.rs::test_the_miri_lane_never_orders_two_threads_by_a_bare_sleep`)
  reads the Miri lane from `.github/workflows/ci.yml` and fires on every
  `thread::sleep` in a lane suite that spawns threads and is neither a
  deadline-bounded poll nor a `MIRI-SLEEP:`-marked budget. The sweep it
  replaced found 13 sites, 4 of them real hazards (an unbounded poll, two
  count-bounded waits, a lease wait bounded by a retry count).
- The suite is now **793 passed / 0 failed / 7 ignored** (83 unit + 662
  integration in 87 files + 48 doc-tests).
- The new `tests/visibility.rs` (15 tests) pins the VISIBILITY law: the
  sender sees the reaper backlog, an acknowledged delivery is booked as
  compensated and a dropped one as uncompensated (the crate says what it
  could not prove), a delivery lost to a full mailbox is uncompensated AND
  booked as `BufferOverflow`, the node-bound resource channel counts the
  pending teardown, the shutdown barrier waits for the resource side, a
  lost hand-off is booked in the node, a dead reaper is booked as a
  disconnected channel, and a plain channel stays invisible (the opt-in).
- The new `tests/lease_receiver.rs` (9 tests) pins the RECEIVER: the task
  parks on a waker, the sender wakes it, a DROPPED wait retires its waker
  (cancel-safe), one event goes to exactly one waiter, and the channel ends
  when the last sender is gone. `tests/lock_hierarchy.rs` grew a source gate
  for the lease event: every `self.emit_lease(` site must come AFTER the
  `drop(inner)` of the settle path -- the event leaves the node the same way
  a wake does (the gate was mutation-tested: it fires when the order flips).
- The new `tests/lease_binding.rs` (10 tests) pins the guard->lease contract: the
  stage and the business key ride every NON-COMMIT exit (implicit drop, planned
  abort, watchdog timeout, panic unwind), `commit()` is SILENT, and a full
  reaper mailbox is booked in the node as `BufferOverflow` instead of
  vanishing. The count is the TESTS, not the
  `test result:` LINES: a captured run can repeat a suite's summary line, and
  the raw sum over-counts by 26 on this tree.
- The new `tests/lease_slot_law.rs` (9 tests) pins the slot law: the slot stays
  with the DEAD transaction until the compensation is done, the node looks
  busy until the reaper drains its tail (the shutdown barrier), the
  `BufferOverflow` record NAMES the transaction it lost, a re-entrant
  compensation is refused instead of deadlocking, a commit releases the
  slot at once, and a node without a reaper releases it at the settle.
  Three more pin the INTERRUPTION law: a compensation cancelled mid-flight
  tells the reaper it may be half-applied (and the node counts it), a
  FINISHED compensation is not an interruption, and a plain death is not
  an interruption either.
- Four new bench rows for the paths 0.8.0 introduced and left unmeasured: the
  live occupancy gauge (`SnubberNode::in_flight` -- one atomic load, no
  mutex), the telemetry name (`NodeLabel::new` -- the visible prefix plus an
  FNV-1a of the FULL name), the multi-node board (`NodeSet::snapshots` --
  four cold snapshots) and the one-line verdict (`diagnostic_line` -- the
  FNV-1a hash a user pastes into a bug report). The bench harness publishes
  68 rows now.
- The bench was re-measured on the RELEASED 0.8.0 code and the evidence
  artifact was replaced:
  `docs/evidence/2026-12-05_bench_snapshot_observer_rows.md`. `BENCHMARKS.md`
  cites that file and no other, and the doc gate re-derives every latency
  number from it. The deltas against the previous artifact are the HOST's
  noise floor, not a claim: the rows no code change could touch moved as
  much as the contended ones.
- `SnubberNode::scoped_async(compensate, work)`: the async scope with an
  IN-PLACE compensation. On `Err` the compensation is AWAITED right there,
  with the slot still held (backpressure) and no lock held -- the stack is
  alive, so there is no reason to ship the compensation to another task. The
  sync rollback body is DISARMED (never run), so ONE failure has ONE
  compensation owner. If the compensation fails too, the error carries BOTH
  failures (`SnubberError::CompensationFailed`).
- `TrackedGuard::settle_compensated`: settle a guard whose compensation
  already happened elsewhere -- the body is disarmed, the books mirror an
  abort, and NO lease event flies (the reaper has nothing left to do).
- `AsyncResource<T>` + `ResourceChannel` / `ResourceSender<T>` /
  `ResourceReceiver<T>`: the typed hand-off for a resource that needs an
  ASYNC teardown. The guard owns the TRANSACTION, not the resource: on a
  cancelled stack the resource is MOVED into a bounded typed mailbox and the
  reaper task closes it on a live stack. The hand-off never blocks and a
  full mailbox COUNTS the loss instead of hiding it.
- The lease event now obeys ONE rule: **it flies when the compensation did
  NOT happen in place.** The event is a death notice, not a duplicate
  compensation order.
- The documented lease recipe no longer compensates TWICE: the sync rollback
  body is the EMERGENCY, idempotent cleanup, and the business refund is the
  reaper's single job. A refund in a sync rollback body broke the crate's
  own rollback contract (`send-money-twice` is not idempotent).
- The bounded mailbox is now ONE generic implementation
  (`async_engine::mailbox`) behind two payload types -- the lease events and
  the resource hand-off -- instead of two machines with two sets of laws.
- The new `tests/scoped_async.rs` (9 tests) pins the in-place compensation:
  it runs before the error reaches the caller, the sync body is disarmed, the
  event flies only for a cancelled scope, the slot is held until the
  compensation ends, and a failed compensation carries both errors. The new
  `tests/resource_reaper.rs` (8 tests) pins the typed hand-off: the resource
  reaches the reaper, a committed one never does, a full mailbox counts the
  loss, the channel ends, and a cancelled scope hands the resource over
  while the lease event names the dead transaction.

- The node BOARD is not blind: `NodeSet::find_all_anomalies` runs the NODE-level
  scan (the same one the single-node gate runs), so the aggregated monitoring
  over a batch of shards sees `Uncompensated` and `UnfinishedTeardown` too.
  The cold scan over the wire frame stays blind to them by design -- the
  snapshot is a fixed frame. A new test pins the parity.
- The new `tests/lease_wakers.rs` (4 tests) pins the WAKER law under `Clone`:
  the mailbox wakes ALL the waiters, exactly ONE takes the event, the losers
  keep waiting, and a CANCELLED wait neither strands the event nor steals it
  from the waiter that is left. The RESOURCE channel is the SAME mailbox (one
  generic implementation, two payload types), so `tests/resource_reaper.rs`
  grew the two matching tests: one resource goes to exactly one of K waiters,
  and a cancelled wait does not strand the resource. The price of `wake_all` is
  a thundering herd -- with K cloned reapers every event wakes K waiters and
  ONE wins it -- so one mailbox is fine for a handful of reapers and must NOT
  be scaled to dozens of threads.

## 0.8.0 — 2026-12-05

The admission fast path is LOCK-FREE: a minted-coordinate admission claims
its slot with one compare-exchange and never takes the node mutex, and so
does the SUCCESSFUL SETTLE (see Added). Two library changes, and both are
correctness fixes: the rollback phase view is now PER BODY instead of per
node, and the fast path can no longer BARGE in front of a task that is
already queued -- a settle that finds a waiter TRANSFERS the slot to the
queue instead of releasing it into the open (see Fixed). The pipe protocol is the
second: every wire frame now carries a checksum, and the drain keeps a
TABLE of armed transactions instead of one slot (see Fixed). The rest of
the release is about what the project can prove about itself: the bench
suite got the rows that were missing, the storm harnesses got a declared
report schema plus machine identity, and the doc gate got three new
oracles — so a published number is now re-derived from a committed
artifact instead of being asserted in prose. The release BREAKS the public API on purpose — see *Breaking changes*
below: `enter_*` now means one thing, and the telemetry frames carry the
node NAME instead of a marker. The breaks are declared in the
`<!-- api-breaks -->` block above, and the migration is mechanical.

<!-- api-breaks
SnubberNode::enter_erased_holding
SnubberNode::enter_erased_holding_auto
SnubberNode::probe_erased
SnubberNode::probe_erased_auto
SnubberNode::enter_supervised_erased
NodeSet::register
SnapshotV1.node_label
-->

### Breaking changes

0.8 is the release where the crate stops pretending. Two families of
public API changed shape, and every change is a REPAIR of a promise the
docs used to make and the code used to break:

- `enter_*` now means ONE thing — you took a bulkhead slot and hold it
  until `commit()` / `abort()` / `Drop`. `SnubberNode::enter_erased_holding`
  is now `SnubberNode::enter_erased`, and
  `SnubberNode::enter_erased_holding_auto` is
  `SnubberNode::enter_erased_auto`. The probe path is no longer an `enter_*`
  at all: `SnubberNode::probe_erased` is now `SnubberNode::arm_probe` and
  `SnubberNode::probe_erased_auto` is `SnubberNode::arm_probe_auto` (the
  slot is RELEASED at admission — that guard owns the rollback, never the
  slot). `SnubberNode::enter_supervised_erased` is now
  `SnubberNode::arm_supervised_probe`.
- `spawn_guarded` HOLDS the bulkhead slot for the whole worker. It used to
  arm a probe and release the slot at entry, so a node configured with
  `max_in_flight(1)` happily ran two workers at once. It now bounds LIVE
  workers.
- `Anomaly::node` and `MetricSample::node` are `NodeLabel` (was
  `&'static str`), and the diagnostics entry points take `&NodeLabel`:
  `diagnostics::find_anomalies`,
  `diagnostics::find_anomalies_for_snapshot`,
  `diagnostics::scan_anomalies_for_snapshot`, `diagnostics::write_health`,
  `diagnostics::print_health`, `diagnostics::write_triage`,
  `diagnostics::write_diagnostic_line`, `diagnostics::diagnostic_line` and
  `diagnostics::diagnostic_hash`.
- `diagnostics::NodeSet::register(name, node)` is now `register(node)`
  (the label comes from the node itself); `register_as(label, node)` takes
  an explicit one. `NodeSet::snapshots()` yields `(NodeLabel, SnapshotV1)`.
- `SnapshotV1.node_label` is a new field and `SNAPSHOT_VERSION` is
  now `8`: the frame carries the node NAME (32 B at 476..508) instead of
  nothing. The frame is still exactly 512 bytes.

The `<owned>` marker is gone for good: a runtime-named node is now visible
in the anomaly rows, in the metric export and in the post-mortem dump.

### Added

- The admission fast path is LOCK-FREE. A minted-coordinate admission
  (`enter_auto`, `enter_async_auto`) with no rate limiter, no overbooking
  policy, a Closed breaker and room in the bulkhead claims its slot with
  ONE compare-exchange on a packed admission word — the live slot count
  and the breaker position in one `AtomicU64` — and never takes the node
  mutex. The mutex keeps NO second copy of the occupancy: the live count,
  the priority histogram and the breaker position live in ONE atomic
  book, so an open breaker can never be overtaken by an admission that
  read it as Closed. Everything else (a wire epoch, a rate limit,
  `EvictOldest`, a full bulkhead, an open breaker) falls through to the
  locked pipeline, which owns the refusal and its telemetry; the fast
  path books no fault. The SUCCESS settle is lock-free too: it resets the
  failure streak, books the committed column and releases the slot with
  atomic RMWs, and takes the node mutex only to hand the freed slot
  to a parked waiter or to close an armed window. The FAULT settles stay
  under the mutex. The sharding law stands: the ceiling is still PER NODE.
  Tripwires: `tests/lock_free_admission.rs` (conservation and the
  ceiling under contention, an open breaker refusing the fast path, the
  fast and the locked path booking the same books, the async fast path,
  and a source gate that the fast path never takes the ledger lock),
  mutation-checked.
- The SUCCESSFUL SETTLE is LOCK-FREE too. A successful `commit()` releases the
  slot, books the `committed` column and resets the failure streak with
  THREE atomic RMWs on the admission book -- the node mutex is never taken
  unless the settle must hand the freed slot to a PARKED waiter (a queue
  operation) or must close an ARMED windowed batch (the window is
  mutex-held). The FAULT settles (abort, timeout, implicit drop) stay under
  the mutex, because `FaultRecord` owns a `String` and an allocation under
  the lock is the poisoned path. The committed column, the failure streak,
  the parked-waiter depth and the preempt flag now live in the SAME atomic
  book as the occupancy, and the stats card no longer keeps a second copy of
  the breaker position: `stats()` reads it from the book. A waiter that
  parks right after the settle finds the free slot under the lock and admits
  itself, so the hand-off has no lost wakeup. Tripwires:
  `tests/lock_free_settle.rs` (the committed column is exact under
  contention, a success resets the failure streak, an armed window still
  observes the successes, a parked waiter still receives the freed slot, and
  a source gate that the success settle books before it considers the
  mutex), mutation-checked.
- The PARK HANDSHAKE that the lock-free settle needs: the slot is released
  outside the mutex, so a waiter that decides to park now ANNOUNCES itself
  before it re-reads the occupancy, and the settle reads the waiter depth
  only after the release. The two orders are fenced, so the waiter and the
  settle can no longer miss each other: the waiter either sees the freed
  slot and admits itself, or the settle sees the announcement and hands the
  slot over. Before the handshake a waiter could park with a free slot and
  wait for a wake that never came.
- `SnubberNode::in_flight()` — the live occupancy (armed guards plus
  outstanding reservations), read lock-free: the depth gauge for a
  dashboard, next to `lane_in_flight()`.
- `tests/node_labels.rs` — the node NAME rides the telemetry: the inline
  label (23 visible bytes + a hash of the full name), the 32 bytes it takes
  in the 512 B snapshot frame (476..508), and a runtime-named shard visible
  in the anomaly row, the metric export and the frame — never a marker.
- `tests/erased_slots.rs` — the law of the erased slot: a probe guard owns
  the ROLLBACK, never the slot (`holds_slot()`), a holding guard holds it
  until it settles, and `spawn_guarded` really bounds the LIVE workers.
- `RollbackPhase::untracked` counts the rollback bodies that ran WITHOUT a
  registry slot: the node's live-body registry holds `max_in_flight + 4`
  bodies (at least 16), up to the new `snubber::ROLLBACK_BODY_SLOTS_MAX`
  (1024). EVERY body the bulkhead can hold is named, and the counter stays
  `0` for any node with `max_in_flight <= 1020`. While the counter is
  non-zero the phase view can UNDER-report — a stall of an unnamed body can
  be missed — and it never over-reports, because an age always belongs to
  the body it names.
- `snubber::ROLLBACK_BODY_SLOTS_MAX` — the published ceiling for the
  live-body registry, beside the other ceilings the crate exports.
- The multi-body view: `SnubberNode::rollback_bodies()` lists every LIVE
  rollback body (oldest first, each with its own identity and its own age),
  and `watchdog::poll_rollback_all` / `poll_rollback_all_node` turn that
  into one verdict per body that is really late. The phase view names the
  OLDEST live body; these name every stuck transaction, each verdict
  naming the body it measures. The list is empty exactly when
  `poll_rollback_node` returns `None`, and the single verdict is its
  oldest entry. `RollbackBody` (new) is the per-body record:
  `epoch`, `task_id`, `elapsed_ms`.
- `tests/rollback_phase.rs` — the concurrency law of the rollback phase,
  from OUTSIDE the crate: a hung body named with its own identity, a
  settled body that lends its age to nobody, a clock that follows the
  survivor, and eight bodies at once that never mix their identities.
- Two bench groups for the APIs the docs carried as structure without a
  measurement: `layer2_watchdogs` (`MemoryTrend::sample`,
  `MemoryTrend::verdict`, `HandleWatch::sample`, `jitter_ms`,
  `AimdLimit::on_success` + `on_pressure`) and `layer5_cold_evidence`
  (`FlightTape::record_code` + `newest`, `FlightTape::last_with_code`,
  `snapshot_v1.decode()`, `snapshot_v1.diff`, `write_triage`,
  `RankedSet::insert`). `scripts/bench.sh` and `scripts/bench.ps1` carry the
  same 11 new labels — the map went from 52 keys to 64 and the published
  table from 53 rows to 64.
- `tests/doc_sync.rs::test_bench_rows_quote_their_own_measurement` pairs each
  BENCHMARKS.md row with the snapshot row it names (contended rows resolve
  through the exporter's key-to-label map) and requires every citation in
  that row to round or truncate from THAT measurement. The existing oracle
  only proved a number was real somewhere in the artifact.
- The snapshot path is one constant, `BENCH_ARTIFACT`, and BENCHMARKS.md must
  link the file that constant names — a doc pointing at yesterday's artifact
  while the gate reads today's is how a stale row survives a refresh.
- Storm reports now carry their own machine identity: the `system` block
  (`cpu_name`, physical/logical cores, OS caption and build, `rustc`,
  PowerShell version, build profile) rides in every multi-lineage report, so a
  published latency can be attributed to the host that measured it instead of
  being asserted in prose. Each storm also writes a console transcript
  (`-LogPath` / `--log`) and per-lane stats (`-StatsPath` / `--stats`);
  `-LaneRoot` gives every lane its own working directory, which is what makes
  the worker's relative `target/supervised_worker.pid` private per lineage.
- Three storm gates in `tests/doc_sync.rs`:
  `test_storm_tables_match_committed_reports` rebuilds every mode row,
  per-lane bullet, histogram-band line, killer-counter line, machine caption
  and rescue-accounting fragment from the committed report and requires an
  exact line match — after first checking the artifact against itself
  (verdict, schema, release profile, gate count per lane, conservation across
  lanes, `final_generation == kills + 1`, zero stale pids).
  `test_pool_storm_tables_match_committed_reports` does the same for the three
  `supervisor_pool_stress*` rows.
  `test_storm_harnesses_publish_one_report_schema` parses the report payload of
  both harnesses and requires the same top-level keys in the same order,
  because one oracle has to read a Windows artifact and a POSIX artifact
  without branching on which harness wrote it.
- `scripts/ci_storm_summary.py` publishes a storm's gate table where a reader
  without a GitHub session can reach it: `::error::` / `::warning::` /
  `::notice::` workflow commands (the anonymous
  `/check-runs/<id>/annotations` API returns them; the step log and the
  artifact zip do not) plus a Markdown section in `$GITHUB_STEP_SUMMARY`. It
  reads the transcript as well as the report, so a storm that died before
  writing one still names the stage it stopped at, and a storm whose step was
  skipped reports "not attempted" instead of a false crash. It exits 0 whatever
  it finds: it reports, the storm decides.
- The POSIX harness now marks the stages it enters (`[LAUNCH]`, `[ARM]`),
  appends the dead supervisor's own `supervisor.err` tail to the abort line
  rather than only its exit code, and turns an unhandled exception into
  `[ABORT] <Type>: <message>` plus a CI annotation before returning 1.
  `stress.yml` compiles every script under `scripts/` before the first storm
  (a syntax error used to surface as an unexplained exit code 1 inside the
  storm step) and uploads `supervisor.err` beside `supervisor.out`, for every
  shape and with its own `--lane-root` per shape.
- `scripts/check_python_bindings.py` gates the defect class a syntax check
  cannot see: a name read in a scope that never binds it. It walks the AST
  across function, lambda and class scopes and resolves a scope's defaults,
  annotations and decorators in the scope that encloses them, then exits 1
  naming file, line, scope and symbol. `--self-test` asserts the reported
  symbols for 12 planted shapes — the bug itself, its twin inside a lambda, a
  module-level read, and the nine that must stay quiet (lambda parameter,
  comprehension target, `except` alias, `for`/`with`/walrus targets, closure,
  module constant, default value, decorator, and the class-constant-in-method
  shape it deliberately does not report) — so the checker cannot rot into an
  always-green step. Both stress jobs run it over `scripts/` before the
  first storm.
- `scripts/ci_storm_summary.py` now puts the dispatch percentiles in the
  headline annotation (`dispatch_p50_us`, `dispatch_p99_us`,
  `dispatch_max_us`, `peak_rate_per_sec` beside the rate and the four buckets),
  because on a public repository those figures are otherwise reachable only
  from a step log — which an anonymous request cannot read — and the CI table
  in BENCHMARKS.md would otherwise have to quote a number no reader can check.
- `scripts/stress_multi_lineage.ps1` gates the shape it ran, per lane:
  `lane N armed_hold matches flag` compares the `armed_hold` stamp the worker
  wrote into its own report against the `-ArmedHold` flag the harness passed.
  The POSIX harness has had this gate since schema 2; without it in PowerShell
  a lane that silently lost the flag would still have published a PASS under
  the armed-hold label — the row both BENCHMARKS.md and the CI annotations
  quote. The per-lane battery is therefore 11 gates under `-ArmedHold` and 10
  without it, and the three refreshed Win32 storms carry 48 / 43 / 92 gates.
- `tests/doc_sync.rs` reads the new battery: the gate count formula moved to
  `lanes x 11|10 + 4|3`, `test_storm_tables_match_committed_reports` counts the
  `armed_hold matches flag` checks and requires one per lane (the arithmetic
  alone cannot say *which* gate the harness wrote), it now also requires
  BENCHMARKS.md to link the very artifact it re-derives each row from, and
  `test_both_storm_harnesses_gate_the_armed_hold_shape` refuses either harness
  dropping the shape gate or growing a second emission site.
- `test_powershell_scripts_are_pure_ascii` reads every `scripts/*.ps1` as bytes
  and names the first non-ASCII offset: the Windows runner decodes a BOM-less
  UTF-8 file as cp1252, so an em dash arrives as `U+201D` — a quote character
  to PowerShell — while a local `Parser::ParseFile` decodes as UTF-8 and
  reports the same file clean. The check requires at least four files, so a
  reflowed glob cannot leave it vacuously green.
- `docs/INVARIANTS.md` and `docs/USER_GUIDE.md` describe the current oracle and
  harness instead of their 2026-10-30 shape: the guide names the per-lane
  `armed_hold matches flag` gate and the three shapes CI runs per flavor, and
  the invariants table states the `lanes x 11|10 + 4|3` battery, the
  shape-gate count, the artifact-link pinning, where the CI rows come from and
  why the PowerShell sources are held to ASCII.
- The 2026-10-31 Win32 storm set (`docs/evidence/2026-10-31_multi_lineage_*`)
  and the POSIX figures from Stress #149 replace the 2026-10-30 set and the
  pre-schema-2 CI rows in BENCHMARKS.md; `docs/evidence/README.md` records the
  exact command behind each new artifact and why the older sets stay.
- The wire frames are SEALED. Every `ProcessToken` frame carries a CRC32
  over its body in the last four payload bytes, and `SnubScanner` drops a
  frame whose seal does not match — counted, never armed. The magic stays a
  SYNC WORD; the seal is what makes a frame a frame. New public handles:
  `ProcessToken::seal()`, `ProcessToken::from_body_bytes_verified()`,
  `snubber::TOKEN_DATA_LEN` (24 B of app data) and
  `snubber::TOKEN_CRC_OFFSET` (where the seal starts).
- The drain keeps a TABLE of armed tokens instead of ONE slot:
  `PipeDrain::take_armed_all()` hands back every transaction that was open
  at death (oldest first), `armed_count()` and `arm_overflow()` report the
  table's state, and `snubber::ARMED_SLOTS_MAX` (64) is its published
  ceiling. `await_post_mortem_all()` is the post-mortem twin, and
  `PoolLane::take_rescued_tokens()` hands back the tokens that did not fit
  in `PoolReap::token`.
- `PipeDrain::seal_failures()` and `PipeDrain::legacy_frames()` — the wire
  census: how many frames were dropped for a bad seal, and how many
  unsealed (legacy) frames were accepted. (The counter was named
  `crc_failures()` earlier in this unreleased cycle; it is
  `seal_failures()` now, because the wire it counts carries a keyed tag as
  well as a CRC — see Added.)
- `snubber::auth` — the crate's keyed primitive: `AuthKey` (128 bits) and
  SipHash-2-4 under it (`sip_hash_2_4`, `SipHasher` for a streamed payload,
  `ct_eq` for the constant-time comparison). The crate never MINTS a key — std has
  no CSPRNG and a homebrew PRNG is not a key — so the app mints one with the
  OS and hands the same 16 bytes to both ends (`AuthKey::from_hex` / `write_hex`
  carry it as 32 hex digits). The key's `Debug` prints a fingerprint, never the
  bytes.
- The AUTHENTICATED wire: `TOKEN_MAGIC_AUTH` (`SNUK`), `TOKEN_FRAME_AUTH_LEN`
  (48 = 4 B magic + 36 B body + an 8 B keyed tag), `TOKEN_BODY_AUTH_LEN`
  (44 = the bytes that follow the magic), `ProcessToken::to_bytes_authenticated` /
  `authenticated_tag_ok` / `from_authenticated_bytes`,
  `ProcessToken::write_to_authenticated`, `StateDigest::write_to_authenticated`,
  `SnubScanner::with_key` and `PipeDrain::{manual, spawn, drain_sync}_with_key`
  (plus the `_with_clock_and_key` twins). A frame is a token only if its keyed tag
  verifies; a plain CRC frame on a keyed drain is REFUSED, because the CRC is
  public and accepting it would hand the attacker back the hole the key
  closed. The two failure kinds are counted apart: `seal_failures()` (a tag
  that did not verify) and `auth_failures()` (the wire did not match).
- `PoolLane::take_refused_tokens()` and `PoolLane::foreign_tokens()` — the
  authorization census: a token naming another lane's namespace is refused,
  counted and kept, never executed.
- `tests/wire_auth.rs` — the tripwires for the authenticated wire: a forged
  frame, a wrong key, the wrong wire in both directions, a torn frame, a
  poisoned state digest, and a log line carrying the magic.
- `snubber::ProtocolWriter` — the PROTOCOL SINK: one sink, one wire.
  It writes token frames and state digests to any `std::io::Write`
  (`write_token` / `write_digest` / `flush`), and a sink built
  `with_key` can only ever emit the authenticated frame — a plain frame
  cannot land in a keyed channel. `ProtocolWriter::stdout()` /
  `stdout_with_key(key)` are the sinks of a supervised child: stdout
  carries FRAMES, the child's logs go to stderr.
- `snubber::spawn_protocol_child(cmd, key)` — a private protocol
  channel in ONE call: the child's stdout is piped, the returned
  `PipeDrain` reads it, and with a key the drain demands the
  authenticated wire. The crate cannot create OS pipes itself (`unsafe`
  and platform-specific), so it wires the app's own `Command` instead.
- `AuthKey::hex()` and `AuthKey::from_env(name)` — key
  provisioning through the ENVIRONMENT, never argv (argv is visible to
  every process on the machine). A missing or malformed value is refused,
  never repaired into a predictable key.
- `examples/21_private_protocol_channel.rs` — the recipe, runnable:
  the parent spawns the child on a private channel and hands the key over
  in the environment, the child writes a LOG LINE to stderr and one
  signed FRAME to stdout, and the parent proves the frame arrived
  (`frames=1 arms=1 rescue=1`) before it kills the child and takes the
  rescue.
- `snubber::REFUSED_SLOTS_MAX` (64) and `PoolLane::refused_overflow()` —
  the refused list is BOUNDED. The lane keeps the NEWEST 64 refused tokens
  and COUNTS every one it dropped: a broken child that floods the pipe with
  foreign tokens must not be able to eat the supervisor's memory, and a
  flood must be visible, never silent.
- `SnubberNodeBuilder::admission_horizon(n)` and `SnubberNode::admission_horizon()` —
  the SYNC backpressure GAUGE gets its OWN knob. The async waiter-queue
  ceiling (`queue_capacity`) and the sync gauge used to be ONE number with
  two laws; now they are two numbers, each with one law. `0` disables the
  gauge; the default follows the queue capacity, so an unchanged builder
  behaves exactly as before.
- `PoolLane::allow_rollback_opcodes(list)` and
  `PoolLane::unauthorized_opcodes()` — the lane's OWN opcode vocabulary.
  The namespace says whose hardware a token names; the opcode says what
  the parent would DO with it. A token whose opcode is outside the
  declared list is REFUSED, counted and kept — the parent never runs a
  command the lane was not authorized to run. `None` (the default)
  allows every opcode: the crate does not guess the app's vocabulary.
  `Some(&[])` allows none.
- `StateDigest::get_u32(offset)` / `get_u64(offset)` /
  `get_bytes(offset, len)` — bound-checked readers for the OPAQUE
  digest: a field that does not fit yields `None`, never a wrapped value
  and never a panic. The app owns the digest layout, so the app owns the
  bounds.
- `tests/protocol_channel.rs` — eight cases: the two ends agree,
  the two ends CANNOT disagree silently (a plain writer cannot reach a
  keyed drain and the other way round), one sink speaks exactly one
  wire, the key comes from the environment, the child's log line never
  reaches the channel, and the crate never writes to stdout.

### Changed

- The async admission queue is FAIR: the freed slot is a RESERVATION, not a
  hint. A settle hands the slot to ONE parked waiter and the slot MOVES
  with it (it stays counted in `in_flight`; the waiter redeems it on its
  next poll), so a fresh arrival can no longer barge in front of a task
  that already queued. A waiter that is cancelled (dropped) or whose
  admission is refused GIVES THE SLOT BACK, and the node hands it to the
  next waiter — the baton never stops. Consequences: the queue is served
  in order, a queued task is never refused with `QueueFull` after it was
  woken, and a woken task no longer burns its `task_ttl` on re-parks
  caused by a scoop. A settle that cannot free a slot wakes NOBODY: a
  wake without a slot would be a hint, and the hinted waiter would re-park
  at the BACK of the queue, scrambling the order the queue promises. A
  refusal between the wake and the poll (breaker open, memory pressure,
  an expired lease) returns the reservation as well — the permit never
  leaks, and the baton keeps moving.
- `queue_capacity(0)` means ONE thing now: the ASYNC WAITER QUEUE IS
  DISABLED (nobody may park; a caller that finds the bulkhead full is
  refused immediately with `QueueFull`). The old `max(1)` floor silently
  turned a zero-capacity queue into a one-slot buffer, and on the sync
  side the same `0` made the horizon fire on EVERY admission. The sync
  gauge has its own knob now (`admission_horizon`), where `0` disables it.
- The supervisor's own lifecycle lines (`[SUPERVISOR:…]`) now go to
  STDERR, not stdout. Stdout is the PROTOCOL CHANNEL: a crate that
  printed its own diagnostics into the middle of a frame stream would be
  the very hole the wire closes. The fault console already wrote to
  stderr; the supervisor did not, and a supervisor that is itself a
  supervised worker polluted its parent's channel. The oracle
  `tests/protocol_channel.rs::the_crate_never_writes_to_stdout` scans
  `src/` and fails the suite on the first bare `println!`.
- The snapshot frame carries its OWN magic. `snubber::SNAPSHOT_MAGIC` is
  now `b"SNAP"`; it used to be `b"SNUB"` — the token wire magic. Two wire
  formats that share a magic can be mistaken for each other: a 512 B
  snapshot landing in the token pipe parsed as a 44 B token (a forged
  commit, and with an unknown opcode a forged arm). The READ side still
  accepts the legacy magic, so a snapshot written by an older crate still
  loads; the WRITE side only ever writes the new one. A reader that
  hard-codes `b"SNUB"` must be updated — `SnapshotV1::decode` is the
  supported path.

### Fixed

- A fresh arrival could BARGE in front of a task that was already queued.
  The settle frees the slot outside the node mutex and only then hands it
  to the queue, and the occupancy dropped to zero in between: an arrival
  that claimed the slot in that window took the place of the queued waiter
  -- the FIFO law of the async queue was broken in the one place the
  reservation could not cover it. The waiter count now rides in the SAME
  atomic word as the slot count, so "is somebody waiting?" is answered
  ATOMICALLY with the release, and a settle that finds a queued waiter
  TRANSFERS the slot instead of releasing it -- the occupancy stays at the
  ceiling for the whole hand-off, so the fresh arrival finds a full
  bulkhead and is refused. Tripwires: `tests/async_fairness.rs` (a racer
  hammers the node while the holder settles and is never admitted) and
  `tests/lock_free_settle.rs` (source gates: the waiter count lives in the
  packed word, the release and the decision are ONE atomic step on that
  word, and
  the settle reaches the mutex only through the transfer flag).
- The payload TAIL meant two different things on two wires.
 The 28 B
  payload is 24 B of app data plus a 4 B frame seal — but only the
  SEALED wire carries that seal, so a token decoded from the
  AUTHENTICATED wire arrived with a ZERO tail that a reader could
  mistake for app data. Every decoder now fills the tail with the seal:
  the sealed wire keeps the transmitted bytes, the authenticated wire
  (which has a keyed tag instead of a seal field) and a legacy unsealed
  frame get the same CRC32 computed over the same body bytes. The same
  transaction therefore decodes IDENTICALLY on every wire, and
  `payload[..24]` is the only app data on any of them. This changes what
  `ProcessToken::from_body_bytes` returns in the tail — a behavior change, not an
  API break. The seal is computed in ONE place now, so the encoder, the
  verifier and the decoder cannot drift apart. Tripwires:
  `tests/wire_seal.rs` (the tail on the sealed, the authenticated and the
  legacy path; the wire-independent decode; the tail never carrying app
  data; the armed token the emergency handler receives).
- The success settle could ERASE a failure that came AFTER it. The
  lock-free settle released the slot FIRST and reset the failure streak
  AFTER, so a failure that slipped into the freed slot in that window
  was wiped by the late `store(0)` — and the breaker never tripped. The
  streak reset now PRECEDES the slot release (the locked arm has always
  done that), so a failure that lands after the reset survives it: the
  reset is a `Release` store and the failure is an `AcqRel` RMW, so the two
  are ordered. Tripwires: `tests/lock_free_settle.rs` (source gates for the
  order in both lock-free arms, for the preempt clear in the lock-free
  path, and for the waiter re-reading the occupancy under the mutex
  before it parks).
- A MINTED ticket could be shed as a stale packet — a live request
  silently discarded. `enter_auto` (and every other auto-minted
  admission) minted its ticket OUTSIDE the node's lock and then let the
  `EpochGate` compare it against the wire's epoch space. Two threads
  racing on one node therefore had a loser: the thread that minted 100
  and arrived second saw a gate that had already adopted 101, and its
  OWN fresh transaction was refused with `EnterError::StaleEpoch`. On
  the async path that refusal is `Refusal::Ignore` — the app answered
  HTTP 200 OK and the request never ran. The gate is the WIRE's gate
  (one producer, one epoch sequence), so it now polices the CALLER's
  coordinates only; a minted ticket is a coordinate, not a wire epoch,
  and it is fresh by construction. A replayed caller epoch is still cut
  HARD (no hidden retry), and a minted ticket never burns the wire's
  epoch space. Tests: `tests/minted_epoch_space.rs`.
- A FALSE magic could swallow a REAL frame. The scanner reads a fixed
  number of bytes after a magic, so a genuine frame whose own magic sat
  inside those bytes was consumed and thrown away: one line of garbage
  cost the supervisor a real transaction — a denial of service on the
  channel.
- `LeaseSender::pending()`: the death notices still QUEUED in the reaper
  mailbox, seen from the SENDER side. A backlog that only grows is a
  stuck reaper -- and the slots those deliveries hold stay held, so the
  shutdown barrier never opens.
- `LeaseDelivery::settle_compensated()`: the reaper ACKNOWLEDGES the
  compensation after it ran. The slot comes home either way, so the
  acknowledgement is what makes a compensated delivery and an abandoned
  one different: the node books them in two columns,
  `compensated_deliveries()` and `uncompensated_deliveries()`.
- `ResourceChannel::pair_bound(cap, &node)`: a resource channel VISIBLE
  to a node. A hand-off the mailbox could not take is booked in the
  node's faults (`BufferOverflow` or `ChannelDisconnected`) instead of
  living only in the sender's counter, and the teardowns the node still
  owes are counted in its own column (`pending_teardowns()`).
- `SnubberNode::is_quiescent()`: the STRICT shutdown barrier -- no live
  transaction AND no pending teardown. `in_flight() == 0` alone says
  nothing about the resources, whose async teardown lives in another
  channel.
- `ResourceHandover<T>` and `TeardownToken`: the typed hand-off with the
  proof of the teardown's end. The token lives inside the handover, so
  the end of the teardown cannot be reported early by accident.
- `ResourceHandover::settle_teardown()`: the RESOURCE side gets the same
  acknowledgement as the lease side. The reaper says "the teardown ran to
  the end"; without it the node books `unfinished_teardowns()` -- a
  reaper that died inside the teardown and a reaper that forgot to
  acknowledge look the same to the crate, and the resource may be HALF
  closed.
- `SnubberNode::unfinished_teardowns()`: teardowns nobody proved
  finished.
- `find_anomalies_for_node()` / `scan_anomalies_for_node()`: the
  NODE-level anomaly scan -- the snapshot verdict PLUS the node's own
  columns (an unproven compensation, an unfinished teardown). The
  snapshot is a fixed wire frame and cannot carry them.
- `write_triage_node()` and `LiveColumns`: the triage card of a LIVE
  node, with the live columns in a `live` line. Its verdict is CRIT when
  the protection broke -- the fixed-frame card keeps its old shape.
- `AnomalyKind::Uncompensated` and `AnomalyKind::UnfinishedTeardown`:
  the two new verdicts. Both ignore `min_sample` -- ONE broken
  compensation is a verdict, not a statistic. A failed frame now RESYNCHRONIZES: the scanner looks for the
  next magic INSIDE the bytes it consumed, one byte after the false one,
  and recovers the frame behind it (a partial body is kept and completed
  from the stream). The shift register survives the failure, so a magic
  that straddles the boundary is still found.
- A zero-seal (LEGACY) frame could be IMPERSONATED by text. The legacy
  exception accepts a frame whose seal field is zero — but a real legacy
  frame never carries a magic inside its body. A candidate that does is
  refused (counted as a seal failure) and the scanner resynchronizes on
  the inner magic, so garbage can no longer arm a token.
- The User Guide's wire table said "48 B (44 B body + an 8 B keyed tag)" —
  and 44 + 8 is not 48. Both wires are now written as 4 B magic + 36 B
  body + the seal (4 B CRC32) or the keyed tag (8 B).
- A broken (or hijacked) child could make the supervisor release ANOTHER
  lineage's hardware. A rescued token carries only `(task, opcode, payload)`, and
  the lane executed whatever it found: a token naming another lane's
  resource namespace was executed like its own. The namespace is now the
  authorization — a token is executed by the lane it NAMES (the claim must
  equal the lane index; a legacy un-namespaced id claims lane 0) — and a
  refused token is counted (`PoolLane::foreign_tokens()`), kept
  (`PoolLane::take_refused_tokens()`) and never mixed into the rescue table.
  The reap stays an `Ambush` when every token was refused: the hardware is
  still held, so the death is not a clean escape.
- The frame seal was a CHECKSUM where the protocol needed an IDENTITY.
  CRC32 is public, so a third party in the token pipe could recompute it
  and forge a frame that verifies: the seal closed accidental corruption,
  not the injection vector it was meant to close. The crate now also
  speaks an AUTHENTICATED wire (48 B, keyed SipHash-2-4 tag) — and the
  same primitive MACs a state file on disk (`app.snub`, `SNBK`): the app
  signs the bytes it writes and verifies them before it loads them, with
  the key kept OUTSIDE the file.
- The crate never said out loud WHO it defends against. The limits
  were scattered — a seal here, a "what a key does not buy" there — and a
  reader could reasonably believe a CRC32 protects against somebody with
  write access. The User Guide now opens Layer 4 with an explicit THREAT
  MODEL: the adversary is a WRITER into the channel (not the producer);
  CRC32 catches the flipped bit, the torn pipe and the bad disk, not a
  hacker with write access; and under a COMPROMISED-CHILD model only the
  parent's rules help — the lane namespace, the lane opcode allowlist and
  the opaque, bound-checked digest.
- The pipe protocol could be FORGED by ordinary output. The framing magic
  `SNUB` is a public literal and the 44 B frame carried NO checksum, so the
  literal bytes `SNUB` inside a worker's stdout (a log line, a dump)
  followed by 40 bytes of prose parsed as a frame: an unknown opcode in that
  fake body ARMED a garbage emergency token — a spurious rollback in the
  supervisor — and the real frame was swallowed. The crate's own 512 B
  snapshot frame shares the magic, so the collision was reachable with no
  attacker at all. Every frame now carries a CRC32 seal over the body; the
  scanner drops what does not match (`seal_failures()`), and the wire version
  is learned from the FIRST frame, so an older child keeps working
  (`legacy_frames()`). The seal is error detection, not authentication: a
  producer that recomputes the CRC still forges a frame — which is why the
  crate now also speaks an AUTHENTICATED wire (see Added).
- A second arm ERASED the first one's rescue. The drain kept exactly ONE
  armed slot, so two transactions armed on one pipe at the same time left
  only the last one rescuable; the reap then reported a genuine ambush as a
  clean escape and skipped the emergency handler. The drain now keeps a
  TABLE of armed transactions, each settled only by the commit that NAMES
  it, and hands back every open transaction.
- `take_stdin_digest()` read 64 bytes BLIND — no checksum at all — so any
  64 bytes on the child's stdin became a "digest" and the successor restored
  corrupted state. The parent now writes 68 B (the digest + a 4 B CRC32
  seal) and the child verifies it: a torn write or a bad seal yields
  `None` and the successor starts cold.
- The visible telemetry no longer carries the crate's name: the health
  pulse is `[PROTECTION PULSE]`, the triage line is
  `[PROTECTION TRIAGE]`, the fault console line is
  `[protection:<level>][<kind>]` and the alert line is
  `[PROTECTION:ALERT]`. The public type names (`SnubberNode`,
  `SnubberGuard`, `SnubberError`) are unchanged — renaming them would
  break every user.

- Mixed telemetry in the rollback phase under `max_in_flight > 1`. The node
  kept `epoch`, `task_id` and the clock stamp as three NODE-GLOBAL
  scalars: every new rollback body overwrote the identity, so
  `watchdog::poll_rollback_node` could report a hung body's AGE next to a
  newer body's task id — measured against the pre-fix mirror as
  `RollbackStall { epoch: 2, task_id: 22, elapsed_ms: 1201, budget_ms: 1000 }`
  while body 1 was the one hanging. The stamp was written once per busy
  period and never cleared, so a body that began while another one was
  alive inherited the FIRST body's start: a false `RollbackStall` for a body
  that never ran long. The mirror now holds a REGISTRY of live bodies (one
  slot each, released when the body settles) and the view answers with the
  OLDEST live body, so an age and an identity always belong to the same
  transaction. `RollbackPhase::epoch` and `RollbackPhase::task_id` now
  name that body (they used to name whichever body started LAST) and read
  `0` while no body runs. Pinned by the four cases in
  `tests/rollback_phase.rs` (all four fail against the pre-fix mirror with
  exactly the reported symptoms) and by five unit tests on the private
  stamp API in `src/node.rs`.
- The registry's slot claim uses a STRONG compare-exchange: a weak one may
  fail SPURIOUSLY (Miri does exactly that), and every spurious failure
  would skip a free slot for good — the registry would shrink, bodies
  would count as untracked and the view would under-report. Miri caught it
  on the first run of the new suite; native runs never showed it.
- The registry's reader is a seqlock, and it now carries the READ BARRIER
  a seqlock needs: an `Acquire` load is a one-way barrier, so the relaxed
  data loads could be reordered after the second sequence load and a slot
  recycled in that window could hand back a mix of two bodies (the old
  `task_id` with the new `started_ms`). The reader places
  `fence(Ordering::Acquire)` before the second load. Found by review —
  neither Miri nor an x86 run can show this one.
- Integration tests spawning compiled examples (`tests/checkpoint_loop.rs`,
  `tests/supervisor_memory_loop.rs`, and
  `tests/supervisor.rs::stdin_digest_chain_is_closed_tick0`) assumed
  `current_exe().parent().parent()` is `target/<profile>`, which fails under
  Cargo's newer `build-dir` layout (`target/<profile>/build/<pkg>/<hash>/out/`).
  Shared `tests/common/mod.rs::example_bin` now builds the example with
  `--message-format=json-render-diagnostics`, reads Cargo's `"executable"` path
  directly (with an ancestor-profile fallback), and caches it per process.
- `.github/workflows/ci.yml` (`Run Full Test Suite`) creates `target/` (`mkdir -p target`)
  before `cargo test --locked 2>&1 | tee target/test-suite.log` so `tee` does
  not fail with `os error 2` on a fresh workspace, which previously left
  `target/test-suite.log` absent and skipped failure annotations.
- `.github/workflows/stress.yml` skips push/PR runs on pure doc/asset changes
  (`paths-ignore`) and moves the slow-queue `macos-latest` multi-lineage leg to
  `schedule` / `workflow_dispatch` (keeping `ubuntu-latest` on every non-doc
  push/PR); `scripts/stress_multi_lineage.py` now batches macOS `monitor()`
  `ps` queries into one `batch_proc_stats` subprocess per 100 ms tick instead
  of spawning up to 3 `ps` processes per lane per tick.
- BENCHMARKS.md carried a CI storm table whose rows came from runs predating
  `report_schema: 2` — `0.91 s / 1,095 kills/s`, `5 / 11–14 µs` — and no oracle
  could re-derive any of it, because a runner's report is not a repository
  artifact. The table now quotes one named run — Stress #149, the first whose
  annotations carry the dispatch percentiles — states that in its own caption,
  and cites #148 only for the fact it established (the first POSIX completion
  of schema 2). No cell inherits a figure from a run that did not publish it.

- `scripts/stress_multi_lineage.py` read `rate_windows` in three places — the
  monitor thread's argument tuple, `peak_rate`, and the report's
  `rate_window_per_sec` — and bound it in none, so every POSIX storm died with
  `NameError: name 'rate_windows' is not defined` inside the first second
  (Stress #146 and #147, both flavors). It fired after the supervisors were
  spawned and before any report was written, which is why the run left live
  processes and no artifact. The binding the monitor appends to and the report
  reads now exists. `py_compile` stayed green across all of it: a name that is
  never assigned is not a syntax error, which is what
  `scripts/check_python_bindings.py` is for.
- BENCHMARKS.md published `pool.expired_lanes(lease) (4 lanes)` as 5.4 ns for
  four days. That is `SnubberGuard::new` + `commit`'s measurement; the sweep
  is **516.2 ns** (129 ns per lane), and the existence-only oracle could not
  see the borrow because 5.4 ns really exists in the artifact. The row's
  prose was wrong too: `expired()` and `idle_ms()` each take the lane state
  lock, so an expired lane costs two locks and two clock reads plus the
  result `Vec` — not "one state lock per lane".
- The whole matrix and the contended table re-pointed at the 2026-10-30
  run pair; `docs/evidence/2026-10-30_bench_snapshot.md` is the frozen
  evidence, with 2026-10-26 kept as the record of the earlier tree.
- Storm histogram buckets were named `le_50` / `gt_10000` while holding the
  count of the band `(prev, bucket]` — a disjoint count wearing a cumulative
  name, so `<=500: 7272` read as "7,272 dispatches under 500 µs" when 8,942
  of the run's 10,000 were. The keys are now `band_50` … `band_above_10000`,
  the console prints the band bounds (`100-200: 1,933`), the sum of the nine
  bands equals `kills_completed` and the oracle checks exactly that. Because
  this is a report-shape break for anything reading the old keys, the payload
  now declares `report_schema: 2` and the gate requires it.
- A lane whose resource window could not be read used to publish a growth
  computed from a fabricated sample. .NET answers `Process.HandleCount` with
  `0` for a process that exited between the refresh and the read while the
  cached memory fields still hold their last live values, so the window ended
  on a `−68` handle drop that never happened. A poll whose tuple is incoherent
  is now dropped and counted in `sample_drops`, `handles_first` / `handles_last`
  are recorded only when readable, and a lane fails the new
  `resource window readable` gate unless it can show both ends of both
  counters. Handle growth is printed signed (`-3…+1`), so a real dip is
  visible instead of being smoothed into a flat line.
- `docs/USER_GUIDE.md` described the pool storms from the superseded
  2026-10-26 debug artifacts — `wall_ms=55 / 474 / 194` and "99,628 live
  `report()` samples" — numbers that are real but belong to a tree this
  release no longer measures, and that no gate could re-derive because only
  BENCHMARKS.md is read against the artifact. The paragraph now names the
  `2026-10-30_pool_*` release set and states the deterministic facts (bucket
  splits, `[9, 9, 9, 9]` / `[7, 7, 7, 7]` generations, which mode proves the
  deadlock bucket) while the clock columns move to BENCHMARKS.md, which the
  oracle rebuilds. `test_pool_storm_tables_match_committed_reports` reads the
  guide too: `wall_ms`, `monitor_checks` and the superseded set fail it, and
  so does a guide that stops naming the artifacts it describes.
- The console transcripts the storm harnesses write matched `.gitignore`'s
  `*.log`, so the `_run.log` files BENCHMARKS.md links could not be
  committed: the links would have pointed at nothing on a fresh clone while
  every local gate stayed green. `!docs/evidence/*.log` makes the evidence
  tree an exception, and both storm oracles now assert that every artifact
  path they cite exists in the tree.
- `scripts/stress_multi_lineage.ps1` carried three em dashes inside comments.
  They parse cleanly in local UTF-8 and are decoded as cp1252 on the Windows
  runner, where the last byte of each arrives as `U+201D`; the file is pure
  ASCII now, and the new byte-level gate keeps it that way.
- A wait for an event another thread produces is no longer bounded by a retry
  count. `tests/supervisor.rs::supervisor_with_lease_terminates_hung_worker_and_rescues_token`
  failed once under parallel load on `assert!(drain.eof(), "pipe must hit EOF after
  worker is killed")`: the EOF wait was `for _ in 0..50 { ... yield_now(); }`, and
  `yield_now` is a scheduler hint, not a wait — fifty of them can retire before the
  drain thread gets a timeslice, so the "timeout" was zero and the test passed only
  because the machine was idle. It and four more waits (two gateway retries in
  `tests/channel.rs`, the gateway drain wait, the releaser arm in `tests/profiling.rs`)
  are bounded by an `Instant::now()` deadline now, and the yields that are NOT waits
  (a contention yield, a worker idle spin) say so with an `F21:` marker. The manual
  executor in `tests/async_primitives.rs` is a wait too — its waker is a no-op, so the
  future can only become ready when another thread changes the state it polls —
  and it now carries the same deadline plus a poll ceiling scaled with
  `#[cfg(miri)]` (the ceiling is the backstop for a clock that stands still). The new
  `tests/doc_sync.rs::test_waits_are_deadline_bounded_not_count_bounded` scans every
  `tests/*.rs` and fails the suite naming file:line when a `yield_now()` sits in a
  loop with neither a deadline nor an `F21:` marker; a planted count-bounded wait
  fails it, so the gate is not vacuous.
- `tests/isr_bridge.rs::spsc_ring_preserves_fifo_under_concurrency` failed on the
  Linux CI runner with "a 10k push stream against a 16-slot ring must see Full
  refusals" while the ring was perfect. The assertion carried an escape hatch
  that was dead by construction (`seen` counts popped signals and is already `n`
  when the consumer joins), so it reduced to `shed_count() > 0` — it demanded
  that the producer outrun the consumer at least once, which is a property of
  the scheduler, not of the ring. On this box the producer always filled the 16
  slots (20 of 20 probe runs); on the runner the consumer kept up and the ring
  never held 16 pending signals. The Full path is now asserted on its own ring
  with no consumer (fill 16, the 17th is refused, the refusal is counted,
  nothing is evicted, push order survives), and the concurrent test keeps the
  law it was written for: FIFO order and exactly-once delivery.

### Removed

- README's *Platform boundary — what the crate cannot see* page. It enumerated a
  secure desktop, a removed low-level hook, a held button and the counters
  nobody sampled — everything the crate does not do — and a reader takes such a
  list as the library's feature set. The contract is the reaction the crate
  builds; the platform edges belong to the application that owns them.
  `test_readme_does_not_advertise_what_the_crate_cannot_see` fails if the frame
  returns in any spelling: the heading, `platform monitor`, `blind spot`, or any
  of `OpenInputDesktop` / `SetWindowsHookEx` / `SendInput` / `mouse_event`.

### Tests

- The suite is **717 passed / 0 failed / 7 ignored** (83 unit + 592
  integration in 80 files + 42 doc-tests) on the 0.8.0 tree. The count is
  the TESTS, not the `test result:` LINES: a captured run can repeat a
  suite's summary line, and the raw sum over-counts by 26 on this tree.
- The ANTI-BARGE law got three tripwires: a SOURCE gate that the waiter
  count rides in the packed admission word and is read INSIDE the
  compare-exchange, a SOURCE gate that both lock-free settle arms use
  `release_or_transfer` and the `transferred` branch
  (`tests/lock_free_settle.rs`), and a BEHAVIOURAL check that a fresh
  arrival is never admitted while a waiter is queued -- a racer hammers
  the node while the holder settles, and the racer is refused every time
  (`tests/async_fairness.rs`).
- Miri: the library (82 passed + 1 miri-ignored) and 35 integration suites,
  0 UB. The `profiling` dwell lane needs a SCALED budget under Miri
  (`max_wait_ms` 20 ms native, 10,000 ms under Miri): the refusal it
  reports reproduces on the pre-change tree too, so it is a host-speed
  reading and not a regression.
- The bench was re-measured on this tree and the evidence artifact was
  replaced: `docs/evidence/2026-12-05_bench_snapshot_barge_transfer.md`.
  `BENCHMARKS.md` cites that file and no other, and the doc gate re-derives
  every latency number from it.

### Documentation

- The user guide still carried the application the crate was first built for:
  a click bot. §2.5 named a `click_node`, a `ClickDaemon` struct, a
  `click_worker` node, a `do_click()` call and a `MouseHoldGuard` that held
  the hardware; §4.6 packed a `clicks: u64` field; Layer 5 registered a
  `click_worker` and a `hotkey_listener` in a `NodeSet` and quoted
  `[DIAG 0x8FA3 click_worker …]`. The names are neutral now (`worker_node`,
  `WorkerDaemon`, `worker`, `do_step()`, `RelayGuard`, `relay_listener`,
  `steps: u64`) so the guide reads as a library manual and not as one
  application's source. The CASES stay exactly where they were — the
  millisecond physics of the `thread::spawn` race, the `last_fault` clone that
  shows up in the profiler at 160 CPS, and the `TerminateProcess` storm
  harness: they are the evidence that the library grew out of a real Windows
  fight with clamped input, not out of a sterile example.
- The same node-name string lived in the rustdoc examples (`src/diagnostics.rs`,
  `src/node.rs`); it is `worker` there too, so the guide and the API docs
  quote one line instead of two.
- The rustdoc examples carried the rest of that application: a `clicker_engine`
  node, an `enum Clicker` state machine, a `clicker-sm` node and a
  `builder("clicker")` whose payload counted `cps` (clicks per second); the
  `desktop()` preset advertised "(clicker, Tauri, Win32 hooks)". They read
  `worker_engine`, `enum Machine`, `machine-sm` and `builder("worker")` with a
  `rate` payload now, and the preset reads "(automation script, Tauri, Win32
  hooks)". The test twins moved with them — `tests/invariants.rs` (the
  `enter_checked` mirror: `ClickParams` became `RateParams`, `cps` became
  `rate`), `tests/transition_orphan.rs` (`enum Clicker` became `enum Machine`),
  `tests/erased.rs` and `tests/async_gate.rs` (the quoted `"cps == 0"` detail
  string) and `tests/diagnostics.rs` (the `click_worker`, `click` and `hotkey`
  node names) — because a doc that names one thing while its test names
  another is exactly the drift the doc gate exists to catch.
- The test suite carried the same vocabulary: `enum ClickerCommand` in
  `tests/channel.rs`, a `cps` payload in `tests/guard.rs` and
  `tests/policy.rs`, a `cps` local in `tests/worker_lifecycle.rs`, and
  `tests/input_boundary.rs` with a `click_invariant`, a `field/click_loop`
  node, a `hotkey_flap` test and a held `button`. They read `GatewayCommand`,
  `rate`, `runs`, `interval_invariant`, `field/loop`, `burst_flap` and
  `resource_held` now; the rustdoc example that named a `win32_mouse_driver`
  node says `win32_driver`, and the supervisor's stdout noise fixture no
  longer claims a mouse button. `AGENTS.md` (local-only) follows the test
  rename.
- The README now leads with the map and the examples instead of the internals.
  `The five layers` and the 20-row `Examples` table sit right after `The delta`,
  so a reader picks a shape before reading a contract; `What it guarantees`
  is six short bullets (the `Advisory` half-window nuance, the
  `ProbeSlot`/`HoldingSlot` type split and the per-layer essays moved to the
  guide). The two opening examples no longer repeat one business case:
  `Quick start` stays on the `server` preset, and `The delta` moved to a
  physical relay pin under the single-flight `desktop` preset — the preset now
  sits where the resource really is single. The README's `### Bulkhead Scope`
  section went with the rest: the scope law lives in the API doc of
  `probe_erased_auto` and in the User Guide it names, and the README stays a
  showcase.
- The `probe_erased_auto` doc comment pointed at the README's `Bulkhead Scope`
  section, which is why that section had to stay. The pointer now names the
  User Guide ("The iron law: the worker takes the slot"), the README
  section is gone, and
  `tests/doc_sync.rs::test_erased_probe_bulkhead_scope_stays_documented` holds
  the law in its two real homes while failing the suite if the internals creep
  back into the README.




## 0.7.6 — 2026-10-30

Additive: the trend window names a steep partial slope, the README states what
the crate cannot see, and a breaking-change declaration now travels in this
file instead of a folder. Two single-writer laws are tightened: the rollback
clock can no longer be erased by a body that never claimed it, and a drain
commit can no longer settle an arm it does not name. Nothing is removed and
nothing is renamed.

### Added

- `LeakClassification::Advisory { growth_kb, projected_growth_kb, samples,
  rate_kb_sec }`: a partial window that rose for at least
  `ADVISORY_MIN_SAMPLES` (3) samples and at least half of `N`, whose growth
  projected across a full window (`growth * (N - 1) / (samples - 1)`) would
  cross the trip mark. The rate divides by the intervals actually held, not by
  `N - 1`. It is an early slope, never a latch: `is_rising()`, `is_leaking()`
  and `is_pressured()` stay `false` for it, `code()` answers `"advisory"`,
  and only a full window may latch. Tripwires:
  `advisory_names_a_steep_partial_window_early_and_never_latches`,
  `advisory_needs_three_samples_and_at_least_half_a_window`,
  `a_steep_partial_window_is_advisory_and_never_leaking`,
  `project_growth_extrapolates_and_saturates`.
- `LeakClassification::is_advisory()`.
- README *Platform boundary — what the crate cannot see*: a secure desktop, a
  removed hook, a button held by a dead run and any counter nobody sampled are
  the application's to detect; the crate owns the shape of the reaction. The
  "not for" list now says it is not a platform monitor. Tripwire:
  `test_readme_states_the_platform_boundary`.
- The release gate reads the `<!-- api-breaks ... -->` block in this file's
  version section as the declaration channel, so CI sees the declared names
  without publishing the local `api-breaks/` folder (still gitignored, still
  the audit copy; the two must agree). Tripwire:
  `test_declared_api_breaks_are_in_the_changelog`.

### Fixed

- The rollback clock has one writer class. `RollbackStamp::close` used to
  answer "this was the last body" by storing `IDLE_MS` into
  `RollbackMirror::started_ms`, while a concurrent `begin` could claim the same
  word between that read-modify-write and the store. The body that survived
  then reported `active: true` with `elapsed_ms: 0` for its whole life —
  exactly the wedge `watchdog::poll_rollback` exists to name, and nothing on
  the public surface could see it. `begin` now increments `active` first and
  stamps the clock only when that increment saw an empty count (the
  fetch-add hands the `prev == 0` answer to exactly one body), a closing body
  never writes the clock, and `rollback_phase` answers `0` from the live count
  rather than from the stamp. Scheduling could not reproduce the handover on
  x86 (one thread closed 14,649,379 times against 1,758 begins, 0 blind
  stamps — both RMWs sit on one cache line, so the window is a
  weak-memory/lower-optimisation hazard, not a local one); the fix removes the
  second writer instead of relying on that measurement. Tripwires:
  `a_closer_leaves_the_clock_it_did_not_claim`,
  `concurrent_bodies_share_one_clock_a_closer_cannot_take`.
- The drain's armed token is settled only by the commit that names it.
  `apply_token` cleared `DrainState::armed` for any `OP_COMMIT` frame and
  ignored that frame's `task`, so a commit belonging to a different
  transaction — a shared `task = 0`, a settle from a second subsystem on the
  same pipe, a replayed commit — erased the rescue token of the transaction
  that actually was armed. The reap then classified a genuine ambush as
  **clean escape**, the emergency handler never ran, and the hardware stayed
  held. The clear now requires `armed.task == token.task`, and the commit
  still counts: `DrainCounters::commits` keeps reporting the frame census,
  which is a statement about the stream, not about one transaction. The
  single slot itself is unchanged and now published as the boundary it is: an
  arm replaces the token before it, so one pipe rescues one un-settled
  transaction and concurrent independent transactions are one lane each
  (`WorkerPool`) with `task` ids unique per un-settled transaction — the 44 B
  frame carries no generation of its own.
- `RUSTDOCFLAGS="-D warnings"` broke `cargo doc` (CI #232): `handles.rs`
  linked `MemoryTrend::is_leaking`, whose private path stopped resolving when
  the trend verdict moved to `MemoryReport`, and `memory.rs` documented the
  `Advisory` floor by linking the private `ADVISORY_MIN_SAMPLES` from a public
  item. The first now links `MemoryReport::is_leaking`, the second states the
  value ("at least three samples").

### Tests

- `EnterFuture::poll` promises to retire its own queue entry on every terminal
  `Ready`, and the two post-park refusal gates that can fire after a future is
  already queued — external memory pressure and a generation bump — were never
  asserted to drain. `a_parked_future_refused_on_memory_drains_its_queue_entry`
  and `a_parked_future_refused_on_a_stale_epoch_drains_its_queue_entry` now
  park a future, refuse it on the next poll, and require `waiter_len() == 0`
  plus a further admission on the same node. Removing the retirement arm in
  `async_engine/entry.rs` turns both red (`left: 1, right: 0`).
- `concurrent_parked_wakers_all_wake_inside_their_deadline`: six threads drive
  150 admissions through a two-slot bulkhead and poll ONLY when their own
  waker fires, so a wake lost on the settle path shows up as the five-second
  deadline expiring rather than a busy re-poll. The lane counts its parks and
  refuses to pass without them (`>= threads`), because the same churn with an
  empty queue measures nothing — the first version of this test did exactly
  that and finished in `0.00s`. Suppressing the wake in
  `TrackedGuard::commit` turns it red in 5.00 s.
- That lane asserts a WALL-CLOCK property, so Miri is not its audience and it
  carries `cfg_attr(miri, ignore)`: on the CI-pinned `nightly-2026-10-09`, four
  threads stranded at iteration 0 after 169.24 s while the wake path itself
  never misbehaved — the interpreter spends the five seconds inside the slot
  holder's spins. The other 19 lanes of `async_primitives` still run under
  Miri, so the queue's atomics stay audited there, and the concurrent park/wake
  is audited natively by the release suite. (CI #233 was red on exactly this.)
- The `will_wake` comment in `enter_async_repeated_polls_do_not_bloat_waiter_queue`
  named the wrong mechanism: the queue dedups by the entry's own
  `Arc<AtomicBool>` identity (`will_wake` would cross-match two futures
  polled by one task), which is what `node.rs` documents.
- `breaker_churn_trips_recovers_and_conserves` asserted `queue_depth() == 0`
  as its ghost-waiter check, but `waiters` is filled only by the async park
  and that storm is sync-only — the counter is `0` before the first attempt,
  so the assert could not fail and the comment credited it with covering the
  law. The assert is gone; the same law is pinned where a ghost waiter is
  reachable, by the two post-park refusal lanes above and
  `dropped_parked_future_deregisters_its_queue_slot`.
- The armed-token clear is asserted from both ends. `drain_feed` pins the
  rule (`a_commit_settles_only_the_arm_it_names`), that the guard shape the
  crate itself emits still settles (`sequential_arms_settle_on_their_own_commit`),
  that a lone commit does nothing (`a_lone_commit_neither_arms_nor_settles`)
  and what the single slot costs (`a_second_arm_replaces_the_first_unsettled_token`),
  and `supervisor_pool` pins the consequence a caller acts on: a foreign
  commit on a lane must reap `ReapClass::Ambush`, not `Escape`
  (`a_foreign_commit_cannot_turn_an_ambush_into_an_escape`). With the
  unconditional clear back in `apply_token`, the drain lane fails
  `left: None, right: Some(11)` and the pool lane
  `left: Escape, right: Ambush`.

### Documentation

- `task_ttl` states its real scope: the clock runs from the park the waiter is
  currently sitting in. A waiter popped as a settle winner and re-parked after
  losing the slot in the wake-to-poll gap starts a fresh wait, so `task_ttl`
  bounds one queue wait, not the total wall time across losing attempts. The
  re-park only happens when a real slot was released, which is what keeps the
  ceiling from becoming a starvation knob. The idle wording for
  `RollbackMirror::started_ms` ("no rollback clock has been stamped on this
  node yet") follows the same law.

## 0.7.5 — 2026-10-29

One type per concept, typed erased slots, and the flight tape inside the
cold frame. Breaking: the public surface loses the duplicate trend types and
the 0.7 deprecated erased aliases; nothing is renamed for taste.

**This release carries those breaks under a patch number, by the owner's
decision** — upgrading from 0.7.1 needs the migration below. Every reported
item is named under *Changed (breaking)*; the release gate refuses an
undeclared break and refuses a declaration that stopped breaking.

<!-- api-breaks
LeakWatch
LeakWindow
MemoryTrendVerdict
growth_crosses
::leaks
SnubberNode::enter_erased
SnapshotV1.tape
-->

### Added

- `SnapshotV1::tape: FlightTape<6>` rides inside the 512 B cold frame at
  offset 330 (`SNAPSHOT_TAPE_OFFSET`, `SNAPSHOT_TAPE_CAP`): `len` u8, `next`
  u8, six 24 B cells, block ends at 476 ≤ 508 bytes. The frame is now
  `SNAPSHOT_VERSION` 7 — v6 frames refuse as `BadVersion` — and the block
  starts exactly where the two flag bytes end, compile-asserted against both
  the CRC region and the flag offset. `from_stats` leaves the ring empty: the
  app records into `snap.tape` before `encode()`, and a decode clamps a
  hostile `len`/`next` instead of trusting the bytes. `write_triage` prints
  `tape  events=N last=<epoch>/<task>@<code>`.

### Changed (breaking)

- `MemoryTrend<N>::sample` now returns `MemoryReport { level, trend }`: the
  `MemoryVerdict` and the `LeakClassification` of the same sample, computed
  independently. The 0.7 verdict reported `Soft`/`Hard` before it read the
  window, so a caller that trusted the single value never saw a rising ring
  underneath; `MemoryTrend<N>::verdict()` re-reads the same report without
  feeding the ring.
- `LeakWatch`, `LeakWindow`, `growth_crosses` and `MemoryTrendVerdict` are
  gone from the public API. The ring is crate-internal (`TrendRing`), owned by
  `MemoryTrend<N>` and `HandleWatch<N>` — one owner per ring, one answer per
  question, instead of two types that could disagree.
- `MemoryTrend<N>::leaks()` and `HandleWatch<N>::leaks()` are replaced by
  `samples()` and `newest()`; the ring itself is no longer public.
- `ErasedGuard` carries its admission kind: `ErasedGuard<ProbeSlot>` from
  `probe_erased`/`probe_erased_auto`/`enter_supervised_erased`,
  `ErasedGuard<HoldingSlot>` from `enter_erased_holding`/
  `enter_erased_holding_auto`. A function that needs the booked slot can say
  so in its signature, and the compiler refuses a guard whose slot was
  released at entry. `SlotKind` is sealed: only those two kinds exist.
  `ErasedGuard::new`/`with_commit_hook` build `ErasedGuard<HoldingSlot>`;
  `struct App { hold: Option<ErasedGuard> }` still names the holding shape.
- The 0.7 deprecated aliases `SnubberNode::enter_erased` and
  `SnubberNode::enter_erased_auto` are removed. They were the probe with the old name — a call that read as a
  hold and released the slot at entry; `probe_erased` / `probe_erased_auto`
  say what they do, and `enter_erased_holding` is the one that keeps the
  slot.

## 0.7.1 (2026-10-29)

0.7.1. First, four follow-ups from the 2026-10-29 audit of the 0.7.0
integration: two close a class of drift (a threshold and a label that could
disagree with the code they describe), one publishes a measurement that was
missing, and one moves a detector the consumer had already written twice.
Then the memory-trend batch: the leak detector gains a shape, a rate and a
composed verdict, so a consumer no longer keeps a ring and a level watch
side by side and reconciles them by hand, and the same derivative is
applied to handle counts, which RSS can never show. Then the ordering and
pacing batch: teardown order becomes a type, the concurrency ceiling learns
the sustainable limit instead of a build-time guess, and retries spread
without an RNG. Last, supervision: a child that ignores the soft memory mark
is now retired before the hard wall, with its last verified state handed to
the successor generation.

### Added

- `MemoryTrendVerdict::Leaking { growth_rate_kb_sec }` — a verdict is no
  longer only "over a limit": a full rising window under BOTH limits now
  refuses new admissions with the growth it measured. It is a new type
  rather than a variant of `MemoryVerdict` because that enum has no `repr`:
  a field-carrying variant leaves every discriminant unspecified, which
  `cargo-semver-checks` reports as a major change. `MemoryVerdict` is
  untouched, and `MemoryTrendVerdict::level()` yields it, so a caller that
  only understands levels keeps working.
- `LeakWindow` + `LeakWatch::window()`: one read of the ring — samples,
  full, rising, oldest, newest — without consuming evidence. `growth_kb()`
  lives on the window, so `push` and every reader share one definition of
  "a trend".
- `LeakWatch::growth_rate_kb_sec(interval_ms)` + the free `rate_kb_sec`:
  KiB/s over the span the caller owns, `growth * 1000 / ((N - 1) *
  interval_ms)`, saturating instead of wrapping. `None` (or `0`) when the
  caller supplied no interval or the window is one sample wide — the crate
  never invents a clock.
- `LeakClassification` + `LeakWatch::classify(trip_kb, interval_ms)`:
  `Warming { samples }` / `Stable { growth_kb }` / `Rising { growth_kb,
  rate_kb_sec }` / `Sawtooth`. The last one is the honest gap in the
  monotonic rule — a window that climbs and drops never trips, and now it
  is nameable instead of invisible. Naming a shape is not a verdict; the
  caller decides whether that shape is a fault.
- `MemoryTrend<const N: usize>`: level watch + leak ring as one cold-path
  value with one verdict per sample. The level outranks the trend (`Hard`
  is never relabelled `Leaking`, `Soft` stays `Soft`), and the ring is fed
  even while a level verdict is reported, so a pressure episode does not
  blind the trend. `levels_only` builds the level half with the trend
  disabled. Tests: level priority, warming/stable/rising/sawtooth shapes,
  rate over two intervals, saturation, a dip clearing the rate, and a
  level-only trend that can never report a leak.
- `HandleWatch<const N: usize>` (`handles`, core, `Copy`): the derivative
  rule applied to a count RSS cannot see — handles, file descriptors,
  sockets. A leaked handle is a few bytes of a kernel table, never a
  resident page, so a memory watch is blind to it. The crate still makes no
  OS call: `sample(probe)` takes a caller-supplied `FnMut() -> Option<u64>`,
  and a probe that returns `None` records NOTHING and reports `None` —
  substituting `0` would be a false dip that clears the window and disarms
  the detector on exactly the host whose probe failed. `note(count)` is the
  same step for callers that already hold the number. Tests: a flat
  baseline reads `Sawtooth` and a slow drift `Stable`, a rising window
  names its rate, an unreadable probe leaves the ring untouched, and a dip
  clears the evidence.

- `ExecutionEnvelope::pad_to_floor(wall_us)` + `pad_payload_to_floor(bytes)`:
  raise a measurement to the declared floor and leave anything above it
  untouched, for the caller that must not finish faster than its floor (a
  pacer, a coalescing window) and pads its own wait. The ceiling is not
  touched, so an overrun still reads `Over`, and a `0` floor leaves the value
  as it was. Documented limit: padding the reported duration of work that did
  not happen is the silent-skip signal the floor exists to catch. Tests:
  padding clears the floor verdict, never shortens and never launders an
  overrun, and a disabled floor changes nothing.
- `FlightTape<const N: usize>` + `TapeEntry` (`tape`, core, `Copy`, no
  allocation, no clock): the last `N` `(epoch, task_id, code)` events in a
  fixed array, in the node's `VecDeque` flight-recorder role but usable where
  an allocation on the way to a crash is the first thing to fail (OOM,
  firmware). A full tape overwrites its oldest cell, so it always holds the
  last `N` events in order; `last_with_code` walks newest first; `N = 0`
  records nothing instead of panicking. Tests: short tape in event order,
  overwrite at capacity, `N = 0`, newest-match search direction, and `clear`
  rewinding the cursor.
- `AimdLimit` (`policy`, core, `Copy`, 16 B): additive increase /
  multiplicative decrease for a concurrency ceiling, so the limit converges
  on what the downstream sustains instead of a build-time guess. `on_success`
  adds `step` up to `max`, `on_pressure` keeps `keep_percent` of the ceiling
  and never drops below `min`; the constructor clamps `keep_percent` to
  `1..=99` (0 collapses to `min`, 100 never shrinks — neither is a
  decrease), `max` to at least 1 and `step` to at least 1. Fed one outcome
  per window, never one per admission. Tests: the ceiling, the floor, and a
  broken policy being clamped.
- `jitter_ms(base_ms, spread_percent, salt)` + `Backpressure::jittered(..)`
  (`policy`, core, no RNG, no clock): a symmetric ±`spread_percent` band
  around the node's advice, offset by the SplitMix64 finalizer over a
  caller-supplied salt. Same salt, same delay — deterministic and testable;
  distinct salts spread a herd. `spread_percent == 0` returns the base, and
  `salt == 0` lands on the low edge (documented, not treated as neutral).
  `Backpressure::jittered` moves only `retry_after_ms`; depth and kind stay
  the diagnosis. Tests: determinism, band membership and symmetry, the
  disabled cases, no wrap near `u64::MAX`, and a reading that moves only the
  delay.
- `RankedNode<const RANK: u8>` + `RankedSet<const CAP: usize>` +
  `RankedEntry` (`rank`, `std`): teardown order carried by the type instead
  of by a runtime `rank: u8` argument every call site can get wrong. Higher
  `RANK` stops first, ties keep insertion order, and the set sorts at insert
  (one backward shift in a fixed array) so a stop loop reads front to back
  with no sort and no allocation. A full set refuses with
  `RankedSetError::Full` and keeps its order — evicting would silently drop
  a stop step. The rank becomes data only on admission (`RankedEntry::rank`),
  because one set holds entries of many `RANK` types. Tests: ordering by
  rank rather than registration, tie stability, refusal on a full set, and
  the rank being a type parameter.
- `Rotation` + `RotationPolicy` + `RotationStep` + `RotationHandoff`
  (`supervisor`, `std`, all `Copy`): preventive rotation. `MemoryPolicy`
  says when memory is a problem; this says what to do while there is still
  headroom. The first soft sample opens `grace_ms` in which the child may
  still drain itself and exit on its own path; the deadline is fixed there
  and never extended by later samples, and a sample below soft closes the
  window, so a spike that recovers never rotates. A child still alive at
  the deadline gets a standing `Rotate` order (a missed tick cannot read an
  overdue child as healthy). `handoff` then takes the last verified 64 B
  digest off the retired drain, bumps the generation and counts the
  rotation in one call; `Supervisor::spawn_successor` spawns the successor
  with that digest on stdin — or a NULL stdin (immediate EOF, never a
  block on the inherited terminal, never a hybrid state) when the child was
  killed before publishing a complete three-frame digest. `max_rotations`
  (`0` = unlimited) bounds the churn, and a `Hard` sample is never a
  rotation trigger — that path belongs to `MemoryPolicy::should_kill`.
  Tests: window boundary, no deadline extension, recovery below soft, hard
  path, budget exhaustion, unlimited budget, disabled policy, an unplanned
  death that keeps the budget, digest handoff, torn digest, and two real
  successor processes (digest bit-exact on stdin / immediate EOF).
- `SnubberNode::rollback_budget_ms()`: the budget the node was built
  with, `0` when the clock is unarmed. The observer no longer has to keep
  its own copy of a number the builder owns — that copy is how a watcher
  ends up timing bodies against a budget no node ever armed.
- `watchdog::poll_rollback_node(&node)`: the same read as `poll_rollback`,
  timed against the node's own budget. This is the form a supervisor tick
  should call; the 0.6-shaped `poll_rollback(&node, budget_ms)` stays
  exactly as it was (a public signature is a contract, and the semver gate
  treats an arity change as breaking even under the 0.x minor rule), so
  the threshold can come from the caller but the default can no longer
  drift from the builder.
- `LeakWatch<const N: usize>` + `growth_crosses(growth_kb, trip_kb)` in
  `memory` (core, `Copy`, 96 B at `N = 10` on 64-bit, 88 B on 32-bit): the leak is a DERIVATIVE,
  not a level. `push` returns `Some(newest − oldest)` only when the ring
  is full and every sample beats its predecessor; one sample below its
  predecessor clears the window, because a healthy process oscillates.
  `N` and the trip mark stay caller policy (`N = 0` never reports,
  `trip_kb == 0` disables the verdict). The crate still measures nothing:
  the caller feeds one external sample per tick. Tests: partial window,
  full strictly-rising window, wrap-around recompute, one dip, `N = 0`,
  the trip mark as a growth, and the two composed. Doc-synced into
  `USER_GUIDE.md` §6 and the quick reference; `INVARIANTS.md`
  Invariant 8 states the rule.
- Contended bench row `enter_erased_holding_auto + commit (6 threads)`:
  the holding erased path had no saturation number, so its cost under
  contention was unquoted. Measured 2026-10-29 on the same host and
  settings as the 2026-10-26 table: 1157.9 / 1180.2 ns on two full runs
  (~1158 ns published in `BENCHMARKS.md` and the evidence snapshot).

### Changed

- `watchdog::poll_rollback_node(node)` is the form a supervisor tick
  should call: it reads the node's own budget. `tests/rollback_guardrails.rs`
  pins both directions (unarmed node → `None` even with a caller budget;
  armed node → `budget_ms` equals the builder's), and NanoClick's 1 Hz
  watcher and release latch were migrated to it.
- `tests/doc_sync.rs` now pins bench row LABELS, not only numbers. A
  wrong label (`enter_erased_auto` naming the `probe_erased_auto` row)
  survived the 2026-10-28 doc fix because the exporters carried a third
  copy of every label: the next bench run would have restored it. The
  gate reads the literal closures out of `benches/admission_bench.rs`,
  requires every label to name a function its closure actually calls,
  requires both exporter maps to agree, and requires the artifact and
  `BENCHMARKS.md` cells to start with that label (or the Criterion key).
  It catches wrong NAMES, not imprecise prose.

### Fixed

- A `#[cfg(test)]` block in `src/tape.rs` collected into a `Vec`, so the
  core-only lane (`cargo test --no-default-features --lib`) did not compile
  while every default-feature run passed; CI caught it after the release
  cut. The assertions now compare against fixed arrays through
  `Iterator::eq`. Gate 5 runs that lane on the host before the bare-metal
  compile in both the `.sh` and `.ps1` flavors, so a std type in a test block
  can no longer ship from a locally green tree: injecting the `Vec` back
  fails the gate with `core-only unit tests do not build or pass`.

## 0.7.0 (2026-10-28)

Four seams the first consumer had already worked around in application
code, now typed by the crate: a CPU sampler that can read per-thread
state, a core liveness witness with no OS handle, an opt-in preemption
policy, and an erased admission that can actually hold the ceiling. The
API is additive except for the erased names, which keep their old
spellings as deprecated aliases; core/bare-metal and the zero-dependency
manifest are unchanged.

### Added

- `TrackedGuard::with_cpu_sampler_shared(Arc<dyn Fn() -> u64 + Send + Sync + UnwindSafe + RefUnwindSafe>)`:
  the CPU sampler may now capture state (a thread handle, a worker's own
  counter) instead of being a plain `fn() -> u64`. Same arming law — the
  sample is taken on attach and every verdict measures a delta — and the
  shared sampler wins when both are attached. `with_cpu_sampler(fn)` is
  unchanged and still allocates nothing. `node` is `std`-gated, so the
  `core`/`alloc` lanes never see the field; `TrackedGuard<fn()>` grows
  304 → 320 B (measured, `tests/guard_sampler.rs`), the price of one fat
  pointer. Tests: capture-aware SPIN and SLEEP verdicts, the size ceiling,
  a compile-time assertion that `TrackedGuard` keeps `UnwindSafe` +
  `RefUnwindSafe` (the auto-trait bounds are part of the sampler type — a
  bare `dyn Fn` strips both), and a text tripwire that no unguarded
  `pub use node` enters `src/lib.rs`.
- `sentinel` module (core): `ProcessWitness` / `NoWitness`, `SentinelSample`,
  `SentinelConfig` and `Sentinel`, plus the pure rule `classify_liveness`.
  A supervised process can now report `Alive`, `Silent { idle_ms }` or
  `Dead { armed }` without the crate opening a handle: the OS adapter is
  application code, like `OrphanGuard`. `None` from a witness means
  "cannot observe", never "dead"; the grace comparison is strict
  (`idle_ms == grace` is still `Alive`) and `idle_grace_ms = 0` disables
  `Silent` only. Core-only: no clock, no allocation, no `std`. Unit tests
  run in the `--no-default-features --lib` lane.
- `PipeDrain::armed()` (non-consuming peek at the rescue slot) and
  `PipeDrain::sentinel_sample()` (one `SentinelSample`, `witness_alive`
  is `None`), plus the public `await_post_mortem(&drain, eof_grace_ms)`
  that `run_loop` now calls instead of its inline loop. An application
  with its own supervisor no longer re-derives the EOF-grace rule — and
  can no longer lose the last `RECOVER` token by taking the slot too
  early. `tests/sentinel_pipe.rs` proves the late-token rescue.
- `PreemptPolicy` on the builder: `BackgroundOnly` (default, the Phase 1
  law — only `Critical` knocks, only pure-`Background` occupancy) or
  `StrictSenior` (any lane knocks every strictly junior lane: `Normal`
  over `Background`, `Critical` over `Background` + `Normal`). Both stay
  cooperative: one request, caller retries, victims yield through their
  own conduit. One default-behaviour fix rides along —
  `preempt_requested` now clears when the node fully drains
  (`in_flight == 0`) instead of on the first `Background` settle, so a
  late or unpolled victim cannot silently swallow the request. New
  diagnostics: `SnubberNode::preempt_policy()`. Tests:
  `tests/priority_preemption.rs` (4 added, the three Phase 1 tests
  unchanged).

### Changed

- **Erased admissions split by name.** The probe path is now
  `probe_erased` / `probe_erased_auto`: it releases the bulkhead slot at
  entry, exactly as `enter_erased_auto` always did — same code path, an
  honest name. A slot that is held until settle is a separate entry,
  `enter_erased_holding` / `enter_erased_holding_auto`, so
  `max_in_flight(N)` becomes a real ceiling over LIVE erased
  transactions and `commit()` / `abort()` / `Drop` each release exactly
  one slot and wake one parked `enter_async` waiter. Before → after:

  | 0.6 name | 0.7 name | Behavior |
  |---|---|---|
  | `enter_erased(epoch, task_id, rb)` | `probe_erased(epoch, task_id, rb)` | unchanged: slot released at entry |
  | `enter_erased_auto(rollback)` | `probe_erased_auto(rollback)` | unchanged: slot released at entry |
  | — | `enter_erased_holding(epoch, task_id, rb)` | new: slot held until settle |
  | — | `enter_erased_holding_auto(rollback)` | new: slot held until settle |

  `enter_erased` / `enter_erased_auto` stay as `#[deprecated(since =
  "0.7.0")]` aliases. README gained a "Bulkhead Scope" section,
  `tests/doc_sync.rs` pins `probe_erased_auto` as the canonical target,
  and `tests/erased_holding.rs` (6 tests) pins the holding path:
  ceiling, one release on commit, on drop and on a panicking rollback,
  the probe path unchanged, and conservation. `tests/guard_alloc_budget.rs`
  now storms the holding path too (300k guards per phase, still 0 B net).

## 0.6.13 (2026-10-27)

A patch release of the verification machinery, one teardown ordering and the
docs, two hours after 0.6.12. The public API is unchanged:
`cargo-semver-checks` 0.51.0 against v0.6.12 reports 202 checks pass, 58 skip.

### Fixed

- `scripts/release_gate_verdict.sh` read a `FAIL (...)` line that shared its
  line with the `[n/7]` progress prefix as a non-failure, and accepted a
  tolerated semver SKIP as a complete audit. The scan now matches the `FAIL`
  token anywhere on the line, requires the gate's own final verdict, and
  rejects exit 0 that still carries a SKIP. Ten synthetic logs pin the
  matrix, including `FAIL (` plus a tolerated SKIP -> exit 1.
- `ResumeFuture::drop` removed its waker under the queue mutex and dropped it
  inside the same critical section. Removal stays under the lock (it is the
  dedup boundary); the drop now runs after the guard is released. A probe
  waker whose `Drop` calls `try_lock` proves it: `left: 2` on the old
  `retain`, `1` after the fix.
- `friction_wait_ms` (sync and async twins) computed `depth * cap` in u64:
  `max_wait_ms = u64::MAX` panicked in debug and wrapped in release. Both use
  u128 intermediates and `saturating_add` now; a regression holds a slot at
  `u64::MAX` and asserts the ceiling is returned exactly.
- Gate 6 reported every non-zero verifier exit as "breaking API change". CI
  hit this false verdict for real: cargo-semver-checks 0.48.0 parses rustdoc
  JSON v56/v57 only, stable 1.99 emits v61, so the tool never ran. The gate
  now classes 0 clean / 1 semver violation / 2 gate misconfiguration /
  3 verifier could not run, and `check_compile_gates.{sh,ps1}` names the
  class; a legacy 0.48-style exit 1 is split by the `--- failure <lint>`
  report heading.

### Changed

- `cargo-semver-checks` is pinned to 0.51.0 in both CI install steps (quality
  and Windows parity): it parses rustdoc v57/v60/v61.
- The compile gates print `PARITY` only after a clean failure tally, so a
  failed audit never ends with a complete-looking fingerprint; a tolerated
  local semver SKIP still prints it after the reduced-coverage verdict.
- The suite floor moves 300 -> 450 with an ignored ceiling of 8 (measured
  suite: 467 passed, 7 ignored, 67 result lines).
- CI gains a real 32-bit runtime lane: `frame_fuzz` runs on
  `i686-pc-windows-msvc` (WoW64), reproduced locally; the quality job keeps
  the i686 compile check.
- `benches/admission_bench.rs`: `drain_sync` verification left the timed
  window, while `feed` assertions stay inside it because the bench-hygiene
  gate requires every timed `feed` to assert its parsed frame count.

### Documentation

- `OP_STATE` packaging is documented as 24/24/16 bytes (frames 0/1 carry 24
  digest bytes, frame 2 carries 16), matching `drain.rs` and `supervisor.rs`.
- `SafeLockExt` describes its poison tick as best-effort: skipped while the
  ledger lock is held, under-reporting by design.
- `Protected::abort` keeps a structural guard invariant
  (`expect("protected guard invariant")`) instead of fabricating an empty
  `TransactionHeader`.
- Bench topology statements match the harness: contended rows are 6
  concurrent OS threads with no CPU affinity pinning, and the SPSC bridge is
  a two-thread handoff, not an inter-core bus measurement. `BENCHMARKS.md`,
  `docs/USER_GUIDE.md` and the bench comments say the same thing.

## 0.6.12 (2026-10-27)

Rollback bodies are named, budgeted and observable from outside the node
lock; the false "rollback re-entry deadlocks" law is gone. No existing
public signature changed — the new surface is additive (`#[non_exhaustive]`
enums, new methods, new `RollbackPhase` fields). `SnubberStats` keeps its
0.6.11 shape: it is exhaustively constructible, so the rollback columns
live on `RollbackPhase` instead of growing that struct.

### Fixed

- The User Guide claimed that calling back into the same node from a
  rollback body "deadlocks". Measured on all three paths it does not: the
  ledger lock is released before the body runs. The guide now states the
  measured behavior (sync refuses at capacity, async parks, erased scopes
  are granted), and `tests/doc_sync.rs` fails if the myth returns.
- A slow rollback left no trace (`last_fault: None` after 400 ms). It now
  lands in `RollbackPhase::stalls` / `max_ms` and — when
  the body RETURNS past the budget — in
  `reported[FaultKind::RollbackStall]`, `last_fault` and the flight ring.
  A body that panics mints no verdict: an unwind is not a measurement.
- `tests/lock_hierarchy.rs` now proves what Invariant 6 only asserted:
  every rollback invocation site (13, inventory count asserted) runs with
  the node ledger lock released.

### Added

- `SnubberNode::rollback_phase()`: lock-free view (`active`, `epoch`,
  `task_id`, `elapsed_ms`, `budget_ms`, `max_ms`, `stalls`, `reentries`)
  answerable from any thread while a body runs.
- `SnubberNodeBuilder::rollback_budget_ms(n)`: arms the phase clock. The
  default stays clock-free — two atomic writes per body, no clock read.
- `watchdog::poll_rollback(&node, budget_ms) -> Option<RollbackStall>`:
  a pure read (no lock, thread or allocation) that books nothing. The
  observer supplies the cadence; the node supplies the clock, so an
  unarmed node honestly returns `None` instead of inventing age.
- `RollbackReentrancy::{Allow (default), Refuse}` plus
  `SnubberNodeBuilder::rollback_reentrancy(..)`: `Allow` keeps 0.6.x
  behavior and counts re-entries in `RollbackPhase::reentries`;
  `Refuse` returns `EnterError::RollbackReentrant` before any lock on the
  same thread (sync and async), other threads unaffected.
- `FaultKind::RollbackStall` (14th kind, `Warn`, metric tag
  `rollback_stalls_total`), `StallKind::RollbackStall` and
  `classify_rollback(elapsed_ms, budget_ms)`.
- `examples/20_rollback_budget.rs`: a rollback body that re-locks a held
  mutex, named from outside the lock; the example exits while its worker
  stays wedged.

### Changed

- `SnapshotV1` is v6: the per-kind `reported` tail grew 13 → 14 for
  `RollbackStall`. The 512 B frame contract holds (330/508 B used); older
  frames refuse as `BadVersion` instead of half-parsing.
- `StallKind::RollbackStall` is declared LAST (after `DeadlockStall`), not
  between `CpuSpin` and `DeadlockStall`: inserting it there shifted
  `DeadlockStall` from 3 to 4, which `cargo-semver-checks` reports as
  `enum_no_repr_variant_discriminant_changed`. Appending keeps every
  0.6.11 discriminant (and any caller-side `as` cast) where it was.
- The three rollback counters do NOT join `SnubberStats`: that struct is
  exhaustively constructible in 0.6.11, so any added field — public or
  private — is a `constructible_struct_adds_field` break. `stalls`,
  `max_ms` and the new `reentries` are read from `rollback_phase()`, whose
  shape is free because the type does not exist in 0.6.11.
- Docs carry the rules CI taught us: README's guarantee list names the
  rollback view, the guide's quick-reference table gains `rollback_phase`
  / `rollback_budget_ms` / `rollback_reentrancy` / `poll_rollback` rows
  (layer column pinned by `tests/doc_sync.rs`), and Invariant 12 states
  "append enum variants last" and "never add a field to a constructible
  struct — publish a new `#[non_exhaustive]` view".
- The guide gained a "Host runtimes" section stating the four integration
  laws without metaphors or numbers: a cancelled await books
  `FaultKind::ImplicitDrop` (cancellation is not a clean abort — expected
  timeouts are decided inside the guarded future, and `checkpoint` names
  the stage if one still unwinds), a blocking rollback is budgeted and
  polled from outside, Rayon's rollback runs after the join and the panic
  still reaches the caller, and `SafeLockExt` keeps the same `Mutex` with
  a best-effort counted recovery whose data needs revalidation. A
  doc_sync oracle pins the whole section plus the "does not replace
  `Mutex`" law in README and guide; the negative proof (an extra
  "replaces `Mutex`" line) fails with the cross-doc tripwire.

### Tests

- `tests/rollback_guardrails.rs`: 15 tests plus one `#[ignore]`
  subprocess canary pin the measured re-entry law, the held bulkhead slot,
  the phase view, the budget verdict, the re-entrancy policy and the
  outside watchdog. The canary now requires the child to name its own
  `RollbackStall` before the parent kills it. The taxonomy test also pins
  the 0.6.11 `StallKind` values (`0..=3`) as a local oracle for
  `enum_no_repr_variant_discriminant_changed`: moving `RollbackStall` back
  between `CpuSpin` and `DeadlockStall` fails it with `[0, 1, 2, 4, 3]`
  (injected, observed, reverted byte-for-byte).
- Suite 446 → 465 passed (67 result lines); `scripts/release.sh` runs the
  rollback canary as an ignored release lane, and a lane that executes
  0 tests fails the release.

## 0.6.11 (2026-10-27)

Audit-3 closeout (PLAN_AUDIT3 findings K1/K2, H1–H7, D1–D4; D5 was
dismissed after re-checking the examples). No API changes; the public
surface, wire format and telemetry layout are untouched.

### Fixed

- Panic-macro discipline is a compiler oracle now: `src/lib.rs` carries
  `#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)]`, so
  an `unwrap`/`expect`/`panic!` in ANY library function — including
  helpers called while the node mutex is held — fails the clippy gate.
  The old Gate 3 text scan saw only three function bodies; its scans for
  those macros were removed (the remaining Gate 3 scan keeps the
  allocation/formatting half — `format!`/`print*` under the lock — which
  has no stable lint). The seven legitimate `expect` sites (protected
  resource invariant, pre-lock rollback take, async single-settle) carry
  `#[allow(clippy::expect_used)]` with their reason; the eight internal
  test modules allow the panics they deliberately exercise. MSRV 1.70
  library lanes (`cargo check --lib`, core/alloc/std) unaffected.

- Gate 2's counter scan scope is derived at run time from `pub struct
  SnubberStats` (every `pub u64` / `pub [u64; N]` field) plus `in_flight`,
  in both the POSIX and PowerShell flavors; the hand-maintained 15-name
  list it replaces had already drifted (`poisoned_rejected` is written by
  the node but was not listed, so a bare `+=` there passed silently). The
  derived set is 31 names — `PARITY: ... counters=31 ...` now follows the
  struct, so a new ledger bucket is covered without editing any script.
  Proven by injection: `pulse_stalls += 1` fails (the old list missed it),
  a fresh `pub fuzz_probe: u64` field with a bare `+=` fails with no list
  edit anywhere, both revert green.

- The duplicated bench literals left the docs: the README/GUIDE
  cross-check (`test_bench_numbers_agree_across_readme_and_guide`, 20
  hard-coded tokens) is replaced by
  `test_bench_numbers_match_evidence_artifact` in `tests/doc_sync.rs`,
  which compares both docs against the committed Criterion snapshot
  (`docs/evidence/2026-10-26_bench_snapshot.md`): every `~<number> ns/µs`
  citation must round or truncate to an artifact row (derived
  per-frame/per-lane figures and qualitative `~0` are skipped by rule),
  and a row cited by both docs must be cited with a common value. The
  old test went silent the moment both docs carried the same stale
  number — the new one fails that injection, and fails a one-sided
  wrong value too. Audit found nine stale citations (README `~94/~52/
  ~126` vs measured 93.3/51.2/125.1; GUIDE additionally `~8.0/~21.5/
  ~152/~546` vs 7.9/21.7/156.0/542.2); all docs now quote the artifact.

- The release-tag gate only accepts "marked Unreleased" when the
  `## Unreleased` heading sits above the version's own section with no
  other section heading between the two: a stale marker below the
  section (or inside an old section's body) no longer satisfies the
  gate. The `.ps1` compile-gates battery scans metaphors
  case-sensitively, matching the POSIX gate's `grep`.

- A guard with no watchdog armed takes no admission stamp
  (`needs_stamp`): `armed_at_ms` is written only when a deadline exists,
  and the passthrough dummy never reads the clock. `node.enter + commit`
  drops 124 → ~91 ns, the passthrough canary 96.5 → ~55 ns (50-sample
  Criterion runs, 2026-10-27). The documented cost: `FaultRecord::elapsed_ms`
  and `GuardSnapshot::elapsed_ms` are `0` for guards without a deadline;
  the timing contract is still pinned by a deadline-armed timeout test.
- The token bucket can no longer be refilled twice for the same wall
  time. `now_ms()` is read before the node mutex, so two admissions can
  reach the lock out of order; the old code then wrote the older stamp
  into `rate_last_ms`, and the next admission counted the interval
  again, admitting one extra burst of `rate_per_sec`. The refill now
  lives in one helper that only moves the stamp forward
  (`src/node.rs::refill_tokens`), shared by the sync and async paths and
  pinned by `bucket_stamp_never_moves_backwards` (fails on the old
  formula with `stamp rewound: 900 != 1000`).
- `EnterFuture` honours the documented eviction verdict: when the waker
  queue entry it owns has already been retired by an `EvictOldest`
  evictor, the next poll returns `Ready(Err(EnterError::QueueFull))`
  instead of re-parking into a fresh slot (which burned capacity and
  could evict a bystander). The entry flag is read under the lock that
  stamps it; a settle pop leaves it clear, so that re-park stays honest.
- The ISR shed counter saturates at `u16::MAX` instead of wrapping to
  zero — a shed count of 65,536 no longer reports "0 shed". Implemented
  as a `compare_exchange_weak` loop (no deprecated `fetch_update`, MSRV
  1.70 intact) and pinned by a 65,536-push test.
- Per-lane counters and admission hooks clamp with
  `Priority::MAX_INDEX` and `u32::try_from(..).unwrap_or(u32::MAX)`
  instead of the literal `min(2)` and an `as u32` truncation, so the
  bound follows `Priority::COUNT` and an over-large in-flight reading
  cannot wrap.
- The supervisor no longer clamps an out-of-range `OP_STATE` sequence id
  to chunk 2: a frame whose `task` is not 0/1/2 is malformed and is
  dropped, instead of overwriting the tail chunk and its authoritative
  full-digest CRC.
- `lock_poison_tolerant` documents why skipping `hard_clamp_slots` on the
  recovery path is safe (a foreign mutex poison cannot tear `NodeInner`;
  the holder finishes its own mutation, and `lock()` clamps on its own
  poison path).
- A `core`-only build is warning-clean again: `Priority::MAX_INDEX` was
  `dead_code` without `std`, so the const-assert block now pins
  `Priority::MAX_INDEX + 1 == Priority::COUNT` (the lane table's last
  dense index) and the constant is used in every feature combination —
  no `allow(dead_code)` waiver.
- Sync admission no longer reads the OS clock when the token bucket is
  disarmed. `7481e9a` hoisted `now_ms()` out of the mutex unconditionally
  to keep clock reads off the lock, which made every default admission
  pay one clock read; the bucket's arming is now mirrored outside the
  mutex (`SnubberNode::rate_per_sec`) and the stamp is taken only when a
  token is actually checked. Full 50-sample bench on the same machine:
  `node.enter + commit` 126.0 → 166.2 → 124.2 ns (baseline → regression →
  fix); `enter_erased_auto` 208 → 243 → 205 ns.

### CI and release gates

- The declared MSRV is now built. Every lane used `@stable`, so
  `rust-version = "1.70"` was an unverified claim; a new `msrv` job checks
  the library on Rust 1.70 in three shapes (core, core + alloc, std).
  Proven locally with `cargo +1.70 check --locked --lib` (all three
  green) and a negative probe: a temporary `LazyLock` fails on 1.70 with
  `E0658` (`lazy_cell` unstable). The guide now states the honest scope —
  the dev graph (criterion → clap) needs Rust 1.74+, so tests and benches
  are outside the floor and this lane deliberately does not use
  `-D warnings` (linting stays in the stable quality job; 1.70's
  dead-code lint disagrees on cfg-dependent items).
- `scripts/check_api_diff.ps1` no longer hard-fails when the baseline tag
  is HEAD (the release commit itself): it falls back to the previous tag,
  mirroring the `.sh` gate, and fails only when no previous tag exists.
  `check_compile_gates.ps1` Gate 6 delegates to that script instead of
  duplicating the rule.
- The stress harness refuses to run an external supervisor in CI
  (`CI=true/1` for `.sh` and `.py`; `.ps1` fails on any skip in every
  environment): without a launched child there is no pid for the
  RSS/fd/exit gates, so the run would report without leak evidence.
- `scripts/release.sh` no longer lets a tolerated semver SKIP hide a real
  gate failure. The verdict moved into `scripts/release_gate_verdict.sh`,
  which fails on any `FAIL:`/`FAILED` line or unexpected SKIP before it
  considers the local-only semver SKIP; a non-zero gate exit with no
  tolerated SKIP fails too, and a missing `PARITY:` fingerprint now stops
  the release instead of being grepped with `|| true`. Proven against
  crafted logs: semver-SKIP + `FAIL:` → rc 1, foreign SKIP → rc 1,
  opaque exit 1 → rc 1, tolerated SKIP alone → rc 0 with WARN.
- Gate 2 and Gate 7 of `scripts/check_compile_gates.sh` no longer abort
  on a clean scan. Both did `HITS="$(grep …)"; rc=$?` under
  `set -euo pipefail`: a zero-hit grep killed the script before `rc=$?`,
  so the `OK` branch (and the `PARITY:` line) never printed and the audit
  silently did its best impression of a passing gate. The scans now keep
  their exit code with `|| rc=$?`; proven by running the gates on a tree
  with every masking comment removed — both print `OK` and `PARITY:
  gates=7 counters=15 functions=3 metaphors=5` (before the fix the same
  tree exited 1 with no output at all).
- `termination-smoke` no longer hangs. The test used to launch the
  supervisor itself and then pass `--external-supervisor` (`.sh`) or
  nothing (`.ps1`), which tripped the CI `--launch` gate; the harness
  exited, the supervisor blocked in `child.wait()` waiting for kills that
  never came, and both matrix jobs burned the 20-minute job timeout. The
  test now spawns only the harness with `--launch` / `-Launch` (profile
  debug, matching its own build) and waits on it through a hard deadline,
  asserting its exit status — a refusing or wedged harness fails the lane
  in seconds. The dead `--external-supervisor` flag is removed from
  `stress_harness.sh`; kill-only mode still exists for a locally launched
  supervisor. Measured locally: 25 kills, verdict PASS, harness 0.9 s,
  lane 2.3 s (CI=true: 4.3 s) against the old 20-min cancel.
- The three Miri jobs compile with `RUSTFLAGS="-D warnings"` (on top of
  the existing `-Zmiri-strict-provenance`), so nightly-only lints fail
  the lane instead of scrolling past. `scripts/release.sh` now passes
  `--locked` to `cargo clippy` and `cargo publish --dry-run`, matching CI.
- The core-only lane now denies warnings. Gate 5 in
  `check_compile_gates.{sh,ps1}` and the two `--no-default-features`
  steps in `ci.yml` run under `RUSTFLAGS="-D warnings"`, so a warning on
  bare `core` fails the gate instead of printing and passing. The `.ps1`
  gate saves and restores the caller's `RUSTFLAGS`.

### Documentation

- Public docs no longer name things that do not exist: the bench label
  map and README use the real `success_rate_per_mille`; `rate_per_sec`
  documents its own `RateLimited` column instead of `BulkheadFull`;
  `queue_capacity` is labelled as the alias of the canonical
  `queue_limit`; the async entry module states the real waker-queue
  defaults (`queue_limit` 32, `RejectNew` — not "1024, oldest evicted");
  three dead `docs/FUTURE_TRAPS.md` pointers now cite
  `docs/INVARIANTS.md` (Invariant 3, Verification Protocol); and the
  `no_std` surface names `Protected` as core with `SafeLockExt` as
  `std`. Negative grep (`success_permille`, `FUTURE_TRAPS`,
  `1024, oldest evicted`) is empty; `cargo doc -D warnings` is clean.
- The `no_std` drain quickstart in `README.md` now compiles. It passed a
  `u64` tick value to `PipeDrain::manual_with_clock`, whose argument is a
  `ClockFn` (`fn() -> u64`); README fences are not doctested, so nothing
  caught it. The fixed snippet is duplicated as a doctest on
  `manual_with_clock`, and the badge moved to 428 (401 tests + 27
  doctests, 5 ignored).
- The three pool storm reports are committed under `docs/evidence/`
  (2026-10-26, with a provenance README). README and USER_GUIDE quote the
  committed files — `wall_ms=55/474/194`, 99,628 lease observer samples —
  and say which fields are deterministic counters and which are wall
  clock.
- README explains that `target/bench/snapshot.md` is rendered by
  `scripts/bench.sh` into the gitignored `target/` tree and archived by
  the `bench-full` CI lane; no copy lives in the repository.
- USER_GUIDE states the actual SKIP policies: platform-gated skips print
  and pass locally for `.sh`/`.py` but fail under `CI=true/1`; `.ps1`
  fails on any skip in every environment.
- The layer map is one document again. `src/lib.rs` now describes the
  same five layers as README and the User Guide (Layer 3 is the
  runtime-agnostic async engine, not the `alloc` extensions), states
  that `alloc` upgrades the existing layers in place rather than adding
  one, and the README rows for the supervised entry points, friction
  hooks and `NodeName` carry their real layer (4, 2, 2).
- `missing_docs` is `deny` instead of `warn`: the documented surface is
  already complete, so a new undocumented public item now fails the
  build in every feature combination instead of scrolling past as a
  warning.
- Every layer heading now carries the same canonical name in all three
  public docs (`Core RAII Guard`, `Concurrency Bulkhead`,
  `Runtime-Agnostic Async`, `Process Supervisor`, `Diagnostics &
  Health`); README's Layer 3 was still called "Async Waker Queue".
  `tests/doc_sync.rs` locks the bytes.
- The README benchmark tables are re-measured from two full 50-sample
  runs on 2026-10-26. The provenance paragraph records why the old table
  was not reproducible at its own commit (lock-free rows matched, guarded
  admission rows read 30–40% higher — the clock regression) and the
  contended rows quote full-run artifacts instead of a smoke check.
- The README table now publishes the rows that were measured but never
  listed (Layer 1.5 pulse/ISR, `TaskConduit`, `gateway`, `next_sequence`,
  `stats()`), and `scripts/bench.{sh,ps1}` map all 52 Criterion rows to
  operation labels instead of exporting 34 of them as snake_case names.

### Documentation

- The README latency table drops the `SnubberStats::shed_total` +
  `success_rate_per_mille` micro-bench row (two getter loads, no
  operation to choose); the bench and exporter labels stay. A `doc_sync`
  tripwire fails the suite if a public doc cites `success_permille` —
  a method that has never existed (the real one is
  `success_rate_per_mille`) — or if `src/node.rs` loses either real
  getter.

- The `no_std` clock-injection snippets no longer withhold the signature.
  The USER_GUIDE transport example called
  `PipeDrain::manual_with_clock(app_tick_ms)` with `app_tick_ms` and
  `uart_chunk` undeclared; it now declares
  `fn app_tick_ms() -> u64 { 0 }` and a byte chunk, and the comment names
  the type (`ClockFn = fn() -> u64, NOT a number`) in both docs. A
  `doc_sync` tripwire fails the suite when any public rust fence calls
  `manual_with_clock` without declaring `fn ...() -> u64` in the same
  snippet.

- Bench numbers no longer diverge between docs. The README prose
  (`attach + note_death` ~192/~173 ns, `report()` ~111 ns, lease sweep
  ~517 ns) and 14 USER_GUIDE rows (contended 925/899/146/34 ns, storm
  `wall_ms=486`, transition/priority/auto ~126/~126/~130 ns, gateway
  ~50.5 ns, conflation ~21.6/~16.0 ns, pool rows ~192/~173/~111/~517 ns)
  were stale against the 2026-10-26 Criterion run; every figure now
  quotes that run (`971/923/184/40` contended, `225/187` ambush/escape,
  `107` report, `519` expired_lanes, `474 ms` mixed storm, `90/87/94`
  post-`needs_stamp` entries). A new `doc_sync` tripwire pins 16 shared
  tokens across README and the guide and requires the four dual-site
  numbers (table + prose) twice per doc, so a one-site update fails the
  suite.

- The API & Cost Quick Reference table's `Layer` column is re-audited
  against the guide's own chapter map: 52 rows moved (hang/ISR/pulse
  rows to 1.5, memory/`StateDigest`/orphan/`RestartTracker` rows to 4,
  async admission and `ResumeFuture` to 3, the pool and drain rows to
  4, the §4.8 impedance-bridge rows — conflation, envelope, harness —
  to 4, `SafeLockExt` to 1/`std` (its `protect` module), diagnostics
  rows to 5). `ClosurePolicy` stays 2/`alloc` per the `src/lib.rs`
  layer map. A legend above the table defines the column, and a new
  `doc_sync` tripwire pins 23 representative rows to their layer so the
  column cannot silently rot again.

- The erased-guard bulkhead boundary is stated at preset level: the
  README gained a "Bulkhead Scope (erased guards)" guarantee entry —
  `max_in_flight(N)` bounds concurrent admissions, not live erased
  transactions (`enter_erased_auto`/`spawn_guarded` release the slot at
  admission) — the `enter_erased_auto` doc carries the same note, and a
  `doc_sync` tripwire fails the suite if either disappears.

- `docs/INVARIANTS.md` section 2 gained the "Gate taxonomy": a table
  classifying every compile gate, `doc_sync` check family and the
  test-count badge as either a semantic oracle (compiler, real build,
  real run, committed artifact) or a drift tripwire (text scan standing
  in where stable Rust has no oracle), each with the reason. The gate
  scripts and `tests/doc_sync.rs` headers point at the section. No gate,
  threshold or assertion changed; nothing was deleted — tripwires stay
  because where no oracle exists, a loud drift alarm IS the protection.

- The bench matrices moved out of the selling docs into
  [BENCHMARKS.md](BENCHMARKS.md): the 52-operation table, the contended
  group and the USER_GUIDE quick reference now live in one file, and
  README.md / docs/USER_GUIDE.md keep a link plus the measurement
  conditions. No latency figure remains in README or the User Guide —
  `test_bench_numbers_match_evidence_artifact` now fails the suite if a
  citation reappears there, still checks every BENCHMARKS.md citation
  against the committed snapshot, and compares the two BENCHMARKS.md
  sections against each other per artifact row. The quick-reference
  `Layer` column pin reads the moved table.
- The User Guide no longer narrates release history. The `v0.5` /
  `v0.6.0` header teasers, the version label on the Extensibility
  chapter and the nine `Fixed in …` audit-batch sections are gone; the
  guide now states in its header that it describes the current behavior
  — with no link to this file and no mention of changes at all. The
  audit tables moved verbatim to "Audit-batch fix tables" at the bottom
  of this file, and the EvictOldest one-slot overbooking ceiling is
  stated as current contract in the Layer 2 shed-policy bullet (the
  BENCHMARKS.md link that pointed at the deleted anchor now targets
  Layer 2). A `doc_sync` tripwire fails the suite if the guide carries
  a `Fixed in …` heading, a version-labelled Extensibility heading, a
  `v0.…` header teaser or any mention of `CHANGELOG` again.
- The API & cost quick reference moved back into the User Guide as a
  signature, layer and footprint dictionary with no measurements: the
  measured cost cells were replaced with their structural costs, and
  the no-nanoseconds tripwire keeps it that way. BENCHMARKS.md keeps
  the operation matrix and the contended group (the single numeric
  home); the `doc_sync` layer pins read the guide's table.
- A README audit (readme-forge checklist) fixed four first-screen
  defects: the version stamps `(0.6.0)` / `(0.6.1)` / `(0.6.2)` on the
  Extensibility, Liveness and Audit-Hardened guarantee bullets are gone
  (current state, not history — the same rule the User Guide already
  follows); the `tests-N passed` badge now links to the CI workflow
  instead of an empty `href`; and the demo GIF moved below the fold
  (after Quickstart) off the first screen.
- The termination-storm tables moved out of the README into
  BENCHMARKS.md, and their numbers are re-derived instead of transcribed:
  the old table quoted a 2026-10-22 console run whose raw JSON was never
  committed (and the untracked `target/` copy is gone), so both storms
  were re-run on the same machine (4 lanes × 2,500 = 10,000
  `TerminateProcess`, release profile, 2026-10-27) and the raw
  `multi_lineage_report.json` / `multi_lineage_stats.json` of each mode
  are frozen verbatim under `docs/evidence/` (armed-hold: 23.96 s, 417.4
  kills/s, p50 323.4 µs, 10,000/10,000 ambush; free-running: 14.48 s,
  690.7 kills/s, 1,800 / 67 / 8,133). README keeps only a link;
  BENCHMARKS.md carries the section, including the CI-runner table
  (CI-log figures, marked as such). The guide's storm chapter drops the
  un-derivable 2026-10-22 measured figures (single-lineage 63.7/78.6
  kills/s, 4-lane 390.6/719.8 kills/s, CI rates) and now describes the
  gates themselves, linking BENCHMARKS.md for the numbers. A new
  `doc_sync` oracle derives every headline storm token from the
  committed JSONs at test time and fails on divergence — proven by
  injection (wrong `417.4` → TRIPWIRE → surgical revert → green). The
  storm oracle is the 439th passing test (badge moved 438 → 439, 5
  ignored).
- The README is rewritten from the readme-forge blueprint (write mode)
  rather than patched again: the first screen is now title → one
  guarantee sentence → hygiene line → `scoped_checked` quick start →
  delta → when-not, the ten former guarantee essays are folded into
  eleven bullets under "What it guarantees", and the firmware story sits
  under its own heading after the limits. Measured: prose (excluding
  code, tables and badges) 20,624 → 7,680 characters, whole file 23,112 →
  12,725; prose *lines* read 81 → 104 only because the old file kept
  unwrapped lines up to 1,011 characters. What survived is verifiable
  only: the format ceilings are published constants re-checked in source
  this pass (3 lanes `src/policy.rs:137`, 4 stages `src/node.rs:4562`,
  16 ISR slots `src/isr.rs:30`, 28 B payload `src/drain.rs:17`, 512 B
  snapshot `src/diagnostics.rs:27`, 250 ms EOF grace
  `src/pool/mod.rs:59`, 44 B frame `src/drain.rs:89`, 64 B digest
  `src/supervisor.rs:524`, 16 B envelope `src/envelope.rs:124`), the
  10 000 msg/s → 60 FPS workload is re-derivable with
  `cargo run --example 17_impedance_bridge`, and every measured latency
  left the file (tilde-citation scan: 0 hits; banned-fluff scan: 0 hits).
  All 27 local links resolve, the quick-start signature matches
  `SnubberNode::scoped_checked` (`params, invariant, rollback, work`), the
  `doc_sync` pins (erased-bulkhead scope, layer map, guide anchors) pass
  unchanged at 13/13, and the badge stays 439.
- The first screen now leads with syntax, not with laws: Quick start (demo
  GIF under the snippet) and The delta sit above the eleven guarantee
  bullets. Measured on the rendered file — the first fenced block moved from
  line 69 to line 22, the first `rust` fence from line 77 to line 30, and the
  list lines a reader had to scroll past before any code went 42 → 0. Prose
  weight is unchanged (104 lines / 7,680 characters), and the `doc_sync`
  layer-map and erased-bulkhead pins still pass 13/13: they pin wording and
  format, so reordering a section costs nothing.
- The README sells instead of arguing (owner's copy review, 2026-10-27). Four
  edits: the hook's loose "whoever supervises the work gets a classification of
  what actually happened" is now "the supervising process receives an exact
  post-mortem diagnosis of the failure"; Quick start leads with the two-closure
  `scoped` (`rollback`, `work` — signature verified at `src/node.rs:2490`)
  instead of `scoped_checked` + `snub_check!`, and the invariant-checking form
  is shown one step later in The delta, whose `WITH` block is now one argument
  per line; the six-line erased-guard scope disclaimer is out of the guarantee
  list (it duplicated USER_GUIDE §2.5 "Scope correction"); and the
  "`std` is a real boundary" lecture left "When to use / when not" for the
  `Embedded & no_std` chapter, where the module split and the format ceilings
  (3 lanes, 4 stages, 16 ISR slots, 28 B payload, 512 B snapshot, 250 ms grace
  — all re-checked in source) already live. Prose 104 → 98 lines /
  7,680 → 7,260 characters, guarantee bullets 11 → 10, first `rust` fence at
  line 31, 27/27 local links resolve, banned-fluff and tilde-citation scans 0.
- The badge row is now five instruments in canonical order — GitHub (source
  teleport, because this same file renders on crates.io and docs.rs, where the
  reader is NOT on GitHub), Crates.io, **docs.rs** (was missing entirely;
  `https://docs.rs/snubber/badge.svg` is a live rustdoc-build status, not a
  static pill), CI, license — and the `tests-439 passed` vanity badge is gone.
  The count was a CI-log fact masquerading as a landing-page fact: it duplicated
  the CI badge, needed a hand-edited number or a script run to stay honest, and
  no top-tier crate (anyhow, serde, rayon, tokio, ripgrep) publishes one. All
  five hrefs verified live over HTTPS (crates.io returns 403 to `curl` by bot
  policy, the badge itself is 200). The `#![forbid(unsafe_code)]` / MSRV / `std`
  facts stay in the prose hygiene line rather than becoming a sixth pill.
- The README snippets are now compiled, not eyeballed. `src/lib.rs` gained
  `#[cfg(doctest)] #[doc = include_str!("../README.md")] struct ReadmeDoctests;`,
  so `cargo test --doc` type-checks every runnable Rust block in README.md
  against the real API — the mechanism that would have caught doc bug H5 (a
  snippet with a wrong arity) at build time instead of at reader time. Three
  fences were rewritten to pass it: the Quick start `scoped` block and The
  delta `WITH` block are self-contained `no_run` programs over plain locals and
  one `struct Request { amount: i64 }`, and the `PipeDrain` transport block now
  imports `snubber::PipeDrain` and declares its byte chunk (it previously called
  `feed(uart_chunk)` with no import and no binding). The hand-rolled `WITHOUT`
  half stays illustrative pseudo-code and is the one registered `rust,ignore`
  fence. `cfg(doctest)` keeps the README out of `cargo doc` / docs.rs output;
  docs.rs already builds 0.6.10 at 100% coverage, so the new badge reports a
  live status rather than a new failure. Prose is flat under this change
  (104 → 105 lines, 7,603 → 7,661 characters, measuring non-fence / non-table /
  non-badge lines); the +30 file lines are all inside code fences.
- Registry-side metadata fixed, because the README is only half the landing
  page. `<img src="assets/demo.gif">` rendered on GitHub and nowhere else:
  `cargo package` excludes `assets/` (the GIF is 1.8 MB) and crates.io / docs.rs
  have no repository tree to resolve a relative path against, so the demo went
  to an absolute `raw.githubusercontent.com/Ar3ss12/snubber/main/...` href. The
  manifest's discovery fields were re-tuned against the live crates.io category
  list (`/api/v1/categories`, 58 slugs): `epoch` → `no_std` in keywords (five,
  the cap), and the verified `embedded` category added (four of five) next to
  the crate's bare-metal story. `[package.metadata.docs.rs]` now asks for
  `all-features = true` and `--cfg docsrs`; that cfg is inert until a
  `#[cfg(docsrs)]` gate consumes it, and `feature(doc_cfg)` / `doc_auto_cfg`
  were deliberately NOT added: they are nightly-only, and turning a passing
  docs.rs build red would falsify the badge shipped above.

### Tests

- New `doc_sync::test_readme_badges_are_instruments` pins the row's shape:
  exactly 5 `[![…]](…)` lines, one linking to the repo, the registry, docs.rs,
  the CI workflow and `#license`; no badge may carry an empty `]()`, and no
  badge may publish a test count (`tests-…` / `%20passed`). `doc_sync` 13 → 14.
- `scripts/check_test_count.sh` is retargeted, not deleted: the README has no
  badge to reconcile any more, so it now parses the real `cargo test` log,
  fails on any failure or a parse collapse (the 300-passed floor stays), and
  fails if a numeric test count returns to the README — matching the CI step
  renamed to "Suite Health Gate" and the docs/INVARIANTS.md gate-taxonomy row.
  Negative proof on the injection (a `tests-999%20passed` badge):
  `test_readme_badges_are_instruments` → "TRIPWIRE FIRED: the README badge row
  has 6 badges"; script → "FAIL: README.md publishes a test count again";
  surgical string revert → 14/14 and `OK: suite green and the README publishes
  no test count`.
- The doctest run grew from 27 to 31 fences (30 pass, 1 registered `ignore`):
  the four new ones are the README's Quick start, WITH-delta and `PipeDrain`
  blocks compiling, plus the WITHOUT half standing down.
- Three new `doc_sync` tripwires guard that mechanism rather than its prose,
  because a silently deleted hook costs nothing to notice:
  `test_readme_is_wired_into_doctests` (the `#[cfg(doctest)]` +
  `include_str!("../README.md")` pair must survive in `src/lib.rs`),
  `test_readme_fences_have_a_compile_verdict` (exactly 3 `rust,no_run` fences,
  `rust,ignore` capped at one and still the WITHOUT block, no modifier-free
  fence — a bare fence would execute in CI, and every ignore is unproven code),
  `test_readme_assets_are_absolute` (every embedded `src="…"` is `https://`, and
  a raw.githubusercontent path must exist in the tree at the branch the URL
  names). `doc_sync` 14 → 17.
  Negative proofs, one injection each, surgical string revert after:
  `node.scoped(` → `node.scoped_typo(` in Quick start → doctest E0599
  "no method named `scoped_typo` found for struct `SnubberNode`", `test result:
  FAILED. 29 passed; 1 failed`; absolute GIF href → `assets/demo.gif` and
  `rust,no_run` → `rust` on the transport fence → both gates fire by name with
  their line numbers; `#[cfg(doctest)]` → `#[cfg(anydoc)]` in `src/lib.rs` →
  "TRIPWIRE FIRED: src/lib.rs lost the README doctest hook". After the reverts:
  17/17 doc_sync, 30+1 doctests, full suite green.

- `doc_sync::test_readme_states_erased_bulkhead_scope` became
  `test_erased_bulkhead_scope_stays_documented`: it pinned the README, and the
  owner ordered that paragraph out of the README, so the pin moved with the
  text rather than being dropped — it now requires the same correction in
  `docs/USER_GUIDE.md` ("not a lease on the slot for the worker's lifetime",
  "serialize two live erased workers") plus the unchanged
  `enter_erased_auto` doc window. Negative proof: guide wording changed to
  "…worker's run" → TRIPWIRE FIRED → surgical string revert → 13/13. Suite
  count is untouched (13 → 13, badge 439 passed / 5 ignored).

- New `channel` test closes the senders and asserts the receive side
  settles as `GatewayRecvError::Disconnected`; the snapshot tamper test
  matches the exact `SnapshotError` variants (`BadCrc{want,got}`,
  `BadMagic`, `BadVersion(read)`) instead of a bare `is_err()`.
- Four formerly flaky suites are deterministic now: `checkpoint_budget`
  counts allocations thread-locally (a parallel test thread can no
  longer inflate another measurement's peak); `profiling` replaces the
  1 ms sleep handshake with an AtomicBool handshake;
  `async_gate`'s no-park bound is 500 ms; `affordances` joins the
  paused worker behind a 5 s `recv_timeout` (a deadlock fails in
  seconds, verified by a withheld-resume probe).
- New `isr_bridge` cross-thread FIFO test pushes 10,000 pulse signals
  from one thread through the 16-slot SPSC ring while another pops them,
  asserting opcode/reason/16-bit-sequence order end to end (Miri-scaled
  to 200 pushes; both loops bounded by a 30 s deadline so a lost or
  reordered signal fails instead of hanging). The pressure gauge asserts
  refused pushes, not losses. The suite ships executable coverage for
  the core branches at last: `cargo test --no-default-features --lib`
  and `--features alloc` (19 tests each) run in CI quality, and the
  suite joined the Miri concurrency lane.
- Four gates that could not fail now compare against an independent
  oracle. `conservation_model` drops the
  `admission_total() == started + shed_total()` tautology and checks the
  caller-side ledger instead (folding `evicted` into `shed_total` now
  fails 3 vs 2). `clock_park::no_wdt_feed_is_a_noop` pins a zero-sized
  `NoWdt` and a syscall-free call (a 2 ms sleep in `feed` fails).
  `stress_breaker_churn` replaces `reset_breaker(); assert Closed` with a
  dedicated `trip_after_failures(1)` node that trips, admits one probe and
  closes on commit (a probe that no longer closes reports `HalfOpen`).
  `doc_sync` locks a canonical one-line tagline per layer next to each
  heading in all three docs (deleting one fires the tripwire).
- `tests/state_handoff.rs::out_of_range_state_chunk_is_not_chunk_two`
  (an out-of-range `task` must not promote to chunk 2) and
  `src/isr.rs::shed_saturates_at_the_ceiling_without_wrap`.
- `tests/conservation_model.rs::mixed_policy_columns_conserve_every_attempt`
  drives `EvictOldest` overbooking, the `max + 1` bulkhead ceiling, a
  `Critical`-over-`Background` preemption request, a watchdog timeout,
  commit, planned abort and implicit drop through one node and compares
  every column against an explicit ledger:
  `admission_total() == total_started + shed_total()`, `evicted` and
  `preempted` excluded from the shed side, and `reported[]` verified as
  an alert ledger rather than a conservation term.
- `tests/doc_sync.rs::test_layer_map_is_identical_across_public_docs`
  requires each of the five canonical layer names to appear exactly once,
  byte-for-byte, in `src/lib.rs`, `README.md` and `docs/USER_GUIDE.md`,
  in ascending order; `test_documented_module_paths_exist` fails when
  prose cites a `src/...` module that is not on disk (it caught README's
  `Async Waker Queue` and now guards against stale paths like the old
  `src/async_entry.rs`).

## 0.6.10 (2026-10-26)

Audit-2 closeout (PLAN_AUDIT2 findings F-01..F-26; tag and publish only
on an explicit release order, so this section is documented-ahead of any
tag and the release-identity gate reports WARN until then).

### Fixed

- `SnubberGuard::abort` and `ErasedGuard::abort` now swallow a panicking
  rollback under `std` (`catch_unwind(AssertUnwindSafe(..))`), matching
  the documented contract and the `Drop` path: a planned abort never
  escalates into a double-panic process abort. Without `std` the
  behaviour is unchanged (a rollback panic during unwind aborts the
  process — a Rust rule, documented). `commit` is untouched.
- `PoolLane::note_death` no longer stamps `last_exit`/`last_class` onto a
  successor that attached while the reaper sat in the EOF grace (or after
  that successor's own life and reap advanced the generation). The death
  itself stays counted in the lane counters and returned in `PoolReap`;
  only the "latest" fields belong to the generation that actually died.
- The sync queue horizon is telemetry-only. When live admissions reach
  `queue_capacity`, the node records the `BufferOverflow` gauge
  (`buffer_overflow_total`, console line) but no longer executes
  `policy.action` on the admission that still succeeds. Previously a
  `TripBreaker`/`RollbackAndAlert`/custom policy armed on `BufferOverflow`
  tripped the breaker or latched the UI alert on successful admissions.
  The async `RejectNew` queue-full refusal is a genuine rejection and
  keeps the full policy, including `bulkhead_rejections`.
- Every automatic fault path (guard settle, async TTL timeout, async
  evict-oldest, admission refusals: bulkhead/stale/rate/breaker/poison)
  now bumps `reported[kind]` exactly once via `record_locked`, so
  `metric_samples()` and the console alert see `count >= 1` during the
  incident. The old split (only explicit `report()` and the rate/poison/
  preempt codes wrote the slot) left automatic faults invisible to both
  exporters. `bump_reported` is renamed `bump_column` and books only the
  mechanism column for explicit reports; explicit `report()` and the
  automatic path of the same kind now land on the same column.
- A named `report(FaultKind::BufferOverflow, …)` no longer credits
  `bulkhead_rejections` (a shed/conservation column). A BufferOverflow
  RECORD is capacity telemetry; the sync queue horizon raises it on an
  admission that still SUCCEEDS, so folding it into the shed columns
  broke the conservation law `admission_total() == total_started +
  shed_total()`. The async `RejectNew` queue-full refusal is a genuine
  rejection and still books `bulkhead_rejections`.
- `check_timeout` no longer bumps `reported[Timeout]` by hand;
  `record_locked` owns the slot for every path, so no caller can rewind
  or double a published counter.
- `lock_poison_tolerant` no longer re-locks the node ledger synchronously
  on the recovery path: a caller that held the node lock while recovering
  a poisoned foreign mutex deadlocked on the ledger it already owned.
  Recovery now ticks `poison_recoveries` best-effort via `try_lock` —
  a skipped tick under-reports one recovery; a synchronous re-lock wedged
  the caller forever. The doc comment now says exactly that.

### Documentation

- Every published number now carries a source. The README benchmark
  tables are marked historical (2026-10-24 / 2026-10-25 full 50-sample
  runs, command included); the contended table quotes the archived
  2026-10-25 artifact (925 / 899 / 146 / 34 ns — the previous 918 / 911 /
  140 / 35.5 values match no artifact) and shows the 2026-10-26 smoke
  re-run alongside, with the rule "quote full-run artifacts, not smoke
  checks". Storm numbers now match the 2026-10-25 reports
  (`wall_ms=53/479/199`, 101,290 lease samples) and name their artifacts.
- README no longer names `pool-gates` (an artifact name) as the CI job
  for the pool storms — it is the `release-ignored` job of `ci.yml`; the
  guard bullet no longer claims a `Copy` shell (`SnubberGuard` is not
  `Copy`); `src/lib.rs` says five layers, matching README/USER_GUIDE.
- `docs/INVARIANTS.md`: "four properties" → thirteen invariants (the
  document lists 13); the `mem::forget` example size is corrected to
  1,648 B with the measurement command (`-Zprint-type-sizes`, nightly
  toolchain log) instead of the unsourced 2,288 B.
- Compile asserts added where the docs claim them: `Priority::COUNT == 3`
  and `DEFAULT_EOF_GRACE_MS == 250` are now `const`-checked
  (`src/policy.rs`, `src/pool/mod.rs`).
- USER_GUIDE storm numbers and contended rows synced to the same
  artifacts; `queue_capacity` semantics documented in one place (async
  waker-queue ceiling, sync admission horizon, async `0` → 1 floor).

### Tests

- New `queue_horizon` test pins the documented async asymmetry of
  `queue_capacity(0)`: the waker-queue capacity floors to 1, exactly one
  waiter parks, the second is refused with `QueueFull` and the full
  policy fires (sync `0` means the horizon fires on every admission —
  different semantics, both now tested).
- New `affordances` test proves `lock_poison_tolerant` recovers a
  poisoned foreign mutex while another thread hammers `stats()`: the
  recovery never re-locks the ledger, `poison_recoveries >= 1` and the
  recovered guard reads 0.
- Test honesty (stage 6): `wakes_happen_after_drop_in_node` is now a
  function-scoped order audit (every `notify_all`/`w.wake()` in node.rs
  follows a `drop(inner)` in the same function) instead of a count
  heuristic; the termination example exports `frames_sum`/`arms_sum`/
  `commits_sum` plus a `misclassified_stillborn` contradiction counter,
  and `supervisor_termination` asserts cross-source floors (`arms_sum >=
  ambush + escape`, `commits_sum >= escape`) instead of tautological
  sums; all feed-path benches assert the parse result inside
  `b.iter_black_box` and `bench_hygiene` fails any `.feed(` line whose
  result is not asserted.
- New `tests/rollback_panic.rs`: panicking rollbacks on explicit abort
  return `SnubberEvent::Aborted`, fire the rollback exactly once and
  release the slot (SnubberGuard, node TrackedGuard, ErasedGuard).
  Negative runs verified per root fix (lib.rs, erased.rs): disabling the
  catcher turns the tests red. The erased probe test was updated from
  pinning the old "abort surfaces the panic" behaviour to the
  documented swallow contract. README badge 416 → 419.
- New `supervisor_pool` tests: attach-during-grace (thread + attach
  handshake, no sleep margin) leaves the successor's `last_exit`/
  `last_class` at `None`; a reaper without a successor still stamps its
  own telemetry. Negative run verified: removing the generation/pid
  guard turns the attach test red. README badge 414 → 416.
- New `tests/queue_horizon.rs`: `TripBreaker` and `RollbackAndAlert`
  armed on `BufferOverflow` do not fire on horizon hits over
  `queue_capacity(0)`; the gauge still exports `buffer_overflow_total`
  and the conservation law holds; the async `QueueFull` refusal with the
  same policy still trips the breaker and books `bulkhead_rejections`.
  Negative run verified: restoring `record_locked` in the horizon branch
  turns 2 of 4 tests red.
- New `tests/metrics_reporting.rs`: every automatic path exports exactly
  one metric sample with `count >= 1`, the hook snapshot carries the same
  alert count, named vs automatic reports of one kind agree on the
  reported slot and the mechanism column, and BufferOverflow records
  never enter the conservation law. Negative run verified: removing the
  centralized `reported[]` bump turns 5 of 6 tests red.
- `trap1_no_double_count_implicit_drop_with_reported` now pins the fixed
  contract: one guard settle produces `reported[ImplicitDrop] == 1`
  (previously it pinned the invisible-fault bug as `== 0`).

### Tooling / CI

- The three stress harnesses share one SKIP verdict formula:
  platform-gated skips are printed and allowed locally, but any skip
  fails the run in CI. `stress_harness.sh` counts `SKIPPED` and gates the
  verdict on it unless `CI` is unset; `stress_multi_lineage.py` gained
  the same `CI`-aware rule; `stress_harness.ps1` prints SKIP rows
  (tri-state OK/FAIL/SKIP) and fails the verdict on any skip. Negative
  runs verified against the real verdict lines with synthetic state.
- The Miri leak-lane comment now references the actual exclusions
  (`tests/channel.rs:13` throttle retry, `tests/task_engine.rs:296`
  wall-clock TTL) and documents that the lane intentionally mirrors the
  core suite set — the concurrency suites rely on real-time deadlines and
  process spawns Miri cannot schedule deterministically.
- README no longer claims the heavy kill lanes gate every push: the
  multi-lineage POSIX storm (4×250 armed-hold + 4×500 free-running) and
  a 25-kill termination smoke gate every push/PR; the 200-kill
  single-process harness, the 100-kill PowerShell harness, the Win32
  multi-lineage storm and the full `#[ignore]` termination gate run on
  the weekly schedule or manual dispatch.
- USER_GUIDE documents all three `queue_limit`/`queue_capacity` semantics
  in one place (async waker-queue ceiling, sync admission horizon,
  telemetry-only behavior, and the async `0` → 1 floor).
- `scripts/release.sh` now parses every `SKIP (...)` line in the compile
  gates log and tolerates exactly one, verbatim —
  `SKIP (cargo-semver-checks not installed)`. Any other SKIP fails the
  release; the old condition only checked the presence of the semver
  SKIP, so a combination like "semver SKIP + Gate 5 SKIP" passed.
- Every ignored release lane (`supervisor_pool_stress*`,
  `stress_breaker_churn`, `supervisor_termination`) now requires
  `executed > 0`: a green `0 passed` (renamed test, cfg'd-out module,
  target-filter typo) fails the gate instead of silently passing. The
  same executed>0 check is mirrored in the `release-ignored` and
  `termination-smoke` CI jobs (bash shell on both Linux and Windows).
  Negative proofs: a synthetic log with a foreign SKIP dies; a
  `0 passed` lane log dies; honest logs pass with the executed count.
- README tests badge 404 → 414 (10 new tests from the telemetry and
  queue-horizon fixes); the badge drift gate caught the difference.
- `scripts/release.sh` (plus the new `justfile`) runs the whole release
  gate in one command: fmt, clippy, full suite + doctests + badge drift,
  compile gates, the `#[ignore]` release lanes, the release identity gate
  and `cargo publish --dry-run`. `--fast` stops after the compile gates
  for a pre-commit check. The gap was manual: the 0.6.9 CI failure came
  from a release-only lane that nothing ran before the release.
- The ignored release lanes (pool storms, breaker churn, termination
  smoke) moved from the Stress workflow into `ci.yml`, so they gate every
  push/PR in the main run; the Stress workflow keeps the scheduled storms.
- Miri jobs pin `nightly-2026-10-09` instead of a floating `@nightly`: the
  0.6.9 Miri failure was a std change in a newer nightly, not a repository
  change, so bumping the pin is now a deliberate commit.
- `just check|release-lanes|release|package-dry|publish` wrap the same
  commands in `scripts/release.sh` for humans and agents.

### Tests

- `block_caller_parks_then_admits_freed_slot` no longer bets that a 10 ms
  sleep leaves the freeing commit inside the 50 ms park window. A runner
  can deschedule the committing thread for longer than that margin, after
  which the parked caller legally reports `BulkheadFull` (the CI failure
  was this, not a lost slot: the old shape passed 900 local runs). The
  friction hook now proves the caller reached the full-bulkhead branch and
  blocks until the holder commits, so the re-check after the park always
  sees the freed slot.

### Docs

- `docs/INVARIANTS.md` gains "Test threshold convention: determinism, not
  percentages": volume floors must be tied to the mechanism under test
  (`admitted >= breaker_trips`), never to a share of attempts, and
  best-effort standard-library behavior must not be asserted without
  `cfg(not(miri))`. A companion section, "Test synchronization convention:
  handshake, not sleep margins", forbids sleeping as cross-thread
  synchronization and requires bounded waits.

## 0.6.9 — 2026-10-25

Eighth-audit batch (hook panics, scanner reset order, lock hygiene, honest
tests and benches, CI teeth). No API removals.

### Fixed

- A panicking `friction_fn` / `pressure_fn` / custom backpressure hook no
  longer leaves `half_open_probe` set forever: the probe flag is cleared
  under a fresh lock and the panic is resumed to the caller. A wedged
  breaker used to survive until a manual `reset()`.
- `SnubScanner::push` resets its frame state before invoking `on_token`,
  so a caught panic inside the callback can no longer redeliver the same
  token on the next chunk.
- `publish_fault` swaps `last_fault` and drops the replaced `FaultRecord`
  after the node lock is released; an owned `NodeName` no longer runs
  foreign destructor code inside the critical section. The doc comment
  now also states the one-time `flight` realloc that follows an external
  shrink.
- Re-parking an async waiter replaces its `Waker` with `mem::replace` and
  drops the old waker outside the node lock; `deregister_waiter` removes
  the exact parked entry and drops it outside the lock as well. A waker
  destructor can no longer re-enter or deadlock the node.
- `Conduit` wakes parked futures via `mem::take` (no allocation under the
  wakers lock) and drops a replaced `ResumeFuture` waker after unlock.
- The node reads the clock outside its mutex: rate-limit admission takes
  the timestamp before locking, and `check_timeout` snapshots the settle
  time after rollback but before the fault record is written.
- `PipeDrain::feed` after `finish()` now increments `feeds_after_eof()`
  and reports zero frames for the discarded chunk; the documented clock
  rule matches the code (no clock read under a drain lock).

### Changed

- Documentation names the real receivers and layers: `lane.attach` /
  `lane.note_death` (not `pool.*`), `PipeDrain::{feed, finish, write_to}`
  as `std` transport on top of the `core` scanner, and `pool.report()` as
  one included `Vec<LaneSnapshot>` allocation rather than "no
  allocation". Public accessors for `PoolConfig`, `PoolLane`,
  `PoolReport`, `ExecutionEnvelope`, `ProfileHarness`, `HarnessReport`
  and `ProcessToken::commit` are now listed.
- README bench IDs match the source (`*_threads_6`, `push_pop`,
  `classify_stall_ceiling`), and the latency table carries a measurement
  date, the Criterion command, and the CI artifact lane
  (`bench-criterion-<run_id>`, `scripts/bench.sh --skip-run`).
- Ordering comments now match the code: the gateway depth gauge is
  Relaxed (the authoritative cap is `try_send`; the throttle latch stays
  Release/Acquire), the two free-standing `SeqCst` fences in the erased
  transaction are gone (the ledger mutex is the ordering edge),
  `next_sequence` explains why a Relaxed ticket is enough, and the lane
  `pid`/`drain` pair documents the absence of a panic point between the
  two stores. `task_ttl` is documented as starting at the first park and
  never re-stamping.

### Tests

- New coverage: a winner dropped between settle-pop and re-poll hands the
  free slot to the next waiter; a HalfOpen async probe cancelled in the
  queue does not wedge the breaker; an async admission recovers from a
  deliberately poisoned ledger (`poison_recoveries`, commit,
  conservation). The ISR example now asserts the laser is off after the
  cycle-3 abort as well.
- `stress_breaker_churn` no longer demands that 10% of the storm's attempts
  be admitted. Once the window trips, HalfOpen admits exactly one probe and
  refuses every other attempt, so the lane structurally yields about four
  admissions per trip (release: 301 admitted, 75 trips, 11698 breaker
  refusals). The volume floor is now tied to the churn the lane exists to
  prove (`admitted >= breaker_trips`, `breaker_rejections > 0`) instead of
  to a share of attempts that only held while the storm ran slowly enough
  to admit work before the first trip.
- `fake_waker_identity_matches_allocation` keeps its clone-identity
  assertion only outside Miri. std builds the `Arc` waker and its clone
  vtable as two identical const promotions and relies on LLVM merging
  them, so the clone carries the same vtable pointer natively; Miri never
  runs LLVM and each promotion stays a separate allocation, making
  `will_wake` (best-effort by contract) return false. The engine dedups on
  its own `Arc<AtomicBool>` identity, so no library behavior depended on
  the assertion.

### Tooling / CI

- Both gate flavors print an identical `PARITY:` fingerprint, and a
  Windows CI step fails if the `.sh` and `.ps1` counters diverge; CI
  detection is strict (`CI=true|1` only) in bash and PowerShell.
- New release-identity gate compares `Cargo.toml`, the latest tag and
  `CHANGELOG.md` (warns for a documented-but-untagged version, fails for
  an undocumented one; never creates tags).
- New `miri-leaks` job runs without `-Zmiri-ignore-leaks` over the lib
  and 14 suites; the scheduled `bench-full` job archives Criterion
  output; `termination-smoke` exercises the supervisor kill path on
  Ubuntu and Windows on every push.
- Stress harnesses require `--launch` or an explicit
  `--external-supervisor` under CI; the supervisor test passes the
  latter because it owns the child itself.

## 0.6.8 — 2026-10-23

Seventh-audit batch (core accounting, async liveness, erased slots, honest
examples and gate teeth). Details: USER_GUIDE "Fixed in 0.6.8".

- Conservation is now an API-level invariant:
  `admission_total() == total_started + shed_total()`. `shed_total()`
  counts every first-pass refusal exactly once (capacity, stale, rate,
  breaker, poisoned lock, memory); `evicted` and `preempted` are
  side-events of an admission already in `total_started`, so they no
  longer inflate the shed side. `rate_rejected` is no longer mirrored
  into `bulkhead_rejections`.
- Depth gauge subtracts `explicit_aborts` and `implicit_drops`, so a
  settled transaction never shows as in flight.
- Rate shedding has its own `FaultKind::RateLimited` (index 12,
  `FaultKind::COUNT` 13): a `BulkheadFull` TripBreaker override can no
  longer fire on a paced refusal, hooks and health see the honest event,
  and `rate_rejected` is booked once. `SnapshotV1` bumps to v5 and grows
  the reported tail 12 → 13 (322/508 bytes).
- Admission stamps and fault details are built in PHASE B: every
  rejection arm drops the state lock before `arming.clone()`/`format!`,
  and the rate counter uses `saturating_add` like every other bump.
- Async admission probe state is cleared on every terminal `Ready`
  (spurious re-polls no longer leave `half_open_probe` wedged, and a
  Ready future retires any queue entry it still owns by identity).
  `Drop for EnterFuture` hands the freed slot to the next waiter in
  `deregister_waiter`, so a cancelled task cannot strand a quiescent
  queue; an evictor's verdict clears the flag without waking a phantom.
- `enter_erased` / `enter_supervised_erased` book the success when the
  erased guard's `commit()` runs, never at admission: `committed += 1`,
  one window outcome, streak reset; a guard that never commits cannot
  inflate `success_rate_per_mille`. Rollback books one planned abort
  (`explicit_aborts += 1`, keeping the depth gauge balanced against the
  `total_started` booked at admission) and still re-opens a HalfOpen
  probe.
- Poison recovery: gateway books, conduit drafts and the cancel-reason
  guard recover `into_inner` instead of silently dropping the update
  (`.ok()` issued the notify unlocked, re-opening a lost-wakeup window).
- `Protect` runs the rollback BEFORE taking the resource (same order as
  `Drop`): the closure can still read the protected value.
- `PipeDrain::feed` takes the ingest lock before the EOF check (a
  concurrent close is fully ordered, not half-applied), and the
  injectable clock is read once per chunk OUTSIDE the state lock
  (`apply_token_at`).
- Channel: HWM is computed as `c - c/4` (no overflow at absurd
  capacities) and the throttle depth is loaded with `Acquire` so a
  refusal cannot act on a stale depth.
- Overflow and clamp fixes: `task_ttl` converts `as_millis` with
  `try_from` (saturates, never wraps), restart-window reserve uses
  `saturating_add`, lane histograms are clamped to the aggregate
  `in_flight` after lock recovery, and profile stage slices are clamped
  to `stage_count`.
- Tests, examples, benches: conservation asserted in the invariants,
  bulkhead-ceiling and industrial suites; the pool storms gate app-side
  token receipt and lane lineage (`tokens_seen`, `token_lane_mismatch`),
  so `rescued == ambush` is no longer the only witness; rollback effects
  are observable
  state (DB handles, iron energization, laser latch, real advised sleep)
  instead of counters that can be faked; fake wakers use
  `Waker::from(Arc<dyn Wake>)` (Miri strict provenance); the bit-flip
  fuzzer asserts a non-zero, fully accounted mutant sweep; bench hygiene
  covers `TaskConduit::pair` / `PipeDrain::drain_sync`, rejects
  `std::io::sink()` (a discarding writer understates `write_to`), and
  requires `iter_batched` for per-sample drains so construction stays
  untimed.
- Scripts/CI: a grep error (rc=2), a missing report, a skipped check
  (missing tool or thumb target) and a baseline equal to `HEAD` all FAIL;
  `--locked` on every cargo invocation (thumb gates, publish dry-run);
  `cargo-semver-checks` exposes no `--locked`, so both API gates hash
  `Cargo.lock` around the run and FAIL if it was rewritten; the stress
  harness refuses to publish a verdict when its stats report is missing
  or empty; harnesses fail on zero samples; deadlock literals removed
  from termination reports.
- Settle paths no longer call `mem::forget`: `SnubberGuard` and
  `ErasedGuard` `commit`/`abort` construct their events and let the
  disarmed guard drop normally. The fields were taken first, so the
  forget was harmless, but it skips drop glue for every field — the
  exact shape that leaked one `NodeInner` per transaction from
  `TrackedGuard` before 0.5.2. `#![deny(clippy::mem_forget)]`, a new
  script gate (7/7) and a 250k-guard allocation storm (Layer 1 guards
  owning heap payloads plus the node erased path in commit and abort) keep
  it removed.
- One allocation per erased admission: `ErasedGuard` now holds a single
  boxed `ErasedSettle` transaction instead of separate rollback and commit
  closures, and the node path boxes a transaction that already carries its
  node clone. `enter_erased_auto + commit` measured 301.6 → 207.75 ns
  (two filtered Criterion runs: 209.21 / 207.75 ns mean), with none of the
  settle, abort-bookkeeping or supervisor-token semantics changed.
- Miri runs with `-Zmiri-strict-provenance` in both CI lanes.
- The benchmark exporter publishes only `.../new/estimates.json` (a real
  ns latency): it also published `change/` entries, i.e. a relative delta
  printed as "nanoseconds". CI now runs one bench and greps the exported
  table instead of only compiling benches. The ignored pool storms and
  `stress_breaker_churn` run on every push and PR (`pool-gates`); only
  the supervisor and multi-lineage harnesses stay scheduled.
- Docs: README saturation claim is measured (~1.1M admissions/sec on six
  contending threads), `WorkerPulse` footprint is arch-conditional,
  pool numbers re-measured (attach/reap ~192/~173 ns with the drain built
  outside the timed window, `write_to` ~2.1 ns into a real writer, report
  ~111 ns, lease sweep ~517 ns), the drain and async rows re-measured
  (`PipeDrain::feed` 21.2 → 10.8 us per 256 frames, async ready poll
  ~152 ns, `enter_erased_auto` ~208 ns after the single-box transaction
  replaced two boxes and two `Arc` clones), storm timings re-measured, and the API table
  gains `PoolReap` / `LaneSnapshot` / `PoolTotals` / `expired_lanes` /
  `DEFAULT_EOF_GRACE_MS` / argv-twin rows.
- The POSIX storm harness gates descriptor growth on macOS too: it counts
  `/proc/<pid>/fd` on Linux and parses `lsof -nP -p <pid> -F f` on macOS
  (1 Hz, since `lsof` walks every descriptor), so the four per-lane handle
  checks no longer degrade to platform skips. A skipped check still fails
  the verdict, so the macOS lane is judged on executed checks.
- Two timing-sensitive tests no longer race the clock:
  `spurious_repolls_do_not_reset_the_ttl_clock` ignores Miri and stops
  predicting the poll result from wall-clock time (it accepts either park
  or expiry at the 1 ms-clock boundary and asserts `queue_wait_ms` spans
  from the first park), and `spawn_guarded_binds_thread_guard_leash`
  synchronises through an mpsc handshake instead of a 20 ms sleep.

## 0.6.7 — 2026-10-23

Sixth-audit batch: conduit waker identity, core-exposed drain, honest
bookkeeping, CI/script teeth. Details: USER_GUIDE "Fixed in 0.6.7".

- `ResumeFuture` waker identity is an explicit `Arc<AtomicBool>` flag
  (`Arc::ptr_eq`), not `will_wake`: two futures polled by one task no
  longer cross-match and orphan a sibling's directive-queue entry. Wakers
  are drained from the queue under the lock and woken OUTSIDE it —
  executor code can never run under the conduit's wakers lock.
- The conduit's wakers lock is poison-tolerant (`into_inner` recovery);
  the pause/cancel directive path survives a foreign panic under the
  lock.
- Async queue TTL origin is preserved across spurious re-polls: a
  re-parked waiter keeps its FIRST-park stamp, so a re-poll loop can
  never starve `task_ttl` (regression test:
  `tests/task_engine.rs::spurious_repolls_do_not_reset_the_ttl_clock`).
- `memory_pressure` verdict loads pair with the `Release` store
  (`Acquire`): a pressure refusal can no longer be decided from a stale
  verdict.
- New `drain` module in core: `ProcessToken` / `SnubScanner` /
  `OP_*` / `TOKEN_*` are available without `std` (feed-driven parsing
  on bare metal); `supervisor` re-exports keep every historical path.
- A snapshot const-assert pins the flag region below the CRC region:
  adding `FaultKind`s beyond the wire contract is a compile error, not
  a silent collision.
- Honest refusal buckets in four suites: swallowed `Err(_)` arms are
  gone; every attempt lands in exactly one counted bucket tied to the
  node's own books (`stress_breaker_churn`, `priority_preemption`,
  `transition_orphan`, `industrial`, `bulkhead_capacity`).
- CI: `--locked` on every cargo invocation; a semver-gate SKIP fails
  under CI (`check_api_diff` both flavors); `bench.sh` refuses an empty
  snapshot in every mode and publishes atomically (temp + move).
- Storm harnesses: zero sampling fails the leak gates instead of
  silently skipping them; `stress_multi_lineage.py` reports
  platform-skipped checks as explicit SKIP, not PASS.
- Docs: `failure_rate` documented as a windowed-batch breaker (the
  counters reset after every `window` outcomes — not a continuous
  sliding window); README `no_std`/`alloc` surface list matches the
  module gates; USER_GUIDE cites the TTL regression test and adds the
  `run_supervised_guard_with_grace` / core `drain` API rows.

## 0.6.6 — 2026-10-23

Fifth-audit batch: async liveness, storm-harness hygiene, CI hardening.
Details: USER_GUIDE "Fixed in 0.6.6".

- `ResumeFuture` implements `Drop`: the parked waker is removed from the
  directive queue when the future is dropped mid-`.await` (no leak, no
  stale wake).
- `enter_async_auto` zero-wait re-check no longer refuses a verified-free
  slot: after the post-park admission re-check, a `wait_ms == 0` caller
  (AdviseOnly / Custom pacing) is admitted like any other.
- Async waiter identity is the queue entry itself (own `evicted` flag
  via `Arc::ptr_eq`), not `will_wake` — two `EnterFuture`s inside one
  task no longer cross-match and orphan a sibling's queue entry.
- Async queue TTL now counts from the FIRST park (re-parks refresh the
  waker, not the clock), so queue-wait telemetry and TTL expiry measure
  real waiting time.
- `note_memory_kb` stores the pressure verdict under the bulkhead lock
  (no more out-of-lock window where pressure state could be overwritten
  by a concurrent admission).
- `TaskConduit::update_state` recovers from a poisoned state lock
  instead of silently no-op-ing the update.
- `run_supervised_guard_with_grace`: EOF grace is configurable; the
  pool's `note_death` grace loop backs off with a poll-count bound so a
  non-advancing injected clock cannot spin forever.
- OP_STATE doc corrected to 3 frames; the false-"SNUB"-byte desync
  limitation is documented on `PipeDrain` (wire-format break to fix in a
  major release, not silently).
- Storm harnesses: `stress_multi_lineage.py` kills the lane worker after
  a hard-killed supervisor (no orphaned spinner past `finalized`),
  `stress_harness.sh` traps EXIT/INT/TERM and uses `mktemp` latency
  files; `bench.ps1` refuses to publish an empty snapshot and drops its
  dead `$layer` table; `bench.sh`/`bench.ps1` units unified (`us`).
- Gate scripts: PowerShell flavor is case-sensitive on parity-critical
  gates; the `.sh` Gate 6 no longer swallows the baseline==HEAD warn.
- CI: `permissions: contents: read` on both workflows, `concurrency`
  group + `timeout-minutes` on every CI job, `--locked` on every cargo
  invocation, checkout/upload-artifact re-pinned to current majors
  (v7), and a scheduled/manual Windows lane running the Win32
  `stress_multi_lineage.ps1` storm.
- Tests: `failure_rate` clamp/disable semantics covered (3 new tests),
  `enter_paced_async` both branches (AdviseOnly refusal + admit after
  pace), `print_health` smoke, exact-JSON-number parsing for storm gates
  (`json_num`), token-bucket test de-flaked, storm gate now an
  `#[ignore]` breaker-churn stress; the three numeric storm-gate asserts
  no longer match by substring.
- Docs: erased-guard "iron law" scope correction (the admission probe is
  not a lifetime lease; serialize live workers yourself), wake-window
  semantics in Layer 3, honest `no_std` surface list in the README,
  `PulseTick` reworded as internal, Layer 5 helper exports row.

## 0.6.5 — 2026-10-23

Fourth-audit cleanup batch: every remaining P2/P3 finding closed.

- `OverflowPolicy::EvictOldest` / settle paths / `enter_erased` bulkhead
  semantics: previously implicit behavior is now documented where the
  contract lives (async settle wake window; erased guards are not bounded
  by `max_in_flight` once admitted — enforce an in-flight ceiling in the
  daemon).
- `failure_rate(window, 0)` no longer trips on a fully successful window:
  `percent` is clamped to `1..=100` (`0` reads as "any failure in the
  window trips", not "trip always").
- `PipeDrain::take_armed` / `take_state`: a poisoned lock is recovered
  instead of silently dropping a rescue token (`DrainState` holds no
  tearable invariants).
- `next_sequence` is a pure atomic bump (the bulkhead lock is no longer
  taken to mint a ticket).
- Gate-script hygiene: portable POSIX grep patterns (no `\b` / `\s` /
  `[[:<:]]`), indent-safe `record_locked` extraction, BOM-safe lib.rs
  reads, honest SKIP summary with a skip count, SKIP = FAIL under CI.
- CI: `cargo doc` runs with `RUSTDOCFLAGS=-D warnings`; `Cargo.lock`
  freshness enforced via `--locked`; the PowerShell gate flavor runs on
  the Windows job (with the bare-metal target and `cargo-semver-checks`
  installed there); weekly scheduled re-runs of both workflows; GitHub
  Actions pinned to commit SHAs.
- New tests: `take_stdin_digest` full/torn stdin round-trip, std-side
  contract tests for the firmware-facing `CpuClock` / `IdlePark` /
  `WdtSink` family, a strengthened Condvar-pause regression test.
- Docs: unmeasured cost rows are explicitly marked `structural:`; public
  `CHANGELOG.md` added; API quick-reference rows for `SafeLockExt`,
  `ClosurePolicy`, `TransactionHeader`, `GatewayStats`, `ResumeFuture`,
  `PulseTick`, `LeaseEvent`.

## 0.6.4 — 2026-10-23

Post-release audit strike: one core-concurrency hole and a decorative CI
gate closed with teeth. Details: USER_GUIDE "Fixed in 0.6.4".

- `EvictOldest` overbooking capped at exactly one slot (ceiling `max + 1`);
  beyond it callers are refused with `BulkheadFull`. Before: repeated
  re-booking desynchronized `lane_in_flight` from `in_flight` and
  permanently disabled Critical-over-Background preemption.
- `enter_erased` / `enter_supervised_erased`: the half-open probe settles
  before a panicking rollback resumes — the breaker can no longer weld
  shut.
- Async `EvictOldest` reaches full sync-arm telemetry parity
  (`record_locked` + fault publication + per-kind policy).
- Gate 6 (public API semver) runs for real in CI: full-history checkout
  with tags, `cargo-semver-checks` installed, tag `v0.6.3` as the
  baseline; a SKIP under CI is a failure.
- `stress_harness.sh` kills only identity-verified worker processes
  (image name + monotonic start time).

## 0.6.3 — 2026-10-23

Audit closeout: every finding fixed in one release. Details: USER_GUIDE
"Fixed in 0.6.3".

- `OP_SNAPSHOT` frames are neutral (arm nothing, clear nothing).
- Catastrophic `report()` calls funnel through the same streak trip as
  the guard settle paths.
- Ghost async waiter eliminated: a future admitted on a spurious re-poll
  deregisters its queue entry unconditionally.
- `take_state` consumes the digest; `last_state` is the non-consuming
  peek.
- Generation-0 children get `Stdio::null()` stdin.
- `admission_total` parity between `SnapshotV1` and `SnubberStats` (both
  exclude `evicted`).
- Harness/gate hardening: launch-without-report = FAIL, Gate 3
  empty-extraction = FAIL, line-anchored attribute greps, wedged
  supervisors are reaped and failed.

## 0.6.2 — 2026-10-23

Audit hardening: 13 behavioral fixes. Details: USER_GUIDE "Fixed in 0.6.2".

- Default `BulkheadFull` action is `DiscardSilently` (capacity shedding
  never trips the breaker); an explicit per-kind `BreakerOpen` still sheds
  immediately.
- The HalfOpen probe settles on the erased guard's real outcome.
- `IsrBridge::try_pop` drains malformed cells instead of delivering them.
- One probe at a time in HalfOpen.
- Watchdog timeouts feed the streak breaker.
- A `BulkheadFull` rejection no longer burns the caller's epoch.
- Custom friction advisories are clamped to the node's pacing ceiling.
- Supervisor EOF wait is a bounded 250 ms grace, not a busy spin.

## 0.6.1 — 2026-10-23

Concurrency liveness: six fixes, each with a deterministic regression
test. Details: USER_GUIDE "Fixed in 0.6.1".

- Gateway depth drift fixed (signed counter; the throttle latch can no
  longer wedge on an empty queue).
- A timed-out HalfOpen probe re-opens the breaker instead of wedging it.
- `EpochGate` adopts a new generation at epoch 0 (reboot re-handshake).
- `EvictOldest` wakes the evicted async waiter (its poll resolves
  `QueueFull`, never a zombie park).
- A future dropped while parked deregisters its own queue entry.
- Lane generation bumps before the EOF grace; conduit wakeups are issued
  under the waiter's mutex.

## 0.6.0 — 2026-10-23

Worker pool + true `no_std` + API extensibility.

- `pool`: N isolated worker lineages per process — lanes with attach /
  `note_death` rescue semantics, lease sweep, eviction, per-class
  counters, multi-lineage storm harness.
- True `no_std` (`core` layer builds for `thumbv7em-none-eabihf`),
  `PipeDrain::feed` / `ProcessToken::write_to` drain-feed transport,
  injectable clocks (`MonotonicMs`, `ClockFn`).
- Extensibility: `#[non_exhaustive]` public enums, `Arc` friction /
  pressure handlers, `snub_check_map!`, dynamic `NodeName`, supervisor
  argv API, format-ceiling contract.

## 0.5.3 — 2026-10-22

Benchmark coverage + re-measurement of the whole public surface; POSIX
storm harness and CI wiring.

## 0.5.2 — 2026-10-22

Settlement `Arc` leak eliminated with zero-leak gates; multi-lineage
storm with honest kill classification.

## 0.5.1 — 2026-10-19 / 2026-10-20

Three-circuit hang classifier (`CpuSpin` / `SleepBlocked` /
`DeadlockStall`) with the `DeadlockSuspected` settle verdict;
builder-sealed pass-through canary with a differential proof.

## 0.5.0 — 2026-10-18

Priority preemption, supervisor restart policies, invariant hardening.

---

## Audit-batch fix tables

The per-audit contract tables (root cause → contract now → regression
test) that used to live at the bottom of the User Guide, moved here
verbatim: the guide describes the current state, this file owns the
history. Each table matches the version section above it by name.

## Fixed in 0.6.1: concurrency liveness

Six audit-driven fixes; each has a deterministic regression test.

| Fix | Contract before | Contract now | Test |
|---|---|---|---|
| Gateway depth drift | A take racing the producer's increment skipped its decrement; the counter crept up until the throttle latch wedged on an empty queue | Signed counter: every send adds exactly 1, every take subtracts exactly 1; `depth()` saturates at 0 | `tests/channel.rs::depth_counter_returns_to_zero_after_concurrent_storm` |
| HalfOpen probe wedge | `check_timeout` on a probe left `half_open_probe` armed forever — the breaker refused everything | A timed-out probe re-opens the breaker (same contract as an implicit-dropped probe); `reset_breaker()` restores traffic | `tests/circuit_breaker.rs::probe_timeout_reopens_breaker_instead_of_wedging_half_open` |
| EpochGate gen-0 adoption | A new generation was adopted and its epoch-0 packet rejected — the rebooted client's first packet (and every retransmission) was lost | A new generation is always a fresh re-handshake, epoch 0 included; "epoch 0 is never fresh" applies within one generation only | `src/lib.rs` tests: `generation_bump_at_epoch_zero_is_a_fresh_handshake`, `node_gate_adopts_new_generation_at_epoch_zero` |
| `EvictOldest` waker loss | The oldest parked async waker was dropped without `wake()` — the task hung as a zombie | The victim is marked and woken; its next poll resolves to `Err(EnterError::QueueFull)` | `tests/async_primitives.rs::evict_oldest_wakes_the_evicted_future_with_queue_full` |
| Dropped parked future | A future dropped while parked left its waker in the queue forever, starving later admissions | `Drop` deregisters exactly its own queue entry (identity flag, no allocation on the ready path) | `tests/async_primitives.rs::dropped_parked_future_deregisters_its_queue_slot` |
| Lane generation timing | `note_death` bumped the lane clock AFTER the up-to-250 ms EOF grace — a successor attaching inside the window inherited the dead child's generation | The clock bumps before the grace wait: `attach()` during the window always returns a fresh generation | `tests/supervisor_pool.rs::successor_gets_fresh_generation_during_eof_grace` |
| Conduit lost wakeup | `resume()` / `send_directive` called `notify_all` without holding the mutex the sync waiter holds across its check-to-park window | Notifications are issued under the same `cancel_reason` mutex — check-then-park and store-then-notify are mutually exclusive | `tests/conduit.rs::resume_never_loses_the_wakeup_under_pause_churn` |

Bench group `layer2_async_waiters` (ready poll and park/wake/admit
roundtrip; numbers in [BENCHMARKS.md](../BENCHMARKS.md)) pins the async
admission path.

## Fixed in 0.6.2: audit hardening

Second audit pass; behavioral fixes, each with a regression test.

| Fix | Contract before | Contract now | Test |
|---|---|---|---|
| Bulkhead shedding vs breaker | Default `FaultAction` for `BulkheadFull` was `BreakerOpen`: capacity saturation closed a HalfOpen probe as if work had succeeded | Default is `DiscardSilently` (counted, never trips — Capacity Shedding law); an explicit per-kind `FaultAction::BreakerOpen` still sheds the caller immediately, overriding `AdaptiveBlock` parking | `tests/backpressure.rs::explicit_breaker_open_action_sheds_without_parking` |
| Erased probe settlement | `enter_erased` / `enter_supervised_erased` committed a throwaway probe at admission — the breaker went Closed before the real work ran | The probe settles on the erased guard: `commit()` = Closed, drop/abort = Open; nothing else closes it meanwhile | `tests/erased.rs::erased_admission_does_not_close_half_open_breaker` |
| `IsrBridge::try_pop` vs malformed cells | An opcode-0 cell consumed a ring slot and returned a zeroed `IsrSignal` to the caller | `try_pop` drains malformed cells internally and keeps walking; a valid signal behind them is always delivered | `tests/isr_bridge.rs::malformed_cell_does_not_stall_the_drain` |
| Second probe in HalfOpen | An implicit drop while already HalfOpen armed a second probe; the first stayed half-settled | One probe at a time: the streak path only re-arms from Closed/Open, never HalfOpen | `tests/circuit_breaker.rs::implicit_drop_in_half_open_does_not_arm_a_second_probe` |
| Watchdog feeds the streak breaker | `check_timeout` TimedOut settled counters but never counted toward `trip_after_failures` | Non-probe timeouts feed the streak like any other failure and can trip the breaker | `tests/circuit_breaker.rs::watchdog_timeouts_trip_the_streak_breaker` |
| Bulkhead rejection burned the epoch | The sync admission path adopted the epoch before the bulkhead decision — a `BulkheadFull` rejection made the caller's retry a `StaleEpoch` | The epoch is adopted only at PHASE C arming; admission checks freshness with `peek` (no adoption), so a shed caller can retry the same packet | `tests/bulkhead_capacity.rs::bulkhead_rejection_leaves_the_epoch_free_for_retry` |
| Custom advisory uncapped | A custom `friction_fn` could return `retry_after_ms` far above the node's own pacing ceiling | The `Custom` verdict's advisory is clamped to the node's configured cap | `tests/backpressure.rs::custom_pressure_advisory_is_capped_by_the_node_ceiling` |
| Supervisor EOF busy spin | The drain wait spun `yield_now` 50 times regardless of the child's exit progress | Bounded 250 ms grace with 1 ms sleeps (`DEFAULT_EOF_GRACE_MS`), then proceeds | existing `supervisor_memory_loop` coverage |
| Soft verdict honesty | `[SUPERVISOR:MEMORY_DRAIN]` read like a command to the child, but the pipe is one-way and nothing was sent | Log line ends `action=no_kill_self_drain_expected`; docs state the worker self-drains via its own `SnubberNode` soft limit | `tests/supervisor_memory.rs` (log-tag asserts unchanged) |
| Lineage bump tag | `[SUPERVISOR:RESTART]` printed although the one-shot call never spawns a successor | `[SUPERVISOR:LINEAGE_BUMP] gen=N restart=caller_decides` | no test asserted the old tag |
| Harness burst counters | `ProfileHarness` burst/streak counters wrapped on `usize` overflow | Saturating arithmetic | `tests/harness.rs` (unchanged determinism) |

Documentation-only corrections in the same pass: `eof_grace_ms = 0` (poll
once, instant `Deadlocked`) and `u64::MAX` (unbounded) are documented on `PoolConfig` and
`PoolLane::note_death`; `reap_timeouts` is a documented no-op touch-point (watchdog
settlement is cooperative via `check_timeout`); `INVARIANTS.md` tags the
Windows-only stress command with its POSIX equivalents.

## Fixed in 0.6.3: audit closeout

Third audit pass; every finding fixed in one release.

| Fix | Contract before | Contract now | Test |
|---|---|---|---|
| `OP_SNAPSHOT` frame | `apply_token` treated the cold-diagnostics opcode as an arm: a lone snapshot frame incremented `arms`, and a snapshot arriving between an arm and its commit looked like a second armed transaction | The opcode is neutral: it arms nothing and clears nothing; the next `OP_COMMIT` or emergency opcode still settles the armed token | `tests/drain_feed.rs::snapshot_marker_neither_arms_nor_clears` |
| `report()` feeds the streak breaker | Catastrophic `report()` calls incremented `consecutive_failures` but never tripped — an Open breaker stayed welded until `reset` instead of re-arming its probe | `report()` funnels through the same streak trip as the guard settle paths: Closed trips to HalfOpen (trip counter +1), Open re-arms the probe | `tests/circuit_breaker.rs::reported_failures_re_arm_the_probe_from_open` |
| Ghost async waiter | An `EnterFuture` admitted on a spec-legal spurious re-poll left its queue entry parked forever — the bulkhead permanently lost one slot | The future deregisters its waiter on `Drop` unconditionally (identity-matched, idempotent); a re-park retires the superseded entry first | `tests/async_primitives.rs::admitted_on_spurious_repoll_leaves_no_ghost_waiter` |
| `take_state` honesty | `take_state` peeked and returned the digest without clearing it — "take" lied, and a stale digest could be re-handed to a second replacement | The call consumes the digest: the next call returns `None`; `last_state` remains the non-consuming peek | existing supervisor tests (peek/consume split) |
| Gen-0 child stdin | The generation-0 child inherited the supervisor's TTY on stdin while the pipe is one-way child→out | Stdin is `Stdio::null()`: a worker following the `take_stdin_digest` doc reads EOF immediately | behavioral, gen-0 spawn path |
| Lane `last_exit` after attach | A lane attached to a replacement worker kept the previous worker's exit code until the new one died | `attach` clears `last_exit`: death classification reflects only the current worker | existing `supervisor_pool` coverage |
| EvictOldest telemetry | The queue-horizon overflow recorded a bulkhead rejection although the call was NOT refused | Recorded as telemetry only (bump 0): counters match what callers actually observe | Gate 3 (record_locked body) covers the table |
| `admission_total` parity | `SnapshotV1::admission_total` added `evicted` while `SnubberStats::admission_total` did not — two public counters for the same name disagreed | Both exclude `evicted`; the +1 overbooking of an EvictOldest admission is already counted in `total_started` | `src/diagnostics.rs` (in-file parity asserts) |
| Pending-PASS harness loophole | A supervisor harness that launched a child but died before writing the report still printed PASS | Launch mode requires the report; missing report = FAIL; the deadlock check requires the `deadlock` key in the JSON (a malformed report can no longer false-pass) | `scripts/stress_harness.ps1`, `scripts/stress_harness.sh`, `scripts/stress_multi_lineage.ps1` |
| Gate 3 empty-body false-pass | The zero-panic-under-lock gate silently passed when `fn record_locked` was renamed or moved (extracted body was empty) | Both the `.sh` and `.ps1` gates FAIL on an empty extraction | `scripts/check_compile_gates.sh`, `scripts/check_compile_gates.ps1` |
| Attribute-anchor greps | Gate greps matched the veto/no_std attributes anywhere in a line (a commented-out copy would satisfy them) | Anchored to line start (`^#!\[`) in both gate flavors | `scripts/check_compile_gates.sh`, `scripts/check_compile_gates.ps1` |
| Wedged supervisor harness | The `.sh` harness waited 600×0.1 s for a child that wedged before EOF and then reported the stale state | After the grace window the harness kills the child (`kill -9`) so the verdict reflects the wedged run, not a hung wait | `scripts/stress_harness.sh` |

Documentation-only corrections in the same pass: `AsyncGate` construction
shown as `AsyncGate::new(node)?`; grace/no-op semantics documented on
`PoolConfig` and `PoolLane::note_death`; `WorkerPulse` memory comment
distinguishes 4 B without a 64-bit CAS; EvictOldest sample notes the
transient `max + 1` admission; `note_death(Some(code), ..)` examples match
the API; INVARIANTS.md states the EvictOldest `C + 1` exception to
Invariant 2; The bench matrix measures `commit` allocation-free.

## Fixed in 0.6.4: post-release audit strike

Fourth pass found one core-concurrency hole and a decorative CI gate; both closed with teeth.

| Fix | Contract before | Contract now | Test |
|---|---|---|---|
| `EvictOldest` ceiling | Every saturated call re-booked: with `max + 2` live guards `hard_clamp_slots` erased the surplus from `in_flight` while `lane_in_flight` kept counting — the Critical-over-Background preemption precondition (`lane_in_flight[0] == in_flight`) could never hold again, silently disabling preemption | Overbooking is capped at exactly one slot (ceiling `max + 1`); a caller arriving beyond it is refused with `BulkheadFull` like any other shed | `tests/bulkhead_capacity.rs::evict_oldest_overbooking_caps_at_max_plus_one` |
| Panicking erased rollback | In `enter_erased` / `enter_supervised_erased` the probe settle lived in the same hook AFTER the user rollback: a panicking rollback unwound past it, `ErasedGuard::drop`'s `catch_unwind` swallowed the panic, and the breaker stayed welded (stale `half_open_probe`) until a manual reset | The settle runs BEFORE the panic resumes (`catch_unwind` around the rollback, settle, `resume_unwind`): the books are always honest, the panic still reaches the caller of `abort()` / `commit()` | `tests/erased.rs::panicking_rollback_still_settles_the_erased_probe` |
| Async eviction telemetry | The async `EvictOldest` arm bumped only the raw `stats.evicted` counter: no `record_locked`, no `FaultRecord`, no per-kind policy — a user's `.policy(EvictedOldest, ..)` never fired on the async path | Full sync-arm parity: `record_locked` (bump 4) + `publish_fault` + `emit`, so the per-kind policy and hooks fire and the counter is counted exactly once | `tests/async_primitives.rs::async_eviction_reports_evicted_oldest_telemetry` |
| Gate 6 in CI (decorative) | `cargo-semver-checks` never ran: CI checkout had no tags (`SKIP`), the tool was never installed, and both SKIPs still printed "All invariant gates PASSED" with exit 0 | `ci.yml` fetches full history + tags, installs `cargo-semver-checks`; under `$CI` a SKIP is a FAIL (`.sh` gate), and the repo is tagged per release (`v0.6.3` baseline) | `scripts/check_compile_gates.sh` CI mode |
| Harness kill identity (.sh) | `stress_harness.sh` followed the pid file / `pgrep` fallback straight to `kill -9`: a recycled pid, or any process whose argv merely CONTAINS the target path (a `tail -f` on the log, an editor), could be killed | Identity gate before every kill: `/proc/<pid>/exe` image name + monotonic starttime vs the last victim (Linux), image-name match on macOS/BSD — parity with the `.ps1` / `.py` killers | `scripts/stress_harness.sh::target_is_worker` |

Documentation-only: `README.md` now attributes the correct verdict names
to `classify_stall` (`CpuSpin` / `SleepBlocked` / `DeadlockStall` — the
settle verdicts `SpinDetected` / `DeadlockSuspected` belong to
`guard.check_timeout()`); INVARIANTS.md states the enforced $C+1$
refusal.

## Fixed in 0.6.6: fifth-audit batch

Async liveness, storm-harness hygiene, and CI hardening.

| Fix | Contract before | Contract now | Test |
|---|---|---|---|
| `ResumeFuture` waker leak | A future dropped mid-`.await` (e.g. by `tokio::select!`) left its waker in the conduit directive queue: the queue grew per cancellation and stale wakers were woken on the next directive | `Drop` removes the future's own parked waker (identity `will_wake` match under the wakers lock); no leak, no stale wake | `tests/conduit.rs::dropped_resume_future_removes_its_parked_waker` |
| Zero-wait refusal after re-check | `enter` with `wait_ms == 0` (AdaptiveBlock `max_wait_ms: 0` / zero-friction custom curve) refused with `BulkheadFull` even when the slot freed while the caller was inside PHASE B (friction runs OUTSIDE the lock) | `else if in_flight >= max_in_flight` — the verified-free slot is admitted; a genuinely full bulkhead still refuses | `tests/bulkhead_capacity.rs::zero_wait_caller_admits_a_slot_freed_during_friction` |
| Async waiter identity | Re-poll dedup used `will_wake`, so two `EnterFuture`s inside one task cross-matched and the sibling's queue entry was orphaned | Identity is the queue entry's own `evicted` flag (`Arc::ptr_eq`); re-park replaces the waker on that entry only | `tests/async_primitives.rs::enter_async_repeated_polls_do_not_bloat_waiter_queue` |
| Async queue TTL origin | `enqueued_at_ms` never reset on re-parks: TTL/queue-wait measured from construction of the future, not from actual waiting | Stamped at the first park; TTL measures real queue time — and spurious re-polls never re-stamp it | `tests/task_engine.rs::spurious_repolls_do_not_reset_the_ttl_clock`, `tests/async_primitives.rs::dropped_parked_future_deregisters_its_queue_slot` |
| Conduit poison | `update_state` silently returned on a poisoned state lock — the pause/cancel directive update vanished | Lock is recovered (`into_inner`) and the update applied; poison bookkeeping stays with the poisoner | `tests/conduit.rs` |
| EOF grace forever-loop | `note_death`'s grace loop compared only against the clock: a non-advancing injected clock (firmware, tests) spun forever without a verdict | Poll-count backstop `polls >= grace*2` breaks without a deadlock verdict (a verdict needs a clock) | `tests/supervisor_pool.rs` grace window |
| Storm-gate JSON parsing | Three storm gates asserted numbers by substring (`"reaped":32` matches `"reaped":320`): a collision false-passed the gate | Shared `json_num` parses the exact field value; mismatch is a loud FAIL | `tests/common/mod.rs`, three storm tests |
| Harness worker orphan (.py) | After a supervisor hard-kill the worker kept spinning past `finalized=True` — the supervisor that would reap it was dead | The lane worker is killed right after the hard kill, identity-gated | `scripts/stress_multi_lineage.py` |
| PS gate case sensitivity | The PowerShell gate flavor matched case-insensitively where the `.sh` gate is case-sensitive (unsafe scan, counter gate, lock-hygiene, attribute anchors) | `-CaseSensitive` / `-cmatch` on the parity gates | `scripts/check_compile_gates.ps1` |

Scope corrections (documentation-only): the erased "iron law" section now
states that the admission probe is not a lifetime lease on the slot —
`max_in_flight(1)` does not serialize two live erased workers; Layer 3
documents the settle wake-window semantics (a wake is a hint, not a
reservation); the README lists the real `no_std` surface; `PulseTick` is
documented as internal; the Layer 5 helper exports got a quick-reference
row.

## Fixed in 0.6.10: second-audit (PLAN_AUDIT2) batch

Telemetry honesty, horizon semantics, abort contract, gate teeth, provenance.

| Fix | Contract before | Contract now | Test |
|---|---|---|---|
| Automatic fault export | Guard settles, async TTL timeouts, evictions and admission refusals left `reported[kind]` at 0, so `metric_samples()` and the console alert showed `count=0` during an incident | Every automatic path bumps `reported[kind]` exactly once via `record_locked`; explicit `report()` and the automatic path of one kind land on the same slot | `tests/metrics_reporting.rs` |
| BufferOverflow conservation | A named `BufferOverflow` record credited `bulkhead_rejections`, widening `admission_total() == total_started + shed_total()` | BufferOverflow is capacity telemetry, never a shed column; the async `QueueFull` refusal still books `bulkhead_rejections` | `tests/metrics_reporting.rs` |
| Queue horizon | The sync horizon executed `policy.action` on an admission that still SUCCEEDED, tripping breakers and latching alerts on healthy traffic | Telemetry-only: `record_telemetry_locked` books the gauge (`buffer_overflow_total`, console line) and skips every policy command; the async `RejectNew` refusal keeps the full policy | `tests/queue_horizon.rs` |
| `queue_capacity(0)` | One field, three undocumented semantics; async `0` silently behaved as `1` | Sync `0` = horizon fires on every admission; async `0` = waker queue floored to 1 (one waiter, then `QueueFull`) — documented in one place and pinned by tests | `tests/queue_horizon.rs` |
| Lane death telemetry | `note_death` stamped `last_exit`/`last_class` onto a successor that attached during the EOF grace (or after its own reap) | The stamp is guarded by `generation && pid.is_none()`; the death stays in lane counters and `PoolReap` | `tests/supervisor_pool.rs` |
| `abort()` rollback panic | An explicit `abort()` ran the rollback bare, so a panicking rollback escalated into a double-panic process abort — against the documented contract | Under `std` the rollback runs in `catch_unwind(AssertUnwindSafe(..))`, same as `Drop`; without `std` a rollback panic during unwind aborts (a Rust rule, documented) | `tests/rollback_panic.rs` |
| Poison recovery relock | `lock_poison_tolerant` re-locked the node ledger synchronously on the recovery path — a caller holding the node lock deadlocked | Recovery ticks `poison_recoveries` best-effort via `try_lock`; the doc says a skipped tick under-reports, a re-lock wedges | `tests/affordances.rs` |
| Test honesty | `wakes_happen_after_drop` counted instead of ordering; the termination "conservation" was tautological; feed benches never checked the parsed frame count | Function-scoped order audit; cross-source floors plus a `misclassified_stillborn` contradiction counter; every `.feed(` bench asserts its result (banned by `bench_hygiene` otherwise) | `tests/lock_hierarchy.rs`, `tests/supervisor_termination.rs`, `tests/bench_hygiene.rs` |
| Harness SKIP verdicts | Three harnesses, three SKIP policies: sh printed skips and passed, py failed on any skip, ps1 never printed them | One formula where CI is probed (sh, py): platform-gated skips print and pass locally, any skip fails in CI (`CI=true/1`); ps1 remains stricter — it fails on any skip in every environment | `scripts/stress_harness.{sh,ps1}`, `scripts/stress_multi_lineage.py` |
| Docs provenance | Unsourced numbers: contended latencies matching no artifact, storm `wall_ms` diverging from reports, "four properties" over 13 invariants, 2,288 B `NodeInner`, `pool-gates` job name, a `Copy` shell `SnubberGuard` does not have, "Three layers" in lib.rs | Every published number carries a date + command; contended table = archived full run with the smoke re-run shown; storm numbers name their artifacts; 1,648 B with the measurement command; `Priority::COUNT` and `DEFAULT_EOF_GRACE_MS` are now actually const-asserted | `README.md`, `docs/INVARIANTS.md`, `src/policy.rs`, `src/pool/mod.rs` |

## Fixed after 0.6.10: third-audit (PLAN_AUDIT3) batch

Async eviction verdict, ISR counter saturation, bounds that follow
`Priority::COUNT`, malformed handoff chunks, committed storm evidence.

| Fix | Contract before | Contract now | Test |
|---|---|---|---|
| Evicted waiter re-poll | A future whose queue entry an `EvictOldest` evictor had already retired re-parked into a fresh slot on its next poll, burning capacity and evicting a bystander | The entry flag is read under the lock that stamps it; a retired future gets `Ready(Err(EnterError::QueueFull))` on its next poll (the documented verdict). A settle pop leaves the flag clear, so that re-park stays honest | `tests/async_primitives.rs::evict_oldest_wakes_the_evicted_future_with_queue_full` |
| ISR shed counter | `shed_count()` was a `u16` incremented with a plain add: 65,536 sheds wrapped to 0 | Saturating CAS stops at `u16::MAX`; a full ring still sheds, the trip latch is untouched | `src/isr.rs::shed_saturates_at_the_ceiling_without_wrap` |
| Per-lane bounds and hook casts | Per-lane indexing clamped with the literal `min(2)`; admission hooks cast in-flight counts with `as u32` | `Priority::MAX_INDEX` follows `Priority::COUNT`; hooks use `u32::try_from(..).unwrap_or(u32::MAX)` | full suite (inputs in `0..Priority::COUNT` behave identically) |
| Out-of-range `OP_STATE` chunk | A frame whose `task` was not 0/1/2 was clamped to chunk 2, overwriting the tail chunk and its authoritative full-digest CRC | Out-of-range ids are malformed and dropped; the chunk index must be `< 3` | `tests/state_handoff.rs::out_of_range_state_chunk_is_not_chunk_two` |
| Poison-recovery clamp | The `hard_clamp_slots` skip in `lock_poison_tolerant` was undocumented | The comment states why it is safe: a foreign mutex poison cannot tear `NodeInner`, the holder finishes its own mutation, and `lock()` clamps on its own poison path | `src/node.rs` |
| Storm evidence | Storm numbers cited reports that live only in the gitignored `target/` tree and are overwritten by every re-run | The three 2026-10-26 reports are committed under `docs/evidence/` with a provenance README; README and this guide quote that content | `docs/evidence/README.md` |

Release gates follow the same batch: the three Miri jobs compile with
`RUSTFLAGS="-D warnings"` on the pinned nightly; `scripts/release.sh`
passes `--locked` to clippy and to the publish dry-run; the stress
harness refuses any kill-only run under CI (`--launch` is mandatory:
without the supervisor pid there is no RSS/fd/exit evidence); and the
Windows API-diff gate, like the shell one,
diffs a release commit against the previous tag instead of failing.

## Fixed in 0.6.8: seventh-audit batch

Accounting conservation, async liveness, erased booking, honest examples,
gate teeth.

| Fix | Contract before | Contract now | Test |
|---|---|---|---|
| Admission conservation | `admission_total` summed `total_started`, the refusal columns AND `evicted`; a sync `EvictOldest` overbook made the identity impossible to hold | `shed_total()` counts every first-pass refusal exactly once; `evicted` / `preempted` are side-events of an admission already in `total_started`; `admission_total() == total_started + shed_total()` | `tests/invariants.rs`, `tests/bulkhead_capacity.rs`, `tests/industrial.rs` |
| Rate mirror | A `RateLimited` refusal incremented both `rate_rejected` and `bulkhead_rejections` (one shed counted twice) | `rate_rejected` only | `tests/invariants.rs` |
| Depth gauge | `in_flight` proxy was `total_started - committed`, so aborted and implicitly dropped transactions looked in flight forever | Subtracts `explicit_aborts` and `implicit_drops` too | `tests/node_stats.rs` |
| Async terminal `Ready` | An early refusal left the queue entry parked (ghost squatting `queue_limit`); a spurious re-poll could leave `half_open_probe` set | Every terminal `Ready` retires the entry this future still owns (identity-matched) and clears probe state | `tests/async_primitives.rs::admitted_on_spurious_repoll_leaves_no_ghost_waiter` |
| Cancellation handoff | A task dropped between settle-pop and wake left the slot idle until the NEXT settle | `Drop for EnterFuture` observes the free slot in `deregister_waiter` and wakes the next waiter | `tests/async_primitives.rs` |
| Erased admission booking | A throwaway `commit()` at admission wrote `committed += 1` and a clean breaker outcome before any work ran | Admission settles the slot only; the erased guard's real `commit()` books `committed`, one window outcome and the streak reset | `tests/supervisor.rs`, `tests/erased.rs` |
| Erased rollback booking | A rollback (drop/panic) booked NO settle counter: the `total_started` from admission stayed unmatched and the depth gauge reported a ghost in-flight transaction forever | Rollback books one planned abort (`explicit_aborts += 1`) and re-opens a HalfOpen probe; the failure streak is untouched (sync `abort()` parity) | `tests/erased.rs::erased_rollback_books_an_abort_and_clears_the_depth_gauge` |
| Poisoned locks on cold paths | Gateway books, conduit drafts and the cancel-reason guard used `if let Ok` / `.ok()`: the update was dropped, and the notify fired unlocked | `into_inner` recovery; the cancel notify stays under the guard | `tests/conduit.rs`, `tests/channel.rs` |
| `Protect` order | `abort()` took the resource before running the rollback, so the closure saw a freed value | Rollback first, resource second (same order as `Drop`) | `tests/guard.rs` (`error_drops_resource_and_executes_rollback_once`) |
| Drain ordering | `feed` checked EOF before taking the ingest lock (a concurrent close could interleave); the `ClockFn` ran under the state lock | Ingest lock taken before the EOF check; one clock read per chunk outside the state lock (`apply_token_at`) | `tests/drain_feed.rs` |
| Channel HWM / throttle | `capacity * 3 / 4` could overflow at absurd capacities; depth loaded `Relaxed` could bypass an armed throttle | `capacity - capacity / 4`; `Acquire` depth load | `tests/channel.rs` |
| Overflow / clamp | `ttl.as_millis() as u64` truncated on 128-bit `as_millis`; restart reserve could overflow; recovered lane histograms could exceed `in_flight`; `slowest_stage` indexed past `stage_count` | `try_from` saturating cast; `saturating_add`; lane clamp to the aggregate after recovery; clamped stage slice | `tests/profiling.rs`, `tests/node_stats.rs` |
| Example honesty | Examples 03/11/12 "proved" rollbacks with counters they incremented themselves; 04 slept without checking | Observable state (open DB handles, iron energization, laser latch) and a real timed sleep with an elapsed assertion | `examples/03_*.rs`, `examples/04_*.rs`, `examples/11_*.rs`, `examples/12_*.rs` |
| Bench hygiene | `TaskConduit::pair` / `PipeDrain::drain_sync` allocations escaped the HEAVY allowlist; `write_to` benches used `std::io::sink()` (no copy, so the number was fiction); per-sample drains were built inside the timed loop | HEAVY list extended; `sink()` banned; lane attach/reap use `iter_batched` so drain construction is untimed (`attach+reap` 338/407 → 220/177 ns, `write_to` 0.5 → 2.1 ns re-measured) | `tests/bench_hygiene.rs` |
| Script/CI teeth | grep rc=2 read as "no match"; missing reports and tool/target SKIPs passed; a baseline tag equal to `HEAD` compared the crate to itself; `cargo-semver-checks` (no `--locked` flag) could rewrite `Cargo.lock` unnoticed; the stress harness published a PASS even when its stats report failed to write | All are FAILs; `--locked` everywhere; both API gates hash `Cargo.lock` around the run; an empty/missing stats report aborts the harness; zero-sample leak gates fail | `scripts/*`, `.github/workflows/ci.yml` |
| Miri provenance | Fake wakers built via `transmute`-style tricks tripped strict provenance | `Waker::from(Arc<dyn Wake>)`; `-Zmiri-strict-provenance` in both CI lanes | `tests/task_engine.rs`, CI |
| Settle-path `mem::forget` | Layer-1 `commit`/`abort` settled with `mem::forget(self)`, which skips drop glue for every field — the exact shape that leaked one `NodeInner` per transaction from `TrackedGuard` before 0.5.2 | The event is constructed and the disarmed guard drops normally (`Drop` sees the taken slots); `#![deny(clippy::mem_forget)]` plus gate 7 reject any reintroduction | `tests/guard_alloc_budget.rs::layer1_settlement_is_byte_neutral_across_250k_guards` |
| Erased path allocation | `ErasedGuard` boxed the rollback and the commit hook separately, and the node path cloned the node twice and closed over it from two closures: two allocations and two `Arc` clones per admission | One boxed `ErasedSettle` transaction holds the rollback, the hook, the node clone and the optional token; settle, abort bookkeeping and panic semantics are unchanged | `tests/erased.rs`, `tests/supervisor.rs`, `tests/guard_alloc_budget.rs`; `enter_erased_auto + commit` 301.6 → 207.75 ns |

Documentation-only: README saturation figure restated as measured
(~1.1M admissions/sec on six contending threads), `WorkerPulse`
footprint arch-conditional (8 B / 4 B), pool and contention numbers
re-measured on this machine, storm timings re-measured (mixed storm
`wall_ms=474`, 2026-10-26 artifact
`docs/evidence/2026-10-26_pool_mixed_stress_report.json`; ~90k lease
samples), and the API table gains `PoolReap`,
`LaneSnapshot`, `PoolTotals`, `expired_lanes`, `DEFAULT_EOF_GRACE_MS`
and the argv-twin rows.

## Fixed in 0.6.7: sixth-audit batch

Conduit waker identity, core-exposed drain, honest bookkeeping, CI teeth.

| Fix | Contract before | Contract now | Test |
|---|---|---|---|
| `ResumeFuture` waker identity | Re-poll dedup used `will_wake`: two `ResumeFuture`s polled by one task cross-matched, so a pause directive could update the sibling's queue slot and orphan the other | Identity is a minted `Arc<AtomicBool>` flag per parked future (`Arc::ptr_eq`); re-park replaces the waker on its own slot only; `Drop` removes exactly that slot | `tests/conduit.rs::dropped_resume_future_removes_its_parked_waker` |
| Wake outside the wakers lock | `wake_async` called `waker.wake()` while holding the conduit's wakers lock: executor code ran under the lock, and a foreign panic poisoned it silently | Wakers are drained under the lock and woken after it; the lock is poison-tolerant (`into_inner`) | `tests/conduit.rs` |
| Async queue TTL origin (conduit sibling) | The spurious re-poll re-park re-stamped `enqueued_at_ms`, so a task that repeatedly re-polled could starve its own `task_ttl` forever | The TTL clock is stamped at the FIRST park only; re-parks refresh the waker, never the clock | `tests/task_engine.rs::spurious_repolls_do_not_reset_the_ttl_clock` |
| Memory-pressure pairing | `note_memory_kb` stored the pressure verdict with `Release`, but admission paths loaded it `Relaxed`: a pressure refusal could be decided from a stale verdict | Loads pair with the store (`Acquire`) on both sync and async admission paths | `tests/memory_boundary.rs` |
| `FaultKind` wire growth | The snapshot flag region grew silently with `FaultKind::COUNT`; a future kind could walk the flag bytes into the CRC region undetected | Compile-time const-assert: flag region + CRC must fit the snapshot contract, or the build fails | `src/diagnostics.rs` const gate |
| Core drain reachability | `ProcessToken` / `SnubScanner` / `TOKEN_*` / `OP_*` lived in the `std` supervisor module: bare-metal feed-driven parsing was impossible | New always-on `drain` module (core): token wire types, parser, and scanner compile under `no_std`; `supervisor` re-exports keep every historical path; `snubber::ProcessToken` / `snubber::SnubScanner` now resolve at the crate root | `tests/drain_feed.rs`, thumb gate |
| Honest refusal buckets | Four suites swallowed refusals with `Err(_)` or hand-counted one bucket: a miscounted or vanished attempt passed green | Every attempt lands in exactly one counted bucket and the local counts are tied to the node's own books (started / committed / implicit drops / bulkhead / breaker); unexpected refusal kinds panic | `tests/stress_breaker_churn.rs`, `tests/priority_preemption.rs`, `tests/transition_orphan.rs`, `tests/industrial.rs`, `tests/bulkhead_capacity.rs` |
| CI `--locked` | Most cargo invocations (clippy, no_std checks, doc, miri, bench compile) resolved the dependency graph unlocked: a stale `Cargo.lock` surfaced at release, not at PR | Every cargo invocation in CI runs `--locked` | `.github/workflows/ci.yml` |
| Semver-gate SKIP teeth | `check_api_diff` exited 0 on a missing tag baseline or missing tool — a misconfigured workflow skipped Gate 6 silently | Under `CI=true` a SKIP is a FAIL (both `.sh` and `.ps1` flavors); local runs still SKIP | `scripts/check_api_diff.sh`, `scripts/check_api_diff.ps1` |
| Bench snapshot honesty | `bench.sh` warned on an empty snapshot locally and wrote the output file non-atomically: a crashed parser could leave a truncated README table | Empty snapshot fails in every mode (parity with `bench.ps1`); the snapshot is published atomically (temp file + move) | `scripts/bench.sh` |
| Zero-sampling leak gates | Storm harnesses skipped the leak gates when the sampler collected 0 samples (e.g. its `catch{}` swallowed every poll): a run with no samples passed | Zero sampling in launch mode is an explicit FAIL check | `scripts/stress_harness.ps1`, `scripts/stress_harness.sh`, `scripts/stress_multi_lineage.ps1` |
| Explicit SKIP accounting | `stress_multi_lineage.py` booked the macOS-unavailable handle-growth check as a PASS ("n/a") | Platform-gated checks are reported as explicit SKIP rows and never count as passes | `scripts/stress_multi_lineage.py` |
| Windowed-batch wording | `failure_rate` was documented as a "sliding window", but the counters reset after every `window` outcomes: a failure pattern spanning a batch boundary is judged by its batch, and the docs overpromised | Docs (builder, stats fields, preset, USER_GUIDE) describe the filled-batch window honestly | doc sync (0.6.7) |

Documentation-only: the README `no_std`/`alloc` surface list now matches
the module gates (core `drain` added, `conduit`/`conflate` listed as
`std`, `erased`/`name` listed as `alloc`); the USER_GUIDE API table
gained `run_supervised_guard_with_grace` and the core `drain` rows and
cites the TTL regression test.


# Provenance

The public docs state contracts: the user guide says what a call does and
when to reach for it, `BENCHMARKS.md` publishes the measured numbers, the
README is the pitch. This file is the EVIDENCE behind them: how each
number was produced, what moved between runs and why, and which
measurement traps were found and closed.

Nothing here is a contract. If a row and this file disagree, the row wins
and this file is stale.

## How a number is produced

One harness, one host, one profile: `cargo bench --locked --bench
admission_bench` on an AMD Ryzen 5 4600H, release build, Criterion with
800 ms warmup, 2 s measurement and 50 samples, an isolated node per bench.
The exporter (`scripts/bench.sh`, its PowerShell twin
`scripts/bench.ps1`) reads the Criterion trees under
`target/criterion/*/new/estimates.json` and renders two tables: the mean
point estimate of every row and the SPREAD of the same run (the median,
the p90, the p99 and the worst batch). The mean table carries every row; the
spread table publishes only the rows whose tail matters, so the two tables
are NOT the same size. Both exporters carry the same 83-entry label map, so
a published row reads as an operation rather than a Criterion key. To
re-print the table from an existing Criterion tree without running the
benches again, use `scripts/bench.sh --skip-run`.

A PUBLISHED NUMBER DOES NOT MOVE. The tables are snapshots of full runs,
not a live feed: they move with the hardware, the compiler and the load,
and re-measuring them is a deliberate act with its own entry below. The
CI lane `bench-full` re-runs the harness and archives the Criterion tree
and the rendered snapshot as an artifact; it does not rewrite the table.

## The measurement traps that were found

**A hoisted constant is faster than the truth.** Three rows measured a
PURE function of a loop-invariant input, and rustc 1.100 hoisted the whole
call out of the timed window: `process_token.to_bytes()` read 7.6 ns and
`ProcessToken::write_to` 2.0 ns for a 44-byte frame whose bitwise CRC32
seal costs ~52 ns. `black_box` on the OUTPUT is not a barrier; the input
must vary per iteration. The harness now varies the task id, and the three
rows read 53.0 ns, 52.4 ns and 52.6 ns -- one band, because all three pay
the same seal. Three gates close the class: the harness rule (a bench that
measures a pure function must vary its input), the gate FLOORS (a CRC frame
row below 30 ns means the work was hoisted) and a doc floor (a published
frame row cannot read below the algorithm's floor). A gate that carries
ceilings cannot catch this: a hoisted reading is FASTER, not slower.

**A cold row nobody re-measured drifts on its own.** The cold verdict line
(`diagnostic_line` -- the FNV-1a hash a user pastes into a bug report)
read 325 ns against an earlier artifact's 2.24 us, and Criterion's own
baseline agreed (-85.5 %). The bench closure and the crate function were
byte-identical between the two runs, so the earlier figure was simply not
reproducible and is not claimed. A number nobody re-measured for five
months is a claim, not a measurement.

**An unconditional clock read leaves the fast path.** `7481e9a` hoisted an
unconditional `now_ms()` out of the node mutex, so every sync admission
paid an OS clock read even when the token bucket was disarmed (the
default): `node.enter + commit` 126 -> 166 ns. The bucket's arming is now
mirrored outside the mutex and the stamp is taken only when a token is
actually checked, restoring 124 ns. A guard with no deadline armed takes
no stamp at all, which also removed the clock read from the passthrough
canary: `node.enter + commit` 124 -> 91 ns and
`node_passthrough.enter + commit` 96.5 -> 55 ns.

## The run chronology

Each entry is one full re-measurement: what the run measured, and the cause
that is ATTRIBUTED. A row that moved without an attributed cause moved with
the host, and the entry says so.

**2026-10-26.** The first re-run caught the clock regression above. It was
not reproducible against the 2026-10-24 table: a full run at that commit
read 30-40 % higher on the guarded admission rows, which is what exposed
the unconditional clock read.

**2026-10-27.** A guard with no deadline armed takes no stamp at all
(`needs_stamp`).

**2026-10-30.** Two new bench groups were measured that had been published
as structure only: the watchdogs (`MemoryTrend::sample`,
`MemoryTrend::verdict`, `HandleWatch::sample`, `jitter_ms`,
`AimdLimit`) and the cold evidence (`FlightTape`, `snapshot.decode`,
`snapshot.diff`, `write_triage`, `RankedSet::insert`). The exporter
label map went from 52 keys to 64. Five rows moved enough to be more than
noise: `arm_probe_auto + commit` 205.4 -> 168.2 ns (the admission kind
moved into the guard's type, so the probe path no longer branches on it),
`static_node.enter + commit` 125.1 -> 89.8 ns,
`guard.commit_enveloped(64 B)` 142.5 -> 116.6 ns, the async park/wake row
542.2 -> 474.0 ns and the ready poll 156.0 -> 151.4 ns. Only the first has
an attributed cause; the other four are re-measurements across a release
span and no single commit is claimed for them.

**2026-12-04.** The lock-free admission was measured and everything else
re-measured on the same tree. The contended group moved the most:
`node.enter + commit` under six threads 1.03 us -> 254.8 ns, `node.scoped`
1.04 us -> 248.4 ns and the erased holding path 1.25 us -> 340.9 ns -- the
node mutex convoy is gone from the admission path, and what is left is one
atomic word handing its cache line between the six threads. The
uncontended rows paid for the new book: `node.enter + commit` 90.9 ->
116.3 ns, because the slot claim is now a compare-exchange on the packed
word. The Layer 4/5 rows moved for a different reason: the 0.8.0 wire
carries a CRC32 seal on every frame, so `process_token.to_bytes()` 7.6 ->
56.8 ns, `ProcessToken::write_to` 2.0 -> 57.3 ns and `PipeDrain::feed
(one frame)` 97.3 -> 193 ns now pay for the seal. That is wire work, not
admission work. Rows the change cannot touch at all (`RankedSet::insert`
is a pure data structure) read 10-50 % above the October artifact because
the host carried a background load through both December runs; the two runs
agree with each other to 1.61 %, which is the number that says these are
reproducible readings of THIS tree on THIS host.

**2026-12-04, idle host.** The settle pass re-measured the tree on an IDLE
host -- the two earlier December runs carried a background process that
held a core -- so the level of every row moved down, including rows the
change cannot touch. What the settle bought is the A/B: the stage-1 tree
re-measured on the SAME idle host reads 304.2 ns for `node.enter + commit`
under six threads against this tree's 232.2 ns, `node.scoped` 295.3 ns
against 171.2 ns and the erased holding path 335.4 ns against 264.0 ns. The
two rows the change cannot touch -- the gateway channel (182.0 -> 185.4 ns)
and the ISR bridge (36.7 -> 39.9 ns) -- are the noise floor of the pair:
+1.9 % and +8.7 %. The async park row paid +3.2 % (538.5 -> 555.5 ns):
that is the park handshake, the fenced announcement a waiter makes before
it re-reads the occupancy.

**2026-12-05, the anti-barge transfer.** The waiter count moved INSIDE the
packed admission word, so the settle's release and its "is somebody queued?"
decision are one atomic step, and a settle that finds a queued waiter
TRANSFERS the slot instead of releasing it. The change adds NO atomic RMW
and no lock, and the A/B says so: the uncontended settle row reads 95.4 ns
against the previous tree's 100.1 ns (-4.7 %) and the async park row 547.1
ns against 574.1 ns (-4.7 %), while the rows the change cannot touch moved
just as much in the same pair of runs -- the gateway channel -5.1 %, the
ISR bridge +12.8 %, `RankedSet::insert` (a pure data structure) -17.1 %
and `write_triage` +10.2 %. That spread is the noise floor of this host,
and the contended rows sit inside it. The transfer is a CORRECTNESS fix, not
a performance claim. A second pass the same day added the four observer rows
and re-measured everything else on the SAME code: every delta there is the
HOST's noise floor, neither a win nor a regression -- the rows no code
change could touch moved as much as the contended ones (`RankedSet::insert`,
a pure data structure, +51.3 %; the worker-pool rescue +31.5 %). Read the
contended group as a group: its rows swap places between runs, so the range
and the control columns are the evidence, not one row.

**2026-12-09, the released tree.** The released 0.10.0 tree was re-measured
on the same host with the harness unchanged since the 0.8.5 line, so every
delta against the previous artifact is the HOST's, not the crate's. Two
rows are worth naming because a reader would misread them as a performance
claim: the cold verdict line (325 ns against an earlier 2.24 us, not
reproducible, not claimed) and the contended group (+12 % on the enter row,
+16 % on the scoped row, +8 % on the erased row) while the two control rows
it cannot touch -- the gateway channel -5.2 % and the ISR bridge -8.1 % --
moved by as much, and the pure data structure `RankedSet::insert` moved
-25.3 %. The second pass the same day re-measured with ONE harness fix (the
hoisting fix above) and every number in the published table was re-measured
in that pass.

**The ticket rows.** The HTTP perimeter ticket did not exist in the
released tree, so its three rows come from a LATER run of the same harness
on the same host. The other rows keep the numbers the released tree
measured; no delta is claimed between the two runs. The same-host
comparison harness measures the ticket separately, against the primitives
an application would otherwise reach for; those two rows come from that
harness's own run, and its run-to-run drift on this host reaches 7 % on a
contended mutex row.

**2026-12-10, the async and contended ticket rows.** The comparison harness
gained two rows, because the comparison it published was not a fight: a
SYNC ticket admit sat next to tokio's ASYNC semaphore acquire, and the
main matrix carried only the ticket's PARKING shape (park / wake / admit).
The async ticket's READY poll (the future plus the executor hop, exactly
what tokio's row measures) and the ticket under six threads are now rows
of their own. What the run says, from ONE run of the comparison harness:
the async ticket read 261.6 ns against tokio's 179.0 ns -- the ticket LOSES
that row, because both pay the same executor hop and the ticket's own
ready poll (118.2 ns, measured by the crate's own harness, whose ready
poll for the guard twin reads 147.3 ns) is already close to tokio's whole
acquire. Under six threads the ticket read 135.3 ns against the guard's
own contended commit (164.2 ns in the same run): the ticket is CHEAPER.
The same run read the published neighbours at 39.7 ns (parking_lot, 6
threads), 61.2 ns (crossbeam, 6 threads), 99.8 ns (snubber's fast path,
9.6 % above the published row) and 179.0 ns (tokio) -- a busier host,
which is why every new row quotes its neighbour FROM THE SAME RUN.

**2026-12-10, the backend-failure exit.** The HTTP perimeter's THIRD exit
was never measured: the ticket's FAIL path (the backend died) is the one
exit that takes the node mutex -- the success settle and the DECLARED
client-side exit are both lock-free. ONE run of the `layer2_slot_ticket`
group on this host: `slot ticket admit + fail (backend failed)` reads
144.5 ns against the commit's 54.2 ns and the benign drop's 52.4 ns IN
THE SAME RUN -- roughly 2.7x the success settle, because the fault path
books a `FaultRecord`, the failure streak and the policy table under the
lock. The spread of that row is published with it: 143.5 ns at the median,
147.5 ns at p90, 157.3 ns at p99 and at the worst batch.
The breaker is switched OFF in that row (`BreakerPolicy::Off`): the row
must measure the fault path, not the trip that follows it -- a node that
tripped after three failures would refuse the next admission, and the row
would measure a REFUSAL instead. No delta is claimed against the
published commit and benign-drop rows: a published number does not move.

## The process-supervisor storm runs

The termination-storm tables in `BENCHMARKS.md` come from runs of the
harnesses in `scripts/`. The raw reports are not published — the evidence
folder is local to the repository owner.

**2026-10-27.** The single-process pair (Windows). The `_stats.json` files
of that harness are byte-identical duplicates of their reports, because the
harness wrote one payload to two paths.

**2026-10-30.** The storm set that ran before the `armed_hold matches flag`
shape gate existed. It stays in the local evidence set as the record of the
44 / 39 / 84-gate tree, and the oracle refuses a doc that cites it as
current evidence.

**2026-10-31.** The runs behind the Windows table of `BENCHMARKS.md`: the
armed-hold, free-running and saturated shapes, each with its own report.

**2026-12-09.** The POSIX side: the CI annotations of one named workflow
run (`Stress run #149`, commit `7fc5aeb`) — the first run whose annotations
carry the dispatch percentiles. `#148` (`8bcb0d6`) was the first POSIX
completion of `report_schema: 2`; the two runs before it (`#146`, `#147`)
died in the harness, before any report was written. The runner figures
moved between `#148` and `#149` on the same shape (macOS armed-hold read
84.9 kills/s in `#148` and 197.1 in `#149`), which is the reason the table
names the run.

## What is not claimed

- No delta is claimed between two trees that were measured on different
  hosts, or on the same host under different load. A row that moved
  without an attributed cause moved with the host.
- A row is never quoted from a neighbouring row. The doc gate pairs every
  published row with the snapshot row it names and requires the number to
  round or truncate from THAT measurement -- an existence check alone let
  one row publish another row's number for four days.
- The mean hides a slow core, which is why the spread table sits beside it:
  one batch that ran on a loaded core moves the mean and nothing else. The
  percentiles are over the 50 criterion BATCHES (each an average over many
  iterations), not over raw single iterations.
- Differences below 2 ns are inside run-to-run noise and are not claimed as
  wins.

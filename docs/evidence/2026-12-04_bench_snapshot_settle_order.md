# Committed bench snapshot (2026-12-04, lock-free settle, ordered books)

Frozen copy of `target/bench/snapshot.md` -- the per-operation mean point
estimates (ns/op) that `scripts/bench.ps1` assembles from the Criterion
summaries. BENCHMARKS.md -- the single numeric home of the public docs --
cites these numbers and
`tests/doc_sync.rs::test_bench_numbers_match_evidence_artifact` checks
every `~<number>` latency citation against this file, so the table below
is committed verbatim.

Machine: AMD Ryzen 5 4600H, Windows 10 x64, Criterion release profile.
Run: `cargo bench --locked --bench admission_bench` -- every bench group,
64 rows, run in full on 2026-12-04 on an IDLE host (no background load).

The tree these rows measure is the one that carries the LOCK-FREE SETTLE
(F39) AND the ORDERED books (F42): a successful `commit()` resets the
failure streak, books the `committed` column and releases its slot with
atomic RMWs on the admission book, and never takes the node mutex. The
streak reset comes FIRST: the success that freed the slot happened
before any failure that slips into it, so a late reset would erase that
failure and the breaker would never trip. The committed column, the
failure streak, the parked-waiter depth and the breaker position live in
ONE atomic book -- the mutex keeps no second copy of any of them (F1).

WHAT THE ORDER BOUGHT (the A/B). The previous settle tree
(`2026-12-04_bench_snapshot_settle.md`) was re-measured on the SAME idle
host, so the two trees differ by the ORDER of two atomic ops and by
nothing else:

| Row | previous settle tree | this tree | delta |
|---|---|---|---|
| `node.enter + commit (6 threads)` | 232.2 ns | 174.4 ns | -24.9 % |
| `node.scoped (6 threads)` | 171.2 ns | 176.8 ns | +3.3 % |
| `enter_erased_auto + commit (6 threads)` | 264.0 ns | 276.9 ns | +4.9 % |
| `gateway send (6 threads)` (control: no node) | 185.4 ns | 198.2 ns | +6.9 % |
| `IsrBridge::try_push + try_pop (2 threads)` (control) | 39.9 ns | 32.9 ns | -17.5 % |
| `node.enter_auto + commit` (uncontended) | 99.7 ns | 100.1 ns | +0.4 % |
| `enter_async_auto park/wake/admit` | 555.5 ns | 574.1 ns | +3.4 % |

READ THIS HONESTLY. The change is a REORDERING of two atomic operations
in the settle -- the same operations, in the other order -- so it cannot
buy or cost a contended row a quarter of its time. The two CONTROL rows,
which this change cannot touch at all, moved +6.9 % and -17.5 % in the
SAME pair of runs: that is the noise floor of the contended group on this
host, and the contended rows sit INSIDE it. The uncontended rows are the
stable ones (+0.4 % and +3.4 %), and they are the ones that measure the
settle itself. The ordering is a CORRECTNESS fix (F42), not a performance
claim: the numbers here are the tree's readings, not a promise that the
reorder bought anything.

Read the contended group as a GROUP, never as a single row: its rows swap
places between runs (one earlier run of the previous settle tree read
172.0 ns for `node.enter + commit` and 226.7 ns for `node.scoped`; the
settle artifact itself read 232.2 ns and 171.2 ns). The law is the pair,
the range, and the control columns -- quote the artifact, not a smoke
check.

Units: `us` is microseconds, everything else nanoseconds. Rows whose doc
counterparts are derived per-frame/per-lane figures (the `drain_sync` and
`feed` frame costs, the per-lane share of `pool.expired_lanes`) are the
same measurement divided by the row's stated frame/lane count; the doc
test skips those tokens by rule.
| Operation | Average Latency | Notes |
|---|---|---|
| `enter_erased_auto + commit (6 threads)` | **276.9 ns** | contended_multithreaded bench |
| `gateway send (6 threads)` | **198.2 ns** | contended_multithreaded bench |
| `node.enter + commit (6 threads)` | **174.4 ns** | contended_multithreaded bench |
| `node.scoped (6 threads)` | **176.8 ns** | contended_multithreaded bench |
| `IsrBridge::try_push + try_pop (2 threads)` | **32.9 ns** | contended_multithreaded bench |
| `classify_stall_ceiling` | **2.0 ns** | layer1_5_hang_isr bench |
| `IsrBridge::try_push + try_pop` | **7.1 ns** | layer1_5_hang_isr bench |
| `IsrBridge::trip + take_trips` | **9.3 ns** | layer1_5_hang_isr bench |
| `WorkerPulse::kick + PulseWatch::observe` | **5.8 ns** | layer1_5_hang_isr bench |
| `EpochGate::observe` | **2.6 ns** | layer1_core bench |
| `SnubberGuard::new + commit` | **5.4 ns** | layer1_core bench |
| `enter_async_auto (ready poll)` | **156.3 ns** | layer2_async_waiters bench |
| `enter_async_auto park/wake/admit` | **574.1 ns** | layer2_async_waiters bench |
| `ConflateSender::publish (occupied slot)` | **15.6 ns** | layer2_impedance bench |
| `ConflateSender::publish + take_latest` | **21.4 ns** | layer2_impedance bench |
| `guard.commit_enveloped(64 B)` | **121.7 ns** | layer2_impedance bench |
| `node.enter_auto + commit` | **100.1 ns** | layer2_std bench |
| `node.enter + commit` | **107.5 ns** | layer2_std bench |
| `node.enter_with_priority(Critical)` | **104.6 ns** | layer2_std bench |
| `node_passthrough.enter + commit` | **45.4 ns** | layer2_std bench |
| `node_passthrough.scoped + commit` | **45.4 ns** | layer2_std bench |
| `node.scoped (work + auto-commit)` | **98.8 ns** | layer2_std bench |
| `node.transition` | **95.9 ns** | layer2_std bench |
| `TaskConduit::check_directive` | **1.0 ns** | layer2_telemetry bench |
| `gateway send -> recv roundtrip` | **49.7 ns** | layer2_telemetry bench |
| `gateway send (HWM/LWM throttled)` | **16.5 ns** | layer2_telemetry bench |
| `node.next_sequence (auto ticket)` | **4.8 ns** | layer2_telemetry bench |
| `node.stats() snapshot` | **59.8 ns** | layer2_telemetry bench |
| `SnubberStats::shed_total + success_rate_per_mille` | **30.3 ns** | layer2_telemetry bench |
| `AimdLimit::on_success + on_pressure` | **3.7 ns** | layer2_watchdogs bench |
| `HandleWatch<10>::sample (probe)` | **17.6 ns** | layer2_watchdogs bench |
| `jitter_ms (20 % spread)` | **10.5 ns** | layer2_watchdogs bench |
| `MemoryTrend<10>::sample` | **9.8 ns** | layer2_watchdogs bench |
| `MemoryTrend<10>::verdict` | **14.0 ns** | layer2_watchdogs bench |
| `arm_probe_auto + commit` | **208.4 ns** | layer3_alloc bench |
| `PipeDrain::feed (256 frames)` | **35.85 us** | layer4_drain_feed bench |
| `PipeDrain::feed (one frame)` | **193.0 ns** | layer4_drain_feed bench |
| `friction_fn handler call (Arc<dyn Fn>)` | **1.8 ns** | layer4_extensibility bench |
| `friction_wait_ms (adaptive, Arc handler)` | **22.7 ns** | layer4_extensibility bench |
| `friction_wait_ms (adaptive, fn)` | **22.4 ns** | layer4_extensibility bench |
| `NodeName::as_str` | **1.0 ns** | layer4_extensibility bench |
| `NodeName::Owned clone` | **9.9 ns** | layer4_extensibility bench |
| `NodeName::Static clone` | **1.5 ns** | layer4_extensibility bench |
| `ProcessToken::from_bytes` | **52.0 ns** | layer4_layer5_diagnostics bench |
| `process_token.to_bytes()` | **7.6 ns** | layer4_layer5_diagnostics bench |
| `snapshot_v1.encode()` | **1.13 us** | layer4_layer5_diagnostics bench |
| `state_digest.crc()` | **111.4 ns** | layer4_layer5_diagnostics bench |
| `static_node.enter + commit` | **109.7 ns** | layer4_layer5_diagnostics bench |
| `PipeDrain::drain_sync (256 frames)` | **37.38 us** | layer4_pipe_drain bench |
| `StateDigest::write_to(&mut sink)` | **266.2 ns** | layer4_token_sink bench |
| `ProcessToken::write_to(&mut sink)` | **2.0 ns** | layer4_token_sink bench |
| `pool.expired_lanes(lease) (4 lanes)` | **517.8 ns** | layer4_worker_pool bench |
| `lane.attach + note_death (ambush) -> PoolReap` | **302.2 ns** | layer4_worker_pool bench |
| `lane.attach + note_death (escape) -> PoolReap` | **254.6 ns** | layer4_worker_pool bench |
| `namespace_task::pack` | **1.0 ns** | layer4_worker_pool bench |
| `namespace_task::unpack (task_lane + task_local)` | **1.0 ns** | layer4_worker_pool bench |
| `lane.note_memory_kb` | **11.8 ns** | layer4_worker_pool bench |
| `pool.report() (4 lanes)` | **104.8 ns** | layer4_worker_pool bench |
| `FlightTape<6>::last_with_code` | **3.3 ns** | layer5_cold_evidence bench |
| `FlightTape<6>::record_code + newest` | **5.1 ns** | layer5_cold_evidence bench |
| `RankedSet::insert (teardown order)` | **28.0 ns** | layer5_cold_evidence bench |
| `snapshot_v1.decode()` | **1.11 us** | layer5_cold_evidence bench |
| `snapshot_v1.diff (counter deltas)` | **23.4 ns** | layer5_cold_evidence bench |
| `write_triage(card)` | **636.2 ns** | layer5_cold_evidence bench |

# Committed bench snapshot (2026-12-05, anti-barge transfer)

Frozen copy of `target/bench/snapshot.md` -- the per-operation mean point
estimates (ns/op) that `scripts/bench.ps1` assembles from the Criterion
summaries. BENCHMARKS.md -- the single numeric home of the public docs --
cites these numbers and
`tests/doc_sync.rs::test_bench_numbers_match_evidence_artifact` checks
every `~<number>` latency citation against this file, so the table below
is committed verbatim.

Machine: AMD Ryzen 5 4600H, Windows 10 x64, Criterion release profile.
Run: `cargo bench --locked --bench admission_bench` -- every bench group,
64 rows, run in full on 2026-12-05 on an IDLE host (no background load).

The tree these rows measure is the one that carries the LOCK-FREE SETTLE
(F39), the ORDERED books (F42) AND the ANTI-BARGE TRANSFER (F44): the
waiter count rides INSIDE the packed admission word, so the settle's
release and its "is somebody queued?" decision are one atomic step, and
a settle that finds a queued waiter TRANSFERS the slot instead of
releasing it -- the occupancy stays at the ceiling for the whole
hand-off. The settle still never takes the node mutex.

WHAT THE TRANSFER BOUGHT (the A/B). The previous settle tree
(`2026-12-04_bench_snapshot_settle_order.md`) was re-measured on the SAME
idle host, so the two trees differ by the packed-word layout of the
waiter count and by nothing else:

| Row | previous settle tree | this tree | delta |
|---|---|---|---|
| `node.enter + commit (6 threads)` | 174.4 ns | 173.2 ns | -0.7 % |
| `node.scoped (6 threads)` | 176.8 ns | 206.9 ns | +17.0 % |
| `enter_erased_auto + commit (6 threads)` | 276.9 ns | 244.3 ns | -11.8 % |
| `gateway send (6 threads)` (control: no node) | 198.2 ns | 188.0 ns | -5.1 % |
| `IsrBridge::try_push + try_pop (2 threads)` (control) | 32.9 ns | 37.1 ns | +12.8 % |
| `node.enter_auto + commit` (uncontended) | 100.1 ns | 95.4 ns | -4.7 % |
| `enter_async_auto park/wake/admit` | 574.1 ns | 547.1 ns | -4.7 % |

READ THIS HONESTLY. The change moves the waiter count INTO the word the
fast path already compares, and it replaces a separate atomic load with
a read of that same word -- it adds NO atomic RMW to the settle and no
lock. So it cannot cost a contended row a quarter of its time. The rows
this change cannot touch at all moved just as much in the SAME pair of
runs: the gateway channel -5.1 %, the ISR bridge +12.8 %,
`RankedSet::insert` (a pure data structure) -17.1 %, the worker-pool
rescue -16.5 % and `write_triage` +10.2 %. That spread IS the noise
floor of this host, and the contended rows sit INSIDE it. The
uncontended rows are the stable ones, and they are the ones that measure
the settle itself. The transfer is a CORRECTNESS fix (F44), not a
performance claim: the numbers here are the tree's readings, not a
promise that the transfer bought anything.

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
| `enter_erased_auto + commit (6 threads)` | **244.3 ns** | contended_multithreaded bench |
| `gateway send (6 threads)` | **188.0 ns** | contended_multithreaded bench |
| `node.enter + commit (6 threads)` | **173.2 ns** | contended_multithreaded bench |
| `node.scoped (6 threads)` | **206.9 ns** | contended_multithreaded bench |
| `IsrBridge::try_push + try_pop (2 threads)` | **37.1 ns** | contended_multithreaded bench |
| `classify_stall_ceiling` | **2.0 ns** | layer1_5_hang_isr bench |
| `IsrBridge::try_push + try_pop` | **7.2 ns** | layer1_5_hang_isr bench |
| `IsrBridge::trip + take_trips` | **9.4 ns** | layer1_5_hang_isr bench |
| `WorkerPulse::kick + PulseWatch::observe` | **5.8 ns** | layer1_5_hang_isr bench |
| `EpochGate::observe` | **2.6 ns** | layer1_core bench |
| `SnubberGuard::new + commit` | **5.4 ns** | layer1_core bench |
| `enter_async_auto (ready poll)` | **151.6 ns** | layer2_async_waiters bench |
| `enter_async_auto park/wake/admit` | **547.1 ns** | layer2_async_waiters bench |
| `ConflateSender::publish (occupied slot)` | **15.6 ns** | layer2_impedance bench |
| `ConflateSender::publish + take_latest` | **21.3 ns** | layer2_impedance bench |
| `guard.commit_enveloped(64 B)` | **112.4 ns** | layer2_impedance bench |
| `node.enter_auto + commit` | **95.4 ns** | layer2_std bench |
| `node.enter + commit` | **106.5 ns** | layer2_std bench |
| `node.enter_with_priority(Critical)` | **105.5 ns** | layer2_std bench |
| `node_passthrough.enter + commit` | **43.5 ns** | layer2_std bench |
| `node_passthrough.scoped + commit` | **44.0 ns** | layer2_std bench |
| `node.scoped (work + auto-commit)` | **92.3 ns** | layer2_std bench |
| `node.transition` | **91.6 ns** | layer2_std bench |
| `TaskConduit::check_directive` | **1.0 ns** | layer2_telemetry bench |
| `gateway send -> recv roundtrip` | **50.3 ns** | layer2_telemetry bench |
| `gateway send (HWM/LWM throttled)` | **16.6 ns** | layer2_telemetry bench |
| `node.next_sequence (auto ticket)` | **4.8 ns** | layer2_telemetry bench |
| `node.stats() snapshot` | **59.7 ns** | layer2_telemetry bench |
| `SnubberStats::shed_total + success_rate_per_mille` | **30.2 ns** | layer2_telemetry bench |
| `AimdLimit::on_success + on_pressure` | **3.7 ns** | layer2_watchdogs bench |
| `HandleWatch<10>::sample (probe)` | **17.9 ns** | layer2_watchdogs bench |
| `jitter_ms (20 % spread)` | **10.6 ns** | layer2_watchdogs bench |
| `MemoryTrend<10>::sample` | **9.6 ns** | layer2_watchdogs bench |
| `MemoryTrend<10>::verdict` | **13.9 ns** | layer2_watchdogs bench |
| `arm_probe_auto + commit` | **216.7 ns** | layer3_alloc bench |
| `PipeDrain::feed (256 frames)` | **36.17 us** | layer4_drain_feed bench |
| `PipeDrain::feed (one frame)` | **198.0 ns** | layer4_drain_feed bench |
| `friction_fn handler call (Arc<dyn Fn>)` | **1.8 ns** | layer4_extensibility bench |
| `friction_wait_ms (adaptive, Arc handler)` | **22.3 ns** | layer4_extensibility bench |
| `friction_wait_ms (adaptive, fn)` | **22.4 ns** | layer4_extensibility bench |
| `NodeName::as_str` | **1.0 ns** | layer4_extensibility bench |
| `NodeName::Owned clone` | **9.9 ns** | layer4_extensibility bench |
| `NodeName::Static clone` | **1.5 ns** | layer4_extensibility bench |
| `ProcessToken::from_bytes` | **51.9 ns** | layer4_layer5_diagnostics bench |
| `process_token.to_bytes()` | **7.6 ns** | layer4_layer5_diagnostics bench |
| `snapshot_v1.encode()` | **1.11 us** | layer4_layer5_diagnostics bench |
| `state_digest.crc()` | **111.6 ns** | layer4_layer5_diagnostics bench |
| `static_node.enter + commit` | **104.9 ns** | layer4_layer5_diagnostics bench |
| `PipeDrain::drain_sync (256 frames)` | **37.65 us** | layer4_pipe_drain bench |
| `StateDigest::write_to(&mut sink)` | **269.7 ns** | layer4_token_sink bench |
| `ProcessToken::write_to(&mut sink)` | **2.0 ns** | layer4_token_sink bench |
| `pool.expired_lanes(lease) (4 lanes)` | **508.3 ns** | layer4_worker_pool bench |
| `lane.attach + note_death (ambush) -> PoolReap` | **252.3 ns** | layer4_worker_pool bench |
| `lane.attach + note_death (escape) -> PoolReap` | **199.7 ns** | layer4_worker_pool bench |
| `namespace_task::pack` | **1.0 ns** | layer4_worker_pool bench |
| `namespace_task::unpack (task_lane + task_local)` | **1.0 ns** | layer4_worker_pool bench |
| `lane.note_memory_kb` | **11.9 ns** | layer4_worker_pool bench |
| `pool.report() (4 lanes)` | **109.4 ns** | layer4_worker_pool bench |
| `FlightTape<6>::last_with_code` | **3.4 ns** | layer5_cold_evidence bench |
| `FlightTape<6>::record_code + newest` | **5.2 ns** | layer5_cold_evidence bench |
| `RankedSet::insert (teardown order)` | **23.2 ns** | layer5_cold_evidence bench |
| `snapshot_v1.decode()` | **1.14 us** | layer5_cold_evidence bench |
| `snapshot_v1.diff (counter deltas)` | **24.4 ns** | layer5_cold_evidence bench |
| `write_triage(card)` | **701.1 ns** | layer5_cold_evidence bench |
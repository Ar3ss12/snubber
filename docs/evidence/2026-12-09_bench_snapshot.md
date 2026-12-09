# Committed bench snapshot (2026-12-09)

Frozen copy of `target/bench/snapshot.md` -- the per-operation mean point
estimates (ns/op) that `scripts/bench.ps1` assembles from the Criterion
summaries. BENCHMARKS.md -- the single numeric home of the public docs --
cites these numbers and
`tests/doc_sync.rs::test_bench_numbers_match_evidence_artifact` checks
every `~<number>` latency citation against this file, so the table below
is committed verbatim.

Machine: AMD Ryzen 5 4600H, Windows 10 x64, Criterion release profile.
Run: `cargo bench --locked --bench admission_bench` -- every bench group,
68 rows, run in full on 2026-12-09.

THE TREE. The crate code is the RELEASED 0.10.0 tree (tag `v0.10.0`,
commit `a0bac9d`): the lease law (0.9.0) and the replay FACT (0.10.0) are
in it, and NOTHING in `src/` changed since that tag. The bench harness
did not change either -- its last commit is `b62f8de`, before the 0.9.0
line -- so every row below was measured by the SAME code that measured
the previous artifact.

WHAT THIS RUN IS NOT. It is not a performance claim about 0.10.0: the
crate code did not change between the two runs this artifact compares, so
every delta below is the HOST's noise floor -- neither a regression nor a
win is claimed for a row whose code did not change. The rows that moved
most are the ones no code change could touch: the cold verdict line -85.5
%, `RankedSet::insert` (a pure data structure) -25.3 %, and the
one-atomic-load telemetry poll +36 % -- a counter so short that the
measurement is mostly cache state. The CONTENDED group moved inside the
same spread (+12 %, +16 %, +8 %, -5 %, -8 %). Read the group, never a
single row.

THE BIG ONE. The cold verdict line reads 325 ns now and 2.24 us in the
December artifact, and Criterion's own baseline agrees (-85.5 %). The bench
closure and the crate function are byte-identical between the two runs --
so the December figure is NOT reproducible, and this crate does not claim
it. A cold row nobody re-measured for five months can drift by an order
of magnitude without a byte changing. That is the lesson of the artifact
itself: a number nobody re-measured is a CLAIM, not a measurement.

| Row | earlier run (2026-12-05) | this run | delta |
|---|---|---|---|
| `diagnostic_line` (cold verdict line) | 2.24 us | 325.0 ns | -85.5 % |
| `RankedSet::insert` (control: pure data structure) | 35.1 ns | 26.2 ns | -25.3 % |
| `TaskConduit::check_directive` (one atomic load) | 1.1 ns | 1.5 ns | +36.4 % |
| `node.scoped` (6 threads) | 168.9 ns | 196.4 ns | +16.3 % |
| `node.enter + commit` (6 threads) | 172.4 ns | 193.3 ns | +12.2 % |
| `write_triage(card)` (cold card) | 625.4 ns | 690.9 ns | +10.5 % |
| `lane.attach + note_death` (ambush) -> PoolReap | 291.8 ns | 317.8 ns | +8.9 % |
| `enter_async_auto` park/wake/admit | 535.8 ns | 576.3 ns | +7.6 % |
| `enter_erased_auto + commit` (6 threads) | 251.3 ns | 270.2 ns | +7.5 % |
| `ProcessToken::from_bytes()` | 59.8 ns | 52.9 ns | -11.5 % |
| `IsrBridge::try_push + try_pop` (2 threads, control) | 37.2 ns | 34.2 ns | -8.1 % |
| `gateway send` (6 threads, control: no node) | 188.6 ns | 178.8 ns | -5.2 % |

Units: `us` is microseconds, everything else nanoseconds. Rows whose doc
counterparts are derived per-frame/per-lane figures (the `drain_sync` and
`feed` frame costs, the per-lane share of `pool.expired_lanes`) are the
same measurement divided by the row's stated frame/lane count; the doc
test skips those tokens by rule.
| Operation | Average Latency | Notes |
|---|---|---|
| `enter_erased_auto + commit (6 threads)` | **270.2 ns** | contended_multithreaded bench |
| `gateway send (6 threads)` | **178.8 ns** | contended_multithreaded bench |
| `node.enter + commit (6 threads)` | **193.3 ns** | contended_multithreaded bench |
| `node.scoped (6 threads)` | **196.4 ns** | contended_multithreaded bench |
| `IsrBridge::try_push + try_pop (2 threads)` | **34.2 ns** | contended_multithreaded bench |
| `classify_stall_ceiling` | **1.9 ns** | layer1_5_hang_isr bench |
| `IsrBridge::try_push + try_pop` | **7.2 ns** | layer1_5_hang_isr bench |
| `IsrBridge::trip + take_trips` | **9.3 ns** | layer1_5_hang_isr bench |
| `WorkerPulse::kick + PulseWatch::observe` | **5.7 ns** | layer1_5_hang_isr bench |
| `EpochGate::observe` | **2.6 ns** | layer1_core bench |
| `SnubberGuard::new + commit` | **5.3 ns** | layer1_core bench |
| `enter_async_auto (ready poll)` | **148.8 ns** | layer2_async_waiters bench |
| `enter_async_auto park/wake/admit` | **576.3 ns** | layer2_async_waiters bench |
| `ConflateSender::publish (occupied slot)` | **15.7 ns** | layer2_impedance bench |
| `ConflateSender::publish + take_latest` | **21.6 ns** | layer2_impedance bench |
| `guard.commit_enveloped(64 B)` | **111.6 ns** | layer2_impedance bench |
| `node.enter_auto + commit` | **96.0 ns** | layer2_std bench |
| `node.enter + commit` | **104.9 ns** | layer2_std bench |
| `node.enter_with_priority(Critical)` | **105.1 ns** | layer2_std bench |
| `node_passthrough.enter + commit` | **47.5 ns** | layer2_std bench |
| `node_passthrough.scoped + commit` | **47.6 ns** | layer2_std bench |
| `node.scoped (work + auto-commit)` | **88.0 ns** | layer2_std bench |
| `node.transition` | **89.8 ns** | layer2_std bench |
| `TaskConduit::check_directive` | **1.5 ns** | layer2_telemetry bench |
| `gateway send -> recv roundtrip` | **50.0 ns** | layer2_telemetry bench |
| `gateway send (HWM/LWM throttled)` | **16.7 ns** | layer2_telemetry bench |
| `SnubberNode::in_flight (live occupancy read)` | **0.5 ns** | layer2_telemetry bench |
| `node.next_sequence (auto ticket)` | **4.9 ns** | layer2_telemetry bench |
| `node.stats() snapshot` | **61.0 ns** | layer2_telemetry bench |
| `SnubberStats::shed_total + success_rate_per_mille` | **31.1 ns** | layer2_telemetry bench |
| `AimdLimit::on_success + on_pressure` | **3.7 ns** | layer2_watchdogs bench |
| `HandleWatch<10>::sample (probe)` | **17.8 ns** | layer2_watchdogs bench |
| `jitter_ms (20 % spread)` | **10.5 ns** | layer2_watchdogs bench |
| `MemoryTrend<10>::sample` | **9.8 ns** | layer2_watchdogs bench |
| `MemoryTrend<10>::verdict` | **14.8 ns** | layer2_watchdogs bench |
| `arm_probe_auto + commit` | **201.6 ns** | layer3_alloc bench |
| `PipeDrain::feed (256 frames)` | **36.25 us** | layer4_drain_feed bench |
| `PipeDrain::feed (one frame)` | **193.3 ns** | layer4_drain_feed bench |
| `friction_fn handler call (Arc<dyn Fn>)` | **1.8 ns** | layer4_extensibility bench |
| `friction_wait_ms (adaptive, Arc handler)` | **22.5 ns** | layer4_extensibility bench |
| `friction_wait_ms (adaptive, fn)` | **21.0 ns** | layer4_extensibility bench |
| `NodeLabel::new (visible prefix + FNV-1a of the full name)` | **32.5 ns** | layer4_extensibility bench |
| `NodeName::as_str` | **1.1 ns** | layer4_extensibility bench |
| `NodeName::Owned clone` | **10.0 ns** | layer4_extensibility bench |
| `NodeName::Static clone` | **1.5 ns** | layer4_extensibility bench |
| `ProcessToken::from_bytes` | **52.9 ns** | layer4_layer5_diagnostics bench |
| `process_token.to_bytes()` | **7.6 ns** | layer4_layer5_diagnostics bench |
| `snapshot_v1.encode()` | **1.12 us** | layer4_layer5_diagnostics bench |
| `state_digest.crc()` | **113.2 ns** | layer4_layer5_diagnostics bench |
| `static_node.enter + commit` | **105.9 ns** | layer4_layer5_diagnostics bench |
| `PipeDrain::drain_sync (256 frames)` | **36.68 us** | layer4_pipe_drain bench |
| `StateDigest::write_to(&mut sink)` | **269.2 ns** | layer4_token_sink bench |
| `ProcessToken::write_to(&mut sink)` | **2.1 ns** | layer4_token_sink bench |
| `pool.expired_lanes(lease) (4 lanes)` | **516.6 ns** | layer4_worker_pool bench |
| `lane.attach + note_death (ambush) -> PoolReap` | **317.8 ns** | layer4_worker_pool bench |
| `lane.attach + note_death (escape) -> PoolReap` | **287.6 ns** | layer4_worker_pool bench |
| `namespace_task::pack` | **1.0 ns** | layer4_worker_pool bench |
| `namespace_task::unpack (task_lane + task_local)` | **1.0 ns** | layer4_worker_pool bench |
| `lane.note_memory_kb` | **11.8 ns** | layer4_worker_pool bench |
| `pool.report() (4 lanes)` | **112.4 ns** | layer4_worker_pool bench |
| `diagnostic_line (FNV-1a verdict hash)` | **325.0 ns** | layer5_cold_evidence bench |
| `FlightTape<6>::last_with_code` | **3.3 ns** | layer5_cold_evidence bench |
| `FlightTape<6>::record_code + newest` | **5.1 ns** | layer5_cold_evidence bench |
| `NodeSet::snapshots (4 registered nodes)` | **384.1 ns** | layer5_cold_evidence bench |
| `RankedSet::insert (teardown order)` | **26.2 ns** | layer5_cold_evidence bench |
| `snapshot_v1.decode()` | **1.12 us** | layer5_cold_evidence bench |
| `snapshot_v1.diff (counter deltas)` | **24.1 ns** | layer5_cold_evidence bench |
| `write_triage(card)` | **690.9 ns** | layer5_cold_evidence bench |

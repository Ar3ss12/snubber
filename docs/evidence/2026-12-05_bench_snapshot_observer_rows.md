# Committed bench snapshot (2026-12-05, observer rows)

Frozen copy of `target/bench/snapshot.md` -- the per-operation mean point
estimates (ns/op) that `scripts/bench.ps1` assembles from the Criterion
summaries. BENCHMARKS.md -- the single numeric home of the public docs --
cites these numbers and
`tests/doc_sync.rs::test_bench_numbers_match_evidence_artifact` checks
every `~<number>` latency citation against this file, so the table below
is committed verbatim.

Machine: AMD Ryzen 5 4600H, Windows 10 x64, Criterion release profile.
Run: `cargo bench --locked --bench admission_bench` -- every bench group,
68 rows, run in full on 2026-12-05 on an IDLE host (no background load).

THE TREE. The crate code is the RELEASED 0.8.0 tree (tag `v0.8.0`, commit
`16061a7`): nothing in `src/` changed since that tag. What grew is the
HARNESS -- four rows for the paths 0.8 introduced and left unmeasured:
the live occupancy gauge (`SnubberNode::in_flight`), the telemetry name
(`NodeLabel::new`), the multi-node board (`NodeSet::snapshots`) and the
one-line verdict (`diagnostic_line`). Every other row was re-measured on
the same tree.

WHAT THIS RUN IS NOT. It is not a performance claim about 0.8.0: the
crate code did not change between the two runs of this day, so every
delta below is the HOST's noise floor -- neither a regression nor a win.
The rows that moved most are the ones no code change could touch:
`RankedSet::insert` (a pure data structure) +51.3 %, the worker-pool
rescue +31.5 %, `write_triage` -10.8 %. The contended group moved inside
the same spread (`node.scoped` -18.4 %, `node.enter` -0.5 %). Read the
group, never a single row.

| Row | earlier run (2026-12-05) | this run | delta |
|---|---|---|---|
| `node.enter + commit` (uncontended) | 106.5 ns | 105.3 ns | -1.1 % |
| `node.enter_auto + commit` (uncontended) | 95.4 ns | 100.6 ns | +5.5 % |
| `enter_async_auto park/wake/admit` | 547.1 ns | 535.8 ns | -2.1 % |
| `node.enter + commit (6 threads)` | 173.2 ns | 172.4 ns | -0.5 % |
| `node.scoped (6 threads)` | 206.9 ns | 168.9 ns | -18.4 % |
| `enter_erased_auto + commit (6 threads)` | 244.3 ns | 251.3 ns | +2.9 % |
| `gateway send (6 threads)` (control: no node) | 188.0 ns | 188.6 ns | +0.3 % |
| `IsrBridge::try_push + try_pop (2 threads)` (control) | 37.1 ns | 37.2 ns | +0.3 % |
| `RankedSet::insert (teardown order)` (control: pure data structure) | 23.2 ns | 35.1 ns | +51.3 % |
| `write_triage(card)` (control: cold card) | 701.1 ns | 625.4 ns | -10.8 % |

THE FOUR NEW ROWS. Three of them are the paths 0.8 added and nobody had
measured; the fourth is the cold verdict line a user pastes into a bug
report.

| Row | Cost | What it is |
|---|---|---|
| `SnubberNode::in_flight` | 0.5 ns | one atomic load on the admission book, no mutex, no allocation |
| `NodeLabel::new` | 32.6 ns | the visible prefix plus an FNV-1a of the FULL name, fixed size, no allocation |
| `NodeSet::snapshots` | 377.8 ns | four cold snapshots, one per registered node; the fresh vector IS the API |
| `diagnostic_line` | 2.24 us | the FNV-1a verdict line, built per call (its String IS the API) |

Units: `us` is microseconds, everything else nanoseconds. Rows whose doc
counterparts are derived per-frame/per-lane figures (the `drain_sync` and
`feed` frame costs, the per-lane share of `pool.expired_lanes`) are the
same measurement divided by the row's stated frame/lane count; the doc
test skips those tokens by rule.
| Operation | Average Latency | Notes |
|---|---|---|
| `enter_erased_auto + commit (6 threads)` | **251.3 ns** | contended_multithreaded bench |
| `gateway send (6 threads)` | **188.6 ns** | contended_multithreaded bench |
| `node.enter + commit (6 threads)` | **172.4 ns** | contended_multithreaded bench |
| `node.scoped (6 threads)` | **168.9 ns** | contended_multithreaded bench |
| `IsrBridge::try_push + try_pop (2 threads)` | **37.2 ns** | contended_multithreaded bench |
| `classify_stall_ceiling` | **2.1 ns** | layer1_5_hang_isr bench |
| `IsrBridge::try_push + try_pop` | **7.1 ns** | layer1_5_hang_isr bench |
| `IsrBridge::trip + take_trips` | **9.3 ns** | layer1_5_hang_isr bench |
| `WorkerPulse::kick + PulseWatch::observe` | **5.7 ns** | layer1_5_hang_isr bench |
| `EpochGate::observe` | **2.6 ns** | layer1_core bench |
| `SnubberGuard::new + commit` | **5.3 ns** | layer1_core bench |
| `enter_async_auto (ready poll)` | **143.9 ns** | layer2_async_waiters bench |
| `enter_async_auto park/wake/admit` | **535.8 ns** | layer2_async_waiters bench |
| `ConflateSender::publish (occupied slot)` | **15.6 ns** | layer2_impedance bench |
| `ConflateSender::publish + take_latest` | **21.5 ns** | layer2_impedance bench |
| `guard.commit_enveloped(64 B)` | **115.6 ns** | layer2_impedance bench |
| `node.enter_auto + commit` | **100.6 ns** | layer2_std bench |
| `node.enter + commit` | **105.3 ns** | layer2_std bench |
| `node.enter_with_priority(Critical)` | **111.0 ns** | layer2_std bench |
| `node_passthrough.enter + commit` | **49.6 ns** | layer2_std bench |
| `node_passthrough.scoped + commit` | **44.5 ns** | layer2_std bench |
| `node.scoped (work + auto-commit)` | **92.5 ns** | layer2_std bench |
| `node.transition` | **94.4 ns** | layer2_std bench |
| `TaskConduit::check_directive` | **1.1 ns** | layer2_telemetry bench |
| `gateway send -> recv roundtrip` | **49.4 ns** | layer2_telemetry bench |
| `gateway send (HWM/LWM throttled)` | **16.6 ns** | layer2_telemetry bench |
| `SnubberNode::in_flight (live occupancy read)` | **0.5 ns** | layer2_telemetry bench |
| `node.next_sequence (auto ticket)` | **4.8 ns** | layer2_telemetry bench |
| `node.stats() snapshot` | **59.9 ns** | layer2_telemetry bench |
| `SnubberStats::shed_total + success_rate_per_mille` | **30.5 ns** | layer2_telemetry bench |
| `AimdLimit::on_success + on_pressure` | **3.7 ns** | layer2_watchdogs bench |
| `HandleWatch<10>::sample (probe)` | **17.6 ns** | layer2_watchdogs bench |
| `jitter_ms (20 % spread)` | **10.5 ns** | layer2_watchdogs bench |
| `MemoryTrend<10>::sample` | **10.8 ns** | layer2_watchdogs bench |
| `MemoryTrend<10>::verdict` | **14.0 ns** | layer2_watchdogs bench |
| `arm_probe_auto + commit` | **201.0 ns** | layer3_alloc bench |
| `PipeDrain::feed (256 frames)` | **37.21 us** | layer4_drain_feed bench |
| `PipeDrain::feed (one frame)` | **202.8 ns** | layer4_drain_feed bench |
| `friction_fn handler call (Arc<dyn Fn>)` | **1.8 ns** | layer4_extensibility bench |
| `friction_wait_ms (adaptive, Arc handler)` | **22.3 ns** | layer4_extensibility bench |
| `friction_wait_ms (adaptive, fn)` | **22.3 ns** | layer4_extensibility bench |
| `NodeLabel::new (visible prefix + FNV-1a of the full name)` | **32.6 ns** | layer4_extensibility bench |
| `NodeName::as_str` | **1.0 ns** | layer4_extensibility bench |
| `NodeName::Owned clone` | **9.9 ns** | layer4_extensibility bench |
| `NodeName::Static clone` | **1.5 ns** | layer4_extensibility bench |
| `ProcessToken::from_bytes` | **59.8 ns** | layer4_layer5_diagnostics bench |
| `process_token.to_bytes()` | **7.7 ns** | layer4_layer5_diagnostics bench |
| `snapshot_v1.encode()` | **1.12 us** | layer4_layer5_diagnostics bench |
| `state_digest.crc()` | **113.6 ns** | layer4_layer5_diagnostics bench |
| `static_node.enter + commit` | **104.2 ns** | layer4_layer5_diagnostics bench |
| `PipeDrain::drain_sync (256 frames)` | **40.33 us** | layer4_pipe_drain bench |
| `StateDigest::write_to(&mut sink)` | **269.8 ns** | layer4_token_sink bench |
| `ProcessToken::write_to(&mut sink)` | **2.1 ns** | layer4_token_sink bench |
| `pool.expired_lanes(lease) (4 lanes)` | **512.0 ns** | layer4_worker_pool bench |
| `lane.attach + note_death (ambush) -> PoolReap` | **291.8 ns** | layer4_worker_pool bench |
| `lane.attach + note_death (escape) -> PoolReap` | **262.6 ns** | layer4_worker_pool bench |
| `namespace_task::pack` | **1.0 ns** | layer4_worker_pool bench |
| `namespace_task::unpack (task_lane + task_local)` | **1.0 ns** | layer4_worker_pool bench |
| `lane.note_memory_kb` | **11.8 ns** | layer4_worker_pool bench |
| `pool.report() (4 lanes)` | **107.7 ns** | layer4_worker_pool bench |
| `diagnostic_line (FNV-1a verdict hash)` | **2.24 us** | layer5_cold_evidence bench |
| `FlightTape<6>::last_with_code` | **3.3 ns** | layer5_cold_evidence bench |
| `FlightTape<6>::record_code + newest` | **5.1 ns** | layer5_cold_evidence bench |
| `NodeSet::snapshots (4 registered nodes)` | **377.8 ns** | layer5_cold_evidence bench |
| `RankedSet::insert (teardown order)` | **35.1 ns** | layer5_cold_evidence bench |
| `snapshot_v1.decode()` | **1.12 us** | layer5_cold_evidence bench |
| `snapshot_v1.diff (counter deltas)` | **23.1 ns** | layer5_cold_evidence bench |
| `write_triage(card)` | **625.4 ns** | layer5_cold_evidence bench |
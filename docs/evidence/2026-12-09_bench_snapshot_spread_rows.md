# Committed bench snapshot (2026-12-09, spread rows)

Frozen copy of `target/bench/snapshot.md` -- the per-operation mean point
estimates (ns/op) that `scripts/bench.ps1` assembles from the Criterion
summaries, AND the spread of the same runs: the median, the p90, the p99
and the worst batch. BENCHMARKS.md -- the single numeric home of the
public docs -- cites these numbers and
`tests/doc_sync.rs::test_bench_numbers_match_evidence_artifact` checks
every `~<number>` latency citation against this file, so the table below
is committed verbatim.

Machine: AMD Ryzen 5 4600H, Windows 10 x64, Criterion release profile.
Run: `cargo bench --locked --bench admission_bench` -- every bench group,
74 rows in EACH of the two tables, run in full on 2026-12-09.

THE TREE. The crate code is the RELEASED 0.10.0 tree (tag `v0.10.0`,
commit `a0bac9d`): the lease law (0.9.0) and the replay FACT (0.10.0) are
in it, and NOTHING in `src/` changed since that tag. The HARNESS grew:
six rows for the contracts 0.9.0 and 0.10.0 introduced and nobody
measured -- the lease death notice, the resource hand-off, the node-level
anomaly gate, the live triage card, the ARMED rate limiter, and the price
of the replay fact.

WHAT THIS RUN IS NOT. It is not a performance claim about 0.10.0: the
crate code did not change between the two runs this artifact compares, so
every delta against the December artifact is the HOST's, not the crate's.

THE SPREAD IS THE POINT. The mean is the number that HIDES a slow core:
one batch that ran on a loaded core moves the mean and nothing else. The
second table is the distribution of the SAME run -- criterion measures N
BATCHES (each an average over many iterations), so the percentiles here
are over those batches, not over raw single iterations. That is the
honest limit of what a criterion run can say about a tail, and it is
still the difference between "96 ns" and "96 ns, and 180 ns on the bad
core".

Units: `us` is microseconds, everything else nanoseconds. Rows whose doc
counterparts are derived per-frame/per-lane figures (the `drain_sync` and
`feed` frame costs, the per-lane share of `pool.expired_lanes`) are the
same measurement divided by the row's stated frame/lane count; the doc
test skips those tokens by rule.

| Operation | Average Latency | Notes |
|---|---|---|
| `enter_erased_auto + commit (6 threads)` | **250.6 ns** | contended_multithreaded bench |
| `gateway send (6 threads)` | **178.7 ns** | contended_multithreaded bench |
| `node.enter + commit (6 threads)` | **195.6 ns** | contended_multithreaded bench |
| `node.scoped (6 threads)` | **196.0 ns** | contended_multithreaded bench |
| `IsrBridge::try_push + try_pop (2 threads)` | **36.9 ns** | contended_multithreaded bench |
| `classify_stall_ceiling` | **1.8 ns** | layer1_5_hang_isr bench |
| `IsrBridge::try_push + try_pop` | **7.1 ns** | layer1_5_hang_isr bench |
| `IsrBridge::trip + take_trips` | **9.4 ns** | layer1_5_hang_isr bench |
| `WorkerPulse::kick + PulseWatch::observe` | **5.7 ns** | layer1_5_hang_isr bench |
| `EpochGate::observe` | **2.5 ns** | layer1_core bench |
| `SnubberGuard::new + commit` | **5.4 ns** | layer1_core bench |
| `enter_async_auto (ready poll)` | **143.9 ns** | layer2_async_waiters bench |
| `enter_async_auto park/wake/admit` | **576.5 ns** | layer2_async_waiters bench |
| `ConflateSender::publish (occupied slot)` | **15.7 ns** | layer2_impedance bench |
| `ConflateSender::publish + take_latest` | **21.5 ns** | layer2_impedance bench |
| `guard.commit_enveloped(64 B)` | **111.7 ns** | layer2_impedance bench |
| `node.enter_auto + commit` | **92.8 ns** | layer2_std bench |
| `node.enter + commit` | **98.3 ns** | layer2_std bench |
| `node.enter_with_priority(Critical)` | **100.1 ns** | layer2_std bench |
| `rate limiter ARMED (node.enter_auto + commit)` | **147.8 ns** | layer2_std bench |
| `node_passthrough.enter + commit` | **42.0 ns** | layer2_std bench |
| `node_passthrough.scoped + commit` | **44.4 ns** | layer2_std bench |
| `node.scoped (work + auto-commit)` | **90.0 ns** | layer2_std bench |
| `node.transition` | **88.7 ns** | layer2_std bench |
| `TaskConduit::check_directive` | **1.5 ns** | layer2_telemetry bench |
| `gateway send -> recv roundtrip` | **50.0 ns** | layer2_telemetry bench |
| `gateway send (HWM/LWM throttled)` | **16.7 ns** | layer2_telemetry bench |
| `SnubberNode::in_flight (live occupancy read)` | **0.5 ns** | layer2_telemetry bench |
| `node.next_sequence (auto ticket)` | **4.9 ns** | layer2_telemetry bench |
| `node.stats() snapshot` | **60.1 ns** | layer2_telemetry bench |
| `SnubberStats::shed_total + success_rate_per_mille` | **30.4 ns** | layer2_telemetry bench |
| `AimdLimit::on_success + on_pressure` | **3.7 ns** | layer2_watchdogs bench |
| `HandleWatch<10>::sample (probe)` | **17.8 ns** | layer2_watchdogs bench |
| `jitter_ms (20 % spread)` | **10.5 ns** | layer2_watchdogs bench |
| `MemoryTrend<10>::sample` | **9.7 ns** | layer2_watchdogs bench |
| `MemoryTrend<10>::verdict` | **14.1 ns** | layer2_watchdogs bench |
| `arm_probe_auto + commit` | **198.8 ns** | layer3_alloc bench |
| `LeaseChannel::send + try_recv (death notice)` | **42.8 ns** | layer3_lease bench |
| `AsyncResource drop -> mailbox hand-off` | **62.1 ns** | layer3_lease bench |
| `PipeDrain::feed (256 frames)` | **35.89 us** | layer4_drain_feed bench |
| `PipeDrain::feed (one frame)` | **194.6 ns** | layer4_drain_feed bench |
| `PipeDrain::feed (replayed arm, fact stated)` | **211.3 ns** | layer4_drain_feed bench |
| `friction_fn handler call (Arc<dyn Fn>)` | **1.8 ns** | layer4_extensibility bench |
| `friction_wait_ms (adaptive, Arc handler)` | **22.4 ns** | layer4_extensibility bench |
| `friction_wait_ms (adaptive, fn)` | **22.4 ns** | layer4_extensibility bench |
| `NodeLabel::new (visible prefix + FNV-1a of the full name)` | **33.5 ns** | layer4_extensibility bench |
| `NodeName::as_str` | **1.0 ns** | layer4_extensibility bench |
| `NodeName::Owned clone` | **9.9 ns** | layer4_extensibility bench |
| `NodeName::Static clone` | **1.5 ns** | layer4_extensibility bench |
| `ProcessToken::from_bytes` | **52.6 ns** | layer4_layer5_diagnostics bench |
| `process_token.to_bytes()` | **7.6 ns** | layer4_layer5_diagnostics bench |
| `snapshot_v1.encode()` | **1.12 us** | layer4_layer5_diagnostics bench |
| `state_digest.crc()` | **111.6 ns** | layer4_layer5_diagnostics bench |
| `static_node.enter + commit` | **101.6 ns** | layer4_layer5_diagnostics bench |
| `PipeDrain::drain_sync (256 frames)` | **36.51 us** | layer4_pipe_drain bench |
| `StateDigest::write_to(&mut sink)` | **268.9 ns** | layer4_token_sink bench |
| `ProcessToken::write_to(&mut sink)` | **2.0 ns** | layer4_token_sink bench |
| `pool.expired_lanes(lease) (4 lanes)` | **512.2 ns** | layer4_worker_pool bench |
| `lane.attach + note_death (ambush) -> PoolReap` | **312.2 ns** | layer4_worker_pool bench |
| `lane.attach + note_death (escape) -> PoolReap` | **289.2 ns** | layer4_worker_pool bench |
| `namespace_task::pack` | **1.0 ns** | layer4_worker_pool bench |
| `namespace_task::unpack (task_lane + task_local)` | **1.0 ns** | layer4_worker_pool bench |
| `lane.note_memory_kb` | **11.8 ns** | layer4_worker_pool bench |
| `pool.report() (4 lanes)` | **111.8 ns** | layer4_worker_pool bench |
| `find_anomalies_for_node (the node-level gate)` | **79.4 ns** | layer5_cold_evidence bench |
| `diagnostic_line (FNV-1a verdict hash)` | **307.3 ns** | layer5_cold_evidence bench |
| `FlightTape<6>::last_with_code` | **3.3 ns** | layer5_cold_evidence bench |
| `FlightTape<6>::record_code + newest` | **5.1 ns** | layer5_cold_evidence bench |
| `NodeSet::snapshots (4 registered nodes)` | **381.1 ns** | layer5_cold_evidence bench |
| `RankedSet::insert (teardown order)` | **27.3 ns** | layer5_cold_evidence bench |
| `snapshot_v1.decode()` | **1.11 us** | layer5_cold_evidence bench |
| `snapshot_v1.diff (counter deltas)` | **23.9 ns** | layer5_cold_evidence bench |
| `write_triage(card)` | **674.6 ns** | layer5_cold_evidence bench |
| `write_triage_node(card + live columns)` | **849.9 ns** | layer5_cold_evidence bench |

| Operation | Median | p90 | p99 | Worst batch | Notes |
|---|---|---|---|---|---|
| `enter_erased_auto + commit (6 threads)` | **251.4 ns** | **272.1 ns** | **357.2 ns** | **357.2 ns** | contended_multithreaded bench |
| `gateway send (6 threads)` | **166.2 ns** | **216.7 ns** | **253.1 ns** | **253.1 ns** | contended_multithreaded bench |
| `node.enter + commit (6 threads)` | **192.9 ns** | **207.2 ns** | **309.0 ns** | **309.0 ns** | contended_multithreaded bench |
| `node.scoped (6 threads)` | **193.3 ns** | **206.6 ns** | **292.9 ns** | **292.9 ns** | contended_multithreaded bench |
| `IsrBridge::try_push + try_pop (2 threads)` | **33.1 ns** | **51.0 ns** | **56.1 ns** | **56.1 ns** | contended_multithreaded bench |
| `classify_stall_ceiling` | **1.8 ns** | **1.9 ns** | **2.0 ns** | **2.0 ns** | layer1_5_hang_isr bench |
| `IsrBridge::try_push + try_pop` | **7.1 ns** | **7.1 ns** | **7.5 ns** | **7.5 ns** | layer1_5_hang_isr bench |
| `IsrBridge::trip + take_trips` | **9.2 ns** | **9.8 ns** | **11.2 ns** | **11.2 ns** | layer1_5_hang_isr bench |
| `WorkerPulse::kick + PulseWatch::observe` | **5.7 ns** | **5.7 ns** | **5.8 ns** | **5.8 ns** | layer1_5_hang_isr bench |
| `EpochGate::observe` | **2.5 ns** | **2.6 ns** | **2.7 ns** | **2.7 ns** | layer1_core bench |
| `SnubberGuard::new + commit` | **5.3 ns** | **5.4 ns** | **5.6 ns** | **5.6 ns** | layer1_core bench |
| `enter_async_auto (ready poll)` | **142.1 ns** | **146.9 ns** | **164.0 ns** | **164.0 ns** | layer2_async_waiters bench |
| `enter_async_auto park/wake/admit` | **572.7 ns** | **587.1 ns** | **623.4 ns** | **623.4 ns** | layer2_async_waiters bench |
| `ConflateSender::publish (occupied slot)` | **15.6 ns** | **15.9 ns** | **16.6 ns** | **16.6 ns** | layer2_impedance bench |
| `ConflateSender::publish + take_latest` | **21.1 ns** | **22.1 ns** | **24.4 ns** | **24.4 ns** | layer2_impedance bench |
| `guard.commit_enveloped(64 B)` | **110.6 ns** | **114.9 ns** | **119.3 ns** | **119.3 ns** | layer2_impedance bench |
| `node.enter_auto + commit` | **91.7 ns** | **95.6 ns** | **99.7 ns** | **99.7 ns** | layer2_std bench |
| `node.enter + commit` | **97.8 ns** | **99.2 ns** | **109.6 ns** | **109.6 ns** | layer2_std bench |
| `node.enter_with_priority(Critical)` | **98.8 ns** | **102.2 ns** | **118.5 ns** | **118.5 ns** | layer2_std bench |
| `rate limiter ARMED (node.enter_auto + commit)` | **144.1 ns** | **152.7 ns** | **212.0 ns** | **212.0 ns** | layer2_std bench |
| `node_passthrough.enter + commit` | **41.9 ns** | **42.1 ns** | **44.1 ns** | **44.1 ns** | layer2_std bench |
| `node_passthrough.scoped + commit` | **43.9 ns** | **45.4 ns** | **49.0 ns** | **49.0 ns** | layer2_std bench |
| `node.scoped (work + auto-commit)` | **88.8 ns** | **94.8 ns** | **99.8 ns** | **99.8 ns** | layer2_std bench |
| `node.transition` | **88.1 ns** | **90.2 ns** | **94.3 ns** | **94.3 ns** | layer2_std bench |
| `TaskConduit::check_directive` | **1.5 ns** | **1.5 ns** | **1.7 ns** | **1.7 ns** | layer2_telemetry bench |
| `gateway send -> recv roundtrip` | **49.6 ns** | **51.7 ns** | **55.2 ns** | **55.2 ns** | layer2_telemetry bench |
| `gateway send (HWM/LWM throttled)` | **16.5 ns** | **17.0 ns** | **18.9 ns** | **18.9 ns** | layer2_telemetry bench |
| `SnubberNode::in_flight (live occupancy read)` | **0.5 ns** | **0.5 ns** | **0.6 ns** | **0.6 ns** | layer2_telemetry bench |
| `node.next_sequence (auto ticket)` | **4.8 ns** | **4.9 ns** | **6.0 ns** | **6.0 ns** | layer2_telemetry bench |
| `node.stats() snapshot` | **59.6 ns** | **61.0 ns** | **64.4 ns** | **64.4 ns** | layer2_telemetry bench |
| `SnubberStats::shed_total + success_rate_per_mille` | **30.1 ns** | **31.5 ns** | **34.2 ns** | **34.2 ns** | layer2_telemetry bench |
| `AimdLimit::on_success + on_pressure` | **3.6 ns** | **3.7 ns** | **3.9 ns** | **3.9 ns** | layer2_watchdogs bench |
| `HandleWatch<10>::sample (probe)` | **17.5 ns** | **18.7 ns** | **19.8 ns** | **19.8 ns** | layer2_watchdogs bench |
| `jitter_ms (20 % spread)` | **10.4 ns** | **10.6 ns** | **11.1 ns** | **11.1 ns** | layer2_watchdogs bench |
| `MemoryTrend<10>::sample` | **9.6 ns** | **9.8 ns** | **10.8 ns** | **10.8 ns** | layer2_watchdogs bench |
| `MemoryTrend<10>::verdict` | **13.9 ns** | **14.3 ns** | **15.9 ns** | **15.9 ns** | layer2_watchdogs bench |
| `arm_probe_auto + commit` | **198.5 ns** | **199.3 ns** | **205.9 ns** | **205.9 ns** | layer3_alloc bench |
| `LeaseChannel::send + try_recv (death notice)` | **42.3 ns** | **44.1 ns** | **45.9 ns** | **45.9 ns** | layer3_lease bench |
| `AsyncResource drop -> mailbox hand-off` | **61.4 ns** | **64.6 ns** | **69.2 ns** | **69.2 ns** | layer3_lease bench |
| `PipeDrain::feed (256 frames)` | **35.64 us** | **36.51 us** | **39.34 us** | **39.34 us** | layer4_drain_feed bench |
| `PipeDrain::feed (one frame)` | **192.0 ns** | **201.0 ns** | **216.2 ns** | **216.2 ns** | layer4_drain_feed bench |
| `PipeDrain::feed (replayed arm, fact stated)` | **207.7 ns** | **221.6 ns** | **265.2 ns** | **265.2 ns** | layer4_drain_feed bench |
| `friction_fn handler call (Arc<dyn Fn>)` | **1.8 ns** | **1.8 ns** | **2.0 ns** | **2.0 ns** | layer4_extensibility bench |
| `friction_wait_ms (adaptive, Arc handler)` | **22.3 ns** | **22.7 ns** | **24.5 ns** | **24.5 ns** | layer4_extensibility bench |
| `friction_wait_ms (adaptive, fn)` | **22.3 ns** | **22.6 ns** | **24.4 ns** | **24.4 ns** | layer4_extensibility bench |
| `NodeLabel::new (visible prefix + FNV-1a of the full name)` | **32.8 ns** | **36.6 ns** | **38.7 ns** | **38.7 ns** | layer4_extensibility bench |
| `NodeName::as_str` | **1.0 ns** | **1.1 ns** | **1.2 ns** | **1.2 ns** | layer4_extensibility bench |
| `NodeName::Owned clone` | **9.9 ns** | **10.0 ns** | **11.1 ns** | **11.1 ns** | layer4_extensibility bench |
| `NodeName::Static clone` | **1.5 ns** | **1.5 ns** | **1.6 ns** | **1.6 ns** | layer4_extensibility bench |
| `ProcessToken::from_bytes` | **52.0 ns** | **54.1 ns** | **57.3 ns** | **57.3 ns** | layer4_layer5_diagnostics bench |
| `process_token.to_bytes()` | **7.6 ns** | **7.7 ns** | **7.9 ns** | **7.9 ns** | layer4_layer5_diagnostics bench |
| `snapshot_v1.encode()` | **1.11 us** | **1.15 us** | **1.19 us** | **1.19 us** | layer4_layer5_diagnostics bench |
| `state_digest.crc()` | **110.9 ns** | **113.3 ns** | **118.6 ns** | **118.6 ns** | layer4_layer5_diagnostics bench |
| `static_node.enter + commit` | **100.4 ns** | **103.6 ns** | **113.7 ns** | **113.7 ns** | layer4_layer5_diagnostics bench |
| `PipeDrain::drain_sync (256 frames)` | **36.13 us** | **37.61 us** | **40.40 us** | **40.40 us** | layer4_pipe_drain bench |
| `StateDigest::write_to(&mut sink)` | **265.5 ns** | **273.6 ns** | **302.4 ns** | **302.4 ns** | layer4_token_sink bench |
| `ProcessToken::write_to(&mut sink)` | **2.0 ns** | **2.1 ns** | **2.4 ns** | **2.4 ns** | layer4_token_sink bench |
| `pool.expired_lanes(lease) (4 lanes)` | **509.0 ns** | **518.7 ns** | **566.6 ns** | **566.6 ns** | layer4_worker_pool bench |
| `lane.attach + note_death (ambush) -> PoolReap` | **314.3 ns** | **358.2 ns** | **566.9 ns** | **566.9 ns** | layer4_worker_pool bench |
| `lane.attach + note_death (escape) -> PoolReap` | **286.0 ns** | **373.1 ns** | **490.4 ns** | **490.4 ns** | layer4_worker_pool bench |
| `namespace_task::pack` | **1.0 ns** | **1.0 ns** | **1.2 ns** | **1.2 ns** | layer4_worker_pool bench |
| `namespace_task::unpack (task_lane + task_local)` | **1.0 ns** | **1.0 ns** | **1.1 ns** | **1.1 ns** | layer4_worker_pool bench |
| `lane.note_memory_kb` | **11.8 ns** | **11.9 ns** | **12.8 ns** | **12.8 ns** | layer4_worker_pool bench |
| `pool.report() (4 lanes)` | **110.4 ns** | **115.3 ns** | **122.9 ns** | **122.9 ns** | layer4_worker_pool bench |
| `find_anomalies_for_node (the node-level gate)` | **79.0 ns** | **80.5 ns** | **83.6 ns** | **83.6 ns** | layer5_cold_evidence bench |
| `diagnostic_line (FNV-1a verdict hash)` | **304.6 ns** | **315.4 ns** | **328.1 ns** | **328.1 ns** | layer5_cold_evidence bench |
| `FlightTape<6>::last_with_code` | **3.2 ns** | **3.3 ns** | **4.3 ns** | **4.3 ns** | layer5_cold_evidence bench |
| `FlightTape<6>::record_code + newest` | **5.1 ns** | **5.1 ns** | **6.2 ns** | **6.2 ns** | layer5_cold_evidence bench |
| `NodeSet::snapshots (4 registered nodes)` | **377.0 ns** | **394.5 ns** | **415.8 ns** | **415.8 ns** | layer5_cold_evidence bench |
| `RankedSet::insert (teardown order)` | **26.9 ns** | **39.4 ns** | **43.9 ns** | **43.9 ns** | layer5_cold_evidence bench |
| `snapshot_v1.decode()` | **1.11 us** | **1.11 us** | **1.21 us** | **1.21 us** | layer5_cold_evidence bench |
| `snapshot_v1.diff (counter deltas)` | **23.0 ns** | **26.5 ns** | **28.5 ns** | **28.5 ns** | layer5_cold_evidence bench |
| `write_triage(card)` | **671.7 ns** | **681.8 ns** | **742.0 ns** | **742.0 ns** | layer5_cold_evidence bench |
| `write_triage_node(card + live columns)` | **837.5 ns** | **883.9 ns** | **951.4 ns** | **951.4 ns** | layer5_cold_evidence bench |

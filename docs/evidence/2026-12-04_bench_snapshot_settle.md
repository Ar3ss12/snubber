# Committed bench snapshot (2026-12-04, lock-free settle)

Frozen copy of `target/bench/snapshot.md` -- the per-operation mean point
estimates (ns/op) that `scripts/bench.ps1` assembles from the Criterion
summaries. BENCHMARKS.md -- the single numeric home of the public docs --
cites these numbers and
`tests/doc_sync.rs::test_bench_numbers_match_evidence_artifact` checks
every `~<number>` latency citation against this file, so the table below
is committed verbatim.

Machine: AMD Ryzen 5 4600H, Windows 10 x64, Criterion release profile.
Run: `cargo bench --locked --bench admission_bench` -- every bench group,
64 rows, run in full on 2026-12-04 on an IDLE host (no background load;
the two earlier December runs carried one).

The tree these rows measure is the one that carries the LOCK-FREE SETTLE
(F39): a successful `commit()` releases the slot, books the `committed`
column and resets the failure streak with three atomic RMWs on the
admission book, and never takes the node mutex. The committed column, the
failure streak, the parked-waiter depth and the breaker position live in
ONE atomic book -- the mutex keeps no second copy of any of them (F1).

WHAT THE SETTLE BOUGHT (the A/B). The stage-1 tree (`e1295be`, the
lock-free ADMISSION) was re-measured on the SAME idle host, so the two
trees differ by the settle and by nothing else:

| Row | stage 1 | stage 2 (this file) | delta |
|---|---|---|---|
| `node.enter + commit (6 threads)` | 304.2 ns | 232.2 ns | -23.7 % |
| `node.scoped (6 threads)` | 295.3 ns | 171.2 ns | -42.0 % |
| `enter_erased_auto + commit (6 threads)` | 335.4 ns | 264.0 ns | -21.3 % |
| `gateway send (6 threads)` (control: no node) | 182.0 ns | 185.4 ns | +1.9 % |
| `IsrBridge::try_push + try_pop (2 threads)` (control) | 36.7 ns | 39.9 ns | +8.7 % |
| `node.enter_auto + commit` (uncontended) | 103.2 ns | 99.7 ns | -3.4 % |
| `enter_async_auto park/wake/admit` | 538.5 ns | 555.5 ns | +3.2 % |

The two control rows are the ones this change cannot touch, and they are
the noise floor of this pair: +1.9 % and +8.7 %. The three contended node
rows moved -21 % to -42 %, far outside that floor. The async park row
paid +3.2 %: that is the PARK HANDSHAKE (F39b) -- the waiter announces
itself before it re-reads the occupancy, one fenced atomic pair on the
park path.

Read the contended group as a GROUP, never as a single row: its rows
swap places between runs (one earlier run of this tree read 172.0 ns for
`node.enter + commit` and 226.7 ns for `node.scoped`; this one reads
232.2 ns and 171.2 ns). The law is the pair, the range, and the control
columns -- quote the artifact, not a smoke check.

Units: `us` is microseconds, everything else nanoseconds. Rows whose doc
counterparts are derived per-frame/per-lane figures (the `drain_sync` and
`feed` frame costs, the per-lane share of `pool.expired_lanes`) are the
same measurement divided by the row's stated frame/lane count; the doc
test skips those tokens by rule.

| Operation | Average Latency | Notes |
|---|---|---|
| `enter_erased_auto + commit (6 threads)` | **264.0 ns** | contended_multithreaded bench |
| `gateway send (6 threads)` | **185.4 ns** | contended_multithreaded bench |
| `node.enter + commit (6 threads)` | **232.2 ns** | contended_multithreaded bench |
| `node.scoped (6 threads)` | **171.2 ns** | contended_multithreaded bench |
| `IsrBridge::try_push + try_pop (2 threads)` | **39.9 ns** | contended_multithreaded bench |
| `classify_stall_ceiling` | **2.0 ns** | layer1_5_hang_isr bench |
| `IsrBridge::try_push + try_pop` | **7.1 ns** | layer1_5_hang_isr bench |
| `IsrBridge::trip + take_trips` | **9.2 ns** | layer1_5_hang_isr bench |
| `WorkerPulse::kick + PulseWatch::observe` | **5.7 ns** | layer1_5_hang_isr bench |
| `EpochGate::observe` | **2.5 ns** | layer1_core bench |
| `SnubberGuard::new + commit` | **5.4 ns** | layer1_core bench |
| `enter_async_auto (ready poll)` | **151.3 ns** | layer2_async_waiters bench |
| `enter_async_auto park/wake/admit` | **555.5 ns** | layer2_async_waiters bench |
| `ConflateSender::publish (occupied slot)` | **15.6 ns** | layer2_impedance bench |
| `ConflateSender::publish + take_latest` | **21.5 ns** | layer2_impedance bench |
| `guard.commit_enveloped(64 B)` | **117.4 ns** | layer2_impedance bench |
| `node.enter_auto + commit` | **99.7 ns** | layer2_std bench |
| `node.enter + commit` | **109.4 ns** | layer2_std bench |
| `node.enter_with_priority(Critical)` | **111.6 ns** | layer2_std bench |
| `node_passthrough.enter + commit` | **44.0 ns** | layer2_std bench |
| `node_passthrough.scoped + commit` | **45.2 ns** | layer2_std bench |
| `node.scoped (work + auto-commit)` | **97.3 ns** | layer2_std bench |
| `node.transition` | **96.9 ns** | layer2_std bench |
| `TaskConduit::check_directive` | **1.0 ns** | layer2_telemetry bench |
| `gateway send -> recv roundtrip` | **50.0 ns** | layer2_telemetry bench |
| `gateway send (HWM/LWM throttled)` | **16.5 ns** | layer2_telemetry bench |
| `node.next_sequence (auto ticket)` | **4.8 ns** | layer2_telemetry bench |
| `node.stats() snapshot` | **59.5 ns** | layer2_telemetry bench |
| `SnubberStats::shed_total + success_rate_per_mille` | **30.8 ns** | layer2_telemetry bench |
| `AimdLimit::on_success + on_pressure` | **3.7 ns** | layer2_watchdogs bench |
| `HandleWatch<10>::sample (probe)` | **17.5 ns** | layer2_watchdogs bench |
| `jitter_ms (20 % spread)` | **10.5 ns** | layer2_watchdogs bench |
| `MemoryTrend<10>::sample` | **9.6 ns** | layer2_watchdogs bench |
| `MemoryTrend<10>::verdict` | **14.0 ns** | layer2_watchdogs bench |
| `arm_probe_auto + commit` | **213.3 ns** | layer3_alloc bench |
| `PipeDrain::feed (256 frames)` | **31.50 us** | layer4_drain_feed bench |
| `PipeDrain::feed (one frame)` | **175.6 ns** | layer4_drain_feed bench |
| `friction_fn handler call (Arc<dyn Fn>)` | **1.8 ns** | layer4_extensibility bench |
| `friction_wait_ms (adaptive, Arc handler)` | **22.1 ns** | layer4_extensibility bench |
| `friction_wait_ms (adaptive, fn)` | **22.1 ns** | layer4_extensibility bench |
| `NodeName::as_str` | **1.0 ns** | layer4_extensibility bench |
| `NodeName::Owned clone` | **9.9 ns** | layer4_extensibility bench |
| `NodeName::Static clone` | **1.5 ns** | layer4_extensibility bench |
| `ProcessToken::from_bytes` | **7.2 ns** | layer4_layer5_diagnostics bench |
| `process_token.to_bytes()` | **51.4 ns** | layer4_layer5_diagnostics bench |
| `snapshot_v1.encode()` | **1.12 us** | layer4_layer5_diagnostics bench |
| `state_digest.crc()` | **111.3 ns** | layer4_layer5_diagnostics bench |
| `static_node.enter + commit` | **106.3 ns** | layer4_layer5_diagnostics bench |
| `PipeDrain::drain_sync (256 frames)` | **31.97 us** | layer4_pipe_drain bench |
| `StateDigest::write_to(&mut sink)` | **259.4 ns** | layer4_token_sink bench |
| `ProcessToken::write_to(&mut sink)` | **49.5 ns** | layer4_token_sink bench |
| `pool.expired_lanes(lease) (4 lanes)` | **513.9 ns** | layer4_worker_pool bench |
| `lane.attach + note_death (ambush) -> PoolReap` | **282.1 ns** | layer4_worker_pool bench |
| `lane.attach + note_death (escape) -> PoolReap` | **241.5 ns** | layer4_worker_pool bench |
| `namespace_task::pack` | **1.0 ns** | layer4_worker_pool bench |
| `namespace_task::unpack (task_lane + task_local)` | **1.0 ns** | layer4_worker_pool bench |
| `lane.note_memory_kb` | **11.9 ns** | layer4_worker_pool bench |
| `pool.report() (4 lanes)` | **106.4 ns** | layer4_worker_pool bench |
| `FlightTape<6>::last_with_code` | **3.2 ns** | layer5_cold_evidence bench |
| `FlightTape<6>::record_code + newest` | **5.1 ns** | layer5_cold_evidence bench |
| `RankedSet::insert (teardown order)` | **31.8 ns** | layer5_cold_evidence bench |
| `snapshot_v1.decode()` | **1.10 us** | layer5_cold_evidence bench |
| `snapshot_v1.diff (counter deltas)` | **23.0 ns** | layer5_cold_evidence bench |
| `write_triage(card)` | **643.3 ns** | layer5_cold_evidence bench |

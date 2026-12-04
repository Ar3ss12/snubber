# Committed bench snapshot (2026-12-04)

Frozen copy of `target/bench/snapshot.md` — the per-operation mean point
estimates (ns/op) that `scripts/bench.ps1` assembles from the Criterion
summaries. BENCHMARKS.md — the single numeric home of the public docs —
cites these numbers and
`tests/doc_sync.rs::test_bench_numbers_match_evidence_artifact` checks
every `~<number>` latency citation against this file, so the table below
is committed verbatim.

Machine: AMD Ryzen 5 4600H, Windows 10 x64, Criterion release profile.
Run: `cargo bench --locked --bench admission_bench` — every bench group,
64 rows, run in full twice on 2026-12-04; this file is the second run.

The tree these rows measure is the one that carries the LOCK-FREE
ADMISSION (F38): the node's live occupancy lives in ONE atomic book, and
the fast path claims its slot with a single compare-exchange on the
packed admission word — breaker position and slot count in one word, one
source of truth, no second copy under the mutex.

Run-to-run agreement: the two 2026-12-04 runs agreed outside the
contended group with a median absolute delta of 1.61 % and a maximum of
8.54 %. The contended group moved by design (-7.35 % to +10.06 %); it
moves between runs because it is the group that measures thread
scheduling.

Against `2026-10-30_bench_snapshot.md` (the 0.7.6 tree) two things moved:

1. The CONTENDED GROUP, and it is the headline. `node.enter + commit`
   under six threads went 1.03 us -> 254.8 ns, `node.scoped` 1.04 us ->
   248.4 ns and the erased holding path 1.25 us -> 340.9 ns: the mutex
   convoy on the node ledger is gone from the admission path.
2. The Layer 4/5 rows, because the 0.8.0 wire changed: every frame
   carries a CRC32 seal, so `to_bytes`, `write_to`, the scanner and the
   pool rows all pay for the seal. That is 0.8.0 work, not admission work.

The uncontended Layer 2 rows read ~10-30 % above the 2026-10-30
artifact, and so do rows this change cannot touch at all (`RankedSet::
insert` is a pure data structure). The host was busy during both runs —
a background game process held a core for the whole session — so the
LEVEL of the cold rows carries that load. The two runs agree with each
other to 1.61 %, which is the number that says these are reproducible
readings of this tree on this host; the comparison against a quieter
October host is not a crate regression. Re-measure on an idle machine
before reading the cold rows as a floor.

Supersedes `2026-10-30_bench_snapshot.md`, kept as the evidence of what
the earlier tree measured.

Units: `us` is microseconds, everything else nanoseconds. Rows whose doc
counterparts are derived per-frame/per-lane figures (the `drain_sync` and
`feed` frame costs, the per-lane share of `pool.expired_lanes`) are the
same measurement divided by the row's stated frame/lane count; the doc
test skips those tokens by rule.
| Operation | Average Latency | Notes |
|---|---|---|
| `enter_erased_auto + commit (6 threads)` | **340.9 ns** | contended_multithreaded bench |
| `gateway send (6 threads)` | **157.6 ns** | contended_multithreaded bench |
| `node.enter + commit (6 threads)` | **254.8 ns** | contended_multithreaded bench |
| `node.scoped (6 threads)` | **248.4 ns** | contended_multithreaded bench |
| `IsrBridge::try_push + try_pop (2 threads)` | **39.4 ns** | contended_multithreaded bench |
| `classify_stall_ceiling` | **2.7 ns** | layer1_5_hang_isr bench |
| `IsrBridge::try_push + try_pop` | **7.5 ns** | layer1_5_hang_isr bench |
| `IsrBridge::trip + take_trips` | **9.7 ns** | layer1_5_hang_isr bench |
| `WorkerPulse::kick + PulseWatch::observe` | **5.8 ns** | layer1_5_hang_isr bench |
| `EpochGate::observe` | **3.0 ns** | layer1_core bench |
| `SnubberGuard::new + commit` | **5.4 ns** | layer1_core bench |
| `enter_async_auto (ready poll)` | **159.2 ns** | layer2_async_waiters bench |
| `enter_async_auto park/wake/admit` | **611.2 ns** | layer2_async_waiters bench |
| `ConflateSender::publish (occupied slot)` | **16.3 ns** | layer2_impedance bench |
| `ConflateSender::publish + take_latest` | **22.3 ns** | layer2_impedance bench |
| `guard.commit_enveloped(64 B)` | **139.7 ns** | layer2_impedance bench |
| `node.enter_auto + commit` | **108.6 ns** | layer2_std bench |
| `node.enter + commit` | **116.3 ns** | layer2_std bench |
| `node.enter_with_priority(Critical)` | **117.2 ns** | layer2_std bench |
| `node_passthrough.enter + commit` | **47.1 ns** | layer2_std bench |
| `node_passthrough.scoped + commit` | **46.3 ns** | layer2_std bench |
| `node.scoped (work + auto-commit)` | **104.2 ns** | layer2_std bench |
| `node.transition` | **106.8 ns** | layer2_std bench |
| `TaskConduit::check_directive` | **1.2 ns** | layer2_telemetry bench |
| `gateway send -> recv roundtrip` | **51.6 ns** | layer2_telemetry bench |
| `gateway send (HWM/LWM throttled)` | **17.1 ns** | layer2_telemetry bench |
| `node.next_sequence (auto ticket)` | **5.0 ns** | layer2_telemetry bench |
| `node.stats() snapshot` | **66.8 ns** | layer2_telemetry bench |
| `SnubberStats::shed_total + success_rate_per_mille` | **35.0 ns** | layer2_telemetry bench |
| `AimdLimit::on_success + on_pressure` | **3.9 ns** | layer2_watchdogs bench |
| `HandleWatch<10>::sample (probe)` | **19.9 ns** | layer2_watchdogs bench |
| `jitter_ms (20 % spread)` | **11.3 ns** | layer2_watchdogs bench |
| `MemoryTrend<10>::sample` | **11.1 ns** | layer2_watchdogs bench |
| `MemoryTrend<10>::verdict` | **16.2 ns** | layer2_watchdogs bench |
| `arm_probe_auto + commit` | **231.8 ns** | layer3_alloc bench |
| `PipeDrain::feed (256 frames)` | **34.64 us** | layer4_drain_feed bench |
| `PipeDrain::feed (one frame)` | **193.0 ns** | layer4_drain_feed bench |
| `friction_fn handler call (Arc<dyn Fn>)` | **2.1 ns** | layer4_extensibility bench |
| `friction_wait_ms (adaptive, Arc handler)` | **22.3 ns** | layer4_extensibility bench |
| `friction_wait_ms (adaptive, fn)` | **22.6 ns** | layer4_extensibility bench |
| `NodeName::as_str` | **1.2 ns** | layer4_extensibility bench |
| `NodeName::Owned clone` | **10.1 ns** | layer4_extensibility bench |
| `NodeName::Static clone` | **1.7 ns** | layer4_extensibility bench |
| `ProcessToken::from_bytes` | **7.7 ns** | layer4_layer5_diagnostics bench |
| `process_token.to_bytes()` | **56.8 ns** | layer4_layer5_diagnostics bench |
| `snapshot_v1.encode()` | **1.19 us** | layer4_layer5_diagnostics bench |
| `state_digest.crc()` | **122.2 ns** | layer4_layer5_diagnostics bench |
| `static_node.enter + commit` | **118.5 ns** | layer4_layer5_diagnostics bench |
| `PipeDrain::drain_sync (256 frames)` | **36.19 us** | layer4_pipe_drain bench |
| `StateDigest::write_to(&mut sink)` | **299.0 ns** | layer4_token_sink bench |
| `ProcessToken::write_to(&mut sink)` | **57.3 ns** | layer4_token_sink bench |
| `pool.expired_lanes(lease) (4 lanes)` | **565.2 ns** | layer4_worker_pool bench |
| `lane.attach + note_death (ambush) -> PoolReap` | **485.7 ns** | layer4_worker_pool bench |
| `lane.attach + note_death (escape) -> PoolReap` | **384.2 ns** | layer4_worker_pool bench |
| `namespace_task::pack` | **1.2 ns** | layer4_worker_pool bench |
| `namespace_task::unpack (task_lane + task_local)` | **1.2 ns** | layer4_worker_pool bench |
| `lane.note_memory_kb` | **12.2 ns** | layer4_worker_pool bench |
| `pool.report() (4 lanes)` | **134.5 ns** | layer4_worker_pool bench |
| `FlightTape<6>::last_with_code` | **4.0 ns** | layer5_cold_evidence bench |
| `FlightTape<6>::record_code + newest` | **5.5 ns** | layer5_cold_evidence bench |
| `RankedSet::insert (teardown order)` | **36.4 ns** | layer5_cold_evidence bench |
| `snapshot_v1.decode()` | **1.20 us** | layer5_cold_evidence bench |
| `snapshot_v1.diff (counter deltas)` | **27.6 ns** | layer5_cold_evidence bench |
| `write_triage(card)` | **719.9 ns** | layer5_cold_evidence bench |

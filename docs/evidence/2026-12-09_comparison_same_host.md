# Same-host comparison (2026-12-09)

The COMPARISON harness lives in `scripts/bench_compare/` -- a SEPARATE
crate, because the `snubber` library stays zero-dependency and the
published .crate must not carry parking_lot, tokio, crossbeam or flume.
The numbers below were measured on the SAME host, with the SAME criterion
profile (800 ms warmup, 2 s measurement, 50 samples), in the SAME process
as the crate's own bench -- so the comparison holds even where the APIs
promise different things.

Run: `cargo bench --locked --manifest-path scripts/bench_compare/Cargo.toml`

WHAT THIS IS NOT. These are ANALOGUES, not twins. A mutex SERIALIZES: one
holder at a time. A semaphore COUNTS permits. A bulkhead bounds the LIVE
work and the slot travels WITH the transaction -- a refusal is a decision
an application can act on, not a number of permits to wait for. A channel
MOVES BYTES. Read the table as what does this primitive cost, never as
these are the same thing.

THE FLOOR IS THE ATOMIC COUNTER. `AtomicUsize fetch_add + fetch_sub`
(9.2 ns) is not an admission policy: it has no guard, no rollback, no
breaker and no telemetry. It is the price of ONE compare-exchange on a
contended cache line, and every admission row below is read against it.

THE CONTENDED ROWS MEASURE SIX THREADS. The mutex number (44.2 ns) is the
cost of SERIALIZING them -- every operation waits for the others. The
snubber number (158.7 ns) is the cost of ADMITTING them: six transactions
run at once, each holding its own slot, and the slot is released when that
transaction commits or rolls back. Per-operation latency and system
throughput are different questions; a mutex wins the first question only
because it refuses to answer the second.

Units: `us` is microseconds, everything else nanoseconds.

| Primitive | Average Latency | Notes |
|---|---|---|
| `AtomicUsize fetch_add + fetch_sub` | **9.2 ns** | admission_uncontended bench |
| `parking_lot::Mutex lock + unlock` | **10.0 ns** | admission_uncontended bench |
| `snubber node.enter_auto + commit` | **91.1 ns** | admission_uncontended bench |
| `snubber node.enter (wire epoch)` | **101.7 ns** | admission_uncontended bench |
| `std::sync::Mutex lock + unlock` | **9.8 ns** | admission_uncontended bench |
| `tokio::sync::Semaphore acquire (async)` | **182.1 ns** | admission_uncontended bench |
| `crossbeam-channel bounded send + try_recv` | **19.4 ns** | channel_uncontended bench |
| `flume bounded send + try_recv` | **28.0 ns** | channel_uncontended bench |
| `snubber gateway send + try_recv` | **48.9 ns** | channel_uncontended bench |
| `std::sync::mpsc::sync_channel send + try_recv` | **20.7 ns** | channel_uncontended bench |
| `AtomicUsize fetch_add + fetch_sub (6 threads)` | **22.0 ns** | contended_6_threads bench |
| `crossbeam-channel bounded send (6 threads)` | **92.2 ns** | contended_6_threads bench |
| `parking_lot::Mutex lock + unlock (6 threads)` | **44.2 ns** | contended_6_threads bench |
| `snubber node.enter_auto + commit (6 threads)` | **158.7 ns** | contended_6_threads bench |

| Primitive | Median | p90 | p99 | Worst batch | Notes |
|---|---|---|---|---|---|
| `AtomicUsize fetch_add + fetch_sub` | **9.1 ns** | **9.2 ns** | **10.2 ns** | **10.2 ns** | admission_uncontended bench |
| `parking_lot::Mutex lock + unlock` | **10.0 ns** | **10.1 ns** | **10.4 ns** | **10.4 ns** | admission_uncontended bench |
| `snubber node.enter_auto + commit` | **89.8 ns** | **93.5 ns** | **102.2 ns** | **102.2 ns** | admission_uncontended bench |
| `snubber node.enter (wire epoch)` | **101.1 ns** | **103.9 ns** | **109.0 ns** | **109.0 ns** | admission_uncontended bench |
| `std::sync::Mutex lock + unlock` | **9.8 ns** | **10.0 ns** | **11.0 ns** | **11.0 ns** | admission_uncontended bench |
| `tokio::sync::Semaphore acquire (async)` | **178.8 ns** | **187.6 ns** | **211.1 ns** | **211.1 ns** | admission_uncontended bench |
| `crossbeam-channel bounded send + try_recv` | **19.4 ns** | **19.7 ns** | **21.0 ns** | **21.0 ns** | channel_uncontended bench |
| `flume bounded send + try_recv` | **27.8 ns** | **28.2 ns** | **30.8 ns** | **30.8 ns** | channel_uncontended bench |
| `snubber gateway send + try_recv` | **48.4 ns** | **51.0 ns** | **53.5 ns** | **53.5 ns** | channel_uncontended bench |
| `std::sync::mpsc::sync_channel send + try_recv` | **20.5 ns** | **21.2 ns** | **21.8 ns** | **21.8 ns** | channel_uncontended bench |
| `AtomicUsize fetch_add + fetch_sub (6 threads)` | **22.0 ns** | **22.9 ns** | **27.3 ns** | **27.3 ns** | contended_6_threads bench |
| `crossbeam-channel bounded send (6 threads)` | **99.9 ns** | **111.9 ns** | **148.3 ns** | **148.3 ns** | contended_6_threads bench |
| `parking_lot::Mutex lock + unlock (6 threads)` | **43.9 ns** | **45.3 ns** | **53.2 ns** | **53.2 ns** | contended_6_threads bench |
| `snubber node.enter_auto + commit (6 threads)` | **157.5 ns** | **164.0 ns** | **207.1 ns** | **207.1 ns** | contended_6_threads bench |

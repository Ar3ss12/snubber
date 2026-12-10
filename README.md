# snubber

[![GitHub](https://img.shields.io/badge/github-source-blue.svg)](https://github.com/Ar3ss12/snubber)
[![Crates.io](https://img.shields.io/crates/v/snubber.svg)](https://crates.io/crates/snubber)
[![docs.rs](https://docs.rs/snubber/badge.svg)](https://docs.rs/snubber)
[![CI](https://github.com/Ar3ss12/snubber/actions/workflows/ci.yml/badge.svg)](https://github.com/Ar3ss12/snubber/actions/workflows/ci.yml)
[![License](https://img.shields.io/badge/license-MIT%2FApache--2.0-blue.svg)](#license)

> **Transactional safety fuse and failure-recovery engine for Rust.** If a
> protected section fails — `panic!`, an early-return `?`, or the process
> being killed — physical pins, database locks and memory settle back to a
> safe state through `Drop`, and the supervising process receives an exact
> post-mortem diagnosis of the failure.

Zero deps · `#![forbid(unsafe_code)]` · MSRV 1.70 · one crate from CAS-capable bare metal to multi-threaded `std`.

---

## Quick start (10 seconds)

```toml
[dependencies]
snubber = "0.10"
```

Wrap critical work in **`scoped`**: two closures, rollback and action. It
commits on `Ok` and runs the rollback on `Err`, on `panic!` and on early
return:

```rust,no_run
use snubber::SnubberNode;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let node = SnubberNode::server("orders");
    let amount = 4_900;

    let receipt = node.scoped(
        || println!("rollback: refund {amount}"), // runs on Err, on panic!, on early return
        || Ok::<i64, std::io::Error>(amount),     // work: returns Result<T, E>
    )?;

    println!("committed: {receipt}");
    Ok(())
}
```

<p align="center">
  <img src="https://raw.githubusercontent.com/Ar3ss12/snubber/main/assets/demo.gif" alt="snubber Terminal Stress Demo" width="480"/>
</p>

---

## The delta

```rust,ignore
// WITHOUT snubber: the rollback is a second path you maintain by hand
board.drive(7);                  // energize the relay line
let ok = self_test.run();        // panics here -> the line stays energized
if ok { board.release(7); }      // ...and this line never runs
```

```rust,no_run
// WITH snubber: the same scope, plus an invariant checked before anything runs
use snubber::{snub_check, SnubberNode};

/// One relay board: a single physical resource, so one operation at a time.
struct Board;
impl Board {
    fn drive(&self, _pin: u8) {}
    fn release(&self, _pin: u8) {}
}

struct Request {
    pin: u8,
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let board = Board;
    // A device, not a service: the desktop preset is single-flight.
    let node = SnubberNode::desktop("relay-board");
    let req = Request { pin: 7 };

    let receipt = node.scoped_checked(
        &req,
        |r| { snub_check!(r.pin < 16, "pin out of range"); Ok(()) },
        || board.release(req.pin),         // emergency rollback: drop the line
        |r| { board.drive(r.pin); Ok::<i64, std::io::Error>(r.pin as i64) },
    )?;

    println!("settled: {receipt}");
    Ok(())
}
```

---

## The five layers

* One crate, five layers — each is a chapter in the
  [User Guide](docs/USER_GUIDE.md), and each keeps its own contract:
  * **Layer 1: Core RAII Guard:** Rollback is structural: an admitted guard reverts unless it is committed. Stack rollback, `EpochGate`, `Protected`, `SafeLockExt` and the universal ergonomics (`scoped`, `scoped_checked`, `snub_check!`).
  * **Layer 2: Concurrency Bulkhead:** Admission is capped; the breaker fails fast instead of queueing. The fast path claims its slot with one compare-exchange and never takes the node mutex, and so does the successful settle. `SnubberNode`, presets, token buckets, sliding-window breakers, priority preemption (`PreemptPolicy`: `BackgroundOnly` by default, opt-in `StrictSenior`), `passthrough` canary transit, external memory limits and opt-in execution profiles.
  * **Layer 3: Runtime-Agnostic Async:** One parked waker per wait; any executor drives it, with no runtime dependency. `enter_async_auto`, `settle_async`, `scoped_async` (the honest `Err` compensates IN PLACE, with the slot held), `enter_paced_async`, a bounded reaper mailbox whose `recv_async()` parks the task on a waker -- no `spawn_blocking`, no runtime type, zero CPU while it waits -- a delivery that carries the bulkhead slot, so the slot comes home only when the compensation is done, and the flag that tells the reaper a compensation was cut short (a half-applied one is never silent) -- and `AsyncResource`, the typed hand-off that lets a resource outlive a cancelled stack -- plus the VISIBILITY: the reaper acknowledges the compensation, the node counts what it could not prove, and a node-bound resource channel keeps the pending teardowns in the node's own column, so the shutdown barrier waits for them.
  * **Layer 4: Process Supervisor:** The supervisor owns the child process; the drain classifies its wire frames. `PipeDrain` with three drivers (`spawn`, `drain_sync`, `feed` + `finish`), framed tokens, generation bumps, `RestartTracker` backoff, memory euthanasia, preventive rotation with a state hand-off (`Rotation` / `RotationHandoff`), `WorkerPool` and rank-ordered teardown (`RankedNode` / `RankedSet`).
  * **Layer 5: Diagnostics & Health:** One 512-byte snapshot answers whether the system is healthy. `Snapshot`, anomaly detection, `SnapshotDiff`, the ASCII triage card and `assert_no_anomalies!()` -- the node-level gate, which also sees what the fixed snapshot cannot carry: a compensation nobody proved, a teardown nobody proved finished.

---

## Examples

Every file in [`examples/`](examples) runs with `cargo run --example <name>`.

| # | Example | What it proves |
|---|---|---|
| 01 | [Hardware fuse](examples/01_hardware_fuse.rs) | Zero-allocation physical interlock |
| 02 | [Worker daemon](examples/02_worker_daemon.rs) | Autonomous slot claiming by a background worker |
| 03 | [Scoped database](examples/03_scoped_database.rs) | Concurrency limits and adaptive backpressure |
| 04 | [Async web gateway](examples/04_async_web_gateway.rs) | Runtime-agnostic async entry with pacing metadata |
| 05 | [Task conduit](examples/05_task_conduit_steering.rs) | Bi-directional task control and live telemetry |
| 06 | [Process supervisor](examples/06_process_supervisor.rs) | Surviving `kill -9` of a child |
| 07 | [State handoff](examples/07_state_handoff.rs) | Crash-resilient digest passing to a successor |
| 08 | [Hot standby failover](examples/08_hot_standby_failover.rs) | Zero-framework N+1 spare-slot failover |
| 09 | [Pipeline supervisor](examples/09_pipeline_supervisor.rs) | All resilience layers end to end |
| 10 | [Persist snapshot](examples/10_persist_snapshot.rs) | Crash-safe 512 B frame flush the app owns |
| 11 | [Hang classifier](examples/11_hang_classifier.rs) | `SpinDetected` vs `TimedOut` from one sample pair |
| 12 | [ISR bridge](examples/12_isr_bridge.rs) | Interrupt to guard abort over a lock-free SPSC ring |
| 13 | [Canary differential](examples/13_canary_differential.rs) | Naked `passthrough` leaks vs guarded rescue |
| 14 | [Memory recycle](examples/14_memory_recycle.rs) | Soft-limit drain, hard-limit kill verdict |
| 15 | [Supervised memory loop](examples/15_supervised_memory.rs) | Real supervisor + worker on the memory policy |
| 16 | [Streaming checkpoint](examples/16_streaming_checkpoint.rs) | 16 MiB through a 64 KiB buffer; `--naive` dies |
| 17 | [Impedance bridge](examples/17_impedance_bridge.rs) | Raw stream vs conflation vs paced gateway |
| 18 | [Impedance calibration](examples/18_impedance_calibration.rs) | `ProfileHarness` derives the envelope from samples |
| 19 | [Worker pool](examples/19_worker_pool.rs) | N lineages per pool, `--mixed` and `--lease-ms` storms |
| 20 | [Rollback budget](examples/20_rollback_budget.rs) | A wedged rollback body named from outside the lock |
| 21 | [Private protocol channel](examples/21_private_protocol_channel.rs) | stdout carries frames, stderr carries logs |
| 22 | [Lease reaper](examples/22_lease_reaper.rs) | One owner per failure; the slot outlives the death |
| 23 | [Async resource](examples/23_async_resource.rs) | The guard owns the transaction, the resource is yours |
| 24 | [Diagnostics triage](examples/24_diagnostics_triage.rs) | The node-level gate sees what the fixed frame cannot |
| 25 | [Replay fact](examples/25_replay_fact.rs) | The wire cannot prevent a replay; the crate states it |
| 26 | [HTTP perimeter ticket](examples/26_http_perimeter_ticket.rs) | One request, one slot, four exits: the client-side exit is DECLARED |
| 27 | [Supervised worker](examples/27_supervisor_worker.rs) | Parent and worker in one file: the drain rescues what the dead child left armed |

---

## What it guarantees

* **Rollback is structural, and the surface only grows.** An admitted guard
  reverts unless it commits — an error return and a panic leave through the
  same door. Public enums are `#[non_exhaustive]`, so new verdicts are
  additive.
* **It survives the process, not only the function.** A supervised child emits
  a framed 44-byte token when it arms; if it dies (`kill -9`,
  `TerminateProcess`) the parent reads the pipe to EOF and classifies every
  reap — true ambush, clean escape or stillborn.
* **A frame is a frame only if its producer is known.** The token frame
  carries a CRC32 seal — it catches a flipped bit, a torn pipe and a bad
  disk, not a hacker with write access; when the channel is shared the
  48-byte authenticated frame carries a keyed tag instead. A private
  protocol channel is one call: stdout carries frames, stderr carries
  logs.
* **Refusals carry telemetry.** Bulkhead, breaker and three priority lanes
  answer with `retry_after_ms` and queue depth; shedding is counted, never a
  fake success, and under the default policies capacity pressure never trips
  a breaker.
* **A queued task is never barged in front of.** The queue is FIFO-fair: a
  settle that finds a waiter hands the slot over instead of releasing it
  into the open, so the bulkhead stays full for the whole hand-off and a
  fresh arrival is refused. The node also names itself: the telemetry
  carries the node's name, never a marker.
* **Async without a runtime.** `enter_async_auto` parks on
  `core::task::Waker`: 0% CPU while waiting, no Tokio or async-std
  dependency.
* **A hang gets a verdict.** A monotonic clock plus a CPU-sample fold settles
  a hot `loop {}` as `SpinDetected` and a blocked syscall as `TimedOut` —
  identical rollback, distinct diagnosis, no thread killed.
* **Health is one fixed frame.** A 512-byte, zero-allocation `Snapshot` with
  CRC32 answers whether the system is healthy, and `assert_no_anomalies!()`
  turns that into a CI gate.

---

## When to use / when not

* Hardware and interlock sections (relay lines, actuator pins) where a panic
  must not leave an output energized — the `core` surface needs no allocator.
* Per-endpoint or per-tenant admission in a server, replacing hand-rolled
  counters and breakers.
* Supervising child processes you cannot trust to exit cleanly, and workers that
  must hand state to a successor generation.
* Async entry points in a runtime you do not control.
* **Not for:** distributed transactions — settlement is in-process `Drop` plus
  one pipe frame, there is no two-phase commit. Not a lock implementation —
  `SafeLockExt` wraps locks in guard ergonomics, it does not replace `Mutex`. Not
  a thread scheduler — pool lanes restart children, they do not place threads.
  Not an isolation boundary — a compromised child is already inside it; the
  crate refuses to execute what a lane was not authorized for, it does not
  contain the damage.

---

## Embedded & `no_std`

`std` and `alloc` are additive features; without `std` the crate is `core`-only
(`#![cfg_attr(not(feature = "std"), no_std)]`). CI builds **both** `core` and
`core + alloc` for `thumbv7em-none-eabihf`. Bare metal needs a 32-bit
compare-and-swap — the pulse and the ISR latch are RMW atomics — so
`thumbv7em` (Cortex-M4/M7) qualifies and a bare Cortex-M0 (`thumbv6m`)
does not: without a `portable-atomic` shim the crate does not build there.
`core`-only targets get the guard, epoch gate, pulse, ISR bridge, clock,
envelope, policy, drain scanner, memory
watch, handle watch and the flight tape; `alloc` upgrades those layers in place
rather than adding one. The `std`
side owns OS threads, pipes and process trees — `SnubberNode`, the async engine,
supervisor, pool, gateway, conduit, conflate and harness. Format ceilings (3
priority lanes, 4 profile stages, 16 ISR slots, 28 B token payload = 24 B app
data + 4 B frame seal, 512 B snapshot, 250 ms EOF grace) are published
constants, not tunables.

`PipeDrain` is `std` because it owns EOF state and counters, so on a `std`
transport push bytes from a UART/DMA task and declare EOF yourself; on
`core`-only targets the same bytes go straight into the `core` `SnubScanner`.

```rust,no_run
use snubber::PipeDrain;

// std transport layered on the core scanner
fn app_tick_ms() -> u64 { 0 /* firmware SysTick, ms */ }

fn main() {
    let uart_chunk = [0x53, 0x4e, 0x55, 0x42];
    let drain = PipeDrain::manual_with_clock(app_tick_ms); // ClockFn = fn() -> u64, not a number
    let frames = drain.feed(&uart_chunk);                  // any chunking, any size
    println!("complete frames: {frames}");
    drain.finish();                                        // EOF -> rescue classification
}
```

`ProcessToken::write_to(&mut sink)` and `StateDigest::write_to(&mut sink)`
(`std`-gated) replace `emit_if_supervised` when the transport is not stdout; on
bare metal `to_bytes()` returns the 44-byte frame for your own transport.

---

## Performance

Cost shapes; measured figures live in exactly one place.

| Path | Cost / footprint |
|---|---|
| guard arm + `commit` | stack move + owned-field drop, zero heap allocation |
| node admission (bulkhead + breaker) | lock-free: one compare-exchange on the packed admission word, no mutex; no clock read unless a lease or token bucket is armed |
| successful settle (`commit`) | lock-free: the failure-streak reset, the committed column and the slot release are atomic RMWs on the one admission book; the node mutex is taken only to hand the freed slot to a parked waiter -- and the slot is TRANSFERRED to the queue, not released into the open |
| async wait | `core::task::Waker` parking, 0% CPU |
| child-death rescue | one 44 B frame over the pipe, classified at EOF |
| health snapshot | 512 B, zero allocation, CRC32 |

👉 Full 82-operation Criterion matrix, contended group and termination-storm
tables — hardware context and committed artifacts included:
**[BENCHMARKS.md](BENCHMARKS.md)**; signatures and footprints without
measurements: [API & cost quick reference](docs/USER_GUIDE.md#api--cost-quick-reference).

---

## Documentation

* 📊 **[Benchmarks (`BENCHMARKS.md`)](BENCHMARKS.md)** — the single numeric home: latency matrix, contended group, storm tables.
* 🧨 **[Invariants & verification protocol (`docs/INVARIANTS.md`)](docs/INVARIANTS.md)** — formal guarantees, admission conservation, slot-leak proofs, gate taxonomy.
* 📘 **[User Guide (`docs/USER_GUIDE.md`)](docs/USER_GUIDE.md)** — the field manual for the current crate: recipes, traps, per-layer contracts.

---

## Where to go next

* **[docs.rs/snubber](https://docs.rs/snubber)** — the generated API reference.
* **[CHANGELOG.md](CHANGELOG.md)** — release history and the audit-batch fix tables.
* **[`.github/workflows/ci.yml`](.github/workflows/ci.yml)** — the gates this
  README quotes: MSRV lanes, bare-metal builds, storm lanes, and the doctest
  pass that compiles the `scoped` snippets shown in this file.

---

## License

Dual-licensed under either:

* MIT license ([`LICENSE-MIT`](LICENSE-MIT) or <https://opensource.org/licenses/MIT>)
* Apache License, Version 2.0 ([`LICENSE-APACHE`](LICENSE-APACHE) or <https://www.apache.org/licenses/LICENSE-2.0>)

at your option.

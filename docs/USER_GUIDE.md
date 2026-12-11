# snubber — user guide

> `snubber` is a transactional safety fuse for Rust. It guarantees that
> if your function fails — through a panic, a `?` early return, or an
> early `return` — your hardware, database transactions, or memory resources
> automatically reset to a safe state through the `Drop` destructor.
>
> Zero dependencies, no `unsafe`, works from bare-metal firmware
> (`core`-only) to high-throughput desktop and server daemons (`std`). MSRV 1.70
> for the library; the tests and benches need a newer toolchain, because the
> dev-dependency `criterion` resolves to a `clap` that requires Rust 1.74. The
> `msrv` CI lane (`cargo check --lib`, core / core+alloc / std) is what proves
> the floor — a `cargo test` on 1.70 is not a supported configuration.
>
> This guide describes the current behavior of the crate.
>
> The names in the samples (`db`, `gateway`, `outbox`, `order_id`, `hardware`)
> are your application's; the crate's API is the `snubber::` one.
>
> The evidence behind the published figures — how they were produced and what
> they do not claim — lives in [PROVENANCE.md](../PROVENANCE.md).

---

## Quick Start: Zero-Boilerplate Scoped Execution

If you don't want to manually handle `guard.commit()` or track tokens in your head, use the **`scoped`** functional API. It turns transactional safety into a single clean call. Its sealed sibling **`scoped_sealed`** adds a `!Send` `ScopeToken` (thread-leak fails at compile), **`transition_checked`** + `LegalMove` close the state graph (illegal transitions rejected at compile time), **`StaticNode`** validates capacities first in `build()`, and **`Protected`** releases or rolls back the resource with a guard — all opt-in, see the API table:

```rust
use snubber::{snub_check, SnubberNode};

let node = SnubberNode::builder("orders").build();

// 1. One call: runs work, commits automatically on Ok, rolls back on Err or panic
let tx_id = node.scoped(
    || db.rollback_transaction(), // emergency rollback if work fails
    || {                          // protected work unit
        wal.write_entry(&record)?;
        fsync_file()?;
        Ok::<u64, DbError>(record.id)
    }
)?;

// 2. Admission boundary gate + Scoped work: validates invariants before arming hardware
let receipt = node.scoped_checked(
    &payment_request,
    |req| {
        snub_check!(req.cents > 0, "order amount must be positive");
        snub_check!(req.account_id != 0, "account id cannot be zero");
        Ok(())
    },
    || ledger.unlock_funds(),      // rollback if gateway charges fail
    |req| gateway.charge(req),     // protected work unit
)?;
```

### Error Model: `SnubberError<E>`
`scoped` returns `Result<T, SnubberError<E>>`, cleanly separating:
* `SnubberError::Admission(EnterError)` — The node rejected the call at the admission perimeter (circuit breaker open, bulkhead full, rate limited, invariant breach). **Protected resources were never touched; no rollback executed.**
* `SnubberError::Work(E)` — The protected work unit returned an error `Err(E)`. **Emergency rollback was automatically executed via RAII before returning.**

### Symptom → chapter (quick diagnosis)

Five symptoms cover most production incidents; each row links the
chapter that owns the fix.

| Symptom | Where to look |
|---|---|
| The worker dies on `BulkheadFull` right after `thread::spawn` inside `scoped` | [2.5 Long-Lived Worker Daemon](#25-long-lived-worker-daemon-autonomous-slot-claiming) — who does the work takes the slot |
| The soft-limit worker is OOM-killed while streaming its checkpoint | [4.6c Checkpoint physics](#46c-checkpoint-physics-64-b-is-a-ticket-not-storage) — [streaming recipe](#streaming-recipe-bounded-heap) and [cgroup v2 page cache](#cgroup-v2-page-cache-counts-against-the-limit) |
| An async waiter never wakes or the queue wedges | [Layer 3](#layer-3-runtime-agnostic-async-tokio-axum-grpc) — waker queue bounds, `task_ttl`, `settle_async` |
| A dead child's pipe never reaches EOF (`ReapClass::Deadlocked`) | [4.6d Worker pool](#46d-worker-pool-workerpool-n-lineages-one-pipe-per-worker) — the fourth honest bucket and `pool.expired_lanes` |
| The snapshot reports anomalies or counters drift | [Layer 5](#layer-5-diagnostics--health-catastrophic-faults-vs-capacity-shedding--appsnub) — triage card, `assert_no_anomalies!` |

### Vocabulary: which verb means what

The crate grew layer by layer and the verbs carry that history. This is the
whole map; start from the first row.

| Verb | What it gives you | Use it when |
|---|---|---|
| `scoped` / `scoped_checked` / `scoped_async` | one call: run the work, commit on `Ok`, roll back on `Err` or a panic | you own the whole transaction and want it in one expression |
| `arm_probe_auto` | an erased guard that owns the rollback but releases the bulkhead slot at admission | the guard is stored in a struct or crosses an `await`, and the ceiling should bound admissions rather than live work |
| `enter_auto` / `enter_erased_auto` | the slot is yours until you settle it | the ceiling must bound live work |
| `admit_slot` / `admit_slot_async` | a slot ticket with four exits (`commit`, `fail`, `cancel`, the bare `Drop`) | an HTTP perimeter, where the client may disappear mid-request |

`enter_*` is the low-level family: it hands you the slot and the guard and
expects you to settle both. `arm_*` is the canonical entry for application
code. `admit_*` is the perimeter ticket. `scoped*` is the functional wrapper
over the first two.

The cold frame has one type: `Snapshot` — 512 bytes, `#[repr(C)]`,
little-endian, CRC32-sealed. Its wire version is the constant
`SNAPSHOT_VERSION`, and it travels in the frame's own header, so the type
name and the wire version never drift apart.

---

## Production templates

Three complete shapes, each one a program that compiles and runs. The two
under `templates/` are separate crates: the library stays zero-dependency,
so a template that needs a runtime or a web framework carries its own
`Cargo.toml`. The templates live in the repository; they are not part of the
published crate, because cargo does not ship nested packages. Copy one into
your project and point its `snubber` dependency at the published version.

| Shape | What it solves | Run it |
|---|---|---|
| Supervised worker | The parent starts the child, drains its framed stdout and rescues what the dead worker left armed | `cargo run --example 27_supervisor_worker` (source: `examples/27_supervisor_worker.rs`) |
| Async transaction | The slot is held across the await, the death notice goes to a reaper, the resource with an async teardown moves to the closer | `cargo run --manifest-path templates/tokio_lease/Cargo.toml` (source: the `templates/tokio_lease/` crate, `main.rs`) |
| HTTP perimeter | The gate admits the request; every refusal becomes a status the client can act on | `cargo run --manifest-path templates/axum_gate/Cargo.toml` (source: the `templates/axum_gate/` crate, `main.rs`) |

The names in the samples below (`db`, `gateway`, `outbox`, `order_id`) are
your application's; the crate's API is the `snubber::` one.

### The HTTP perimeter

The gate admits the request, and every refusal becomes a status the client
can act on: 429 with a `Retry-After` when the bulkhead is full, 503 when
the breaker is open, 400 when the input is rejected.

`Retry-After` counts in SECONDS (RFC 9110) while the crate's advice counts
in milliseconds, so the template converts it (rounding UP) and sends the
exact value next to it in `x-retry-after-ms`: a client that honours the
standard header waits at least a second, and a client that can act on
milliseconds does not have to guess.

The perimeter admits a **slot ticket**, not a guard. On an HTTP edge the
client is the one who leaves, and a client that hangs up is ordinary
traffic, not a server fault -- so the node DECLARES the benign exit class
(`BenignExits::ClientSide`): a request cancelled mid-flight is counted in
the ticket's own column, with no fault, no streak and no mutex, while the
default stays fail-closed. The ticket carries no rollback body: the
downstream call is the application's own business, and an HTTP request
that unwinds has nothing to undo in the node.

The ticket has FOUR exits, and the perimeter names all of them: `commit()`
when the work succeeded, `fail(kind)` when the BACKEND failed (the node
books the fault, so a downstream that stays broken opens the breaker),
`cancel()` when the client left, and the bare `Drop` -- which on a
`ClientSide` node is the same benign exit, counted without a mutex.

The file ends with the suite that pins that contract:
`cargo test --manifest-path templates/axum_gate/Cargo.toml` runs it, and
the CI lane runs it on every push -- a template that drifts away from
this page turns a lane red instead of reaching production.

```rust
//! Production template: an HTTP perimeter that sheds instead of dying.
//!
//! The handler admits the request through the gate as a SLOT TICKET,
//! maps every refusal to an HTTP verdict (429, 503, 400) and holds the
//! slot for the whole request.
//!
//! The node DECLARES the benign exit class: on an HTTP edge the client
//! is the one who leaves, and a client that hangs up is ordinary
//! traffic, not a server fault. So a request cancelled mid-flight is
//! counted in the ticket's own column -- no fault, no streak, no mutex
//! -- while the default stays fail-closed.
//!
//! The ticket has FOUR exits, and the perimeter uses three of them:
//!
//! * `commit()` -- the work succeeded; the slot comes home and the
//!   failure streak is wiped;
//! * `fail(kind)` -- the BACKEND failed; the node books the fault, so a
//!   downstream that stays broken opens the breaker;
//! * `cancel()` -- the CLIENT left; one lock-free counter, no fault;
//! * the bare `Drop` -- nobody declared the exit, so the node's policy
//!   decides: on this node it is the same benign exit as `cancel()`.
//!
//! Run:
//! ```powershell
//! cargo run --manifest-path templates/axum_gate/Cargo.toml
//! ```
//!
//! Try it:
//! ```powershell
//! curl.exe -X POST http://localhost:3000/charge -d "7"     # 200: committed
//! curl.exe -X POST http://localhost:3000/charge -d "0"     # 502: the ticket failed
//! curl.exe -X POST http://localhost:3000/charge -d "abc"   # 400: never admitted
//! ```

use axum::extract::State;
use axum::http::{header::RETRY_AFTER, HeaderName, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::Router;
use snubber::{
    classify, retry_after_ms, AsyncGate, BenignExits, EnterError, FaultKind, Refusal, SnubberNode,
};
use std::time::Duration;
use tokio::time::sleep;

/// The exact advice, in the unit the crate speaks. `Retry-After` is in
/// SECONDS (RFC 9110); this one is in MILLISECONDS.
const RETRY_AFTER_MS: HeaderName = HeaderName::from_static("x-retry-after-ms");

#[derive(Clone)]
struct App {
    gate: AsyncGate,
}

/// The request: the order id in the body.
async fn charge(State(app): State<App>, body: String) -> Response {
    // The input check runs BEFORE the admission: a bad request never takes
    // a slot and never touches the downstream.
    let order_id: u64 = match body.trim().parse() {
        Ok(id) => id,
        Err(_) => {
            return (StatusCode::BAD_REQUEST, "the body must be an order id").into_response();
        }
    };

    // The admission: one slot for the whole request, as a TICKET. `Err`
    // carries the reason; `classify` turns it into an HTTP verdict.
    let ticket = match app.gate.admit_slot_async().await {
        Ok(ticket) => ticket,
        Err(err) => return verdict(&err),
    };

    // The work: a downstream call that can be CANCELLED. If the client
    // hangs up here, the request future is dropped and the ticket's bare
    // Drop runs -- and on a `ClientSide` node that is a BENIGN exit: one
    // lock-free counter, no fault, no streak, no mutex. The breaker does
    // not open because the CLIENT left.
    match call_downstream(order_id).await {
        Ok(receipt) => {
            // SUCCESS: the slot is released and the failure streak is
            // wiped. No fault, no allocation, no mutex.
            ticket.commit();
            (StatusCode::OK, format!("charged {order_id}: {receipt}")).into_response()
        }
        Err(err) => {
            // The BACKEND failed, not the client. The ticket books it (a
            // FaultRecord, the failure streak, the policy table), so a
            // downstream that stays broken opens the breaker and the next
            // request gets a 503 instead of a slow answer.
            ticket.fail(FaultKind::Timeout);
            (
                StatusCode::BAD_GATEWAY,
                format!("the downstream failed: {err}"),
            )
                .into_response()
        }
    }
}

/// The downstream call. A real one is a database or a gateway; this one
/// sleeps, so the request can be cancelled while it is in flight.
async fn call_downstream(order_id: u64) -> Result<String, &'static str> {
    sleep(Duration::from_millis(20)).await;
    if order_id == 0 {
        // A deterministic failure, so the `fail` branch is reachable.
        return Err("the downstream did not answer in time");
    }
    Ok(format!("receipt-{order_id}"))
}

/// The refusal mapper: every verdict is an HTTP status the client can act
/// on.
fn verdict(err: &EnterError) -> Response {
    match classify(err) {
        Refusal::Backoff => {
            // Capacity is full: tell the client when to come back.
            // `Retry-After` is in SECONDS (RFC 9110) and the crate's
            // advice is in MILLISECONDS -- so convert, rounding UP: a
            // client that comes back too early is a client that comes
            // back too early. The exact advice rides NEXT to it, in the
            // unit the crate actually speaks, so a client that can act
            // on milliseconds does not have to guess.
            let wait_ms = retry_after_ms(err);
            let wait_s = wait_ms.saturating_add(999) / 1000;
            let mut response =
                (StatusCode::TOO_MANY_REQUESTS, "the server is at capacity").into_response();
            if wait_s > 0 {
                if let Ok(value) = HeaderValue::from_str(&wait_s.to_string()) {
                    response.headers_mut().insert(RETRY_AFTER, value);
                }
                if let Ok(value) = HeaderValue::from_str(&wait_ms.to_string()) {
                    response.headers_mut().insert(RETRY_AFTER_MS, value);
                }
            }
            response
        }
        Refusal::FailFast => {
            // The breaker is open: the downstream is degraded.
            (
                StatusCode::SERVICE_UNAVAILABLE,
                "the downstream is unavailable",
            )
                .into_response()
        }
        Refusal::BadRequest => {
            (StatusCode::BAD_REQUEST, "the request was rejected").into_response()
        }
        Refusal::Ignore => (StatusCode::OK, "ignored").into_response(),
        // `Refusal` is `#[non_exhaustive]`: a new verdict gets the
        // conservative answer, never a panic.
        _ => (StatusCode::SERVICE_UNAVAILABLE, "refused").into_response(),
    }
}

#[tokio::main]
async fn main() {
    // One node owns the bulkhead, the breaker and the admission.
    let node = SnubberNode::builder("http")
        .max_in_flight(64)
        // The client leaving is not a fault on this node: the perimeter
        // DECLARES the benign exit class.
        .benign_exits(BenignExits::ClientSide)
        .build();
    let gate = AsyncGate::new(node).expect("the gate accepts this node");

    let app = Router::new()
        .route("/charge", post(charge))
        .with_state(App { gate });

    let listener = tokio::net::TcpListener::bind("localhost:3000")
        .await
        .expect("bind");
    println!("listening on http://localhost:3000/charge");
    axum::serve(listener, app).await.expect("serve");
}
```

### The async transaction

The slot is held for the whole transaction, across the await. The work and
the deadline race in a `select!`; whichever wins, the slot comes home
exactly once. A transaction that dies sends its death notice to the reaper,
and a resource whose teardown is asynchronous moves to the closer instead
of dying on the stack that owned it.

ONE owner per failure, and the template shows all three exits in one run:
the work that succeeds commits silently; the work that fails on a LIVE
stack is compensated IN PLACE, and no death notice flies; the work the
deadline kills is compensated by the REAPER, because there was no
`.await` left to compensate on. The resource is armed INSIDE the work,
before the first await, so a dead frame hands it to the closer instead of
dropping a socket on the floor -- and on the honest-error path it is taken
back, so the compensation and the closer never own the same object.

The shutdown is the last part of the contract: `is_quiescent()` is the
strict barrier (no live transaction AND no pending teardown), and the node
goes only after it opens.

The file ends with the suite that pins the three exits:
`cargo test --manifest-path templates/tokio_lease/Cargo.toml` runs it, and
the CI lane runs it on every push.

```rust
//! Production template: one request, one transaction, one reaper.
//!
//! The handler holds a slot for the whole transaction; the work and the
//! deadline race in a `select!`; the lease channel carries the death notice
//! to a background reaper, and the resource mailbox carries the object that
//! needs an async teardown.
//!
//! The transaction has THREE exits, and this run shows all of them:
//!
//! | order | what happens | who compensates |
//! |---|---|---|
//! | 1 | the work wins | nobody -- the transaction commits silently |
//! | 2 | the DEADLINE wins and kills the frame | the REAPER -- the stack died with the work |
//! | 3 | the work fails | nobody -- the compensation ran IN PLACE |
//!
//! ONE owner per failure: order 2 is compensated by the reaper (the stack
//! died, there was no `.await` left to compensate on), order 3 is
//! compensated in place (the stack was alive). Never both for one
//! transaction -- two owners would mean two refunds for one dead order.
//!
//! Run:
//! ```powershell
//! cargo run --manifest-path templates/tokio_lease/Cargo.toml
//! ```

use snubber::{AsyncResource, LeaseChannel, ResourceChannel, ResourceSender, SnubberNode};
use std::error::Error;
use std::time::Duration;
use tokio::time::sleep;

/// The request budget. Order 2 sleeps past it.
const DEADLINE: Duration = Duration::from_millis(50);

/// A resource whose teardown is ASYNC: it cannot die on the stack that owns
/// it, so it moves to the reaper instead.
struct Outbox {
    lines: Vec<String>,
}

impl Outbox {
    async fn flush(&mut self) -> std::io::Result<()> {
        sleep(Duration::from_millis(5)).await;
        self.lines.clear();
        Ok(())
    }
}

/// The backend call, with its budget.
async fn do_work(order_id: u64) -> Result<(), Box<dyn Error + Send + Sync>> {
    match order_id {
        // The fast path: the work fits in the budget.
        1 => {
            sleep(Duration::from_millis(10)).await;
            Ok(())
        }
        // The slow path: the DEADLINE wins the race and kills this frame.
        2 => {
            sleep(Duration::from_millis(500)).await;
            Ok(())
        }
        // The honest failure: the backend said no, and the stack is alive.
        _ => Err("the backend refused the order".into()),
    }
}

/// ONE transaction: the slot is held for the whole work, and the resource
/// is armed before the first await.
///
/// The transaction lives in this future ON PURPOSE: when the deadline
/// kills the future, the transaction dies WITH it -- the guard fires its
/// death notice to the reaper, and the armed resource falls to the closer.
async fn run_transaction(
    node: &SnubberNode,
    res_tx: &ResourceSender<Outbox>,
    order_id: u64,
) -> Result<Outbox, Box<dyn Error + Send + Sync>> {
    // The slot is held for the whole transaction.
    let mut guard = node
        .enter_async_auto(|| {
            // The guard's OWN rollback: LOCAL cleanup only. The
            // BUSINESS compensation (the refund) belongs to whoever
            // OWNS this failure -- here, or in the reaper, but never
            // both: two owners would mean two refunds for one dead
            // transaction.
        })
        .await?;
    guard.set_context(order_id);

    // The resource is ARMED before the first await: if this frame dies
    // mid-flight, the resource MOVES to the closer instead of dying on
    // the stack that owned it.
    let armed = AsyncResource::new(
        Outbox {
            lines: vec![format!("receipt-{order_id}")],
        },
        res_tx.clone(),
    );

    match do_work(order_id).await {
        Ok(()) => {
            // SUCCESS: the resource comes back to the caller and the
            // transaction commits -- silently, no event, no compensation.
            guard.commit();
            // `into_inner` returns an `Option`: the crate does not
            // hand out a value it cannot prove. The armed slot is
            // filled by construction, so the empty arm cannot be
            // reached.
            let resource = match armed.into_inner() {
                Some(resource) => resource,
                None => panic!("the armed resource is always there"),
            };
            Ok(resource)
        }
        Err(err) => {
            // The HONEST error: the stack is alive, so the compensation
            // runs HERE, in place, with the slot still held.
            //
            // The resource is taken BACK first: the compensation and the
            // closer must never own the same object, so it is closed here
            // and the closer never sees it.
            // The resource is taken BACK first, and the crate says
            // what it can prove: the armed slot is filled by
            // construction, so the empty arm cannot be reached.
            let mut outbox = match armed.into_inner() {
                Some(outbox) => outbox,
                None => panic!("the armed resource is always there"),
            };
            let _ = outbox.flush().await;
            println!("[request] order {order_id}: compensated in place");
            // The guard is disarmed AFTER the compensation: the
            // compensation already ran, so NO death notice flies and the
            // reaper has nothing left to do.
            guard.settle_compensated();
            Err(err)
        }
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    // One node owns the bulkhead, the breaker and the lease sink.
    let (lease_tx, lease_rx) = LeaseChannel::pair(64);
    let node = SnubberNode::builder("orders")
        .max_in_flight(8)
        .lease_sink(lease_tx)
        .build();

    // The reaper: it compensates the transactions that DIED -- the ones
    // whose stack was killed before the compensation could run.
    let reaper = tokio::spawn(async move {
        while let Some(delivery) = lease_rx.recv_async().await {
            let event = delivery.event;
            println!(
                "[reaper] order {} died at stage {}",
                event.context, event.stage
            );
            // ... compensate here: refund, release, retry ...
            // The compensation MUST be idempotent: a scope cancelled
            // DURING a compensation leaves the reaper to compensate too.
            println!("[reaper] order {}: the refund is issued", event.context);
            // The acknowledgement is what lets the slot come home.
            let _ = delivery.settle_compensated();
        }
    });

    // The resource mailbox: the objects that need an async teardown.
    let (res_tx, res_rx) = ResourceChannel::pair_bound::<Outbox>(16, &node);
    let closer = tokio::spawn(async move {
        while let Some(mut hand) = res_rx.recv_async().await {
            println!("[closer] tearing down {} line(s)", hand.value().lines.len());
            // The teardown runs IN PLACE -- and it may fail.
            let closed = hand.value_mut().flush().await.is_ok();
            if closed {
                // Only on Ok: the node can now PROVE the teardown ended.
                let _ = hand.settle_teardown();
            }
            // On Err the node books an unfinished teardown: the resource may
            // be half closed, and the crate says so instead of assuming.
        }
    });

    // The request path.
    for order_id in 1..=3u64 {
        // The deadline: a real request has a budget.
        let deadline = async {
            sleep(DEADLINE).await;
        };

        let outcome = tokio::select! {
            result = run_transaction(&node, &res_tx, order_id) => result,
            _ = deadline => Err("the deadline won".into()),
        };

        match outcome {
            Ok(outbox) => println!(
                "[request] order {order_id} committed with {} line(s)",
                outbox.lines.len()
            ),
            Err(err) => println!("[request] order {order_id} failed: {err}"),
        }
    }

    // The shutdown, in the order that makes it honest.
    //
    // 1. The BARRIER. `is_quiescent()` is the STRICT form: no live
    //    transaction AND no pending teardown. The reaper holds the slot
    //    of a dead transaction until it has compensated it, and the
    //    closer holds a teardown until it has flushed -- so THIS wait is
    //    what proves that nothing is still in flight.
    while !node.is_quiescent() {
        sleep(Duration::from_millis(10)).await;
    }

    // The books, read before the node goes.
    let stats = node.stats();
    println!(
        "[node] {} transactions started, {} trips, {} implicit drops",
        stats.total_started, stats.breaker_trips, stats.implicit_drops
    );

    // 2. The senders go: the resource mailbox first (its sender holds a
    //    handle to the node), then the node itself -- the node holds the
    //    lease mailbox's LAST sender, so dropping it CLOSES that channel
    //    and the reaper can end.
    drop(res_tx);
    drop(node);

    // 3. The background tasks end on their own: both mailboxes are closed.
    let _ = reaper.await;
    let _ = closer.await;
    Ok(())
}
```


---

## Layer 1: Core RAII Guard (Stack Rollback)

Rollback is structural: an admitted guard reverts unless it is committed.

No nodes, no config. Three lines:

```rust
use snubber::SnubberGuard;

let guard = SnubberGuard::new(epoch, task_id, || {
    hardware::force_release(); // runs automatically on failure or panic
});

risky_operation()?; // `?` or panic here → hardware released
guard.commit();     // success: disarm the rollback
```

How it works: the guard owns your rollback closure. `commit()` disarms it (success path). If the scope exits any other way, `Drop` runs the closure. This relies on stack unwinding — the normal Rust panic and `?` path — so it costs almost nothing when nothing fails (including the drop of every owned field; measured figures: [BENCHMARKS.md](../BENCHMARKS.md)).

**Runnable:** `tests/misuse_guard_lifecycle.rs` — the guard settles exactly once: a forgotten guard keeps its slot (a visible stuck state, never a silent free slot), a commit runs no rollback, an implicit drop runs it once, a timeout settles once (and is not counted as a drop), and every started transaction is accounted for exactly once.

**Never write `let _ = node.enter_auto(..)`.** The underscore binds nothing: the guard is dropped at the end of the statement, the rollback runs right there, and the slot is gone before the work starts — the transaction dies before it is born. Bind it to a name (`let _guard = ..`). The compiler cannot fully save you here: the lint that sees the dropped guard (`let_underscore_drop`) is allow-by-default, which is why the guard's own `#[must_use]` message names this exact shape.

### Rules for the rollback closure:
1. **Safe to run twice:** Releasing a button twice is fine; sending money twice is not — put terminal forward actions in `commit()`.
2. **Fast and non-blocking:** Atomic stores, event flags, non-blocking sends.
3. **Re-entrancy is allowed, not free:** the rollback body runs *outside* the node lock (Invariant 6, open-call), so calling back into the same node's admission from it does **not** deadlock — measured in `tests/rollback_guardrails.rs`. What actually happens: `scoped`/`scoped_checked` re-admission succeeds while a slot is free and returns `SnubberError::Admission(EnterError::BulkheadFull)` when the node is at capacity, because **your own rollback still holds its slot until it returns**; the async path returns `Poll::Pending` and wakes only when the body finishes. So a retry loop inside a rollback is a livelock of your thread, not a hang of the node. What is forbidden: re-locking a mutex that `work()` already holds (same thread → real hang, and the node books no verdict on its own — an outside `watchdog::poll_rollback_node` names the still-active body), and assuming the erased path will refuse you — `arm_probe_auto` releases admission at arm time, so nested erased scopes are granted by design.
4. **Memory ordering:** The node's mutex protects node books only. Every guard runs a `SeqCst` fence before the rollback body (free on x86/x64) — but a fence pairs with nothing. If your rollback publishes to shared state that another thread reads, pair it yourself: store with `Release`, load with `Acquire` (or guard the state with your own lock). `Relaxed`×2 reads stale data.
5. **Bind resource to guard:** Wrap the handle in `Protected::new(res, guard)` — `commit()` disarms the guard and returns the resource; any other exit executes rollback and drops the resource. Post-crash access becomes a compile error, not a forgotten `if`.
6. **Seal the scope:** Prefer `node.scoped_sealed(rb, work)` where thread-leakage is the threat — the `!Send` `ScopeToken` makes `spawn` with context a compile error (E0277).

**Runnable:** `tests/misuse_rollback_contract.rs` — the first must, made executable: `check_idempotent(body, witness)` applies the body twice and compares the state around both runs — an idempotent body leaves the same state, a non-idempotent one moves it, which is the shape of the double spend.
7. **Never suppress guard drop:** Never use `std::mem::forget` on guards. A guard owns node references and telemetry allocations. Disarming is done strictly through `commit()`. `commit()` marks the transaction settled while allowing the guard's inner fields to cleanly release their allocations upon leaving scope.

### Watching a rollback from outside

The crate cannot cancel a rollback body (that needs `unsafe`, and no library
has the right to kill your thread), but it can name one — from another
thread, without the node lock:

```rust
let phase = node.rollback_phase(); // lock-free, no allocation
if phase.active && phase.elapsed_ms > my_budget_ms {
    // your reaction: alarm, drain, restart the worker
}
```

`watchdog::poll_rollback_node(node)` packages that read into a typed verdict
for the "it never returned" case — still no lock, no thread, no allocation,
and it books nothing. The threshold is the budget the node was built with,
so a watcher cannot time a body against a number the node never armed:

```rust
use snubber::watchdog::poll_rollback_node;
if let Some(stall) = poll_rollback_node(&node) {
    // stall.epoch / stall.task_id / stall.elapsed_ms / stall.budget_ms
}
```

Two rollback bodies can run at once (`max_in_flight > 1`), and each
one owns its own identity and its own clock. `poll_rollback_node` names the
oldest live body — the one a watcher measures — while
`poll_rollback_all_node` names every body that is really late, oldest
first, each verdict naming the body it measures:

```rust
use snubber::watchdog::poll_rollback_all_node;
for stall in poll_rollback_all_node(&node) {
    // stall.epoch / stall.task_id / stall.elapsed_ms / stall.budget_ms
    // — one entry per stuck transaction, not just the worst one
}
```

The list is empty exactly when `poll_rollback_node` returns `None`, and
the single verdict is its oldest entry. The list allocates only when a
body is over the budget; the read itself is lock-free.

You choose where to poll from (a supervisor tick, a `main` loop) and how
often. The elapsed clock belongs to the node, so `rollback_budget_ms(..)`
must be armed as well; otherwise `elapsed_ms` stays `0` and the function
returns `None` instead of inventing age. When your observer's threshold
must differ from the builder's (an external SLA, a test that has to see
the body sooner), the `poll_rollback(&node, my_budget_ms)` helper still
takes it explicitly — it can be stricter than the builder, but it can no
more manufacture age than the node form.

**What to do instead of re-locking the foreign mutex.** Queue the
compensating action (a lock-free send, an atomic flag) and let the thread
that owns the lock apply it after your body returns. If the lock is truly
required, use `try_lock()` and report the miss instead of waiting. The
crate does not cancel your body and does not kill your thread: the kill
switch belongs to your supervisor (`Supervisor`), and the in-process
alternative is this verdict. Worked example:
`examples/20_rollback_budget.rs` (finishes while its worker stays wedged).

* `active`, `epoch`, `task_id` and `reentries` always work: one
  registry slot per live body, no clock read, nothing to configure.
* `epoch`, `task_id` and `elapsed_ms` belong to the same body — the oldest
  live one. With `max_in_flight > 1` several bodies run at once, and the
  view never mixes them: the age you read is the age of the body it
  names. A body that settles releases its record, so the next body starts
  from zero instead of inheriting a dead body's age (which would read as
  a stall that never happened).
* `elapsed_ms`, `max_ms` and `stalls` need a budget:
  `SnubberNode::builder(..).rollback_budget_ms(200)`. Until one is armed
  they stay `0` — the default keeps the abort path clock-free.
* `untracked` counts bodies that ran without a registry slot: the node
  holds `max_in_flight + 4` live bodies (at least 16), up to
  `snubber::ROLLBACK_BODY_SLOTS_MAX` (1024). So every body the bulkhead can
  hold is named, and the counter stays `0` for any node with
  `max_in_flight <= 1020`. While it is non-zero the view can under-report
  (a stall of an unnamed body can be missed) — it never over-reports,
  because an age always belongs to the body it names.
* An overrun is a named fault, not just a counter: a body that returns
  after its budget lands in `stats().reported[FaultKind::RollbackStall]`,
  in `last_fault`, in the flight ring, and through the default policy
  (`Warn`, metric tag `rollback_stalls_total`). A body that panics mints
  no verdict — an unwind is not a measurement.
* The bulkhead slot is held while `active` is true, so a `BulkheadFull`
  refusal that looks unexplained has its cause named here.
* Honest limits: guards you build by hand (`SnubberGuard::new`,
  `ErasedGuard::new`) carry no node handle and are invisible; a body that
  waits on a foreign lock shows as `active` forever — that is the finding,
  not a gap. Reference: `tests/rollback_guardrails.rs` (the parked,
  overrun and unarmed shapes) and `tests/rollback_phase.rs` (the
  concurrent ones).

### Re-entrant admission from a rollback body is a policy

`RollbackReentrancy::Allow` (default) lets the re-entrant admission compete normally:
an admission attempted on the same thread that is running this node's
rollback body competes normally (slot free → admitted, slot held →
`BulkheadFull`) and is counted in `RollbackPhase::reentries`.
`RollbackReentrancy::Refuse` (opt-in) refuses that attempt *before any
lock* with `EnterError::RollbackReentrant` — other threads are never
affected, because the marker is per-thread:

```rust
let node = SnubberNode::builder("daemon")
    .rollback_reentrancy(RollbackReentrancy::Refuse) // paranoid mode
    .rollback_budget_ms(200)
    .build();
```

`RollbackReentrant` is a caller mistake, not backpressure: `classify()`
maps it to `Refusal::BadRequest` and `backpressure()` returns `None`, so
a retry from inside the same body repeats the mistake. The marker needs
thread identity, so the policy is inert on `no_std` (documented on the
enum); `rollback_phase().reentries` stays the only bucket for refused
attempts.

---

## Layer 1.5: Hang Classification (spin vs sleep vs deadlock + Pulse)

Wall-clock timeouts cannot tell a hot `loop {}` spin from a thread
blocked in a syscall: both blow the wall lease. The hang layer adds a
second signal — thread CPU time — and a third circuit: a silence ceiling
that names an eternal deadlock instead of an eternal `SleepBlocked`. An
8-byte heartbeat (4 B without 64-bit CAS) completes the layer. All math is
`core` + `Copy` (`src/clock.rs`, no `unsafe`, no `std`); OS backends
(`GetThreadTimes`, `clock_gettime`, `DWT_CYCCNT`) live in your app.

### Clock: monotonic, never `SystemTime`

`std` time comes from boot-relative `Instant` (`SystemClock`): NTP
sync, dst changes, and manual edits never move deadlines. Firmware
passes its own tick (`SysTick` / cycle counter) via `MonotonicMs`.

### Classifier: `classify_stall(wall, cpu, wall_budget, cpu_budget)` / `classify_stall_ceiling(.., stall_ceiling)`

| `wall_delta` | `cpu_delta` | ceiling | Verdict | Meaning |
|---|---|---|---|---|
| `<= wall_budget` | any | — | `WithinBudget` | keep working |
| `> wall_budget`, `cpu_budget == 0` | any | below | `SleepBlocked` | wall-only mode: blown lease, short pause — tolerated |
| `> wall_budget` | `< cpu_budget` | below | `SleepBlocked` | blocked in syscall / `Condvar` / driver / brief EDR pause — do not treat as spin |
| `> wall_budget` | `>= cpu_budget` | any | `CpuSpin` | hot spin — de-energize iron past the thread, never kill the thread |
| `> wall_budget` | `< cpu_budget` | `>= ceil` | `DeadlockStall` | wedged lock / dead pipe / over-long suspension (ceiling = default `0` disables) |

### Guard wiring: CPU budget + sampler

```rust
use snubber::{SnubberNode, StallKind, TimeoutCheck};

static CPU_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
fn thread_cpu_ms() -> u64 {
    // App backend: GetThreadTimes / clock_gettime / DWT_CYCCNT delta.
    CPU_MS.load(std::sync::atomic::Ordering::SeqCst)
}

let node = SnubberNode::builder("laser")
    .timeout_ms(100)      // wall lease
    .cpu_budget_ms(50)    // CPU lease: 0 = wall-only (default)
    .stall_ceiling_ms(2000) // silence ceiling: 0 disables (default); suggested wall_budget*20
    .build();
let guard = node.enter(1, 1, || laser_off())?.with_cpu_sampler(thread_cpu_ms);

// Non-destructive probe (no settle):
assert!(matches!(guard.stall_kind(), StallKind::WithinBudget));

// Cooperative checkpoint — settle is identical for all three causes,
// only the verdict differs:
match guard.check_timeout() {
    Ok(g) => { /* within budget, keep working */ }
    Err(TimeoutCheck::TimedOut) => { /* sleep/block under ceiling — rollback ran */ }
    Err(TimeoutCheck::SpinDetected) => { /* hot spin — rollback ran */ }
    Err(TimeoutCheck::DeadlockSuspected) => { /* silence past ceiling — rollback ran */ }
}
```

`with_cpu_sampler` takes a plain `fn() -> u64` (no closure, no alloc,
no lock); the arming sample is captured at attach time so deltas are
measured from arming, not from boot.

When the reading needs captured state — a thread handle, a worker's own
counter — attach a shared closure instead. It is the same contract and
the same arming law, but the closure owns its context:

```rust
use std::sync::{Arc, atomic::{AtomicU64, Ordering}};

let worker_cpu_ms = Arc::new(AtomicU64::new(0));
let sampler = {
    let worker_cpu_ms = Arc::clone(&worker_cpu_ms);
    move || worker_cpu_ms.load(Ordering::Relaxed)
};
let guard = node.enter(1, 1, || laser_off())?.with_cpu_sampler_shared(Arc::new(sampler));
```

`with_cpu_sampler_shared` is the only sampler path that allocates (the
`Arc` you pass is the allocation); the guard stores one fat pointer and
`TrackedGuard<fn()>` is 336 B. The closure is typed
`dyn Fn() -> u64 + Send + Sync + UnwindSafe + RefUnwindSafe`, so the
guard keeps its auto traits (a bare `dyn Fn` would
strip them). When both samplers are attached, the shared one wins.
`node` is a `std` module, so `core`/`alloc` builds do not see this
method at all.

### Heartbeat: `WorkerPulse` (8 B, 4 B without 64-bit CAS) + `PulseWatch`

```rust
use snubber::{PulseWatch, WorkerPulse};

let pulse = WorkerPulse::new();          // worker side: 8 B (4 B without 64-bit CAS)
let mut watch = PulseWatch::new(2000);   // watcher side: 2 s lease
// worker loop: pulse.kick();            // one Release store / iter
// watcher tick: watch.observe(pulse.tick(), wall_now_ms)
//   true  = tick advanced or lease intact
//   false = tick frozen past lease → de-energize iron + report Timeout
```

Contract: the watcher must not kill the worker thread or drop its
guard from outside (poisoned mutexes, leaked allocator state). On a
missed pulse it drives iron to safe state past the thread and reports
via `node.note_pulse_stall(lag_ms)` — the lag lands in `Snapshot`
(the pulse fields) and fires
`AnomalyKind::PulseStall`, so the post-mortem dump answers lag with
`[DIAG 0x… <node> pulse_stall <lag>%]`. The worker settles itself at
its next `check_timeout`.
On firmware the same `kick()` strokes the hardware WDT (`WdtSink`;
`NoWdt` is the `std` no-op). See `examples/11_hang_classifier.rs`.

### ISR bridge: `IsrBridge` (80 B SPSC ring, no `unsafe`)

A hardware ISR cannot take a mutex, sleep, or call `enter()`. It
pushes a packed `IsrSignal` (`opcode:8 | reason:8 | value:16` in one
`AtomicU32`); the main loop pops and steers. `head`/`tail` are
`AtomicU8` — byte atomics, no CAS, no `cpsid i` (the ring's counters and
its `shed` counter need none). The TRIP LATCH is different: `trip_word`
is an `AtomicU32` whose `fetch_or`/`swap` need a CAS — and so does
the crate's pulse (`WorkerPulse::kick`). The WHOLE crate therefore needs a
target with 32-bit CAS: `thumbv7em` (Cortex-M4/M7) or a `portable-atomic`
shim. A bare Cortex-M0 (`thumbv6m`) has neither, and the crate does NOT
build there — `cargo check --target thumbv6m-none-eabi` fails on exactly
those three RMW methods.

```rust
use snubber::{IsrBridge, IsrSignal, OP_EMERGENCY_TRIP, OP_PULSE};

static BRIDGE: IsrBridge = IsrBridge::new();
// ISR: BRIDGE.try_push(IsrSignal::new(OP_EMERGENCY_TRIP, sensor_id, reading));
// main loop:
while let Some(signal) = BRIDGE.try_pop() {
    match signal.opcode() {
        OP_EMERGENCY_TRIP => { guard.abort("hardware_isr_trip"); break; }
        OP_PULSE => pulse.kick(),
        _ => {}
    }
}
```

`try_push` fails `Full` instead of blocking or evicting — an unread
trip is never overwritten. See `examples/12_isr_bridge.rs`.

### Idle park: `IdlePark` (`Condvar` on `std`, `wfi` on firmware)

`park()` names the 0%-CPU sleep: the `std` worker already parks on a
`Condvar` (`TaskConduit::wait_while_paused`); firmware overrides
`IdlePark::park` with `wfi` (core stops its clock until the next
interrupt — the `unsafe` asm lives in your app, never here).
`SpinPark` is the default for bare `core` targets.

---

## Layer 2: Concurrency Bulkhead (Bounded Queues & Backpressure)

Admission is capped; the breaker fails fast instead of queueing.

Wrap long-lived services, drivers, and background workers in a `SnubberNode`. The node is a bounded bulkhead with a flight recorder: it counts every path, remembers the last fault with caller file/line coordinates, and stops hammering dead hardware.

```rust
use snubber::{EnterError, SnubberNode};

let node = SnubberNode::builder("payment_gateway")
    .max_in_flight(16)      // at most 16 concurrent executions (17 under EvictOldest)
    .trip_after_failures(3) // 3 crashes in a row → open circuit breaker
    .build();

match node.enter_auto(|| release_locks()) {
    Ok(guard) => {
        process_transaction()?;
        guard.commit();
    }
    Err(EnterError::BreakerOpen) => {
        // Hardware is sick — serve fallback value, keep painting UI / answering cache.
    }
    Err(EnterError::BulkheadFull) => {
        // All slots busy — back off by advised retry_after_ms(), then retry.
    }
    Err(EnterError::StaleEpoch) => {
        // Late or reordered packet from the past — skip safely.
        // Only a caller's epoch reaches this arm: a minted ticket
        // (`enter_auto`) is fresh by construction and never stale.
    }
    Err(EnterError::RateLimited) => {
        // Over the per-second rate budget — slow down.
    }
    Err(EnterError::InvariantBreach(reason)) => {
        // Bad input rejected during parameter validation before touching hardware — fix the caller.
    }
    Err(EnterError::QueueTtlExpired) => {
        // Task waited in queue longer than task_ttl lease — fail fast.
    }
    Err(EnterError::QueueFull) => {
        // Waiter buffer capacity reached under RejectNew.
    }
    Err(EnterError::PayloadBudgetExceeded(bytes)) => {
        // Inbound payload exceeds byte budget — drop before allocation.
    }
}
```

**Runnable:** `tests/misuse_admission_map.rs` — the refusal map: a rate limit is not a bulkhead full (own column, no mirroring), a replayed packet is ignored (not retried), an oversized payload never reaches the hardware, a dead backend fails fast (never sleeps), and every refusal maps to exactly one reaction.

**A node handle is not a node.** `SnubberNode::clone()` is one `Arc` bump: all handles share one bulkhead, one breaker and one set of books. `let worker = node.clone();` does not give the worker its own perimeter — it gives it a second name for the same one. The second perimeter comes from a second `build()`. **Runnable:** `tests/misuse_node_handle.rs`.

### Presets
- `SnubberNode::desktop(name)` — single-flight (`max_in_flight: 1`) with breaker, optimized for gui apps.
- `SnubberNode::embedded(name)` — tight and quiet, zero noise, for embedded/firmware.
- `SnubberNode::server(name)` — wide bulkhead plus windowed-batch breaker for backend daemons.

**The breaker has three trip triggers, and one switch turns all of them off.** The streak (`trip_after_failures(n)`, off at `n == 0`), the windowed-batch percentage (`failure_rate(window, percent)`, off at `window == 0`) and the fault policy (`Panic -> TripBreaker`) answer to different knobs: a `0` in one of them silences that trigger only. For a node that must never isolate, the switch is `.breaker(BreakerPolicy::Off)` — the admission book refuses every opening transition, so the streak, the window and the policy table are physically unable to fire, in any combination of knobs. Faults are still booked and rolled back: *off* means no isolation, not no telemetry. **Runnable:** `tests/breaker_policy.rs` — the switch, and the same scenario without it.

### Selective Pass-Through (Canary Law, Tests-Only)

`.passthrough(true)` seals a node as open doors at `build()` — immutable, no runtime toggle. Transit returns a dummy guard that never takes a slot, never touches the breaker or `EpochGate`, and drops the rollback uninvoked (`let _ = rollback;` frees captures without running the body). Every transit bumps `passthrough_admissions` lock-free (`Relaxed`, own column — never merged into `total_started`/`Snapshot`, the 512 B wire stays intact). Build two nodes (naked + guarded) and compare: naked leaks, guarded rescues. See `examples/13_canary_differential.rs` and `tests/passthrough_canary.rs`. Never seal a live production perimeter as passthrough.

---

### 2.5 Long-Lived Worker Daemon (Autonomous Slot Claiming)

Consider a concurrency-limited execution perimeter where **only one operation
may execute concurrently** (`max_in_flight(1)`). Any incoming concurrent admission
while the slot is held is rejected at the bulkhead boundary with:
`EnterError::BulkheadFull`.

### The trap: wrapping `thread::spawn` in `scoped_checked`

A developer thinks: *"I need to start the background worker thread safely — I'll
wrap the launch in `scoped_checked`!"*

```rust
// Caller thread (UI or the "Start" command)
worker_node.scoped_checked(&params, validate, || {}, |_| {
    // 1. Caller thread claimed the slot: in_flight = 1. Capacity exhausted.

    std::thread::spawn(move || {
        // 2. The newborn worker thread attempts admission on the same node:
        let _guard = worker_node.arm_probe_auto(..)?;
        // ❌ rejected: The node observes in_flight == 1 and returns BulkheadFull!
        // The worker never started — it aborts immediately.
    });

    // 3. Only after exiting this closure is the slot released (in_flight = 0).
})?;
```

**Measured:** `tests/misuse_scope_traps.rs` — the trap is measured (the bulkhead says one free slot while the worker still runs), and the three honest shapes are pinned: the probe releases its slot at admission, the holding entry books it until the settle, `spawn_guarded` holds it for the whole worker.

Millisecond physics of the race condition:


1. **ms 0:** the main thread calls `scoped_checked`. Snubber opens the
   door, leads it in, locks the gate. The only free slot is taken.
2. **ms 1:** the main thread tells the OS: `thread::spawn` (make me a
   background thread).
3. **ms 2:** while the main thread has not left its braces yet, the
   newborn worker thread starts and makes its first call:
   `worker_node.arm_probe_auto()`.
4. **ms 3:** the node looks at its counter: limit 1, occupied 1. **It
   bounces the worker off the wall.** The worker panics or quietly closes
   with an error.
5. **ms 4:** the main thread finally finishes the launch, the
   `scoped_checked` destructor fires, the slot frees up… but the worker
   is already dead.

You shut the door in the face of the one you just called in.

### Does `scoped` free the slot? Yes — and that is exactly the problem

`scoped` lifecycle:

```text
node.scoped(|| {
    // 1. [enter]: snubber takes the slot. in_flight becomes 1.

    do_some_work(); // 2. Your code runs.

    // 3. [exit]: the closing brace }. Destructor fires: slot back to 0.
});
```

The moment the thread leaves the closure, the slot is **instantly free**
— panic included, via `Drop`. Locking the door is the bulkhead's direct
duty: without it, `max_in_flight(1)` would be an empty word, and two
threads would shred the protected resource.

But `std::thread::spawn` **does not wait** for the worker to finish
its work — it asks the kernel to create a thread and returns as soon as the
thread exists. So the outer `scoped` guards the *creation* of the thread,
not the work itself:

* the worker wakes up before the door is open → it hits the locked door
  and dies;
* the worker wakes up after the door is open → fine, but then why was
  `scoped` there at all? You guarded the spawn call, never the worker loop.

### The iron law: the worker takes the slot

The function that merely creates the thread (`thread::spawn`) must not
touch the node's slots — it is just a dispatcher. The slot is taken by
**the worker itself from the inside**, once awake in the OS:

> **The law.** `enter_*` means one thing: you took a bulkhead
> slot and you hold it until `commit()` / `abort()` / `Drop`. The probe path
> is not an `enter_*` at all — it is `arm_probe_auto`, and the name
> says what it did: the slot is released at admission, so that guard owns
> the rollback only. It is not a lease on the slot for the worker's lifetime:
> the probe is committed at admission, so the slot is free again while the
> worker keeps running. `max_in_flight(1)` on the probe path bounds how many
> workers are being admitted at once, never how many are running — it does not
> serialize two live erased workers; two daemons admitted one after the other
> both keep working.
>
> When the ceiling must bound live work, use the holding path
> (`enter_erased_auto`): the slot stays booked until `commit()`,
> `abort()` or `Drop`, a second admission past the ceiling is refused
> with `BulkheadFull`, and every settle releases exactly one slot.
> `spawn_guarded` follows the holding law — it binds thread + slot +
> leash in one call, so `max_in_flight(N)` bounds N live workers. For a
> lifetime slot without the heap box, keep the typed `TrackedGuard` alive
> for the whole loop and commit in the epilogue.

```rust
// Main thread just spawns, holding no snubber slots:
std::thread::spawn(move || {
    // The worker woke up and takes the probe admission for its own telemetry:
    let guard = match worker_node.arm_probe_auto(|| emergency_release_all_hardware()) {
        Ok(g) => g,
        Err(_) => {
            // Bulkhead full, breaker open, rate limited, memory pressure —
            // admission refused. This is not proof that another worker is
            // running (see the scope correction above); serialize live
            // workers with your own guard if that is the invariant.
            return;
        }
    };

    // ... the worker loop spins for minutes/hours ...

    guard.commit(); // release the admission probe
});
```

### Canonical recipe: `arm_probe_auto` + commit in the epilogue

```rust
use snubber::{ErasedGuard, ProbeSlot, SnubberNode};

struct WorkerDaemon {
    // Nameable guard: lives in the struct field across awaits and loop
    // iterations. A generic `TrackedGuard<F>` cannot do this — every
    // closure is a different anonymous type.
    armed: Option<ErasedGuard<ProbeSlot>>,
}

fn spawn_worker(node: &SnubberNode) -> Result<(), snubber::EnterError> {
    // 1. Arm at spawn. Rollback = emergency hardware release.
    let guard = node.arm_probe_auto(|| hardware::release_all())?;
    // 2. Run the loop (steps, polls, waits — whatever the daemon does).
    // 3. Settle exactly once in the epilogue:
    //    clean stop  → guard.commit()   (disarm, no rollback)
    //    panic / `?` → Drop runs the rollback automatically
    guard.commit();
    Ok(())
}
```

Rules:
1. **One guard per run, settled once.** Never arm per loop iteration —
   the flight recorder would drown in `total_started`.
2. **External stop signals the worker; the worker settles itself.**
   The stop button sets a flag / signals an event; the thread observes
   it, breaks the loop, and calls `commit()` on its own stack (where the
   `RelayGuard` still owns the hardware).
3. **Validate before arming.** Run invariant checks first; on breach call
   `node.report(FaultKind::PoisonedPayload, epoch, task_id)` and start
   nothing — `total_started` stays untouched, no slot burned.

### Holding recipe: `enter_erased_auto` when the ceiling protects a resource

The probe path proves nothing about how many workers are alive. When
`max_in_flight` is what stands between you and two writers on one serial
port, use the holding entry — the slot is booked for the guard's whole life:

```rust
let guard = node.enter_erased_auto(|| hardware::release_all())?;
// Slot held here. A second admission past max_in_flight is refused with
// BulkheadFull, exactly like `enter`, and the caller is the queue.
guard.commit(); // or guard.abort("stop") / Drop — each releases exactly one slot
```

Everything else matches the probe recipe: one guard per run, settle once,
validate before arming. The difference is only the ceiling.

The ceiling is also in the type. Each admission returns the kind of slot it
actually took — `ErasedGuard<ProbeSlot>` from `arm_probe`,
`ErasedGuard<HoldingSlot>` from `enter_erased` — so a function that
must not receive a released slot can say so and let the compiler refuse the
wrong guard:

```rust
use snubber::{ErasedGuard, HoldingSlot};

fn keep_until_settle(_hold: ErasedGuard<HoldingSlot>) {}

let probe = node.arm_probe_auto(|| {})?;         // ErasedGuard<ProbeSlot>
let hold = node.enter_erased_auto(|| {})?;  // ErasedGuard<HoldingSlot>
keep_until_settle(hold);                            // compiles
// keep_until_settle(probe);                        // does not: the slot is gone
```

### Where `scoped` Does belong (short stack-local transactions)

`scoped` is built **exclusively for short transactions on this very
thread (current stack, under ~50 ms)**:

```rust
// Saving config to disk: took the slot → wrote in 2 ms → freed it.
config_node.scoped(|| save_settings_to_file())?;
// Updating shared coordinates: in, update, out.
state_node.scoped(|| update_shared_memory())?;
```

Moral, one line each:
* **Short action right here (≤ 50 ms)?** → `scoped`. It enters, works,
  frees on exit by itself.
* **Long background spinner (worker, timer, daemon)?** → no `scoped`.
  Use **`spawn_guarded`** — thread + guard + leash in one call, so you
  never wire them wrong by hand:

```rust
use snubber::{Directive, SnubberNode, TaskConduit};

let node = SnubberNode::builder("worker").max_in_flight(1).build();
// one call binds all three: the thread, its guard, its leash.
let (join, handle) = node.spawn_guarded(
    || hardware::release_all(), // rollback if the worker dies
    0u64,                       // initial conduit state
    |conduit: TaskConduit<u64, ()>| {
        // The worker armed `enter_erased_auto` First (lane Normal) — it holds
        // the bulkhead slot for the whole work, so `max_in_flight` bounds live
        // workers,
        // publishes liveness, parks cooperatively on directives:
        loop {
            match conduit.check_directive() {
                Directive::Cancel(_) | Directive::Preempted(_) => break,
                Directive::Pause => {
                    let _ = conduit.wait_for_resume();
                }
                _ => do_step(),
            }
        }
        // Exit → guard.commit() automatically.
    },
);
// The controller steers only through the leash — never touches slots:
handle.send_directive(Directive::Cancel("stop"));
join.join().expect("worker").expect("admitted"); // Err(Admission) = wall said no
```

### Priority lanes: who yields when the senior knocks (Phase 1)

Three lanes, ordered by rank (`Background(0) < Normal(1) < Critical(2)`).
Default is `Normal` — every existing `enter*` call keeps its meaning:

```rust
use snubber::{Priority, SnubberNode};

let node = SnubberNode::builder("worker").max_in_flight(1).build();

// Low-priority task holds the single slot on the Background lane:
let bg = node.enter_with_priority(Priority::Background, 1, 1, || release_all())?;

// Emergency stop knocks on the senior lane. Over pure-Background
// occupancy the node files one cooperative `Preempted` request
// (flag + counter, lock released!) and refuses as `BulkheadFull` —
// the caller retries after its victims yield:
match node.enter_with_priority(Priority::Critical, 2, 2, || release_all()) {
    Ok(stop) => {
        stop.commit();
    }
    Err(snubber::EnterError::BulkheadFull) if node.preempt_requested() => {
        // Tell the background worker through its own conduit, then retry:
        // handle.send_directive(Directive::Preempted("e-stop"));
        // ... victim observes check_directive() -> abort("preempted") ...
        // let stop = node.enter_with_priority(Priority::Critical, 3, 3, ...)?;
    }
    Err(other) => return Err(other.into()),
}
```

Victim set (`PreemptPolicy`, default `BackgroundOnly` — no inversion):
`BackgroundOnly` lets only `Critical` knock, and only when every held
slot is `Background` (`lane_in_flight == [n, 0, 0]`); `Critical` vs
`Normal` is a plain `BulkheadFull`, no flag, `preempted` column clean.
`StrictSenior` widens the victim set to every strictly junior lane
(`Normal` may knock `Background`, `Critical` may knock `Background` +
`Normal`); equal-or-senior occupancy still never preempts:

```rust
use snubber::{PreemptPolicy, SnubberNode};

let node = SnubberNode::builder("worker")
    .max_in_flight(1)
    .preempt_policy(PreemptPolicy::StrictSenior) // opt-in; default is BackgroundOnly
    .build();
```

The request flag lives until the node fully drains (`in_flight == 0`), not
until the first victim settles: a victim that settles late, or never polls
its conduit, does not silently drop the request.
The node never forces (R5): who never checkpoints `check_directive()`
is its own enemy — the request waits until the worker yields itself.
Diagnostics: `node.preempt_requested()`, `node.preempt_policy()`,
`node.lane_in_flight()`, `node.in_flight()` (the live occupancy: armed
guards plus outstanding reservations),
`stats().preempted` / `shed_preempted()` (own column, operational shedding, never
trips the breaker, never counted in `admission_total`).

Never stand in the turnstile doorway while calling someone in. If you
walked in yourself — nobody else gets through.

### Execution profile: where the time went (opt-in)

The default `enter*` paths read no profile clock and allocate nothing.
When you need the breakdown, arm a profiled guard — the cost is one `Box`
at admission plus one wall-clock read per timed checkpoint:

```rust
use snubber::{StageKind, SnubberNode};

let node = SnubberNode::builder("export").build();
let mut guard = node.enter_auto_profiled(|| rollback())?;

guard.checkpoint_timed(1, "connect", StageKind::Work);
guard.checkpoint_timed(2, "wait_remote", StageKind::Wait);
guard.checkpoint_timed(3, "write_batch", StageKind::Work);

let (_event, profile) = guard.commit_profiled();
assert_eq!(profile.stage_count, 3);
let slowest = profile.slowest_stage();   // label + wall_us + kind
let pct = profile.cpu_utilization_pct(); // needs a CPU clock
let starved = profile.is_io_starved();   // < 20% CPU while holding a slot
```

* `admit_us` — time inside the admission pipeline.
* `dwell_us` — pre-admission wait (`queue_wait_ms` for sync caller parking).
* `work_wall_us` — guard lifetime from admission return to the commit call.
* `work_cpu_us` — on-CPU time; `0` unless a CPU clock was attached.
* `settle_us` — the commit call itself (does not overlap `work_wall_us`).
* Four stage slots (`PROFILE_STAGES`); further checkpoints set
  `PROFILE_STAGE_OVERFLOW` and merge — they never allocate.

Async admission has the same opt-in wrapper — the profile arms on the
poll that actually admits, so `admit_us` covers the queue wait:

```rust
let guard = node.enter_async_auto_profiled(|| rollback()).await?;
// ... work ...
let (_event, profile) = guard.commit_profiled();
```

Durations are microseconds, saturating at `u32::MAX` (`PROFILE_SATURATED`).
`enter_profiled_with_clock(wall, cpu, rollback)` injects `fn() -> u64`
high-resolution clocks, so tests can drive a static `AtomicU64` and get exact
numbers. `profile.write_summary(&mut out)` renders the ascii breakdown
into any `core::fmt::Write`.

---

### One node, one lock for the books — and a lock-free admission

The admission fast path does not take the node mutex. It claims its slot
with one compare-exchange on a packed admission word — the live slot
count and the breaker position share one `AtomicU64` — and the fast path
never touches the mutex at all.

**The success settle is lock-free too.** A committed guard resets the
failure streak, books the `committed` column and releases its slot in the
same atomic book: no mutex, no allocation. The streak reset comes
first on purpose — the success that freed the slot happened before any
failure that slips into it, so a late reset would erase that failure and
the breaker would never trip. The node mutex is reached only when a
parked waiter has to be handed the freed slot (the hand-off is a queue
operation, and the queue is mutex-protected) or when the node has an
armed windowed-batch breaker (a window has to close a batch).

**The fault settle still books under the lock.** An abort, a timeout and
an implicit drop publish a `FaultRecord` — it owns a `String`, and an
allocation under a lock is the poison path this crate refuses. The books,
the fault telemetry, the waiter queue, the token bucket and the
wire-epoch gate all live behind that one mutex.

**The park handshake.** The slot is released outside the mutex, so a
waiter that decides to park cannot rely on the lock to serialize its
decision against the settle. It announces itself first, and the settle's
"is somebody waiting?" and its release are one atomic step on the packed
admission word: the waiter count rides in the same word as the slot count,
so the settle reads it inside the same exchange that releases the slot.
The two orders cannot both miss each other: the waiter either sees the
freed slot and admits itself, or the settle sees the announcement and
hands the slot over. A parked waiter is always woken — no task waits for a
wake that never comes, and a fresh arrival can never barge in front of a
queued waiter.

**Where the fast path applies.** Minted coordinates (`enter_auto`,
`enter_async_auto`, the `auto` family), no rate limiter, no overbooking
policy, breaker Closed, room in the bulkhead. Everything else — a wire
epoch, a rate limit, `EvictOldest`, a full bulkhead, an open breaker —
falls through to the locked pipeline, which owns the refusal and its
telemetry. The fast path never books a fault: it either admits or steps
aside.

**One book, not two.** The live count, the priority histogram, the breaker
position, the `committed` column, the failure streak and the queue depth
live in one atomic book; the mutex keeps no second copy. Two counters
that must agree, and a settle that updates one of them, is how a bulkhead
starts lying about its depth. The queue depth is not even a second atomic:
it rides inside the packed word, so the settle reads it and releases the
slot in one step.

Measured by the crate's own bench (release, Criterion): the uncontended
row and the 6-thread contended row are both in
[BENCHMARKS.md](../BENCHMARKS.md) — the guide quotes no latency figure of
its own. What the contended row still pays is neither the admission nor
the success settle — both are lock-free now — but the shared ceiling and
the settle's occasional hand-off to a parked waiter.

**The law still stands: shard the node. One node per worker, per DB
shard, per driver.** The fast path took the admission out of the lock
convoy; it did not make the ceiling global — the ceiling you configure is
a ceiling per node.

```rust
// wrong: one lock for the whole server.
let node = SnubberNode::builder("http").max_in_flight(1024).build();

// right: one node per shard. The ceiling is per shard, and every core
// touches its own line.
let shards: Vec<SnubberNode> = (0..shard_count)
    .map(|id| {
        SnubberNode::builder(format!("shard-{id}"))
            .max_in_flight(64)
            .build()
    })
    .collect();
```

`NodeSet` (Layer 5) is the board that keeps them all: register every
shard and the snapshot says which shard died (the node name rides the
frame).

**What is still not lock-free:** the fault settle and the hand-off. A
transaction that fails still books its record under the node mutex, and
that mutex is one per node. The ceiling you configure is therefore a
ceiling per node: make the node small enough to be a shard.


### The slot ticket: one request, one slot, four exits

A guard is the right primitive for a transaction you own: it carries a
rollback, checkpoints, stages, a profile. A traffic perimeter needs
something else: the client is the one who leaves, and a client that hangs
up is ordinary traffic, not a server fault.

`SnubberNode::admit_slot()` hands out a **slot ticket** (`SlotPermit`):
one bulkhead slot for the length of one request, four ways to end.

```rust
use snubber::{BenignExits, FaultKind, SnubberNode};

let node = SnubberNode::builder("http")
    .max_in_flight(256)
    // The client leaving is not a fault on this node.
    .benign_exits(BenignExits::ClientSide)
    .build();

// One compare-exchange claims the slot: no mutex, no allocation.
let ticket = node.admit_slot().expect("admitted");

// ... serve the request ...

ticket.commit(); // the work succeeded
```

**The four exits.**

| exit | meaning | books | takes the mutex |
|---|---|---|---|
| `commit()` | the work succeeded | the committed column, the streak reset | no |
| `fail(kind)` | the backend failed | a `FaultRecord`, the streak, the policy table | yes |
| `cancel()` | the client left | the benign column | no |
| a bare `Drop` | nobody declared the exit | the node's policy decides | it depends |

**The bare Drop is the exit where no code runs** (the future was
cancelled, the request was dropped mid-flight). A bare Drop cannot call a
method, so its meaning has to live on the node: `benign_exits(...)`.

- The default is fail-closed: an uncommitted ticket exit is a bug, booked
  exactly like a forgotten guard (`FaultKind::ImplicitDrop`), and it feeds
  the failure streak. Three consecutive uncommitted exits trip the
  breaker -- the same law that governs the guard.
- `BenignExits::ClientSide` says the opposite: on this node an
  uncommitted ticket exit is the client leaving. It is counted in its own
  lock-free column, and it never touches the streak, never writes a
  `FaultRecord`, never takes the mutex.

The crate does not get more forgiving: it gets a declared exit class.
`permit.cancel()` covers the case where the code does run and knows the
exit was client-side; the node's policy covers the case where it does not.

**The ticket keeps its own ledger.** `slot_started()`,
`slot_committed()`, `slot_failed()`, `slot_benign_releases()` and
`slot_live()` are the ticket's four columns. They are not the guard's
columns: the cold frame derives its depth from the guard's books, and a
ticket's traffic must never grow that depth. The occupancy stays shared
(one admission book, two primitives), so `in_flight()` stays exact for
both and the bulkhead cannot lie.

**`fail(kind)` names an existing kind.** The crate never invents a
category it cannot book: the application picks the closest existing kind
for its failure (`Timeout`, `ChannelDisconnected`), and the crate books
it. The kind is the caller's name for the failure.

**The async entry parks.** `AsyncGate::admit_slot_async()` (and
`node.admit_slot_async()`) is the same contract in an async handler, and
when the bulkhead is full it waits: the future parks its waker in the node
queue (0 % CPU) and is woken when a slot comes home.

The hand-off is a reservation -- the slot travels with the waiter -- so a
fresh arrival cannot barge in front of a queued ticket, and a cancelled
ticket gives the permit back, so the baton never stops. A full queue
refuses with `EnterError::QueueFull` (the ceiling is the node's
`queue_limit`; `0` disables the queue and the ticket refuses fast).

**The ticket carries no rollback.** The queue's hand-off is guard-shaped,
but a hand-off only moves a slot -- the four exits stay the ticket's.

**A cancel storm is a verdict, not a fault.** `AnomalyKind::CancelStorm`
fires when the benign share of the settled ticket exits crosses the flood
threshold, and the node-level triage card prints the ratio ("70 % of the
clients left before the answer"). The verdict is node-level: the cold
frame is a fixed wire contract and cannot carry the ticket's ledger.

**Runnable:** `examples/26_http_perimeter_ticket.rs` -- one node, six
moments: the commit, the client-side cancel, the declared benign drop, the
backend failure, the parked async ticket and the triage card's `tickets`
line.

---

## Layer 3: Runtime-Agnostic Async (Tokio, Axum, gRPC)

One parked waker per wait; any executor drives it, with no runtime dependency.

`snubber` is completely runtime-agnostic: it requires **zero external dependencies** and uses pure `core::task::Waker` parking. The async engine is `std`-gated (it owns OS threads and an admission queue), so it runs identically in Tokio, async-std, smol, or any other `std` executor; `core`-only firmware uses the pulse, ISR and drain layers instead.

### 1. Zero-Runtime Waker Queue (`enter_async` / `enter_async_auto`)
When `max_in_flight` is reached, `enter_async_auto` parks the caller's `core::task::Waker` at **0% CPU** without running background polling threads or spinning:

```rust
let guard = node.enter_async_auto(|| rollback_transaction()).await?;
do_async_io().await?;
guard.commit();
```

Reservation semantics: when a guard settles, the freed slot is handed to one
parked waiter as a reservation — it moves with the waiter, so the slot stays
counted and no concurrent admission can take it in the window between the
wake and the woken task's re-poll. The waiter redeems the slot on its next
poll; its admission check still runs from scratch (breaker, epoch, rate),
but the bulkhead is already satisfied.

The slot is also never released into the open: while a waiter is queued the
settle transfers the slot (the occupancy stays at the ceiling) instead of
freeing it, so a fresh arrival finds a full bulkhead and cannot take the
place of a task that has been waiting. The waiter count rides in the same
atomic word as the slot count, so the question "is somebody waiting?" and
the release are one atomic step — there is no window between them.

A waiter that is dropped before it polls (cancelled) or whose admission is
refused gives the slot back, and the node hands it to the next waiter: the
baton never stops, and a cancelled task never holds a slot hostage.

A settle that cannot free a slot wakes nobody. A wake without a slot would be
a hint, and a hinted waiter re-parks at the back of the queue — that
scrambles the very order the queue promises. The queue stays untouched until
a settle really frees a slot, so the order is absolute.

Consequences: the queue is fifo-fair (a fresh arrival cannot barge in front
of a task that has been waiting), and a queued task is never refused with
`Err(QueueFull)` after it was woken — that refusal now belongs to a task
that never queued, because the queue really is full. The queue also evicts
its oldest parked waiter (telemetry parity with the sync `EvictOldest` path)
so a queue never hides a wedged consumer.

### 2. Async Settle Across `.await` (`settle_async`)
`TrackedGuard` holds **no mutex across `.await` points**. The lock is taken only for the
admission/completion bookkeeping — the same short critical sections behind the measured
`node.enter_auto` / `commit` latencies (see [BENCHMARKS.md](../BENCHMARKS.md); the
settle is not benched in isolation):

```rust
// Runs the future across .await, commits if Ok, aborts and rolls back if Err:
let response = guard.settle_async(async {
    client.post_payment().await
}).await?;
```

**The guard rides the future.** `TrackedGuard` holds no mutex across
`.await`, but it does live in the caller's future state machine: a task
that keeps a guard across an `.await` carries the guard's 336 B with it,
so every concurrent async task pays that footprint (336 B is a little over
five 64-byte cache lines). The crate's own async entries (`scoped_async`,
`enter_async_auto`) keep the same guard alive across the work — that is
the price of a rollback that survives the await. When the transaction does
not need to survive the await, settle it before the await and keep the
guard out of the frame.

### 3. Pacing Without Freezing Worker Threads (`enter_paced_async`)
Never call blocking sleeps (`std::thread::sleep`) in async code. Inject your runtime's timer:

```rust
let guard = node.enter_paced_async(epoch, task, rollback, |wait_ms| {
    tokio::time::sleep(std::time::Duration::from_millis(wait_ms))
}).await?;
```

### 4. Cancellation-Resistant Stage Checkpoints (`checkpoint` / `state_snapshot`)
When `tokio::select!` drops a future mid-work, standard guards lose context. `snubber` preserves the exact milestone reached:

```rust
let mut guard = node.enter_auto(|| rollback_partial_state())?;

step_connect().await?;
guard.checkpoint(1, "connected");

step_send_headers().await?;
guard.checkpoint(2, "headers_sent");

step_read_body().await?; // If dropped here by select! or timeout:
guard.commit();
```

Upon cancellation:
* `FaultRecord` captures `stage: 2`, `stage_label: Some("headers_sent")`, `queue_wait_ms`, `elapsed_ms`.
* `guard.state_snapshot()` provides an atomic, lock-free copy of the running transaction's live telemetry.
* `guard.is_expired()` checks watchdog deadlines non-destructively.

### 5. Task Engine & Queue Bounds
When building high-throughput pipelines, configure bounded waiter buffers and lifetime leases:

```rust
let node = SnubberNode::builder("task_pipeline")
    .max_in_flight(16)                             // concurrent execution slots
    .queue_capacity(64)                            // bounded waker queue buffer
    .task_ttl(std::time::Duration::from_millis(50)) // tasks waiting longer than 50ms fail fast
    .shed_policy(OverflowPolicy::RejectNew)        // or OverflowPolicy::EvictOldest
    .payload_budget(1024 * 1024)                   // 1MB max payload cutoff
    .build();
```

* **`task_ttl`**: Tasks waiting longer than their lease fail fast with `Err(EnterError::QueueTtlExpired)`. The lease clock starts at the **first park** and is never re-stamped: a spurious re-poll, or a re-park after the node was still full, keeps the original stamp. TTL therefore bounds total queue residence, not the time since the last park. A settle does not *lose* the slot to a newer admission (the slot is reserved for the woken waiter), so a woken task is not re-parked by a scoop and does not burn its lease on re-parks. The expiry books a `FaultKind::Timeout` record (the `watchdog_timeouts_total` metric) and refuses the caller with `Err(EnterError::QueueTtlExpired)` — `Refusal::Ignore`, so the request is discarded, not retried. A refusal is not a settled failure: it never feeds the failure streak and never trips the breaker.
* **`queue_capacity` & `shed_policy`**: At capacity, `RejectNew` returns `Err(EnterError::QueueFull)`, while `EvictOldest` discards the oldest waiter. EvictOldest overbooking is capped at exactly one transient slot (`max + 1`): a caller arriving beyond it is refused with `BulkheadFull` like any other shed, and the +1 is an admission already counted in `total_started`, never a double booking. `queue_capacity(0)` Disables the queue: nobody may park, so a caller that finds the bulkhead full is refused immediately (`QueueFull`).
* **`queue_depth()` / `queue_capacity()`**: Live waiter-queue gauge (`waiters.len()`) and its ceiling. Synchronous nodes have no waiter queue; their pre-admission wait is reported by `TrackedGuard::queue_wait_ms()`.
* **Sync queue horizon (telemetry-only)**: the admission horizon is its own knob — `admission_horizon(n)` (`0` disables it; the default follows the queue capacity, so an unchanged builder behaves exactly as before). When live admissions (`queued` — an admissions counter, not a buffer) reach the horizon, the node records one `BufferOverflow` telemetry event (`buffer_overflow_total`) — the admission itself still proceeds and no policy action (`TripBreaker`, `RollbackAndAlert`, custom) runs on its behalf. The horizon is a backpressure gauge, not a refusal; only the async `RejectNew` queue-full refusal above is a genuine rejection and books `bulkhead_rejections`. The two ceilings are separate numbers on purpose: `queue_capacity` governs the async waiter queue, `admission_horizon` the sync gauge. One number, one law.
* **`payload_budget`**: Rejects oversized inputs before memory allocation (`Err(EnterError::PayloadBudgetExceeded)`).

### 6. Memory Limits (external sampler, zero measurement inside)
The crate never reads RSS itself — `no_std` firmware, `/proc`, Win32 and a
Tokio runtime disagree on how. Your sampler passes one reading per second:

```rust
use snubber::{MemoryVerdict, SnubberNode};

let node = SnubberNode::builder("worker")
    .max_in_flight(16)
    .memory_limits(64 * 1024, 96 * 1024) // soft 64 MiB, hard 96 MiB (KiB units)
    .build();

// Sampler thread, 1 Hz (read RSS however your platform does):
let verdict = node.note_memory_kb(rss_kb);
match verdict {
    MemoryVerdict::Ok => {}
    MemoryVerdict::Soft => { /* draining: finish in-flight, then restart */ }
    MemoryVerdict::Hard => { /* supervisor terminates without draining */ }
}
```

* **Soft (`used >= soft_kb`)**: new admissions fail fast with
  `Err(EnterError::MemoryPressure)`; in-flight guards keep running and settle
  normally (cooperative drain). A later sample below soft clears the flag.
* **Hard (`used >= hard_kb`)**: same refusal, plus the supervisor's
  `DeathCause::MemoryLimit` path may terminate the process immediately.
* **Refusal is lock-free**: admissions read one `AtomicBool` Before the node
  mutex, so a pressured node never contends with the sampler or a snapshotter.
  `retry_after_ms()` advises 1 s and `classify()` maps it to `Refusal::Backoff`.
* **No limits (`0`, the default)**: a single relaxed load per admission; the
  sampler still records `memory_used_kb` / `memory_peak_kb` for telemetry.
* **Counters**: `memory_rejections` is its own column (never a failure
  streak, never trips the breaker); `stats().memory_pressure` mirrors the flag.
* **`MemoryWatch` / `MemoryVerdict`** are `core`-only and `Copy` (32 B), so
  firmware can reuse the verdict math without the `std` node.
* **A leak is the derivative, not the level.** `MemoryWatch` answers "over
  budget yet"; a leak is a working set that never falls inside a full window.
  `MemoryTrend<N>` owns both halves — one ring, one
  structure, and a verdict that never hides one behind the other:

  ```rust
  use snubber::{LeakClassification, MemoryTrend};

  // 10 samples = five minutes of evidence at 30 s.
  let mut trend: MemoryTrend<10> = MemoryTrend::new(soft_kb, hard_kb, 120 * 1024, 30_000);
  let report = trend.sample(rss_kb);
  if report.level.is_pressured() {
      drain_and_restart();                       // over soft / hard
  }
  if let LeakClassification::Rising { rate_kb_sec, .. } = report.trend {
      log_leak(rate_kb_sec);                     // full, rising, over the trip mark
      refuse_new_starts();
  }
  ```

  `MemoryReport { level, trend }` is the whole answer: `level` is the
  `MemoryVerdict` (32 B integer math) and `trend` is the window shape
  (`Warming { samples }`, `Stable { growth_kb }`, `Rising { growth_kb,
  rate_kb_sec }`, `Sawtooth`, `Advisory { growth_kb, projected_growth_kb,
  samples, rate_kb_sec }`). Both are computed on every call, so a `Soft`
  level never masks a rising window. `report.is_pressured()` is the logical or of the two;
  `report.code()` is `"hard"` / `"soft"` / `"leaking"` / `"ok"` (the trend
  text is `trend.code()`: `"warming"` / `"stable"` / `"rising"` /
  `"sawtooth"` / `"advisory"`).
  `trend.verdict()` re-reads the same report without feeding the ring, and
  `trend.classification()` returns just the `trend` half.

  The window only decides when it is full and nothing fell inside it. An
  equal sample is NOT a fall — RSS moves in allocator steps — while a fall
  clears the window, because a healthy process is allowed to oscillate (a
  collection, a tray collapse, a pool draining). A caller whose counter is
  noisy arms a noise floor (`with_noise_kb`): a fall of at most that much
  keeps the window alive. `N` is policy, not the detector's; `N = 0` never
  reports. The trip mark is a growth (`trip_kb == 0` disables the verdict) and
  stays caller policy: the crate names the growth, your app names the
  threshold — as a growth (`MemoryTrend::new`) or as a rate
  (`MemoryTrend::with_rate_trip`, KiB per second over the window's own span).
  `Sawtooth` is the honest gap in that rule — a leak that climbs and drops
  never trips, and this variant makes it nameable instead of invisible.
  Rates divide by the span the caller owns: `growth * 1000 / ((N - 1) *
  interval_ms)`, `None` when `interval_ms == 0` or `N < 2`.

  A partial window can still name its slope: when it holds at least
  3 samples — at least half of `N` — never fell, and its growth projected
  linearly across a full window (`growth *
  (N - 1) / (samples - 1)`) would cross the trip mark, the shape is
  `Advisory`. It is an early signal for logs and dashboards, never a latch:
  one more sample can be the fall that ends the run, so `is_rising()` and
  `is_leaking()` stay `false` and `is_pressured()` unchanged. The advisory
  rate divides by the intervals actually held (`samples - 1`), not `N - 1`.
* **`HandleWatch<N>` is that rule for counts, not bytes.** A leaked `HANDLE`,
  file descriptor or socket is kernel state — a few bytes of a table, never a
  resident page — so RSS stays flat while the process inches toward its
  per-process limit. The detector is the same derivative, and the crate still
  makes no OS call: the caller passes a probe.

  ```rust
  use snubber::HandleWatch;

  let mut handles: HandleWatch<10> = HandleWatch::new(256, 30_000);
  // Winsock sockets, opened fds, whatever this platform can read.
  let mut probe = || kernel_handle_count();
  if let Some(shape) = handles.sample(&mut probe) {
      if shape.is_rising() {
          refuse_new_starts();
      }
  }
  ```

  `sample` returns `None` **and records nothing** when the probe returns
  `None`: a platform that cannot read a count at that moment must not look
  like a dip, because a `0` would clear the window and silently disarm the
  detector on exactly the host whose probe failed. `note(count)` is the same
  step for callers that already hold the number (a snapshot, a replay).
  `classification()` / `is_leaking()` / `growth_rate_per_sec()` mirror
  `MemoryTrend`, including the `Sawtooth` gap; `samples()` and `newest()` read
  the window's size and last count; `trip == 0` disables the verdict but
  keeps the window.
* **Snapshot v8** carries `memory_used_kb`, `memory_peak_kb`,
  `memory_soft_kb`, `memory_hard_kb`, `memory_rejections`, `memory_pressure`,
  `queue_depth`, `queue_capacity`, the flight tape (`len` + `next` + six
  `TapeEntry` cells in 146 B starting at `SNAPSHOT_TAPE_OFFSET` (330)) and
  the node name: 32 B at `SNAPSHOT_LABEL_OFFSET` (476) — length, a 23-byte
  prefix and the FNV-1a hash of the full name. Still 512 B (508/508 payload
  bytes used): the tape ends at 476 and the name fills 476..508 exactly,
  compile-asserted. The node leaves the ring empty — the app records into
  `snap.tape` before `encode()`, because only the app knows which events are
  worth the last six cells.
* **Anomalies**: `AnomalyKind::MemoryGrowth` fires on any pressured sample
  (ignores `min_sample`), `AnomalyKind::QueueSaturation` fires when
  `queue_depth / queue_capacity > bottleneck_pct`.
* **Checkpointing under pressure**: `soft` is a level, not a deadline —
  see §4.6c for the 64 B ticket layout, the fixed-buffer streaming recipe
  and the cgroup v2 page-cache trap before you serialize any state.

### 7. Bounded Reaper Channel (`AsyncLease` / `LeaseChannel`)
When guards drop during task completion or cancellation, cleanups can be dispatched to background reaper tasks through bounded channels without blocking the worker thread:
```rust
let (tx, rx) = LeaseChannel::pair(256);
// Non-blocking try_send; channel overflow is recorded as FaultKind::BufferOverflow
```

**The guard can drive the reaper itself.** Bind the mailbox to the node and
every non-commit settle of a typed guard fires one `LeaseEvent`: the stage
reached, the business key, and the fault kind the node booked. `commit()` is
silent -- a successful transaction needs no compensation.

```rust
let (tx, rx) = LeaseChannel::pair(256);
let node = SnubberNode::builder("orders").lease_sink(tx).build();

let mut guard = node.enter_auto(|| hold.release())?;   // emergency, sync, idempotent
guard.checkpoint(2, "gateway_charged");
guard.set_context(order_id);   // the business key, set after the admission
// ... step 3 fails -> guard.abort("db_error") ...
```

**The capacity contract: the mailbox must hold every death notice.**
A notice that does not fit is lost forever -- the compensation never runs,
the node books `uncompensated_deliveries()` and stays CRIT. So the capacity
is not a performance knob, it is a contract with the builder:

| overflow policy | required capacity |
|---|---|
| `OverflowPolicy::RejectNew` (the default) | `max_in_flight` |
| `OverflowPolicy::EvictOldest` | `max_in_flight + 1` |

`EvictOldest` lets one newcomer in over the ceiling (`max_in_flight + 1`),
so it needs one more slot. `SnubberNodeBuilder::build()` refuses a mailbox
that cannot hold that many notices, and the refusal names the numbers
(`capacity 64, already promised 0, required 16`), so the fix is one number.

The promises are counted: two nodes on one channel cannot overcommit it
(the second `build()` panics with `already promised`), and a promise goes
back when the node's ledger dies -- and the queued notices hold that ledger
(each carries the slot), so the promise outlives the node's handle: a
channel is free again only after the reaper has taken the old notices.

Why the contract holds for a node-bound sink: every queued delivery rides a
`SlotPermit`, so the pending notices never outnumber the occupied slots
(`pending <= in_flight <= required`). A mailbox sized to the requirement
cannot overflow, whatever the reaper does.

The one way to still overflow a node-bound mailbox is a slot-less event (a
standalone `AsyncLease`, or a bare `LeaseEvent` fired into the same
channel): it holds no slot, so nothing bounds it. Give it its own channel.

**One owner per failure.** The sync body is the emergency cleanup: it must
be idempotent and it must not need an `.await` (the crate's rollback
contract says so -- `send-money-twice` is not idempotent, so a refund does
not belong there). The business compensation is the reaper's job, it runs
once, and it is triggered by the event. Put the refund in both places and
you refund twice: that is the double-spend this binding removes.

The reaper sees `stage = 2` and `context = order_id` -- it knows which order
to compensate, and it needs no external map from task id to business object.

| Exit | `LeaseEvent.kind` | What the reaper does |
|---|---|---|
| `commit()` | (nothing flies) | nothing to compensate |
| `scoped_async` on `Err` | (nothing flies) | nothing to compensate -- the compensation ran in place |
| implicit drop (`return`, `?`, panic unwind) | `Some(ImplicitDrop)` | undo up to `stage` |
| `abort(reason)` | `None` -- no fault kind was booked (the abort was planned, not a crash) | undo up to `stage` -- the compensation is still owed |
| `check_timeout()` -> `Err` | `Some(Timeout)` | undo up to `stage` |

**`abort(reason)` is not a no-op.** "Planned" names the fault kind, not the
compensation: an `abort` books no fault kind (the node counts it in
`explicit_aborts`, so the snapshot's faults line stays clean), but the
transaction still needs undoing, so the notice flies and the reaper must
undo up to `stage`. Only `commit()` and `scoped_async` on `Err` leave the
reaper with nothing to do -- and there the compensation already ran.
`guard.abort()` and the `Err` of `scoped_async` are not the same thing: one
asks the reaper to compensate, the other compensated in place.

The rule behind the table: **the event flies when the compensation did not
happen in place.** A dead stack (a `select!` kill, a panic unwind) has no
`.await` left to run -- only a reaper can compensate it. A live stack that
returned `Err` has one, and uses it (see below).

The event carries one more fact: `compensation_interrupted`. It is `true`
only when the transaction died while its in-place compensation was in
flight -- a `select!` kill above the compensation, a timeout, or a panic
inside it. The interrupted attempt may have landed halfway (whatever it
applied stays applied), so the reaper is told "compensate again, and the
last attempt may have landed halfway" instead of a plain "compensate".
`SnubberNode::compensation_interruptions()` counts them, and the live
phase view shows the same number in `rollback_phase().interrupted`.

The stage lives in the guard, so the caller never mirrors it into a second
object. `checkpoint_ctx(stage, label, context)` sets stage, label and key in
one call.

A full mailbox is never a silent loss: the node books `BufferOverflow` for
it, so a missing compensation shows up in the node's telemetry -- and the
record names the transaction it lost (`FaultRecord.context`), so "order
4711 was not compensated" is an answer, not "something was lost". The
sender counts the losses too (`dropped_full()` / `dropped_gone()`).

`AsyncLease` is the standalone twin: no node, the same bounded mailbox, the
same `LeaseEvent`. Its `Drop` counts the overflow legs instead of discarding
them.

**Runnable:** `examples/22_lease_reaper.rs` runs the whole law on one
node: the happy path is silent, the honest `Err` compensates in place
(`scoped_async`), a dead stack flies one event to a reaper, the slot stays
held until the reaper acknowledges, and a delivery dropped without the
acknowledgement is booked as uncompensated.

**The receiving half is ours too.** `LeaseReceiver` is not a
`std::sync::mpsc::Receiver`: it carries `core::task::Waker`s, so a reaper
can wait for a death without a spin, without a sleep and without a foreign
runtime:

| Read | Cost | Use it |
|---|---|---|
| `try_recv()` | never blocks | a poll loop, a drain pass |
| `recv()` | blocks the calling thread | a plain thread |
| `recv_async().await` | parks the task, 0% CPU | an async reaper (Tokio, any) |

```rust
// The reaper: a plain `std` future, polled by Tokio -- no `spawn_blocking`,
// no `tokio::sync::mpsc`, no sleep, no spin.
let reaper = tokio::spawn(async move {
    while let Some(delivery) = rx.recv_async().await {
        let ev = delivery.event;                      // what and how far
        gateway.refund(ev.context, ev.stage).await;   // the slot is held here
        let _ = delivery.settle_compensated();        // "compensated": the slot comes home here
    }
});
```

A delivery dropped without the acknowledgement is booked as uncompensated:
the crate cannot prove that the compensation ran, so it says so instead of
assuming. The slot still comes home (the permit drops either way) -- but the
node's own columns and the node-level gate see a transaction nobody proved.

The future is cancel-safe: a wait dropped mid-flight (the timeout branch of
a `select!`) retires its waker, so a later event never wakes a dead task.
The channel ends when the last sender is gone -- the reaper loop finishes
on its own.

The mailbox is bounded: the ceiling is the queue length, an overflow is
counted (`dropped_full()` / `dropped_gone()`), and the node books
`BufferOverflow` for the events that could not land.

### 7a. The honest `Err` compensates in place (`scoped_async`)

There is exactly one failure mode where the stack is still alive: the work
returned `Err`. The task is running, the executor is right there, and
there is no reason to ship the compensation to another task -- it can be
awaited here, with the slot still held (backpressure) and no lock held.

```rust
let receipt = node
    .scoped_async(
        || async { gateway.refund(order_id).await },  // runs only on Err
        async { charge().await },                    // the work
    )
    .await?;
```

| Exit | What runs | Lease event |
|---|---|---|
| `Ok` | the guard commits | nothing flies |
| `Err` | the compensation, in place, before the error reaches you | nothing flies |
| the compensation also fails | -- | nothing flies, and the error carries both failures (`SnubberError::CompensationFailed`) |
| cancelled / panic unwind | the reaper compensates (the stack is dead) | `Some(ImplicitDrop)` |
| a planned abort (`guard.abort(reason)`) | the reaper compensates (nobody compensated in place) | `None` -- no fault kind, but the notice still flies |

The sync rollback body is disarmed on the `Err` path
(`TrackedGuard::settle_compensated`): the in-place compensation is the
rollback for that failure mode, and two owners would mean two refunds for
one dead transaction.

**Disarm after the compensation, never before.** `settle_compensated()`
means "the compensation already ran": it disarms the guard and stops the
lease event from flying. Disarm it before the compensation and a
cancellation in between loses the compensation with nobody to redo it --
the node books a clean planned abort (no fault kind) and the reaper hears
nothing, so the compensation is lost. The
crate's `scoped_async` keeps that order (the disarm happens after the
`await`); if you compensate by hand, keep it too.

A cancellation during the compensation does not lose it: the guard is
still armed, so its death fires the lease event -- and the event says
`compensation_interrupted`, because the interrupted attempt may have
landed halfway.

**The manual path: `TrackedGuard::compensate(fut)`.** When you own the
work yourself, the crate still owns the order. The method consumes the
guard, awaits your compensation in place and disarms the guard after it
-- so "disarm before the compensation" has no door:

```rust
let mut guard = node.enter_auto(|| emergency_cleanup())?;
guard.set_context(order_id);
if work_failed() {
    // The crate runs it and disarms after. The sync body is disarmed
    // (never run): this compensation is the rollback for this failure.
    guard.compensate(async { gateway.refund(order_id).await }).await?;
}
guard.commit();
```

Same law as `scoped_async`: the slot is held across the compensation,
the stall verdict is minted, and a cancellation under the compensation
reaches the reaper with `compensation_interrupted`. The compensation
must still be idempotent.

Two honest limits:

* the compensation must be idempotent -- a scope cancelled during the
  compensation leaves the reaper to compensate too;
* the deadline is cooperative, so it cannot be checked while the
  compensation is awaited: bound the compensation yourself (your own
  timeout). The armed `rollback_budget_ms` still names an overrun.

### 7b. The guard owns the transaction, not the resource (`AsyncResource`)

A cancelled scope drops its futures synchronously, on the spot: there is
no `.await` left to run there. A resource that needs an async teardown (a
TLS `close_notify`, a flushed outbox, a graceful protocol shutdown) would
therefore die mid-flight on the dead stack.

The law: **the guard bounds the life of a transaction (a slot, a stage, a
rollback). Your resources are your objects.** When the resource needs an
async teardown, hand it over:

```rust
let (rtx, mut rrx) = ResourceChannel::pair_bound::<TcpStream>(64, &node);
let reaper = tokio::spawn(async move {
    while let Some(mut hand) = rrx.recv_async().await {
        // The teardown runs in place -- and it may fail.
        let closed = hand.value_mut().shutdown().await.is_ok();
        if closed {
            // only on Ok: the node can now prove the teardown ended.
            let _ = hand.settle_teardown();
        }
        // On Err the handover dies without the acknowledgement: the node
        // books an unfinished teardown -- the resource may be half
        // closed, and the crate says so instead of assuming.
    }
});

// inside the transaction:
let armed = AsyncResource::new(stream, rtx.clone());
// ... the scope dies here -> the resource is moved to the reaper ...
// ... or, on success: let back = armed.into_inner();   // the caller keeps it
//                                (an Option<T>: the crate does not hand out
//                                 a value it cannot prove)
```

`AsyncResource` holds the resource in an `Option<T>` and moves it into a
bounded typed mailbox on `Drop`: the hand-off never blocks, a full mailbox
counts the loss (`dropped_full()`), and a resource that could not be
handed over dies here -- counted, not silent. The reaper waits on a
`core::task::Waker` and burns zero CPU while it waits.

The reaper does not get the bare resource: it gets a `ResourceHandover` --
the resource and the `TeardownToken` that reports the end of the teardown.
The token lives inside the handover, so it cannot die before the teardown
did: the reaper holds the handover across its `.await`, and the gauge
falls when the handover dies. A resource is still open until its teardown
ended, and a node that cannot see that lies in its shutdown barrier (see
7e).

**The acknowledgement.** `hand.settle_teardown()` is how the reaper says
"the teardown ran to the end". Without it the node books the teardown as
`unfinished_teardowns()` -- the same law as the lease side: a reaper that
died inside `stream.shutdown().await` and a reaper that forgot to
acknowledge look the same to the crate, and the resource may be half
closed. The crate does not assume the best.

**Runnable:** `examples/23_async_resource.rs` -- a node-bound resource
channel: the hand-off at the dead stack, the teardown in place, the
acknowledgement, and the two columns the node keeps (`pending_teardowns()`,
`unfinished_teardowns()`) plus the strict barrier `is_quiescent()`.

**The order inside `scoped_async`.** The hand-off happens at `Drop` --
that is, when the owning frame dies -- so inside an async scope it
happens when the work completes. On the honest-`Err` path the order is
therefore: the work returns `Err`, its frame dies, the resource goes to
the background reaper, and only then the in-place compensation runs. The
compensation and the background reaper must never own the same resource:
if the compensation has to close it, take it back on the error path
(`armed.into_inner()`) and close it there -- then it never reaches the
reaper. The crate cannot defer the hand-off for you: the frame's cleanup
is your own code.

A channel built with `ResourceChannel::pair_bound(cap, &node)` is visible
to that node: a hand-off the mailbox could not take is booked in the
node's faults (`BufferOverflow` or `ChannelDisconnected`) instead of
living only in the sender's counter, and the teardowns the node still
owes are counted in its own column (`pending_teardowns()`). A plain
`ResourceChannel::pair(cap)` stays invisible to every node -- that is the
opt-in.

Two channels, two kinds of truth: the lease events say which transaction
died (stage + business key), the resource mailbox carries the object to
close. Each has exactly one owner.

### 7c. The slot outlives the death (`LeaseDelivery`)

A guard settling is not the end of the transaction. When the node is bound
to a reaper mailbox, the compensation still has to run -- and until it does,
the transaction's effect is still live. Releasing the slot at the settle
would let the next arrival walk into the perimeter while the compensation
was still running: the bulkhead would stop bounding the live effect.

So the slot travels into the delivery:

```rust
let reaper = tokio::spawn(async move {
    while let Some(delivery) = rx.recv_async().await {
        let ev = delivery.event;                      // Copy: the notice
        gateway.refund(ev.context, ev.stage).await;   // the delivery is alive here
        let _ = delivery.settle_compensated();        // <- "compensated": the slot comes home here
    }
});
```

`LeaseDelivery` is the notice plus the slot:

| | |
|---|---|
| `delivery.event` | `LeaseEvent` -- `Copy`: the stage, the business key, the fault kind |
| `delivery.permit` | the admission slot, released when the delivery is dropped |

The permit is not `Clone` (a clone would release the slot twice) and it
has no TTL: its `Drop` releases the slot exactly once -- the reaper
finished the compensation, the reaper died mid-flight, or the mailbox was
too full to take the delivery. The slot can neither leak nor come back
early.

The mailbox is bounded, and a delivery the mailbox cannot take is lost: the
permit drops, the slot comes home, and the node books the outcome as
`uncompensated_deliveries()` -- forever, with no re-delivery. That is why
the builder refuses a mailbox that is too small (see 7: `cap >=
max_in_flight`, `+ 1` under `EvictOldest`): with the contract in place a
node-bound sink cannot overflow, and the "too full to take the delivery"
branch above is reachable only by a slot-less event on the same channel.

Two consequences worth knowing:

* **`in_flight() == 0` is a shutdown barrier.** It means "no live
  transaction and no pending compensation". An executor may stop the world
  only now -- not when the guards died, the slots stay held until the
  reaper finishes, so its tail cannot die with the process. With
  a node-bound resource channel, use `is_quiescent()`: it also waits for
  the teardowns (see 7e).
* **`settle_compensated()` is the acknowledgement.** A delivery that is
  dropped without it is booked as `uncompensated_deliveries()`: the crate
  cannot prove the compensation ran, so it says so instead of assuming.
  The slot comes home either way -- the acknowledgement is what makes the
  two outcomes distinguishable.
* **The reaper must not re-enter its own node.** The compensation would
  wait for a slot the reaper itself holds: the sync arm is refused
  (`BulkheadFull`), the async arm would park forever. Compensate against
  another node -- or against none.

The price is throughput: the reaper's speed is the bulkhead's speed. A
slow compensation holds its slot, and a slow reaper holds every slot it
owns. That is the point -- the alternative is a bulkhead that measures
nothing.

### 7d. One reaper, many resource types (the enum, zero allocations)

The lease channel is not generic: it carries `LeaseDelivery`, and the
delivery carries a `u64` business key -- never an object. So one node's
reaper already hears about every resource type the transaction touched.

The resource hand-off is the typed half: `ResourceChannel::pair::<T>`
makes a channel for one concrete type, and the reaper that closes it
knows that type. That is deliberate (no `Box<dyn Any>`, no type
erasure, no allocation), but it leaves one shape unsupported: a single
reaper that closes resources of many types at runtime.

You do not need type erasure for that -- you need an enum:

```rust
enum MyResource {
    Tcp(TcpStream),
    Outbox(Outbox),
}

let (rtx, mut rrx) = ResourceChannel::pair::<MyResource>(64);
let reaper = tokio::spawn(async move {
    while let Some(mut hand) = rrx.recv_async().await {
        let closed = match hand.value_mut() {
            MyResource::Tcp(s) => s.shutdown().await.is_ok(),
            MyResource::Outbox(o) => o.flush().await.is_ok(),
        };
        if closed {
            // only on Ok: the node can prove the teardown ended.
            let _ = hand.settle_teardown();
        }
        // On Err the handover dies without the acknowledgement: the node
        // books an unfinished teardown -- the resource may be half closed.
    }
});
```

One channel, one reaper, zero allocations: the enum is the type erasure,
and it is checked at compile time. The alternatives are worse:

| shape | what it costs |
|---|---|
| `Box<dyn Future<Output = ()> + Send>` per compensation | an allocation exactly when the service may be choking on memory, plus `'static` + `Send` (no `LocalSet`, no `Rc`) |
| `Arc<dyn Closer>` | the allocation moves to the resource's creation, and the close still needs a boxed future (MSRV 1.70 has no rpitit) |
| `Box<dyn Any>` | a box per resource plus a downcast |

A `!Send` resource is fine as long as the channel stays on its thread:
the payload makes the channel `!Send`, so it lives on the LocalSet that
owns it. Only a cross-thread reaper needs `Send` -- that is a property
of threads, not of the crate.

### 7e. What the node can see (the visibility law)

Two holes, both found by measurement, both closed:

**The lease side.** A delivery the reaper dropped without compensating
looked exactly like a compensated one: the permit died either way, the
slot came home either way. So the crate could not tell a reaper that did
its job from a reaper that gave up. Now the reaper says so
(`delivery.settle_compensated()`), and the node keeps two columns:

| | |
|---|---|
| `compensated_deliveries()` | the reaper acknowledged the compensation |
| `uncompensated_deliveries()` | nobody proved the compensation ran |

A delivery lost to a full mailbox lands in the second column: the
transaction died and nobody will ever compensate it. The backlog is
visible too: `LeaseSender::pending()` is the number of death notices
still queued -- a number that only grows is a stuck reaper (and the slots
those deliveries hold stay held, so the barrier never opens).

Both columns count DELIVERIES. A node with no reaper has none: it
compensates in place (the rollback body runs at the drop, or you
compensate by hand), the slot comes home at the settle, and neither
column moves. A node without a reaper cannot report an uncompensated
compensation, because there was never a delivery to acknowledge.

**The resource side.** The hand-off loss is counted in both places: the
sender's counter and the node's own column. A resource whose teardown is still
running is visible to the node too: `in_flight() == 0` is not enough, because
the neighbouring channel may still be closing sockets. A node-bound channel
closes both holes:

| | |
|---|---|
| `pending_teardowns()` | resources handed over whose teardown has not ended |
| `unfinished_teardowns()` | teardowns nobody proved finished (a dead reaper, or a lost hand-off) |
| `resource_handovers_lost()` | hand-offs the mailbox could not take |
| `is_quiescent()` | the strict barrier: no live transaction and no pending teardown |

The teardown's end is not a promise: it rides the handover
(`ResourceHandover` + `TeardownToken`), so it cannot be reported early
by accident.

These counters are the node's own columns: they are not in the `stats()`
snapshot (a fixed wire frame). Read them through the accessors -- and
read them through the gate, because a gate that cannot see them is a gate
that reads `OK` while the compensation is broken.

**What the node cannot see, the node says so.** The snapshot is a fixed
wire frame, so the cold scan (`find_anomalies_for_snapshot`) cannot carry
these columns: a node whose compensation broke reads clean there. The
node-level scan is the one that sees them:

| | |
|---|---|
| `find_anomalies_for_node(&node, &policy)` | the snapshot verdict plus the node's own columns |
| `assert_no_anomalies!(&node)` | the CI gate -- now the node-level scan |
| `write_triage_node(&mut out, &node)` | the triage card plus a `live` line, and `CRIT` when the protection broke |

**Runnable:** `examples/24_diagnostics_triage.rs` -- a planned abort whose
death notice nobody acknowledged: the faults line reads all zeros (no fault
kind), the live line reads `uncompensated=1`, and the card still says
`verdict=CRIT`.

Two new verdicts: `Uncompensated` (a delivery whose compensation nobody
proved) and `UnfinishedTeardown` (a teardown nobody proved finished).
Both ignore `min_sample` -- one broken compensation is a verdict, not a
statistic.

**Two ceilings, and they are not the same one.** The bulkhead bounds
Transactions: a slot is held until the compensation is done. A resource
whose teardown runs in the background reaper is a different clock -- the
slot came home with the compensation, and the teardown may still be
running, so the bulkhead does not cover it. The barrier that does is
`is_quiescent()` (no live transaction and no pending teardown). If the
resource must be covered by the bulkhead too, close it inside the
compensation (take it back on the error path) -- then the slot is still
held while it closes.

**When the backlog grows.** A `pending()` that only grows is a stuck
reaper -- and the slots those deliveries hold stay held, so the barrier
never opens. Two moves, both cheap:

* run K reapers on K cloned receivers: the receiver is `Clone`, and one
  event goes to exactly one waiter (the mailbox hands it to a single
  poller), so the reapers really do work in parallel;
* keep one spare clone of the receiver. A reaper that dies does not drop
  the queued deliveries -- the queue lives in the shared mailbox, and the
  channel closes only when the last sender is gone (the node holds one).
  The spare clone simply takes over the queue.

(That is the opposite of the intuition: a dead reaper does not release
the slots, it leaves them held. The stuck state is visible now -- that is
what `pending()` is for.)

**The cascade: a slow reaper is a refusal point.** The bulkhead bounds the
Live effect, and a pending compensation is a live effect -- its slot stays
held until the reaper acknowledges it. So a reaper that is slower than the
traffic (a compensation gateway that stalls) does not only delay the
compensation: it fills the bulkhead with dead transactions, and every
newcomer is refused with `BulkheadFull`. The node admits `max_in_flight`
concurrent transactions, so a reaper that cannot keep up turns that many
slots into a queue.

The refusal is prompt -- the caller is shed, not parked -- and counted
(`bulkhead_rejections`); the backlog is visible (`pending()` on the sender,
`in_flight()` on the node). This is the honest price of the slot law: the
slot travels with the transaction because the effect is still live. The
alternative is worse -- releasing the slot at the settle would let the
bulkhead admit more work than the compensation can undo, and the pending
effects would pile up unbounded.

**The price of `wake_all`.** The mailbox wakes all the waiters that were
parked when the event arrived -- that is exactly what makes a lost wakeup
impossible, no waiter can be asleep while an event waits -- and the price
is a thundering herd: with K cloned reapers one event wakes K wakers, one
wins it and the others go back to sleep. The arrival retires the waiters
it woke (the send drains the waiter list), so a woken waiter that has not
re-parked is not woken again -- it is already awake, which is the other
half of the no-lost-wakeup guarantee. For a handful of reapers that is
cheap. Do not scale one mailbox to dozens of threads: the wake storm, not
the queue, is the limit.

**One machine, two payloads.** The resource channel is the same mailbox
(`one generic implementation, two payload types`), so it obeys the same
waker law: one resource goes to exactly one waiter, a cancelled wait
neither strands the resource nor steals it from the waiter that is
left, and the wake-all price above is the same. The resource side has
its own cancel-safety tests (`tests/resource_reaper.rs`).

### 8. Zero-Sleep HTTP/gRPC Checkpoint (`AsyncGate`)
For web frameworks (Axum, Actix, Tonic) where sleeping in request handlers is forbidden:
```rust
use snubber::{classify, retry_after_ms, AsyncGate, Refusal};

let gate = AsyncGate::new(node)?;
match gate.admit_auto(|| rollback()) {
    Ok(guard) => { /* process the request */ guard.commit(); }
    Err(err) => match classify(&err) {
        Refusal::Backoff => {
            // Capacity is full: sleep retry_after_ms(&err) in your runtime,
            // then answer HTTP 429 with a Retry-After header.
        }
        Refusal::FailFast => {
            // The breaker is open: answer HTTP 503, or serve the fallback.
        }
        Refusal::BadRequest => {
            // The invariant rejected the input: answer HTTP 400.
        }
        Refusal::Ignore => {
            // A stale epoch: answer HTTP 200 and drop the request. Only a
            // caller's epoch can land here -- `admit_auto` mints its own
            // ticket, and a minted ticket is never stale.
        }
        // `Refusal` is `#[non_exhaustive]`: a new verdict gets the
        // conservative answer, never a panic.
        _ => { /* HTTP 503 */ }
    },
}
```

### 9. Host runtimes: Tokio, Rayon, and the lock you already hold

`snubber` adds no dependency and replaces no runtime: it bounds the entry
points and gives every unwinding path one deterministic exit, while the
runtime underneath keeps doing its own job.

**Tokio.** A cancelled future is dropped, and the admitted `TrackedGuard`
runs its rollback from `Drop` exactly as it does on `Err` or `panic!`. The
ledger books that drop as `FaultKind::ImplicitDrop` (`Error`, catastrophic
for the triage verdict): cancellation is not reclassified as a clean abort.
When a timeout is normal control flow, decide it inside the guarded future
and return `Err`; when it still unwinds, `checkpoint` names the last
completed stage on the fault record and `state_snapshot` gives the live
view. The rollback body runs on the executor thread: keep it short, and
when it can block, arm `rollback_budget_ms` and poll
`snubber::watchdog::poll_rollback_node` from a supervisor tick.

**Rayon.** Wrap one batch in one `scoped`: the rollback runs after Rayon
has joined the workers, so it never races in-flight items, and a panic
continues to the caller of the parallel operation after the rollback. The
closure cannot undo memory — only the compensating action you pass in
makes the batch transactional.

**The lock you already hold.** `SafeLockExt::safe_lock` is the same lock
with a counted poison recovery; it does not replace `Mutex`. That tick is
best-effort (skipped when the ledger is held), and the recovered value may
be inconsistent — revalidate it at the boundary instead of trusting it.

---

## Layer 2 Subsystem: Bi-directional Task Steering (`TaskConduit` & `TaskHandle`)

Traditional functions run blindly once invoked. **Bi-directional Task Steering** (`TaskConduit` and `TaskHandle`) provides zero-dependency, two-way intercom between the invoker and the worker:

```rust
use snubber::{Directive, TaskConduit};

let (conduit, handle) = TaskConduit::pair(42);

// In worker task:
while work_remains() {
    // Check for steering directives (Proceed/Pause/Cancel/SkipStage).
    // check_directive() returns a plain Directive (never an Option).
    match conduit.check_directive() {
        Directive::Pause => {
            conduit.wait_for_resume_async().await; // 0% CPU async parking via Waker
        }
        Directive::Cancel(reason) => return Err(reason),
        Directive::SkipStage => continue,
        Directive::Proceed => {}
    }
    conduit.update_state(|s| s.stage += 1);
    conduit.publish_draft(intermediate_result); // Shared operating table
}

// In controller task / UI:
let live_state = handle.inspect(); // Lock-free live telemetry inspection
handle.send_directive(Directive::Pause);
let draft = handle.take_draft(); // Take intermediate progress without canceling
handle.resume(); // Proceed == resume (there is no Directive::Resume)
```

---

## Layer 4: Process Supervisor & Crash Recovery (Surviving `kill -9`)

The supervisor owns the child process; the drain classifies its wire frames.

**A dead child is a normal event, not a crash.** The supervisor writes the 68 B handoff digest into the child's pipe; the child may already be gone, and then the write fails with a broken pipe. The crate absorbs that error on purpose (the replacement that never read its digest is a replacement that died — the supervisor reports a death, not a crash). Do not "fix" it with `expect()`: a parent that panics over a child that died on purpose loses the very rescue it was there for. **Runnable:** `tests/misuse_dead_child.rs`.

### Threat model (read this before you trust the wire)

The crate has two jobs and they are not the same job: **fault tolerance**
(the worker crashed, the machine lost power — nobody is attacking) and
**Security** (somebody is writing into your channel). Only Layer 4 ever
crosses into the second, and the boundary is worth stating out loud.

**Who the adversary is.** The adversary is a writer into the channel: a
third process, a plugin, a log line that carried the magic, a file
somebody else can write. It is not the producer — a producer that holds
the key can sign anything, and a compromised producer is already inside.

**Two threat models, two answers.**

| | (A) the worker is your trusted code | (B) the child itself is compromised |
|---|---|---|
| what happens | it crashes, hangs, is `kill -9`ed, OOMs; it processes hostile input | rce in a parser, a malicious plugin, an ffi bug |
| what it needs | fault tolerance: the rescue must work | the parent must not execute what it was not told to execute |
| what the crate gives | CRC seals, the armed-token table, the private channel, the rescue | the namespace check, the opcode allowlist, and an opaque digest |

Under (A) you need no cryptography on the hot path: a CRC32 seal catches
the flipped bit, the torn pipe and the bad disk. Under (B) no CRC and no
separate pipe help — the child is inside the boundary already, and only
the parent's rules can help.

**What each mechanism actually buys — and what it does not.**

| Mechanism | Catches | Does not catch |
|---|---|---|
| CRC32 seal (`StateDigest`, `Snapshot`, the token frame) | a flipped bit, a torn pipe, a bad disk, a stale frame | a writer with access: the checksum is public, so anyone recomputes it |
| keyed tag (the authenticated wire) | a forged frame: nobody signs without the key | a compromised producer (it knows the key); a key stored next to the data it protects; a replay — the tag carries no nonce and no sequence, so a captured frame verifies again when it is re-sent. The wire cannot prevent it (freshness is the app's channel discipline: private pipe, monotonic task ids per lineage); the crate can state it — see the next paragraph |
| private channel (stdout = frames, stderr = logs) | an injection through your own logs | a reader of the pipe; a compromised child (it owns the write end) |
| lane namespace (a token names its lane) | a child that rolls back another lineage's hardware | a child that names its own lane with a foreign opcode |
| lane opcode allowlist | a child that arms an opcode the lane was never authorized to run | a child that arms an authorized opcode on its own resource |

**A replay is now visible, and the app decides what it means.** The keyed wire cannot prevent a replay (the tag carries no nonce and no sequence — a field the 44/48 B frame does not have), but the crate can state the fact. Every drain remembers the last `SETTLED_RING_MAX` (64) task ids it settled — and only a commit that really settled an arm counts (a commit for an unknown task does not poison the ring). An arm that names one of those ids is a RE-arm of a settled id: it is counted (`replayed_arms()`), kept for forensics (`take_replayed_tokens()`) and marked on the rescued token (`RescuedToken::replayed`).

**The window is the scope of the detector.** It sees the last 64 settlements of this lineage -- and nothing older. A captured frame replayed after 65 newer transactions names an id that has fallen out of the window: the crate does not see it, does not count it, does not mark it -- the arm is armed normally, and `ReplayPolicy::Refuse` cannot refuse what it cannot see. So the ring is a neighbourhood detector (an immediate repeat inside the last 64 commits), not a lineage-lifetime guarantee: the long tail belongs to the app's own id discipline (monotonic task ids per lineage).

**The window is a time window in disguise.** 64 settlements is 64/R seconds of
history, where R is the settlement rate of this drain: 64 ms at 1000 tx/s,
640 ms at 100 tx/s, 6.4 s at 10 tx/s. The same 64 slots cover a minute of a
quiet line and a blink of a hot one -- so the detector's reach depends on the
load, and no rate the crate knows makes it a barrier. On a hot lineage, treat
the detector as what it is: a fast duplicate check, not a security control.

**Runnable:** `examples/25_replay_fact.rs` -- the captured frame, the fact, the mark and both policies.

The crate does not call it an attack: an app that reuses task ids (a fixed id in a loop) sees a legitimate re-arm flagged instead, so the strict reaction is opt-in. `ReplayPolicy::Refuse` schedules no rescue for a re-arm (it asserts that your task ids are not reused inside that window — the window, not the lineage, is the scope); the default is `ReplayPolicy::Arm` — the arm is armed anyway, marked, so no rescue is ever lost (a lost rescue is worse than a duplicate compensation: the compensation is idempotent by contract).

**The parent's duties under (B).** The crate executes nothing on the
child's behalf — it hands tokens back and the app's rollback body runs.
Three rules make that safe, and all three are yours to enforce:

1. **only the lane's own tokens are executed** — the namespace check
   (`PoolLane` refuses a token naming another lane);
2. **only the lane's authorized opcodes are executed** — declare the
   lane's vocabulary with `PoolLane::allow_rollback_opcodes`; an opcode
   outside it is refused, counted and kept;
3. **the digest is opaque** — the crate never interprets its fields, never
   reads a generation out of it (the generation is the supervisor's own
   clock) and never writes a file from it. Your app owns that layout, so
   your app bound-checks it: read it with `StateDigest::get_u32` /
   `get_u64` / `get_bytes`, which return `None` for a field that does
   not fit instead of a wrapped value.

When a process is vaporized instantly (`kill -9`, `Stop-Process -Force`, `std::process::abort()`, SIGKILL, or hung Win32 drivers), **no destructors (`Drop`) execute in that process**. Rescue must come from an out-of-process supervisor.

`snubber` provides a turnkey process supervisor with 44-byte framed pipe intercom:

1. **Generation Clock (`GenerationClock`):** The supervisor starts workers with `gen=N`. If the worker dies, the supervisor increments to `gen=N+1`. Any delayed zombie packets from the dead worker are cut off at the gate.
2. **Framed Pipe Intercom (`ProcessToken`):** The worker emits framed 44-byte packets (`b"SNUB"` sync magic + a 40-byte body: `u64` task, `u32` opcode, 28-byte payload). The last four payload bytes carry a **frame seal** — a CRC32 over the rest of the body — so only a sealed frame is a token: text that happens to carry the magic is dropped, never armed.
3. **PipeDrain:** The supervisor drains the stream continuously in a background reader with sliding-window sync, filtering out arbitrary `println!` noise. A frame that fails the seal is dropped and counted (`seal_failures()`); a legacy frame from an older child is accepted and counted (`legacy_frames()`). The same parser is reachable without a reader thread — `drain_sync` (blocking `Read`) and `feed` + `finish` (caller-pushed chunks) — and the liveness clock is injectable (`ClockFn`).
4. **Emergency Rescue on EOF:** If the worker is killed mid-transaction while holding an armed token, the pipe closes (`EOF`), and the supervisor immediately executes the registered emergency hardware release outside the dead process. A commit (`OP_COMMIT`) settles only the arm whose `task` it names, so a commit belonging to another transaction cannot erase a pending rescue. The drain keeps a table of armed tokens (ceiling `snubber::ARMED_SLOTS_MAX`), so two transactions armed on one pipe at the same time are both rescued: `take_armed_all()` hands back every open transaction, oldest first. The ceiling is a bound with a consequence: the 65th concurrent un-settled transaction on ONE pipe is REFUSED — it is counted (`arm_overflow()`) and it LOSES its rescue, so a worker's concurrency on one pipe must stay below the ceiling. The rescue now carries what the drain knows: it hands back a `RescuedToken` — the token plus `replayed`, the mark that says the frame re-armed an already settled task id (see the threat model above). The app decides what that means for it: skip the compensation, or run it (it is idempotent by contract).
5. **Authorization:** a rescued token is executed by the lane it names. A child that emits a token for another lineage's resource is refused, counted (`foreign_tokens()`) and kept (`take_refused_tokens()`) — never executed by a supervisor that does not own the hardware. With a shared or writable channel, the frames themselves can be signed: the authenticated wire carries a keyed tag (`SNUK`, 48 B) instead of the public CRC. See 4.4 below. The namespace says whose hardware; the opcode says what the parent would do with it, and only the pool layer can police that (`PoolLane::allow_rollback_opcodes`). The single-lineage path (`run_supervised_guard_with_grace(..., on_dead_token)`) has no lanes — there the callback itself must check that the opcode is one the app allows, because a token inside the app's own namespace can still name an action it must not run.

### Single-Line Supervised Wire-Up:
```rust
// Your app owns the opcode vocabulary (u32); the crate never guesses it.
const OP_HARDWARE_RELEASE: u32 = 1;

// Worker side: one line links token arming, stdout pipe emit, and rollback
let guard = node.arm_supervised_probe(
    ProcessToken::simple(0, OP_HARDWARE_RELEASE, tag),
    move || { hardware::release_relay(relay_id); }
)?;
```

### Transport and clock injection (`feed`, `write_to`, `ClockFn`)
The wire format is transport-agnostic; only the default helpers assume stdout
and an OS reader thread. Three drivers share one incremental scanner:

| Driver | Signature | Use |
|---|---|---|
| `PipeDrain::spawn` | `spawn<R: Read + Send + 'static>(reader)` | Child stdout / OS pipe, own thread |
| `PipeDrain::drain_sync` | `drain_sync<R: Read>(reader)` | In-memory buffers, fuzz sweeps, tests |
| `PipeDrain::feed` | `feed(&self, bytes: &[u8]) -> usize` | UART/DMA chunks, async runtimes, manual pumps |

`feed` accepts any chunking — a byte at a time, several frames per chunk, a
garbage prefix, a torn tail — and returns the number of complete frames
delivered by that call. Call `finish()` when the stream ends: the drain reaches
`EOF`, classifies the rescue and accepts no further bytes.

```rust
use snubber::PipeDrain;

fn app_tick_ms() -> u64 { 0 } // app-owned monotonic ms (firmware SysTick), never SystemTime
let uart_chunk: [u8; 44] = [0; 44]; // chunk pushed by the UART/DMA task

let drain = PipeDrain::manual_with_clock(app_tick_ms); // ClockFn = fn() -> u64, not a number
let frames = drain.feed(&uart_chunk);                  // 0..=N complete frames
let idle = drain.idle_ms();                            // measured on app_tick_ms
drain.finish();                                        // EOF, idempotent
```

The injected `ClockFn` (`fn() -> u64`) stamps every parsed frame and answers
`idle_ms` / `expired`. The default is the process monotonic clock; a fake
counter makes lease tests deterministic and a firmware `SysTick` read removes
the hidden `Instant`.

On the worker side, `ProcessToken::write_to(&mut sink)` and
`StateDigest::write_to(&mut sink)` (both `std`-gated) write the 44-byte
frames to any `std::io::Write` (socket, UART bridge, buffer).
`emit_if_supervised` is only a stdout wrapper over `write_to` plus the
`SNUBBER_SUPERVISED` check. On bare metal there is no `Write`: use
`to_bytes() -> [u8; 44]` and feed your own register/DMA/transport.

### 4.4 The authenticated wire (keyed frames)

The frame seal is a CRC32. It detects accidents — a bit flip, a text line
that happens to carry the magic. It does not authenticate the producer:
CRC32 is public, so anyone who can write into the token pipe recomputes
it and forges a frame that verifies. When the channel is shared (a log
stream, a file another process can write, a third party with access to
the pipe), the seal is a checksum, not a promise.

The crate therefore has a second wire with a keyed tag:

| Wire | Magic | Frame | Who may write a frame that verifies |
|---|---|---|---|
| sealed | `SNUB` | 44 B (4 B magic + 36 B body + a 4 B CRC32 seal) | anyone who can write into the pipe |
| authenticated | `SNUK` | 48 B (4 B magic + 36 B body + an 8 B keyed tag) | only a holder of the key |

The 36 B body is the same on both wires: `u64` task + `u32` opcode + 24 B
of app data. The sealed wire adds a 4 B CRC32 in the payload tail, the
authenticated wire an 8 B keyed tag — the bytes add up: 4 + 36 + 4 = 44
and 4 + 36 + 8 = 48. (`TOKEN_BODY_AUTH_LEN` is 44 because it counts the
bytes that follow the magic: 36 B of body + the 8 B tag.)

Whatever the wire, a decoded token carries the same 28 B payload: 24 B of
app data plus the 4 B frame seal in the tail. The authenticated wire has
no seal field — it has a keyed tag — so the decoder computes the same
CRC32 over the same body bytes. The tail is therefore never app data and
never a zero-filled hole a reader could mistake for data, and the same
transaction decodes identically on both wires: `payload[..TOKEN_DATA_LEN]` is the
only app data on either.

`snubber::auth` holds the primitive: `AuthKey` (128 bits) and SipHash-2-4 under it
(`sip_hash_2_4`, `SipHasher` for a streamed payload, `ct_eq` for the
constant-time comparison). The crate never mints a key: std has no CSPRNG
and a homebrew PRNG is not a key. The app mints one with the OS
(getrandom, BCryptGenRandom, /dev/urandom) and hands the same 16 bytes to
both ends. `AuthKey::from_hex` / `write_hex` carry it as 32 hex digits — the
provisioning path (an env var, a mode-0600 file, the OS key store). The
key's `Debug` prints a fingerprint, never the bytes, and the hasher's
`Debug` prints no state at all -- its state words are the key XORed with
a constant.

Two properties a key needs and the crate owes it: `AuthKey` does NOT
implement `Hash` (a map keyed by a secret hands the raw bytes to the
map's hasher -- use `fingerprint()` as the map key) and its `PartialEq`
is CONSTANT TIME, like the tag comparison. The tag itself is SipHash-2-4
as the spec defines it: the length the finalization mixes in is the
message length modulo 256.

Worker side (sign) and supervisor side (verify):

```rust
use snubber::{AuthKey, PipeDrain, ProcessToken};

// The app minted this with the OS CSPRNG; both ends read the same 32 hex
// digits from the provisioning path.
let key = AuthKey::from_hex(&std::env::var("SNUBBER_KEY")?).expect("32 hex digits");

// Worker: sign the frame instead of writing the plain one.
ProcessToken::simple(task_id, OP_HARDWARE_RELEASE, tag)
    .write_to_authenticated(&mut stdout, &key)?;

// Supervisor: demand the signed wire.
let drain = PipeDrain::spawn_with_key(child.stdout.take().unwrap(), key);
```

The two ends must agree on the wire, and the counters say so when they do
not:

| Counter | Meaning |
|---|---|
| `seal_failures()` | a frame arrived whose tag did not verify (a forgery or a corruption) |
| `auth_failures()` | a frame arrived on the wrong wire (a plain frame on a keyed drain, or an authenticated frame on a keyless one) |

A keyed drain refuses a plain CRC frame on purpose: its checksum is
public, so accepting it would hand the attacker back the exact hole the
key closed.

**Files on disk are the same problem.** A state file (`app.snub`, an
`SNBK` snapshot, any app-side checkpoint) that only carries a CRC
can be edited by anyone who can write the file — the CRC is public. MAC it
with the same primitive and keep the key outside the file:

```rust
use snubber::AuthKey;

// Read the file, tag it, compare in constant time — the key never sits
// in the file it protects.
let key = load_key_from_the_os();          // not from the state file
let mut hasher = key.hasher();             // a streamed file, no big buffer
hasher.update(&file_bytes);
let mut want = [0u8; 8];
want.copy_from_slice(&stored_tag);
if !key.verify(&file_bytes, &want) {
    return Err("the state file was edited");
}
```

**What a key does not buy.** It does not help against a compromised
producer: that producer knows the key and signs its own frames. It does
not help if the attacker can read the key. It does not replace transport
separation — a private channel is still the cleanest answer, and the
authenticated wire is what you use when the channel cannot be private.
Give the child its own pipe (its stdout carries the protocol, its logs go
to stderr) when you can; sign the frames when you cannot.

### 4.4b A private protocol channel (stdout = frames, stderr = logs)

The trust boundary of the wire is the channel. If the protocol shares a
pipe with log output, then a log line is a frame attempt and a third
party with access to the pipe is a frame author. The crate cannot create
OS pipes for the app (`#![forbid(unsafe_code)]`, zero-dep: passing a handle is
unsafe and platform-specific), so it gives the app the instruments and
the app owns the wiring.

**The rule, three lines:**

1. the child's stdout carries frames and nothing else;
2. the child's logs go to stderr (`eprintln!`);
3. the key travels in the environment, never in argv — argv is visible to
   every process on the machine.

**The instruments:**

| Instrument | What it does |
|---|---|
| `snubber::spawn_protocol_child(cmd, key)` | spawns the child with stdout piped and returns `(Child, PipeDrain)`; with a key the drain demands the authenticated wire |
| `snubber::ProtocolWriter` | the protocol sink: one wire per sink, so a plain frame can never land in a keyed channel — `write_token`, `write_digest`, `flush` |
| `ProtocolWriter::stdout()` / `stdout_with_key(key)` | the sink of a supervised child |
| `snubber::AuthKey::from_env(name)` | the child reads the key from the environment; `None` for a missing or malformed value |
| `snubber::AuthKey::hex()` | the parent writes the key into the environment (32 hex digits) |
| `snubber::PipeDrain::spawn_with_key(reader, key)` | the reader side, when the app spawns the child itself |

**Parent side:**

```rust
use snubber::{spawn_protocol_child, AuthKey};

// The key comes from the app's own store (the OS CSPRNG minted it).
let key = AuthKey::from_env("SNUBBER_KEY").ok_or("no key")?;
let mut cmd = std::process::Command::new(exe);
// The key rides in the env — never in argv.
cmd.env("SNUBBER_KEY", std::str::from_utf8(&key.hex())?);

// one call: stdout becomes the protocol pipe, the drain reads it.
let (mut child, drain) = spawn_protocol_child(&mut cmd, Some(key))?;
// drain.counters().arms, drain.expired(lease_ms), drain.take_armed_all() ...
```

**Child side:**

```rust
use snubber::{AuthKey, ProcessToken, ProtocolWriter};

let key = AuthKey::from_env("SNUBBER_KEY").ok_or("no key")?;
eprintln!("[worker] a log line — this belongs on stderr");   // logs -> stderr
let mut protocol = ProtocolWriter::stdout_with_key(key);      // frames -> stdout
protocol.write_token(ProcessToken::simple(task_id, opcode, tag))?;
protocol.flush()?;
```

**The key does not leave the child.** `AuthKey::from_env` reads the
variable; the variable itself stays in the child's environment — and every
process the child spawns inherits it. A worker that launches an external
tool (a script, `ffmpeg`, an OS utility) hands that tool the key unless it
says otherwise:

```rust
// The child must not leak the key into a third-party process.
cmd.env_remove("SNUBBER_KEY");   // or .env_clear() for a clean environment
```

`env_remove` on the child's own `Command` is the clean way: it changes
what the child sees, not the process-wide environment (mutating
`std::env` is `unsafe` in Rust 2024 and racy in a threaded worker).

**What the crate guarantees:** its own output never touches stdout. The
supervisor's lifecycle lines (`[SUPERVISOR:…]`) go to stderr, and the
fault console already did. A crate that printed its own diagnostics into
the middle of a frame stream would be the very hole the wire closes —
the oracle `tests/protocol_channel.rs::the_crate_never_writes_to_stdout`
scans `src/` and fails the suite on the first bare `println!`.

**What it does not buy:** separation stops injection; the keyed tag stops
Forgery. The channel is private only as far as the OS allows — a
compromised child owns the write end, and a third party with access to
the pipe can still write garbage into it (the scanner drops and counts
that). Do both: a private channel and a keyed frame.

**Runnable:** `examples/21_private_protocol_channel.rs` — the parent
spawns the child on a private channel, the child writes a log line and
one signed frame, the parent proves the frame arrived, kills the child
and takes the rescue:

```powershell
cargo run --example 21_private_protocol_channel
# [protocol] frames=1 arms=1 rescue=1 task=Some(7) seal_failures=0 auth_failures=0
```

### Out-of-Process Hard Termination Harness (10,000 OS Kills):
The architecture has been verified against **10,000 real Windows `TerminateProcess` executions** without a single pipe deadlock or lost token. Every reap is classified: **true ambush** (an armed token was still pending at death), **clean escape** (at least one commit was observed) or **stillborn** (no commit and no armed token, typically a kill during process startup). The three counters sum to `reaped` on every run.

`--armed-hold` makes the worker arm once and park; the supervisor publishes the worker pid only after the first arm frame is parsed. A rescue gate of `-MinAmbushPct 70` therefore proves that armed workers were terminated, not startup processes.

For capacity, scale by lineage rather than by threads: `scripts/stress_multi_lineage.ps1` runs N supervisors, each with its own pid file, pipe and killer. The gates on every storm run: per-lane private-memory growth, handle growth, `final_generation == kills + 1`, the per-lane and aggregate bucket conservation (`ambush + escape + stillborn == reaped`), the ambush-rate floor, and a per-lane `armed_hold matches flag` gate that compares what the worker stamped into its own report with the flag the harness was given — a storm that never armed cannot pass.

`scripts/stress_multi_lineage.py` is the Linux/macOS equivalent (Python 3 standard library only). It sends `SIGKILL` instead of `TerminateProcess` and verifies `(starttime, image basename)` before every kill: `/proc/<pid>/stat` field 22 plus `/proc/<pid>/exe` on Linux, `ps -o lstart=,comm=` on macOS. A recycled pid, a stale pid file or a foreign image therefore cannot redirect a kill, supervisors are excluded from the target set, and failed identity reads are never cached. Per-lane RSS growth is gated on both platforms; handle growth is sampled from `/proc/<pid>/fd` on Linux and from `lsof -nP -p <pid> -F f` on macOS, so the handle gate applies on both runners. `.github/workflows/stress.yml` runs three shapes — 4 x 250 armed-hold (70% ambush gate), 8 x 125 saturation and 4 x 500 free-running — on `ubuntu-latest` for every non-doc push and pull request, and on `macos-latest` (alongside `single-process-harness` and `multi-lineage-windows`) on schedule and manual dispatch, each preceded by the Python compile and unbound-name gates.

Measured storm figures live in [BENCHMARKS.md](../BENCHMARKS.md#multi-lineage-termination-storm-out-of-process-rescue): the repository rows are quoted from the storm runs of the commands above — the raw reports are not published, the evidence folder is local to the repository owner — and the CI rows from one named workflow run, because a runner's report is not a repository artifact.

```powershell
# 10,000-kill Rust integration target:
cargo test --test supervisor_termination -- --ignored --nocapture

# Single-lineage release gate (raw Win32 killer, armed-hold rescue proof):
powershell -ExecutionPolicy Bypass -File scripts/stress_harness.ps1 -Kills 1000 -Launch -RawKill -Aggressive -ArmedHold

# 4 independent lineages under a parallel death storm:
powershell -ExecutionPolicy Bypass -File scripts/stress_multi_lineage.ps1 -Lines 4 -KillsPerLine 2500 -Aggressive -ArmedHold
```

```bash
# Same storm on Linux / macOS (SIGKILL path):
python3 scripts/stress_multi_lineage.py --lines 4 --kills-per-line 2500 --aggressive --armed-hold
```



### 4.5 Declarative restart (Phase 2: Declarative process restart tracking)
The supervisor does not guess — it counts. Declare the policy once,
the caller loop owns spawn/sleep:
```rust
use snubber::{Backoff, RestartDecision, RestartPolicy, RestartTracker, RestartWindow};

let mut tracker = RestartTracker::new(
    RestartPolicy::OnCrash,          // Never | OnCrash | Always
    Backoff::exponential(50, 1000),  // 50→100→200…ms cooling, capped
    RestartWindow::new(3, 10),       // max 3 restarts per 10 s
);
loop {
    let code = spawn_and_wait(); // caller owns the process
    match tracker.note_death(Some(code), now_ms()) {
        RestartDecision::Restart { delay_ms, .. } => caller_sleep(delay_ms),
        RestartDecision::GiveUp { .. } => {
            node.report(snubber::FaultKind::ProcessDied, 1, 1);
            break; // storm: park the lineage, operator decides
        }
        RestartDecision::Stop => break, // Never, or clean exit(0)
    }
}
```

### 4.6 Hot state handoff (Phase 3)
64 B state snapshot (`StateDigest`, one cache line, opaque bytes):
child process publishes via `OP_STATE` frames, drain keeps the last complete frame,
replacement process reads it on tick 0 — process restores where it died, not default.

> **Explicit packing (deterministic serialization):** pack field-by-field
> with `to_le_bytes` into the 64 B array — never `transmute`, never raw-pointer
> casts. Padding bytes carry uninitialized memory into the pipe; explicit
> packing leaves no gaps by construction:
```rust
use snubber::StateDigest;
fn pack_state(x: i32, y: i32, flags: u32, steps: u64) -> StateDigest {
    let mut b = [0u8; 64]; // zeroed first — no garbage, ever
    b[0..4].copy_from_slice(&x.to_le_bytes());
    b[4..8].copy_from_slice(&y.to_le_bytes());
    b[8..12].copy_from_slice(&flags.to_le_bytes());
    b[12..20].copy_from_slice(&steps.to_le_bytes());
    // bytes 20..64 stay zero until the next field earns them
    StateDigest::new(b)
}

// --- child process side (same crate) ---
use snubber::StateDigest;
// Child process: pack flat (or a storage ticket for 100 MB on disk)…
let digest = StateDigest::new(packed_64_bytes);
digest.emit_if_supervised(); // no-op when unsupervised
// …death… supervisor hands it to the replacement process stdin tick 0:
```
Chain closed 100% in-crate: the parent side pipes stdin,
writes 68 B (the 64 B digest + a 4 B CRC32 seal — fits any 4 KB kernel
buffer, never blocks), drops for EOF; the replacement process reads on its
first line:
```rust
use snubber::{StateDigest, Supervisor};
// Parent: caller builds Command (exe+args+env), crate pipes + writes:
let mut child = Supervisor::spawn_with_digest(cmd, &digest)?;
// Replacement process, first line of main (once — second call sees EOF):
if let Some(digest) = snubber::take_stdin_digest() {
    restore_from_bytes(digest.bytes); // 42 is back, state restored
}
```

### 4.6b Memory euthanasia (`MemoryPolicy`, Phase 3)
Same external-sample law as §6, supervisor side: the app's sampler reads the
child's RSS, `MemoryPolicy` only does integer compares and names the verdict.

```rust
use snubber::{DeathCause, MemoryPolicy, Supervisor};

let policy = MemoryPolicy::new(64 * 1024, 96 * 1024); // soft drain, hard kill
// Sampler: pid -> resident KiB (the app's platform call: /proc, Win32, cgroup).
let sample = |pid: u32| read_rss_kb(pid);
Supervisor::run_supervised_guard_with_memory(
    "--worker", 5_000, policy, sample, on_dead_token,
);
```

* **Soft** — logged once as `[SUPERVISOR:MEMORY_DRAIN]`. Telemetry for the
  operator, not a control message: the pipe is one-way (child → out), so the
  supervisor cannot command the drain. The worker is expected to sample its
  own memory (`SnubberNode` soft limit → `EnterError::MemoryPressure`),
  refuse admissions, drain in-flight guards, emit a `StateDigest` (§4.6) and
  exit for a successor generation. The supervisor never kills at soft.
* **Hard** — `child.kill()` Without draining; the death is stamped
  `DeathCause::MemoryLimit` (`"process exceeded hard memory limit"`, never
  confused with `HangTimeout`).
* **`hard < soft`** clamps up to soft, so a drain phase always exists;
  `0` disables a threshold; both zero keeps the plain lease loop.
* `policy.watch()` exposes `used_kb()` / `peak_kb()` / limits for the
  postmortem; `policy.death_cause()` is `Some(MemoryLimit)` only at hard.
* The whole chain — soft → refuse → digest → generation bump → successor
  admits — runs in `examples/14_memory_recycle.rs`; the real two-process
  loop (supervisor + worker, drain mode vs `--no-drain`) runs in
  `examples/15_supervised_memory.rs`; the bounded-heap checkpoint itself
  (64 KiB streaming vs `--naive` clone) runs in
  `examples/16_streaming_checkpoint.rs`.

#### Preventive rotation: retire the child before the wall

The soft mark above relies on the child draining itself. A child that never
does — a third-party binary, a busy loop, a drain bug — marches to the hard
limit and is killed with nothing handed off. `Rotation` closes that gap: it
gives the child a bounded window, then retires it and moves its last verified
`StateDigest` to a successor generation.

```rust
use snubber::{
    GenerationClock, MemoryPolicy, PipeDrain, Rotation, RotationPolicy, RotationStep, Supervisor,
};

let policy = MemoryPolicy::new(64 * 1024, 96 * 1024);
let mut rotation = Rotation::new(RotationPolicy::new(250, 4)); // 250 ms, 4 max
let mut clock = GenerationClock::new();

// One sample per tick, fed to both accountants:
let verdict = policy.note(sample(pid)?);
if policy.should_kill() { /* hard: kill without draining */ }
match rotation.observe(verdict, now_ms()) {
    RotationStep::Watch | RotationStep::Draining { .. } | RotationStep::Exhausted => {}
    RotationStep::Rotate { .. } => {
        let _ = child.kill();
        let _ = child.wait();
        let handoff = rotation.handoff(&drain, &mut clock); // digest + gen + 1
        let mut cmd = std::process::Command::new(exe);      // caller owns argv
        cmd.arg("--worker").env("SNUBBER_GEN", handoff.generation.to_string());
        child = Supervisor::spawn_successor(cmd, &handoff)?; // stdin: digest or EOF
        drain = PipeDrain::spawn(child.stdout.take()?);
    }
}
```

* The window opens at the first soft sample and is never extended; a sample
  below soft closes it, so a spike that recovers never rotates.
* `Rotate` is a standing order until `handoff`/`restart` records the new
  generation — a missed tick cannot read an overdue child as healthy.
* `max_rotations` (`0` = unlimited) bounds the lineage churn; once spent,
  soft is telemetry again and the hard wall is the only stop. An unplanned
  death (`rotation.restart()`) never spends the budget.
* `handoff` consumes the digest (`PipeDrain::take_state`) and bumps the
  generation in one call. No verified digest (killed mid-publish) means
  `None`: `spawn_successor` then gives the successor a null stdin, an
  immediate EOF, so it starts from its own defaults instead of blocking or
  restoring a hybrid.
* The crate still owns no process: the loop above is the app's. The crate
  owns the decision, the lineage bump and the stdin delivery.

### 4.6c Checkpoint physics: 64 B is a ticket, not storage

`StateDigest` is exactly 64 bytes (`STATE_LEN`, compile-time gate
`STATE_LEN == 64`). The crate treats the bytes as opaque: it computes one
CRC32 over all 64 bytes (`StateDigest::crc`), splits them into three
`OP_STATE` frames (24 + 24 + 16 B), reassembles them in `PipeDrain` and
silently drops any torn or mismatched set. The field layout below is the
recommended worker-to-successor protocol; the crate does not parse it.

> **Level budget, not time budget**
> `hard_kb - soft_kb` is not a reserve of seconds. It is the allocator's
> headroom. A process that normally holds 64 MiB with `hard_kb = 96 MiB`
> has 32 MiB of one-shot headroom; a single allocation above that is
> killed on the next sampler tick (10 ms), before it can flush state.

> **The ticket law**
> `StateDigest` stores nothing. It certifies that a file was already
> written, synced and sealed by `rename`. A process killed mid-write has
> no sealed file, so no ticket is emitted, and the successor must roll
> back to the previous sealed checkpoint.

#### Fixed layout (64 B, explicit little-endian)

| Offset | Size | Field | Encoding |
|---|---|---|---|
| `[0..4]` | 4 | Magic | `b"SNBK"` (Snubber ChecKpoint) |
| `[4..6]` | 2 | Version | `u16`, `0x0001` |
| `[6..8]` | 2 | Flags | `u16`: bit 0 `COMPRESSED`, bit 1 `ENCRYPTED`, bit 2 `DIRTY_RESUME` |
| `[8..16]` | 8 | Generation | `u64` from `GenerationClock` / `SNUBBER_GEN` |
| `[16..24]` | 8 | Sequence | `u64`, last committed batch/transaction |
| `[24..32]` | 8 | Total bytes | `u64`, exact size of the sealed file |
| `[32..36]` | 4 | CRC32 | `u32` over the file body as written |
| `[36..40]` | 4 | Reserved | `u32`, zero |
| `[40..64]` | 24 | Payload | app slot: file UUID, offset, hash — or zeros |

Every field is written with `copy_from_slice(&value.to_le_bytes())`;
reserved and unused payload bytes stay `0x00`. No padding, no
`transmute`, no uninitialized memory reaches the pipe.

```rust
fn seal(gen: u64, seq: u64, total: u64, crc: u32, file_id: &[u8; 16]) -> StateDigest {
    let mut d = [0u8; STATE_LEN];
    d[0..4].copy_from_slice(b"SNBK");
    d[4..6].copy_from_slice(&1u16.to_le_bytes());
    d[6..8].copy_from_slice(&0u16.to_le_bytes()); // flags
    d[8..16].copy_from_slice(&gen.to_le_bytes());
    d[16..24].copy_from_slice(&seq.to_le_bytes());
    d[24..32].copy_from_slice(&total.to_le_bytes());
    d[32..36].copy_from_slice(&crc.to_le_bytes());
    d[36..40].copy_from_slice(&0u32.to_le_bytes()); // reserved = 0
    d[40..56].copy_from_slice(file_id);
    // [56..64] stays zero
    StateDigest::new(d)
}
```

Successor validation is all-or-nothing: a wrong magic, unknown version,
size mismatch or file CRC mismatch makes the ticket dead. Note the split:
the 3-frame pipe path (`emit_if_supervised` -> `PipeDrain`) verifies the
digest CRC and drops torn sets, and `take_stdin_digest` reads 68 B (the
digest + a 4 B CRC32 seal) and refuses a short read or a bad seal — so a
corrupted handoff yields `None` and the successor starts cold instead of
restoring garbage. The ticket's own magic/version/body CRC remains the
successor's own gate.

```rust
fn restore(digest: &StateDigest, path: &Path) -> std::io::Result<Vec<u8>> {
    let d = &digest.bytes;
    if &d[0..4] != b"SNBK" || u16::from_le_bytes([d[4], d[5]]) != 1 {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "dead ticket"));
    }
    let total = u64::from_le_bytes(d[24..32].try_into().unwrap());
    let want = u32::from_le_bytes(d[32..36].try_into().unwrap());
    let body = std::fs::read(path)?;
    if body.len() as u64 != total || snubber::crc32_ieee(&body) != want {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "torn checkpoint"));
    }
    Ok(body)
}
```

#### Why a naive serialization dies (50 MB state)

`serde_json::to_vec(&state)` — or a plain `state.clone()` — allocates a
second copy of the state. A worker at 64 MiB resident that crosses soft
and then builds a 50 MiB copy reaches 114 MiB, above `hard_kb = 96 MiB`.
The supervisor's 10 ms sampler sees the crossing and calls `child.kill()`
before the first `write_all` reaches the disk. Writing 50 MB at 500 MB/s
takes ~100 ms plus `sync_all`; the level crossing is not a countdown.

#### Streaming recipe (bounded heap)

```rust
use std::path::Path;

const CHUNK: usize = 64 * 1024;

fn write_checkpoint(path: &Path, state: &[u8]) -> std::io::Result<u32> {
    let tmp = path.with_extension("tmp");
    use std::io::Write;
    let mut file = std::fs::File::create(&tmp)?;
    let mut buf = [0u8; CHUNK]; // stack, reused for every chunk
    let mut crc = 0u32;
    for chunk in state.chunks(CHUNK) {
        buf[..chunk.len()].copy_from_slice(chunk);
        crc = snubber::crc32_ieee_update(crc, &buf[..chunk.len()]);
        file.write_all(&buf[..chunk.len()])?;
    }
    file.sync_all()?;          // durability before the seal
    drop(file);
    std::fs::rename(&tmp, path)?; // atomic on POSIX and NTFS
    Ok(crc)
}
```

The seal is STREAMING: `crc32_ieee_update(crc, chunk)` carries the running
value, while the one-shot `crc32_ieee` RESETS the checksum on every call --
a chunked seal written with the one-shot keeps only the LAST chunk's CRC, and
the restore side above (which compares the CRC of the whole body) then rejects
every checkpoint over one chunk as torn.

Peak heap delta is the 64 KiB stack buffer, independent of state size.
Emit the ticket only after `rename` returns:

```rust
let crc = write_checkpoint(&path, state)?;
seal(gen, seq, state.len() as u64, crc, &file_id).emit_if_supervised();
std::process::exit(0);
```

#### cgroup v2: page cache counts against the limit

* Linux container limits are enforced on `memory.current`.
* It includes anonymous memory **and** the page cache of written files.
* A 50 MB `write()` leaves 50 MB of cached pages in the kernel. The heap
  did not grow, but the cgroup counter did.
* With a 150 MB container, a worker at 110 MB that writes a 50 MB
  checkpoint reaches ~160 MB: the kernel OOM-killer terminates the process
  inside `write_all`, before any supervisor logic runs.

Close it in the app: after `sync_all()`, drop the pages with
`posix_fadvise(fd, 0, 0, POSIX_FADV_DONTNEED)` on Linux. Dirty pages must
be synced first — `fadvise` cannot evict them. On Windows,
`GetProcessMemoryInfo` reports the process Working Set and does not
account file cache; `sync_all` (`FlushFileBuffers`) is still required for
durability. A cgroup-aware sampler should read the `anon` field of
`memory.stat` for heap pressure, or budget the checkpoint size into
`hard_kb`.

#### Ownership split

| Guarantee | Owner |
|---|---|
| 64 B ticket, CRC over all 64 B, 3-frame transport, torn frames dropped | crate |
| Threshold verdicts (`MemoryVerdict`), hard-kill decision, 10 ms sampling | crate |
| Serialization, 64 KiB buffer, `.tmp` + `sync_all` + `rename`, `fadvise`, file CRC | app |
| `soft`/`hard` values such that `hard - soft` covers the checkpoint peak | app |

If the process is killed mid-stream, no complete digest reaches the drain
(`PipeDrain::last_state` keeps the previous one) and the `.tmp` file is
never renamed. The successor reads stdin via `spawn_with_digest` /
`take_stdin_digest`, revalidates magic, version, size and CRC, and on any
mismatch rolls back to the previous sealed checkpoint.

**Reference:** `examples/16_streaming_checkpoint.rs` runs both paths
end-to-end — streaming seals 16 MiB and the successor reports
`restored_bytes=16777216`; `--naive` clones the state, crosses `hard_kb`
and is killed mid-`write_all`, leaving `state.tmp` and no ticket.
`tests/checkpoint_ticket.rs` covers the dead-ticket matrix (magic,
version, size, CRC, torn write), `tests/checkpoint_budget.rs` counts heap
bytes through a `#[global_allocator]` (streaming peak ≤ 128 KiB), and
`tests/checkpoint_loop.rs` drives two real supervisor/worker/successor
process chains.

### 4.6d Worker pool (`WorkerPool`): N lineages, one pipe per worker

One `Supervisor` is one lineage. Its `PipeDrain` keeps one armed table —
each entry settled only by the `OP_COMMIT` whose `task` names it, so a
foreign commit cannot turn an ambush into an escape — and one `OP_STATE`
scratch slot, and `take_armed()` returns a token without a lineage id — two
workers behind one supervisor would merge rescue accounting, and one silent
child would stall every waiter behind `child.wait()`. The pool keeps the
wire format and the drain semantics intact and scales the count:

| Part | Single lineage | Pool |
|---|---|---|
| Drain | one stdout | one `PipeDrain` per lane |
| Generation | one `GenerationClock` | one per lane, bumped once per reported death |
| Restart | one `RestartTracker` | one per lane (own backoff and storm window) |
| Memory | one `MemoryPolicy` | one per lane, reset on `attach` |
| Wait | blocking `child.wait()` | one app thread per lane |

```rust
use snubber::pool::{namespace_task, PoolConfig, WorkerPool};
use snubber::{Backoff, PipeDrain, RestartDecision, RestartPolicy, RestartWindow};

let config = PoolConfig::new(4).with_restart(
    RestartPolicy::Always,
    Backoff::none(),
    RestartWindow::unlimited(),
);
let pool = WorkerPool::new(config)?;
let lane = pool.lane(0).unwrap().clone();                 // one Arc per app thread
let generation = lane.attach(pid, PipeDrain::spawn(stdout))?;
// Worker emits ProcessToken { task: namespace_task(0, seq), .. }.
let reap = lane.note_death(Some(exit_code), now_ms)?;
match reap.decision {
    RestartDecision::Restart { delay_ms, .. } => app_sleep(delay_ms),
    RestartDecision::Stop | RestartDecision::GiveUp { .. } => app_parks(lane.index()),
}
```

`note_death` waits up to `eof_grace_ms` (default 250 ms) for EOF and then
classifies from that lane's drain only: **ambush** (un-settled arm, token
returned for the app's rollback), **escape** (commit seen), **stillborn**
(neither). A pipe that never reaches EOF inside the grace window is a
fourth honest bucket — `ReapClass::Deadlocked`, no token claimed — and
`PoolReport::healthy()` is false until `deadlocks == 0`. Conservation
holds per lane and in the totals:
`ambush + escape + stillborn + deadlocks == reaps`.

App ownership is unchanged: the app spawns, kills, sleeps and owns pid
files; the crate owns the classification, the per-lane restart math and
the aggregated `PoolReport` (ascii card + totals). Task ids can be
namespaced (`task = lane << 48 | local`) so a rescued token names its
lineage: `namespace_task`, `task_lane`, `task_local`, `MAX_LANES = 2^16`.

**A lane executes only the tokens it names.** The namespace is not
decoration — it is the authorization. A child that emits a token for
another lineage's resource (a broken child, a hijacked child, a
misconfigured app) must not make this supervisor release hardware it does
not own: such a token is refused, counted (`lane.foreign_tokens()`) and
kept (`lane.take_refused_tokens()`), and the reap stays an
`Ambush` because the hardware is still held. The rule is strict: the
claim must equal the lane index, so a legacy un-namespaced id (which
claims lane 0) belongs to lane 0 — a multi-lane app must namespace its
ids, and a lane that refuses a token says so instead of executing it.

**And only the opcodes the lane was told about.** The namespace says
Whose hardware; the opcode says what the parent would do with it. Give
the lane its vocabulary with `lane.allow_rollback_opcodes(Some(&[OP_HARDWARE_RELEASE]))`
before the child is attached: an armed token whose opcode is outside that
list is refused, counted (`lane.unauthorized_opcodes()`) and kept — the
parent never runs a command the lane was not authorized to run. The
default is permissive (the crate does not guess the app's vocabulary);
`Some(&[])` means "this lane rolls back nothing".

A thread blocked in `child.wait()` sees only its own lane, so one app-side
monitor calls `pool.expired_lanes(lease_ms) -> Vec<(lane, idle_ms)>` on a
tick and kills the lanes it names itself. Only lanes that already parsed a
frame can expire: a child that hung before its first heartbeat is the
app's spawn timeout, not a lease breach. On Windows this is what covers a
worker that answers once and then never exits.

Measured costs (release, Criterion `layer4_worker_pool`): every lane
locks only its own state, so per-reap figures scale with lanes, not with
the pool (per-operation numbers: [BENCHMARKS.md](../BENCHMARKS.md)).
The three pool storms run in the release profile
(`cargo test --release --test supervisor_pool_stress -- --ignored`, plus
`_mixed` and `_lease`); their raw reports are not published — the evidence
folder is local to the repository owner — so the figures live in
Benchmarks.md: 4 lanes × 8 armed
kills reap 32/32 into the ambush bucket with `[9, 9, 9, 9]` generations;
the mixed storm produces an equal four-way split (A/E/S/D = 8/8/8/8, 8
rescued) with `deadlock=true` — the orphan mode keeps its pipe open past
the 150 ms grace, so the deadlock bucket is proven, not simulated; the
lease storm kills 24 workers that answer once and then hang (4 lanes × 6,
25 ms lease) into 24/24 stillborn, `lease_kills` 24, zero deadlocks and
zero conservation breaks, with the observer polling the pool throughout.
The clock columns of those reports — the wall time of the run and the
number of observer checks — move with load, so this guide quotes neither:
[BENCHMARKS.md](../BENCHMARKS.md) is the only home for storm figures. The
pool-storm reports behind them are local to the repository owner, so the
`test_pool_storm_tables_match_committed_reports` oracle rebuilds every one
of them where those reports exist and skips loudly where they do not. The
bucket counters and the per-lane generations are deterministic.

**Reference:** `examples/19_worker_pool.rs` (supervisor and worker modes,
`--mixed` four-class storm, `--lease-ms` euthanasia storm, JSON report),
`tests/supervisor_pool.rs` (21 deterministic tests: lane isolation,
per-lane generation, conservation, per-lane backoff/window, attach/reap
errors, EOF-grace and zero-grace deadlock, live-pipe lease expiry, the
`expired_lanes` sweep naming only the silent lane, Stop/GiveUp delay
contract, hard-limit clamp, task namespace, per-lane memory, state
handoff, 4 lanes × 25 threaded cycles), `tests/supervisor_pool_stress.rs`
(`#[ignore]`: 4 lanes × 8 hard kills, gates `reaped`, `ambush`,
`deadlock`, `final_generation`), `tests/supervisor_pool_stress_mixed.rs`
(`#[ignore]`: armed/clean/silent/orphan cycle, gates the four buckets and
conservation), `tests/supervisor_pool_stress_lease.rs` (`#[ignore]`:
heartbeat-then-hang children, gates `lease_kills`, `conservation_breaks`
and generations). Each storm also gates app-side token receipt
(`tokens_seen`) and lineage (`token_lane_mismatch`), so the pool's
`rescued` counter is checked against a witness rather than against
`ambush`, which it shares an increment with. The three pool storms and
`stress_breaker_churn` run in the `release-ignored` CI job of
`.github/workflows/ci.yml` on every push and pull request; the heavier supervisor and multi-lineage harnesses are
scheduled or dispatch-only.

### 4.7 Orphan contract (Phase 6: no zombies)
```rust
use snubber::{NoOrphanGuard, OrphanGuard};
let guard = NoOrphanGuard; // honest no-op; real Win32 Job Objects implemented in app
assert!(!guard.arm(child_pid));
```

### 4.7b Liveness witness (`Sentinel`): naming death without a syscall

`Sentinel` answers one question for a process the crate does not own:
*is it still there, and is anything still armed?* The OS call
(`OpenProcess`, `pidfd_open`, a Job Object handle) is application code
behind `ProcessWitness`; the crate keeps the arithmetic in `core` — no
clock, no allocation, no system call.

```rust
use snubber::{classify_liveness, NoWitness, Sentinel, SentinelConfig, SentinelSample};

let cfg = SentinelConfig::new(250); // idle grace in ms; 0 disables `Silent`
let sample = SentinelSample {
    idle_ms: 40,
    armed: true,
    witness_alive: NoWitness.alive(), // `None` = cannot observe
};
assert_eq!(classify_liveness(cfg, sample), snubber::SentinelVerdict::Alive);

let mut sentinel = Sentinel::new(cfg);
let verdict = sentinel.observe(sample);
assert_eq!(sentinel.last(), verdict);
```

| Witness says | Token silence | Verdict |
|---|---|---|
| `Some(false)` | any | `Dead { armed }` — death outranks silence |
| `None` | `idle_ms > grace` | `Silent { idle_ms }` — never `Dead` |
| `Some(true)` / `None` | `idle_ms <= grace` | `Alive` |

The comparison is strict: `idle_ms == grace` is still `Alive`. The crate
never kills and never knows a pid — a `Dead` verdict is returned to the
owner, which runs `kill`/`TokenRollback`. `tests/sentinel.rs` pins the
rules; the unit tests run in the `core`-only lane.

The pipe side is one call each: `PipeDrain::sentinel_sample()` fills the
sample from drain state (`witness_alive: None` — the drain sees traffic,
not the process table), and `await_post_mortem` is the EOF-grace rule
`run_loop` itself uses:

```rust
use snubber::{await_post_mortem, PipeDrain, Sentinel, SentinelConfig};

// After the child was reaped: wait out the grace, then take what is armed.
let token = await_post_mortem(&drain, 250); // `None` = clean exit

// The liveness side of the same pipe.
let mut sentinel = Sentinel::new(SentinelConfig::new(250));
let verdict = sentinel.observe(drain.sentinel_sample());
```

Waiting is not optional: a bare `take_armed()` races the reader thread and
reports clean while the child's last frame is still in flight — the
hardware stays armed after the crash. `tests/sentinel_pipe.rs` fails that
injection.

### 4.8 Impedance bridge (Phase 4): conflation, envelope, harness

A 10 000 msg/s producer feeding a 60 FPS consumer is a 166:1 mismatch. There
are three honest answers; pick by what a stale value is worth:

| Topology | Queue length | Stale data | API |
|---|---|---|---|
| Raw stream | unbounded | delivered late, forever | app-owned `mpsc` |
| **Conflation** | **0 or 1** | dropped, counted | `ConflateSender` / `ConflateReceiver` |
| Pacing | bounded | refused with an advised wait | `gateway` HWM 75% / LWM 50% |

**Conflation.** One slot, latest wins. A publish into an occupied slot
replaces the unsampled value and increments `conflated`:

```rust
use snubber::ConflateSender;
let (tx, rx) = ConflateSender::<u64>::pair();
assert!(!tx.publish(1));   // empty slot: plain publish
assert!(tx.publish(2));    // occupied: coalesced
assert_eq!(rx.take_latest(), Some(2));
assert_eq!(rx.take_latest(), None);
assert_eq!(rx.conflated(), 1);
```

Counter law: `published == taken + conflated + occupied`, where `occupied`
is 0 or 1. `publish` returns the replacement flag, so a producer can count
coalescing without a second read. The channel is the `TaskConduit` draft
table (`TaskConduit::publish_draft` returns the same flag,
`conflated_drafts()` mirrors the counter on both ends), so it carries no
`Clone` bound on the payload and never blocks on the consumer. The consumer
samples at its own cadence; `None` means "no publish since the last take",
never "lagging".

**Execution envelope.** A 16-byte `Copy` corridor declared on the node,
judged once per settlement:

```rust
use snubber::{ExecutionEnvelope, SnubberNode};
let env = ExecutionEnvelope::new(100, 1_000, 64, 8_192); // µs, bytes
let node = SnubberNode::builder("quotes").execution_envelope(env).build();

let guard = node.enter_auto_profiled(|| {}).expect("admit");
// ... work ...
let (_event, profile, verdict) = guard.commit_enveloped(payload_bytes);
```

* `0` disables an individual bound; all four zero disables judgement.
* `max < min` raises the ceiling to the floor (the floor is the stronger
  promise). Bounds are inclusive.
* The wall half is judged only for profiled entries
  (`enter_profiled*` / `enter_auto_profiled`) from
  `ExecutionProfile::work_wall_us`; a plain guard has no clock evidence and
  gets `TimeVerdict::Inside`. The payload half is exact for any guard.
* Floor misses tick `SnubberStats::envelope_underflows`, ceiling misses tick
  `envelope_overflows`. Neither feeds the breaker, neither changes
  `SnubberEvent`, neither enters `Snapshot` (the 512 B snapshot frame).
* An underflow is the silent-skip signal: work returned faster or smaller
  than promised, so the cache was stale or the loop never ran.
* `pad_to_floor(wall_us)` / `pad_payload_to_floor(bytes)` raise a value to
  the declared floor and leave anything above it untouched. It exists for the
  caller that must not finish faster than its floor — a pacer, a coalescing
  window — which pads its own wait with the result. Padding the reported
  duration of work that did not happen is the very signal the floor is there
  to catch, so pad the wait, never the story; the ceiling is unaffected and
  an overrun still reads `Over`.

**Harness.** Measure first, promise second:

```rust
use snubber::ProfileHarness;
let report = ProfileHarness::new(64, 4, 3)
    .payload_range(4_000, 12_000)
    .run(0x5EED, |bytes| { /* workload */ let _ = bytes; });
println!("{}", report.summary());
let envelope = report.envelope(50); // floor -50%, ceiling +50%
```

The matrix is **min / median / max**, **jitter** (`max - min`) and
**bursts** — non-overlapping runs of `burst_len` consecutive samples
strictly above the median. `FastPrng` (xorshift32) makes the payload
sequence reproducible from the seed; `run_with_clock` accepts an injected
high-resolution clock, so tests assert exact microseconds.
`run_boundary_harness(samples, seed, work)` is the one-shot default plan
(64 samples, 4 warm-up, burst 3, payload 0).

**Reference:** `examples/17_impedance_bridge.rs` runs one producer through
the raw stream, the conflation slot and the paced gateway side by side;
`examples/18_impedance_calibration.rs` measures a workload, derives an
envelope and judges real settlements, including a deliberate no-op
underflow. Tests: `tests/conflation.rs` (1M publishers, exact coalescing,
payload drop accounting, non-`Clone` payload), `tests/execution_envelope.rs`
(scripted clocks: inside / under / over / zero-disabled / clamp),
`tests/harness.rs` (scripted clock matrix and payload range).

---

## Layer 5: Diagnostics & Health (Catastrophic Faults vs Capacity Shedding + `app.snub`)

One 512-byte snapshot answers whether the system is healthy.

A node that absorbs hits but tells nobody is an opaque black box. `snubber`
splits every fault into two isolated contours — and gives you the tools
to see operational backpressure **before** it becomes an unrecoverable failure.

### The two contours

| Contour | Meaning | Kinds | Breaker |
|---|---|---|---|
| **Catastrophic Fault** (Unrecoverable) | The task died anomalously — algorithmic defect | `Panic`, `Timeout`, `ProcessDied`, `ImplicitDrop` | Feeds the streak, trips breaker |
| **Capacity Shedding** (Operational Backpressure) | The healthy node holds the perimeter — tune capacity | `BulkheadFull`, `BufferOverflow`, `EvictedOldest`, `StaleEpoch`, `BreakerOpen`, `RateLimited`, `ChannelDisconnected`, `PoisonedPayload` | Counted, never trips breaker |

Two rules the table alone does not say:

* **A settled failure feeds the streak; a refusal never does.** The streak is
  fed by a guard that ended badly (a panic, a watchdog timeout, an implicit
  drop). An admission that was refused — `BulkheadFull`, `QueueFull`,
  `RateLimited`, `MemoryPressure`, `QueueTtlExpired` — never touches it and
  never trips the breaker. Backpressure sheds load; it does not isolate the
  node.
* **The one hybrid is the queue TTL expiry.** `task_ttl` books a
  `FaultKind::Timeout` record — the `watchdog_timeouts_total` metric — so a
  node whose async queue was merely slow reads `CRIT` on the card and trips
  the `Catastrophic` anomaly scan. Nothing was armed, nothing was rolled
  back, and the refusal is not a settled failure: the streak stays clean and
  the breaker stays closed. Read the card's `timeouts=` line as "watchdog +
  expired queue waits"; `tests/misuse_slow_queue.rs` pins both halves.

Single source of truth: `FaultKind::is_catastrophic()`. Diagnostic counters on
every snapshot: `stats().catastrophic_faults()`, `shed_bulkhead()`,
`shed_rate()` (own column forever — slow worker vs outer spam),
`shed_stale()`, `admission_total()`.

### Filter 1 — CI gate (stop the skew before release)

```rust
use snubber::assert_no_anomalies;

#[test]
fn scheduler_under_load_stays_clean() {
    run_stress_workload(&node);
    // Iron rule: the test fails red on any anomaly verdict.
    assert_no_anomalies!(&node);
}
```

### Filter 2 — Diagnostics Console (Telemetry Pulse)

```rust
use snubber::{AnomalyPolicy, print_health};

let snap = node.snapshot(); // cold 512 B snapshot, cached
let policy = AnomalyPolicy::default(); // 15% bottleneck / 30% flood / min 100
print_health("worker", &snap, &policy);
// [protection pulse] node="worker"
// critical: 0 breaches
//   bulk_path  | calls: 124000 | shed_bulk: 0 (0%)   | OK
//   spam_path  | calls: 124000 | shed_rate: 142 (0%) | OK
//   stale_path | calls: 124000 | shed_stale: 0       | OK
```

### Filter 3 — production (`app.snub` + one-line diagnosis)

The crate never touches the filesystem — your app owns the flusher
thread (e.g. `snapshot_in(gen)` → `encode()` → tmp + rename every 10 s →
`decode()` + `find_anomalies()` on boot). Fill the tape on the same pass, so
the file keeps the sequence that led to the state:

```rust
let mut snap = node.snapshot_in(generation);
snap.tape.record_code(epoch, task_id, op_code); // last six events, order kept
let frame = snap.encode();                      // 512 B, CRC covers the tape
```

When a user reports *"it lags"*, ask for one line:

```text
[DIAG 0x8FA3 worker bulkhead_starvation 92%]
```

That line is `diagnostic_line(&anomaly.node, &anomaly, &snap)` — a FNV-1a
hash over the counters plus the verdict. The first argument is the
`&NodeLabel` the anomaly carries. No screenshots, no guessing.

### Snapshot diff: what changed since the last sample

```rust
let before = node.snapshot();
// ... 10 s later ...
let after = node.snapshot();

let diff = before.diff(&after); // every field saturating: restarts yield zeros
assert!(!diff.is_empty());
let mut text = String::new();
diff.write_summary(&mut text)?;
// diff: admitted +120 committed +118 aborted +2 dropped +0
//       bulkhead +3 evicted +0 preempted +0 rate +0 stale +0
//       breaker closed->closed trips +0 timeouts +0 pulse +0 lag +0ms
//       memory 4096->6144kb peak +8192kb reject +0 pressure ok->pressure queue 0->2
```

`SnapshotDiff::catastrophic_faults()` gives the panic + timeout +
process-died + implicit-drop delta; `breaker_state_from/to` show a
transition inside the window; memory/queue gauges are reported as
`from/to` pairs (`memory_peak_kb` and `memory_rejections` are monotonic,
so they are deltas). Pure `Copy` math — no wire change.

### Triage card: one ascii verdict per node

```rust
use snubber::write_triage;

let mut card = String::new();
write_triage(&mut card, &snubber::NodeLabel::new("worker"), &snap)?;
// [protection triage] node="worker" verdict=OK
//   breaker  closed
//   admits   124000 (committed 123858 / 99%)
//   faults   drops=0 panics=0 timeouts=0 died=0
//   shed     bulk=0 evict=0 rate=142 stale=0 preempt=0
//   pulse    stalls=0 lag=0ms
//   memory   used=4096kb peak=8192kb soft=65536kb hard=98304kb pressure=ok rejects=0
//   queue    depth=0 cap=64 (0%)
//   live     unavailable (snapshot-only card -- use write_triage_node)
//   tape     events=6 last=4/77@12
```

**Runnable:** `examples/24_diagnostics_triage.rs` -- the card, the node-level
scan, the multi-node set, the ordered teardown (`RankedSet`) and the flight
recorder (`FlightTape`).

`verdict=CRIT` on any catastrophic fault, `WARN` on shedding, a missed
pulse, a non-closed breaker, memory pressure, or a full waiter queue,
`OK` otherwise. The `tape` line is the newest recorded event
(`<epoch>/<task>@<code>`) or `last=none` — the card never invents an order
the frame did not carry. Pure `fmt::Write`, no allocation — works on firmware and
in a stack buffer.

### Multi-node set (explicit, never a `static`)

```rust
use snubber::{AnomalyPolicy, NodeLabel, NodeSet};

let mut set = NodeSet::new();
set.register_as(NodeLabel::new("worker"), &worker_node);
set.register_as(NodeLabel::new("relay_listener"), &relay_node);
for anomaly in set.find_all_anomalies(&AnomalyPolicy::default()) {
    eprintln!("{}", snubber::diagnostic_line(&anomaly.node, &anomaly, &snap));
}
```

Cold paths only: snapshot rarely and cache; never call `stats()` per
CPS in a hot loop (the `last_fault` clone shows up in the
profiler at 160 CPS).

### Ordered teardown (`RankedNode` / `RankedSet`)

`NodeSet` aggregates; it does not order. A stop loop that walks
registration order loses the last frames whenever a sink is stopped before
the engine that writes to it — an ordering fact that no test can see,
because both orders compile. The rank lives in the type:

```rust
use snubber::{RankedNode, RankedSet};

let mut stop: RankedSet<'_, 4> = RankedSet::new();
stop.insert(RankedNode::<1>::new(&log_sink))?;   // kept alive longest
stop.insert(RankedNode::<9>::new(&engine))?;     // stopped first
for entry in stop.iter() {
    shutdown(entry.node());                       // highest rank first
}
```

* **Higher `RANK` is stopped first**, ties keep insertion order. The set
  sorts at insert (one backward shift inside a fixed array), so the loop
  reads front to back — no `Vec`, no sort at read time, no allocation.
* **The rank is a type parameter, not a field.** `RankedNode::<3>::new(..)`
  says the same thing at every call site; a `rank: u8` argument is a number
  any caller can get wrong. The set stores it as data only because one set
  holds entries of different `RANK` types (`RankedEntry::rank`).
* **A full set refuses with `RankedSetError::Full`** and keeps its order; it
  never evicts, because the member that vanished is the node the loop
  forgets to stop. Size `CAP` for the topology, not for the traffic.
* `iter()`, `get(index)`, `len()`, `capacity()`, `clear()`; `RankedNode` and
  `RankedEntry` forward `name()`, `snapshot()` and `stats()`.

### Flight tape (`FlightTape<N>`)

The node's flight recorder is a `VecDeque` behind `std`, and the moment it
is most wanted is the moment the process is out of memory — an allocator
call on the way to a crash is the first thing to fail. `FlightTape<N>` is
the same idea in a fixed array, so it also works on firmware:

```rust
use snubber::FlightTape;

let mut tape: FlightTape<16> = FlightTape::new();
tape.record_code(epoch, task_id, code);      // one event, no allocation
// …the process dies here…
for entry in tape.iter() {                   // oldest → newest
    log(&entry.epoch, &entry.task_id, &entry.code);
}
```

* **It records `(epoch, task_id, code)` and nothing else** — 24 B per cell,
  `Copy`. No file, no line, no text: those are `&'static str` in
  `FlightSlot` and belong to the `std` recorder. `code` is your vocabulary
  (a `FaultKind::index()`, a transition number, an `OP_*` byte); the crate
  never interprets it.
* **A full tape overwrites its oldest cell**, so it always holds the last
  `N` events in order. `N = 0` records nothing instead of panicking — a tape
  sized from a config value must survive a zero.
* `last_with_code(code)` walks newest first, which is the question an error
  handler actually asks: "what was the last thing this task did".
  `newest()`, `oldest()`, `at(i)`, `len()`, `is_full()`, `capacity()`,
  `clear()` round it out.
* **Six cells ride in the cold frame.** `Snapshot::tape` is a
  `FlightTape<6>` at `SNAPSHOT_TAPE_OFFSET` — the largest ring the 508 B
  payload can hold (eight would end at 524 B, and that is a compile error,
  not a silent truncation). Fill it before `encode()`: a decode restores the
  ring byte-for-byte, and `write_triage` prints the newest entry.

---

## Extensibility: hooks, names, gates

### Public verdict enums are `#[non_exhaustive]`

`EnterError`, `FaultKind`, `AnomalyKind`, `ReapClass`, `RestartDecision`,
`Directive`, `Refusal`, `GateError`, `MemoryVerdict`, `DeathCause`,
`GatewaySendError`/`GatewayRecvError`, `PoolError`, `IsrPushError`, `RankedSetError`,
`StallKind`, `TimeVerdict`, `PayloadVerdict`, `SnapshotError`,
`BreakerState`, `SnubberError`, `StageKind` and `TimeoutCheck` carry
`#[non_exhaustive]`. Two consequences:

* Your matches against them must keep a `_` arm. A new verdict compiles
  against your code and hits your arm explicitly — it is never silently
  reinterpreted.
* Inside the crate the matches stay exhaustive on purpose: the
  attribute only binds downstream crates, and a wildcard there would be
  dead code.

### Capture-capable backpressure hooks

`.friction_fn(f)` accepts any `Fn(u32, u32) -> u64 + Send + Sync +
'static` — a plain `fn` still compiles unchanged, a capturing closure now
compiles too. The handler is stored behind `Arc<dyn Fn>` and invoked
outside the node lock (the lock is dropped before the call, so a handler
may re-enter the node). `.friction_fn_ptr(f)` is the explicit
fn-pointer wrapper kept for code that names `FrictionFn` in signatures.

`.pressure_fn(f)` accepts any `Fn(Backpressure) + Send + Sync + 'static`
and puts the node in custom-reaction mode: saturation refuses the caller
without parking and hands the readings to your closure. It is the
closure-friendly replacement for `BackpressurePolicy::Custom(fn)`, which
stays as the legacy variant. Measured cost of the dynamic dispatch and
the full `friction_wait_ms` path (identical with either storage on the
reference machine): [BENCHMARKS.md](../BENCHMARKS.md).

### Adaptive ceiling (`AimdLimit`) and jittered retries (`jitter_ms`)

A fixed `max_in_flight` is a guess made at build time; AIMD replaces the
guess with the largest limit the downstream actually sustained:

```rust
use snubber::AimdLimit;

let mut ceiling = AimdLimit::new(4, 1, 16, 1, 50);
// once per window, not once per admission
let limit = if window_was_clean {
    ceiling.on_success()      // +step, clamped to max
} else {
    ceiling.on_pressure()     // keep 50 %, never below min
};
```

* **One outcome per window.** An additive step per admission grows the
  ceiling without bound between two samples — that is not AIMD, it is noise
  with a counter.
* **`keep_percent` is clamped to `1..=99`**: `0` collapses to `min` and
  `100` never shrinks, and neither is a decrease. `min` is a floor for a
  reason — a ceiling of `0` refuses everything forever.
* **`Backpressure::jittered(spread_percent, salt)`** moves only
  `retry_after_ms`; depth and kind stay the diagnosis. The offset comes from
  the SplitMix64 finalizer over your `salt`, so the band is symmetric around
  the node's advice and its mean stays put:

  ```rust
  use snubber::{jitter_ms, Backpressure, FaultKind};

  let task_id = 42u64;                       // per waiter: id, attempt, thread index
  let advice = Backpressure::new(1_000, 7, FaultKind::BulkheadFull);
  let mine = advice.jittered(20, task_id);   // 800..=1200 ms, same salt → same value
  assert_eq!(jitter_ms(1_000, 20, task_id), mine.retry_after_ms);
  ```

  No RNG and no clock: the crate owns no entropy source, so the caller
  supplies variation and gets determinism back (that is what makes the band
  testable). Pass a salt that differs per waiter — `salt == 0` hashes to `0`
  and always lands on the low edge, i.e. no jitter at all.
* **A spread over `100 %` is full jitter** (`[0, 2·base]`): the band never
  goes negative.

### Runtime node names

`SnubberNode::builder` accepts `impl Into<NodeName>`:

```rust,no_run
use snubber::{SnubberNode, NodeName};

let a = SnubberNode::builder("static/label").build();          // Static, no allocation
let b = SnubberNode::builder(format!("shard-{}", 7)).build();  // Owned, Arc<str>
let c = SnubberNode::builder(NodeName::owned("worker-3".to_string())).build();
```

`node.name()` returns `NodeName` (clone: a fat-pointer copy for
`Static`, one `Arc` increment for `Owned`). `FaultRecord::node` carries
the same label. The `Copy` telemetry frames (`Snapshot`, `MetricSample`,
`Anomaly`) carry a `NodeLabel` — 32 bytes with the name inline: a
23-byte prefix you can read (`"shard-07"`) plus the FNV-1a hash of the
full name, so two names that share a prefix never collide. The old
`<owned>` marker is gone: a runtime-named node is visible in the anomaly
rows, in the metric export and in the post-mortem dump.

### Mapped invariant gate

```rust
use snubber::snub_check_map;

#[derive(Debug, PartialEq)]
enum Gate { Amount }

impl From<&'static str> for Gate {
    fn from(_: &'static str) -> Self { Gate::Amount }
}

fn check(amount: i64) -> Result<(), Gate> {
    snub_check_map!(amount > 0, "amount must be positive");
    Ok(())
}
assert_eq!(check(-1), Err(Gate::Amount));
```

`snub_check!(cond, reason)` is unchanged (`&'static str` early return);
`snub_check_map!(cond, err)` routes the reason through `From` into the
function's own error type.

### Explicit-argv supervision

`Supervisor::run_supervised_guard`, `..._with_lease` and
`..._with_memory` have `_argv` twins that take the full argument vector
(index 0 is the program name, same shape as `std::env::args()`). Tests,
embedded launchers and shells that parsed their own command line use
them instead of inheriting the process argv. Without `--supervisor`, or
when `worker_flag` is present, they return `false` immediately — a
cheap unit-test hook.

### Format ceilings are a contract

Published constants, compile-asserted in the source, not tunables:
3 priority lanes (`Priority::COUNT`), 4 inline profile stages
(`PROFILE_STAGES`), 16 ISR ring slots (`ISR_RING_CAP`), a 28 B token
payload — 24 B of app data (`TOKEN_DATA_LEN`) plus the 4 B frame
seal (`TOKEN_CRC_OFFSET`) — in a 40 B body (`TOKEN_PAYLOAD_LEN` /
`TOKEN_BODY_LEN`), a 512 B snapshot frame (`SNAPSHOT_LEN`), and a
250 ms default pool EOF grace (`DEFAULT_EOF_GRACE_MS`). Changing any of
them is a wire-format version bump, not a patch.

#### The 512 B frame is full, and full is not the same as fixed

`SNAPSHOT_LEN = 512` is not a rounded number: all 508 payload bytes are used
(the flight tape 330..476, the node label 476..508, the CRC32 seal 508..512),
and the crate compile-asserts the layout. A new field in the cold frame is
therefore a version bump, not a patch -- and the bump has three consequences
an app must plan for:

- **The size is in the type.** `encode()` returns `[u8; SNAPSHOT_LEN]` and
  `decode()` takes `&[u8; SNAPSHOT_LEN]`. A frame persisted under the old size
  does not fit the new decoder: the failure lands on the app side
  (`try_into()` -> "short frame"), not in the crate.
- **The version moves with it.** `SNAPSHOT_VERSION` 8 -> 9 makes every older
  frame decode as `BadVersion` -- the crate refuses to half-parse. A file
  written before the upgrade is unreadable after it, on purpose.
- **The cost is the CRC, not the copy.** The seal is the crate's own bitwise
  `crc32_ieee` -- no table, no `unsafe` -- and one CRC pass over the frame
  dominates both the encode and the decode. The measured split and the cost
  of growing the frame live in [BENCHMARKS.md](../BENCHMARKS.md); this guide
  carries no figures of its own. The frame is cheap; the file format is the
  expensive part.

**The reaper's counters split by kind, and only one kind is a gauge.**
`pending_teardowns()` and `in_flight()` are gauges -- they rise and fall, so
a frame catches them only in the instant it was taken; the node-level scan
(`find_anomalies_for_node`) and the card (`write_triage_node`) read the live
values, and that is where they belong. `uncompensated_deliveries()` and
`unfinished_teardowns()` are monotonic failure counters, exactly like
`total_aborted` or `memory_rejections`, which do ride in the frame: a broken
compensation has to be visible in the disk snapshot, because after the
process dies the cold scan has no live node left to read. They stay out of
the current frame version only because that format is frozen -- a version
bump, not a principle -- and they are the first candidates for the next
frame version.

## Multiplatform POSIX / Linux & Embedded Integration

The crate maintains `#![forbid(unsafe_code)]` and zero external dependencies. Platform-specific system calls (`prctl`, `pidfd`, `clock_gettime`) belong in application code, behind the clean traits provided by `snubber`.

### 1. No-Zombie Law: Application-Side `OrphanGuard` Implementations

When a supervisor process terminates abnormally, child worker processes must not become orphaned zombies:

| Target Platform | Kernel Mechanism | App-Side Implementation Pattern |
|---|---|---|
| **Windows** | Job Object (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`) | Assign child process handle to a Job Object configured to terminate all processes on handle closure. |
| **Linux (POSIX)** | `prctl(PR_SET_PDEATHSIG, SIGKILL)` | In child process (pre-exec or line 1 of child `main`): `libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL)`. |
| **Linux 5.3+** | `pidfd_open` / `pidfd_send_signal` | Parent monitors child via pidfd without PID recycling races. |
| **Container / k8s** | Subreaper / init daemon | Use `NoOrphanGuard` (reaping owned by container init PID 1 / dumb-init / tini). |

#### Linux `OrphanGuard` Recipe:
```rust,ignore
pub struct LinuxPdeathsigGuard;

impl snubber::OrphanGuard for LinuxPdeathsigGuard {
    fn arm(&self, _pid: u32) -> bool {
        #[cfg(target_os = "linux")]
        unsafe {
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) == 0
        }
        #[cfg(not(target_os = "linux"))]
        false
    }

    fn backend_name(&self) -> &'static str {
        "linux-prctl-pdeathsig"
    }
}
```

### 2. CPU Time Samplers for Hang Classification

`with_cpu_sampler(sampler: fn() -> u64)` accepts a raw monotonic tick counter. The crate calculates differential math in pure `core`. When the backend must read a per-thread handle or a captured worker counter, use `with_cpu_sampler_shared(Arc<dyn Fn() -> u64 + Send + Sync + UnwindSafe + RefUnwindSafe>)` — same arming law, `std`-only, and the auto-trait bounds keep `TrackedGuard` `UnwindSafe`/`RefUnwindSafe`:

| Target Platform | Syscall / Instruction | App-Side Sampler Implementation |
|---|---|---|
| **Windows** | `GetThreadTimes` | Returns `(KernelTime + UserTime) / 10_000` (ms). |
| **Linux (glibc / musl)** | `clock_gettime(CLOCK_THREAD_CPUTIME_ID)` | Returns `ts.tv_sec * 1000 + ts.tv_nsec / 1_000_000`. |
| **arm Cortex-M (no_std)** | `DWT->CYCCNT` | Read cycle counter directly: `DWT::cycle_count() / (CPU_FREQ_HZ / 1000)`. |

---

## API & Cost Quick Reference

The signature, the layer and the structural cost of every operation — an
index, not a second copy of the numbers. Measured latencies live in
[BENCHMARKS.md](../BENCHMARKS.md), and this table quotes none of them.

The `Layer` column is the chapter number of this guide plus what the row
needs: `core` (no `std`), `alloc`, `std`, `cold` (the diagnostics cold
path), `contended` (a saturated bench lane). A row never disagrees with
the chapter map above.

| Operation | Layer | Cost / Footprint | When to Use |
|---|---|---|---|
| `snub_check!(cond, reason)` | 1 / core | single branch | Universal invariant check, returns `Err` |
| `SnubberGuard::new` | 1 / core | stack move + owned-field drop | Single function synchronous rollback |
| `EpochGate::observe` | 1 / core | 2-D generation + monotonic epoch filter | Monotonic ordering & reboot re-handshake |
| `classify_stall(wall, cpu, wb, cb)` / `classify_stall_ceiling(.., ceiling)` | 1.5 / core | const math, no clock reads | spin vs sleep vs deadlock verdict from one sample pair (+ silence ceiling) |
| `WorkerPulse::kick` + `PulseWatch::observe` | 1.5 / core | 8 B (4 B without 64-bit CAS), 1 atomic store | Heartbeat: missed pulse = de-energize past thread, never kill it |
| `SystemClock` (`MonotonicMs`) | 1.5 / `std` | 1 `Instant` read | Boot-relative monotonic ms |
| `node.cpu_budget_ms(n)` + `node.stall_ceiling_ms(n)` + `guard.with_cpu_sampler(f)` | 1.5 / std | 1 fn call at arming | CPU-spin budget + silence ceiling |
| `guard.with_cpu_sampler_shared(Arc<dyn Fn() -> u64 + Send + Sync + UnwindSafe + RefUnwindSafe>)` | 1.5 / std | +16 B inside the 336 B guard (the `Arc<dyn Fn>` fat pointer) | Same verdicts for per-thread state (thread handle, worker counter) |
| `guard.stall_kind()` | 1.5 / std | 1 clock + 1 sample | Non-destructive hang verdict (no settle) |
| `guard.check_timeout()` | 1.5 / std | 1 clock + 1 sample | Cooperative watchdog: `WithinBudget` / `TimedOut` / `SpinDetected` / `DeadlockSuspected` |
| `snubber::watchdog::poll_rollback_node(&node)` | 1 / std | 1 pass over the live-body registry, no lock/alloc | Outside verdict: the oldest live rollback body, past the node's own `rollback_budget_ms`, with that body's `epoch`/`task_id` |
| `snubber::watchdog::poll_rollback(&node, budget_ms)` | 1 / std | same read, caller's threshold | kept for callers that outrank the builder |
| `snubber::watchdog::poll_rollback_all_node(&node)` | 1 / std | 1 pass over the live-body registry | Every verdict: every live body past the node's own `rollback_budget_ms`, oldest first, each naming its own body |
| `snubber::watchdog::poll_rollback_all(&node, budget_ms)` | 1 / std | same read, caller's threshold | The list form of `poll_rollback` |
| `node.rollback_budget_ms()` | 1 / std | 1 field read | The armed budget, so the watcher and the builder cannot disagree |
| `node.rollback_phase()` | 1 / std | 1 pass over the live-body registry (relaxed loads, +1 clock read only while a body is armed), no lock/alloc | Live rollback view, per body: `active`, `epoch`, `task_id`, `elapsed_ms`, `budget_ms`, `max_ms`, `stalls`, `reentries`, `untracked` |
| `node.rollback_bodies()` | 1 / std | 1 pass over the live-body registry | Every live body, oldest first, each with its own `epoch`/`task_id`/`elapsed_ms` |
| `node.builder(..).rollback_budget_ms(n)` | 1 / std | per body: 1 `active` add + 1 `active` sub + 1 slot claim (strong CAS) + 1 slot release | Arms the rollback clock |
| `RollbackReentrancy::{Allow, Refuse}` + `.rollback_reentrancy(..)` | 1 / std | 1 relaxed load per admission | Policy for an admission attempted from this node's own rollback thread: `Refuse` returns `EnterError::RollbackReentrant` before any lock |
| `IsrBridge::try_push/pop` + `trip/take_trips` + `IsrSignal` | 1.5 / core | 80 B, ~2 bus cycles | ISR signal into main loop |
| `IsrSignal::new(opc, reason, value)` | 1.5 / core | 4 B, const | Pack `OP_EMERGENCY_TRIP` / `OP_PULSE` / `OP_PAUSE` |
| `IdlePark::park` (`SpinPark`/firmware `wfi`/`wfe`) | 1.5 / core | structural: 0% CPU by design | 0%-CPU park: `Condvar` on `std`, `wfi`/`wfe` impl on firmware (`wfe` needs `SEVONPEND=1` at boot) |
| `WdtSink::feed` / `NoWdt` | 1.5 / core | structural: no-op on std | Stroke HW WDT on firmware (same `kick()` feeds it) |
| `node.note_pulse_stall(lag_ms)` | 1.5 / std | structural: 1 atomic max | Record missed pulse into `Snapshot` (the pulse fields) + `AnomalyKind::PulseStall` |
| `node.note_memory_kb(used_kb)` + `memory_verdict()` | 3 / std | 1 lock + 1 atomic store | External RSS sample → `MemoryVerdict` (Ok/Soft/Hard) |
| `MemoryWatch` + `MemoryVerdict` | 4 / core | 32 B, `Copy` | Verdict math for firmware |
| `MemoryTrend<N>::sample(used_kb)` / `verdict()` | 4 / core | 32 B level watch + a `104` B ring at `N = 10`, `Copy`, no clock | One structure, both halves: `MemoryReport { level, trend }` — a `Soft` level never hides a `Rising { growth_kb, rate_kb_sec }` window; `with_rate_trip` and `with_noise_kb` set the mark and the noise floor |
| `HandleWatch<N>::sample(probe)` / `note(count)` | 4 / core | the ring plus two `u64`s, no clock, no allocation | Handle/fd/socket leak by derivative; `with_rate_trip` and `with_noise_kb` set the mark and the noise floor |
| `MemoryPolicy::new(soft, hard)` + `note(used)` | 4 / std | pure integer compares | Supervisor verdict: soft drains, hard kills |
| `Supervisor::run_supervised_guard_with_memory(..)` | 4 / std | 1 sampler call / 10 ms tick | Lease + RSS watchdog |
| `Rotation::new(policy)` + `observe(verdict, now)` | 4 / std | pure integer compares, caller clock | Preventive rotation: a soft window of `grace_ms`, then bounded generation retirements |
| `Rotation::handoff(&drain, &mut clock)` / `Supervisor::spawn_successor` | 4 / std | one 64 B digest copy + one spawn | Retire gen N: last verified digest + `generation + 1` |
| `node.transition(&mut s, next, rb, work)` | 2 / std | one enum write | one enum state machine, no flag drift |
| `node.transition_checked(s, rb, work)` + `LegalMove` | 2 / std | compile-time only (E0277) | Closed graphs: illegal edges rejected at compile (E0277) |
| `node.enter_with_priority(prio)` | 2 / std | same band as plain enter | Critical over Background yields cooperatively |
| `Protected::new(res, guard)` + `commit()` | 1 / core | 0 ns (generics) | Resource burns with guard unless committed |
| `node.scoped_sealed(rb, work)` + `ScopeToken` | 2 / std | same as `scoped` | `!Send` seal: thread-leak fails at compile |
| `StaticNode::<I, Q>::build(name)` | 2 / std | same as builder | Capacities validated first in `build()` |
| `gateway::<T>(cap)` + `host.recv()` | 2 / std | send+receive roundtrip (a bare `try_send` is cheaper — the roundtrip is what the bench row measures) | Multiple senders, one receiver channel |
| `RestartTracker::note_death(code, now)` | 4 / std | pure math | Process respawn backoff tracker, caller sleeps |
| `StateDigest` + `take_state()` | 4 / core | 64 B, copy | Hot handoff: memory survives death |
| `NoOrphanGuard` / `OrphanGuard` | 4 / std | trait only | Parent death = child processes reaped (app impl) |
| `node.enter_auto` | 2 / std | atomic sequence ticket minting | Monotonic auto sequence ticket minting |
| `node.admit_slot()` + `SlotPermit` | 2 / std | one compare-exchange: no mutex, no allocation | The HTTP perimeter: one slot per request, four exits (`commit` / `fail` / `cancel` / the declared bare Drop) |
| `node.admit_slot_async()` | 3 / std | one waker parked, 0 % CPU while queued | The same ticket in an async handler: it waits in the node queue when the bulkhead is full |
| `enter_auto_profiled` + `checkpoint_timed` + `commit_profiled` | 2 / std | 1 `Box` at arm + 1 clock read/stage | Stage wall/CPU breakdown (opt-in; default path untouched) |
| `enter_async_auto_profiled` | 3 / std | 1 `Box` + 2 clock reads | Profiled async admission |
| `guard.profile_snapshot()` | 2 / std | 1 wall + 1 CPU read | Mid-flight profile without settling |
| `ConflateSender::pair()` + `publish` / `take_latest` | 4 / std | queue 0 or 1, replacement counted | Latest-value channel (queue 0 or 1), coalescing counted, no `Clone` bound on payload |
| `ExecutionEnvelope::new(..)` + `execution_envelope(env)` + `commit_enveloped(bytes)` | 4 / std | 16 B `Copy` header | Corridor catches too slow/too big and too fast/too small |
| `ExecutionEnvelope::pad_to_floor(us)` / `pad_payload_to_floor(bytes)` | 4 / core | one compare per call, `const` | Raise a value to the declared floor, never shorten one |
| `ExecutionEnvelope::{off, is_off, is_inside, has_underflow, has_overflow, time_verdict, payload_verdict}` | 4 / std | `const fn` header math on one `Copy` value | Inspect a corridor without admitting: `off()`/`is_off()` disable it, `is_inside()` answers the four-bound question, `time_verdict(wall_us)` / `payload_verdict(bytes)` classify one measurement into `TimeVerdict` / `PayloadVerdict` |
| `ProfileHarness` + `HarnessReport` / `run_boundary_harness` | 4 / std | one `Vec` of samples + sort | Deterministic PRNG, min/median/max/jitter/burst matrix, `report.envelope(headroom)` |
| `snapshot.diff(&later)` + `write_summary` | 5 / cold | pure `Copy` math | Counter deltas + memory/queue window (`SnapshotDiff`) |
| `write_triage(&mut out, &snubber::NodeLabel::new(node), &snap)` | 5 / cold | `fmt::Write`, no alloc | One ascii verdict card per node |
| `node_passthrough_enter` | 2 / std canary | lock-free count + unstamped dummy guard | Open-doors transit: lock-free count + unstamped dummy guard, no slots/breaker/`EpochGate`/clock |
| `node_passthrough_scoped` | 2 / std canary | same transit as passthrough enter | Same transit through `scoped()` — work runs, books stay clean |
| `contended_node_enter_threads_6` (6 threads, shared `enter_auto` admit counter) | 2 / std contended | 6-thread saturation | Lock-free admission and lock-free success settle on the packed atomic word: the claim is one compare-exchange and the mutex is never taken on the way in or out |
| `contended_node_scoped_threads_6` (6 threads) | 2 / std contended | 6-thread saturation | Full transactional cycle under contention (entry + work + auto-commit) |
| `contended_gateway_mpsc_threads_6` (6 producers + drain) | 2 / std contended | 6-thread saturation | Bounded multi-producer write under parallel core flood |
| `cross_thread_isr_bridge_push_pop` (two threads) | 1.5 / core | two-thread handoff, no affinity pinning | Lock-free SPSC ring between two OS threads (honest two-thread handoff latency, not an L1-hot loop; the benchmark pins neither thread to a core) |
| `node.enter_async_auto` | 3 / std | 0% CPU waker park | Async admission under bounded concurrency |
| `slot_ticket_admit_async_ready_poll` | 3 / std | one attempt poll, no allocation on the ready path | The ticket's ready admission through the future: the twin of the guard's ready poll, without the rollback body and without the boxed transaction |
| `snubber_slot_ticket_threads_6` (6 threads) | 2 / std contended | 6-thread saturation | The perimeter ticket under the SAME shared admission word the guard uses -- the same book, a lighter settle |
| `node.in_flight()` | 2 / std | one atomic load | The live occupancy: armed guards plus outstanding reservations, read lock-free (no ledger lock) — the depth gauge beside `node.lane_in_flight()` |
| `guard.commit()` (the success settle) | 2 / std | 3 atomic RMWs, no mutex | The slot, the `committed` column and the failure streak settle in the one atomic book |
| `SnubberNodeBuilder::admission_horizon(n)` + `node.admission_horizon()` | 2 / std | one field, one read | The sync backpressure gauge, its own knob: at `n` live admissions the node records one `BufferOverflow` telemetry event (the admission still proceeds, no policy action runs) |
| `guard.settle_async(fut)` | 3 / std | zero lock during await | Commit across `.await` points |
| `TaskConduit` / `TaskHandle` | 2 / std | lock-free atomics | 2-way live steering, pause/resume waker, drafts |
| `PipeDrain` + `ProcessToken` | 4 / std | 44-byte stream | Hardware rollback across process death (`kill -9`) |
| `AuthKey` / `sip_hash_2_4` / `SipHasher` / `ct_eq` | 4 / core | 16 B key + 8 B tag, no allocation | Keyed authentication for a channel that is not private: SipHash-2-4 under a 128-bit key the app mints with the OS CSPRNG (the crate never mints one) |
| `PipeDrain::manual_with_key` / `spawn_with_key` / `drain_sync_with_key` | 4 / std | one key per drain | The authenticated wire (`SNUK`, 48 B): a frame is a token only if its keyed tag verifies |
| `ProcessToken::to_bytes_authenticated` / `write_to_authenticated` | 4 / core / std | 48-byte frame, 8 B tag | Sign a frame instead of writing the plain one |
| `PipeDrain::replayed_arms()` / `take_replayed_tokens()` / `set_replay_policy()` / `RescuedToken::replayed` | 4 / std | one drain lock each | The replay fact: an arm naming an already settled task id (the last `SETTLED_RING_MAX` = 64 settlements) is counted, kept for forensics and marked on the rescued token |
| `PoolLane::replayed_tokens()` / `take_replayed_tokens()` / `set_replay_policy()` | 4 / std | one lane lock each | The same replay fact, seen from the lane: how many arms named an already settled id, what the channel tried to re-arm, and the policy this lane's drain enforces |
| `PoolLane::take_refused_tokens` / `foreign_tokens` / `refused_overflow` | 4 / std | one lane lock each | Authorization: a token naming another lane's namespace is refused, counted and kept — never executed by a supervisor that does not own that hardware |
| `spawn_protocol_child(cmd, key)` | 4 / std | one pipe + one drain | Spawn the child with stdout piped: that pipe is the protocol channel and the returned drain reads it |
| `ProtocolWriter` (+ `stdout` / `stdout_with_key`) | 4 / std | one sink, one wire | The protocol sink of a child: `write_token` / `write_digest` / `flush` |
| `AuthKey::from_env(name)` / `AuthKey::hex()` | 4 / core (`from_env`: std) | 32 hex digits | Key provisioning through the environment, never argv — argv is visible to every process on the machine |
| `PoolLane::allow_rollback_opcodes(list)` / `unauthorized_opcodes()` | 4 / std | one `Arc<[u32]>` read outside the lane lock | The lane's own vocabulary: a token whose opcode is not in the list is refused, counted and kept — the parent never runs a command the lane was not authorized to run |
| `StateDigest::get_u32 / get_u64 / get_bytes` | 4 / core | `Option`, no allocation | Bound-checked readers for the opaque digest: a field that does not fit yields `None`, never a wrapped value — the app owns the layout, so the app checks the bounds |
| `ProcessToken::commit(task)` / `from_bytes` / `to_bytes` | 4 / core | `commit` is `const` | 44-byte wire frame with a CRC32 seal in the payload tail, no allocation |
| `node.snapshot()` + `encode()` | 5 / cold | 512 B, CRC32 | Crash-safe persistence, app-owned flush thread |
| `find_anomalies()` / `assert_no_anomalies!` | 5 / cold | pure `u128` math | CI gate + diagnostics console + `[DIAG 0x…]` bug reports |
| `NodeSet` set | 5 / cold | explicit `&Node` list + saturating aggregates | Multi-node pulse, never a `static` |
| `RankedSet<CAP>::insert(RankedNode::<R>::new(node))` | 5 / cold | fixed `[Option<RankedEntry>; CAP]` | Teardown order pinned by `const RANK` (higher stops first, ties stable) |
| `FlightTape<N>::record_code(epoch, task_id, code)` | 5 / core | 24 B per cell in a fixed array, no allocation, no clock | Last `N` events before a crash |
| `SafeLockExt` (`Mutex::safe_lock(&node)`) | 1 / std | structural: 1 counter on recovery | Poison-tolerant locking: foreign panic recovers the lock, `poison_recoveries` counts each recovery |
| `ClosurePolicy::new(closure)` + `run()` | 2 / alloc | 1 `Box` at construction | Capturing self-healing command: `run()` executes the boxed closure outside the node lock |
| `TransactionHeader { generation, epoch, task_id }` | 1 / core | 24 B `Copy` | Stamped header for trust boundaries |
| `GatewayStats` | 2 / std | plain `Copy` counters | Gateway channel books: `sent` / `admitted` / `shed` / `throttled` (saturating) |
| `ResumeFuture` | 3 / std | 0% CPU waker park | Future resolved by the next directive (pause/resume/cancel) |
| `EnvelopeVerdict`, `crc32_ieee`, `diagnostic_hash`, `scan_anomalies_for_snapshot`, `find_anomalies_for_snapshot`, `write_diagnostic_line`, `write_health` (Layer 5 helpers) | 5 / std (`find_anomalies_for_snapshot`: alloc) | `Copy` verdict / pure fns / `Write` renderers | Frame-envelope verdict types and the anomaly-scan/hash/render helpers the pool and diagnostic layers are built on |
| `LeaseEvent { task_id, stage, kind }` | 3 / std | `Copy` event | Reaper mailbox payload fired by `AsyncLease` drop |
| `run_supervised_guard_with_grace(worker_flag, lease_ms, eof_grace_ms, on_dead_token)` | 4 / std | one reaped child process | Supervised guard with a configurable terminal EOF grace: a slow-flushing child (big buffered stdout) gets more than the default grace before death classification, so an in-flight rescue token is never misreported clean |
| `ProcessToken` / `SnubScanner` (core `drain` module) | 4 / core | 44-byte wire frame | Token parser reachable without `std`: `ProcessToken::commit` / `to_bytes` / `from_bytes` / `from_body_bytes` and the streaming `SnubScanner::push` work on bare metal |
| `PipeDrain::feed` / `finish` / `write_to` (transport) | 4 / std | `feed`: caller-pushed chunks, no reader thread | Chunk transport layered on the core scanner: `feed` takes raw bytes (UART/DMA adapters call it directly), `write_to` requires a `std::io::Write` sink — on bare metal implement the adapter yourself |
| `lane.attach(..)` / `lane.note_death(..)` → `PoolReap` | 4 / std | one lane lock each | One reap: `class` (`Ambush`/`Escape`/`Stillborn`/`Deadlocked`), rescued `token`, next `generation`, last `StateDigest`, per-lane `RestartDecision` (`respawn_delay_ms()`) |
| `PoolConfig::{with_memory, with_eof_grace}` + `WorkerPool::new` | 4 / std | `const` builder | Pool configuration: per-lane soft/hard RSS limits and the terminal EOF grace (default `DEFAULT_EOF_GRACE_MS`) |
| `PoolLane::{next_epoch, pid, counters, idle_ms, expired, memory_verdict, snapshot}` | 4 / std | one short lane lock per call | Lane introspection: next generation ticket (handshake value), current pid, `DrainCounters`, idle time, lease expiry, last `MemoryVerdict`, and a `LaneSnapshot` row |
| `WorkerPool::total_rescued` / `PoolReport::{deadlocked, conserved, healthy, final_generations}` | 4 / std | saturating fold over lane snapshots | Pool-wide rescue count |
| `pool.report()` / `PoolTotals::of(&lanes)` | 4 / std | four short lane locks + one fold | Aggregated row per lineage (`LaneSnapshot`) plus pool-wide sums |
| `pool.expired_lanes(lease_ms)` | 4 / std | one state lock per lane | Lease sweep: names only lanes whose parsed heartbeat froze past the lease |
| `LaneSnapshot` / `PoolTotals` | 4 / std | `Clone` row / `Copy` totals | Rows carry `conserved()` (`ambush+escape+stillborn+deadlocks == reaps`) |
| `DEFAULT_EOF_GRACE_MS` (250 ms) | 4 / std | published const, compile-asserted | Default terminal EOF grace |
| `Supervisor::run_supervised_guard_with_lease_argv(..)` / `..._with_memory_argv(..)` | 4 / std | explicit `&[String]` argv | Argv twins of the lease/RSS watchdogs for tests, embedded launchers and shells that parsed their own command line (index 0 is the program name) |
| `DrainCounters { frames, arms, commits }` | 4 / std | `Copy`, updated per parsed frame | Drain-side frame census: `commits > 0` means the worker settled at least once |
| `TokenRollback` (`fn(RescuedToken)`) | 4 / std | bare fn pointer | Emergency handler invoked in the supervisor when a dead child leaves an armed token |
| `ProfiledEnterFuture` | 3 / std (opt-in) | 1 `Box` + clock reads | Future returned by `enter_async_auto_profiled`: same waker parking |
| `backpressure_of(&EnterError)` | 2 / std | pure | `Some(Backpressure)` (retry-after + queue depth) for capacity refusals, `None` when retrying cannot help |
| `Backpressure::jittered(pct, salt)` + `jitter_ms(base, pct, salt)` | 2 / core | pure integer math (SplitMix64 finalizer), no RNG, no clock | Spreads retries inside a symmetric ±`pct`% band |
| `AimdLimit::new(init, min, max, step, keep_pct)` + `on_success` / `on_pressure` | 2 / core | 16 B, two integer ops per window | Ceiling that finds the sustainable limit: `+step` per clean window, keep `pct`% per pressure window, floored at `min` |
| `GatewaySender<T>` / `GatewayHost<T>` | 2 / std | sender `Clone` | Channel gateway endpoints from `gateway(capacity)`: signed depth books, HWM/LWM throttle |
| `PipeDrain::take_armed_all()` / `ARMED_SLOTS_MAX` | 4 / std | one table per pipe, ≤ 64 entries | Rescue every transaction that was open at death — a second arm can no longer erase the first one's pending rescue; the 65th concurrent arm on one pipe is REFUSED and counted (`arm_overflow()`) and loses its rescue |
| `REFUSED_SLOTS_MAX` (64) | 4 / std | const, published ceiling | The refused-token list of one lane: the newest 64 are kept, the rest are dropped and counted (`PoolLane::refused_overflow()`) — a child that floods the pipe cannot eat the supervisor's memory |
| `TOKEN_DATA_LEN` (24) / `TOKEN_CRC_OFFSET` (24) | 4 / core | const, compile-asserted | The payload is 24 B of app data + a 4 B frame seal (CRC32 over the body) |
| `TOKEN_MAGIC` / `SNAPSHOT_MAGIC` | 4 + 5 / core | `[u8; 4]` (`SNUB` / `SNAP`) | Two wire formats, two magics: the 44-byte token frame and the 512-byte snapshot header must never be mistaken for each other |
| `LANE_SHIFT` (48) / `TASK_LOCAL_MASK` | 4 / core | published consts | Task-id packing: `lane << LANE_SHIFT \| (local & TASK_LOCAL_MASK)` |
| `STATE_LEN` (64) | 4 / core | const, compile-asserted | Size of `StateDigest` |
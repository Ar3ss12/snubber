//! WHO DOES THE WORK TAKES THE SLOT -- and the traps that break it.
//!
//! A careless caller wraps the wrong thing in a scope. The classic one:
//! "I need to start a background worker safely -- I'll wrap the launch
//! in `scoped`!". The caller takes the slot, the worker runs INSIDE the
//! scope, and the scope ends: the slot comes back while the worker is
//! still working. The bulkhead now LIES -- it says "one free slot" while
//! a second worker is alive.
//!
//! The crate's law is one line: **the entity that does the work takes
//! the slot**. There are three honest shapes, and this file pins all
//! three, plus the trap that breaks them:
//!
//! | shape | the slot is held | the ceiling bounds |
//! |---|---|---|
//! | `enter_auto` / `enter_erased_auto` (HOLDING) | until commit/abort/drop | LIVE work |
//! | `arm_probe_auto` (PROBE) | only the ROLLBACK | concurrent ADMISSIONS |
//! | `spawn_guarded` (HOLDING + leash) | the whole worker | LIVE workers |
//!
//! The trap (the caller takes the slot, the worker runs free) is measured
//! here too: a trap that is not measured is a trap nobody believes.

use snubber::{EnterError, ErasedGuard, HoldingSlot, ProbeSlot, SnubberError, SnubberNode};
use std::sync::mpsc::channel;

#[test]
fn the_scope_trap_frees_the_slot_while_the_worker_still_runs() {
    let node = SnubberNode::builder("scope/trap").max_in_flight(1).build();
    let (running_tx, running_rx) = channel::<()>();
    let (stop_tx, stop_rx) = channel::<()>();

    {
        // THE TRAP: the CALLER takes the slot, the WORKER runs inside the
        // scope. The scope ends first -- the slot comes back -- and the
        // worker is still working.
        let _ = node.scoped(|| {}, {
            let running_tx = running_tx.clone();
            move || {
                std::thread::spawn(move || {
                    let _ = running_tx.send(());
                    let _ = stop_rx.recv();
                });
                Ok::<(), &'static str>(())
            }
        });
        assert_eq!(
            node.in_flight(),
            0,
            "the scope ended: the slot is free again"
        );
        running_rx
            .recv()
            .expect("the worker is running -- the handshake, not a sleep");
        assert_eq!(
            node.in_flight(),
            0,
            "...and the bulkhead says ONE FREE SLOT while the worker still runs: \
             that is the trap, measured"
        );
        stop_tx.send(()).expect("release the worker");
    }
}

#[test]
fn the_worker_that_takes_its_own_slot_is_the_only_honest_shape() {
    let node = SnubberNode::builder("scope/worker")
        .max_in_flight(1)
        .build();
    let (running_tx, running_rx) = channel::<()>();
    let (stop_tx, stop_rx) = channel::<()>();

    let worker_node = node.clone();
    let handle = std::thread::spawn(move || {
        // THE FIX: the WORKER admits itself. It holds the slot for as
        // long as it works.
        let guard = worker_node
            .enter_auto(|| {})
            .expect("the worker takes its own slot");
        let _ = running_tx.send(());
        let _ = stop_rx.recv();
        guard.commit();
    });

    running_rx.recv().expect("the worker is running");
    assert_eq!(
        node.in_flight(),
        1,
        "the slot is held by the worker that does the work"
    );
    // A second worker is refused: the ceiling is honest.
    let err = match node.enter_auto(|| {}) {
        Ok(_) => panic!("the slot is taken: the admission must be refused"),
        Err(err) => err,
    };
    assert_eq!(err, EnterError::BulkheadFull);

    stop_tx.send(()).expect("release the worker");
    handle.join().expect("the worker finishes");
    assert_eq!(node.in_flight(), 0, "the worker gave the slot back");
}

#[test]
fn the_probe_admission_does_not_hold_the_slot() {
    // The PROBE shape: the admission is a PROBE -- the slot is released
    // at admission and the guard owns the ROLLBACK only. The ceiling
    // bounds concurrent ADMISSIONS, never live probe workers.
    let node = SnubberNode::builder("scope/probe").max_in_flight(1).build();
    let guard: ErasedGuard<ProbeSlot> = node.arm_probe_auto(|| {}).expect("the probe is admitted");
    assert_eq!(
        node.in_flight(),
        0,
        "a probe releases its slot at admission: it owns the rollback, not the slot"
    );
    // A second probe is admitted -- the ceiling counts ADMISSIONS.
    let second: ErasedGuard<ProbeSlot> = node
        .arm_probe_auto(|| {})
        .expect("the second probe is admitted");
    guard.commit();
    second.commit();
}

#[test]
fn the_holding_admission_bounds_live_work() {
    // The HOLDING shape: the slot is booked until the settle, so
    // `max_in_flight(N)` really bounds N LIVE transactions.
    let node = SnubberNode::builder("scope/holding")
        .max_in_flight(1)
        .build();
    let guard: ErasedGuard<HoldingSlot> = node
        .enter_erased_auto(|| {})
        .expect("the holding admission is admitted");
    assert_eq!(node.in_flight(), 1, "the slot is booked until the settle");
    let err = match node.enter_erased_auto(|| {}) {
        Ok(_) => panic!("the slot is taken: the admission must be refused"),
        Err(err) => err,
    };
    assert_eq!(err, EnterError::BulkheadFull);
    guard.commit();
    assert_eq!(node.in_flight(), 0, "the settle gave the slot back");
}

#[test]
fn spawn_guarded_holds_the_slot_for_the_whole_worker() {
    let node = SnubberNode::builder("scope/spawn").max_in_flight(1).build();
    // The first worker HOLDS the slot while it works: a handshake, never
    // a sleep -- the second worker must meet a slot that is really taken.
    let (holding_tx, holding_rx) = channel::<()>();
    let (release_tx, release_rx) = channel::<()>();
    let (first, _handle) = node.spawn_guarded(
        || {},
        0u64,
        move |_conduit: snubber::TaskConduit<u64, ()>| {
            let _ = holding_tx.send(());
            let _ = release_rx.recv();
        },
    );
    holding_rx
        .recv()
        .expect("the first worker holds the slot -- the handshake, not a sleep");
    assert_eq!(node.in_flight(), 1, "the live worker holds the slot");

    // The second worker is refused INSIDE its own thread: the join says
    // why. `spawn_guarded` binds thread + guard + leash in ONE call, so
    // the ceiling bounds LIVE workers.
    let (second, _handle2) =
        node.spawn_guarded(|| {}, 0u64, |_conduit: snubber::TaskConduit<u64, ()>| {});
    let second = second.join().expect("the second worker joins");
    assert!(
        matches!(
            second,
            Err(SnubberError::Admission(EnterError::BulkheadFull))
        ),
        "the second worker must be refused, got {second:?}"
    );

    release_tx.send(()).expect("release the first worker");
    first
        .join()
        .expect("the first worker joins")
        .expect("admitted");
    assert_eq!(node.in_flight(), 0, "the slot came back with the worker");
}

#[test]
fn a_worker_that_arms_per_iteration_floods_the_telemetry() {
    // Rule 1 of the canonical recipe: ONE guard per RUN, settled once.
    // A worker that arms per loop iteration does not break the crate --
    // it floods the flight recorder and the `total_started` column, and
    // the mistake must be MEASURABLE.
    let node = SnubberNode::builder("scope/per_iteration").build();
    const ITERATIONS: u64 = 20;
    for _ in 0..ITERATIONS {
        let guard = node.arm_probe_auto(|| {}).expect("admitted");
        guard.commit();
    }
    let stats = node.stats();
    assert_eq!(
        stats.total_started, ITERATIONS,
        "twenty arms are twenty starts: the cost of the mistake is visible"
    );
    assert_eq!(node.in_flight(), 0, "every probe gave its slot back");
}

//! Concurrent rollback bodies: the phase view must be PER BODY.
//!
//! Finding F-23 (mixed telemetry in `RollbackPhase` under
//! `max_in_flight > 1`): the node kept `epoch`, `task_id` and the clock
//! stamp as three NODE-GLOBAL scalars. Every new body overwrote the
//! identity, and the stamp was written once per busy period and never
//! cleared — so with several bodies in flight:
//!
//! * the watchdog could read body A's AGE next to body B's TASK ID
//!   (the age of the hung body, the identity of the newest one);
//! * a body that inherited a settled body's stamp looked stalled without
//!   ever running long.
//!
//! The fix is a registry of LIVE bodies: the view answers with the OLDEST
//! live body, and its age and its identity come from the SAME record.
//! These tests pin that law from OUTSIDE the crate; the unit tests in
//! `src/node.rs` pin the same law on the private stamp API.
//!
//! No assertion lives inside a rollback body: the library swallows a
//! panic there, so every body publishes its arrival over a channel and
//! the test thread — whose panic is NOT swallowed — reads it.

use snubber::watchdog::{
    poll_rollback, poll_rollback_all, poll_rollback_all_node, poll_rollback_node,
};
use snubber::SnubberNode;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::thread::JoinHandle;
use std::time::Duration;

/// How long a test waits for a body to announce itself.
const WAIT: Duration = Duration::from_secs(10);

/// The budget the node is armed with (ms).
///
/// The margins below are wide on purpose: the SURVIVOR's age must stay
/// under the budget (it is young — it inherited nothing), while the
/// SETTLED body's stale age must be over it (that is what the pre-fix
/// mirror reported). Miri's thread handoffs cost real milliseconds, so
/// its budget is the looser one.
#[cfg(not(miri))]
const BUDGET_MS: u64 = 1_500;
#[cfg(miri)]
const BUDGET_MS: u64 = 2_000;

/// How long the FIRST body holds the clock before it settles (ms).
#[cfg(not(miri))]
const HOLD_MS: u64 = 2_200;
#[cfg(miri)]
const HOLD_MS: u64 = 3_200;

/// How long the SURVIVOR has been alive when the view is read (ms).
#[cfg(not(miri))]
const TAIL_MS: u64 = 400;
#[cfg(miri)]
const TAIL_MS: u64 = 400;

/// One rollback body that parks until the test releases it.
struct Parked {
    /// Fires when the body is INSIDE (it announced itself).
    entered: Receiver<()>,
    /// Lets the body return.
    release: Sender<()>,
    handle: JoinHandle<()>,
}

/// Arm a body that parks until it is released.
///
/// The body runs on the implicit-drop path: `drop(guard)` settles the
/// transaction and the rollback runs there, OUTSIDE the ledger lock.
fn park_body(node: &SnubberNode, epoch: u64, task_id: u64) -> Parked {
    let (entered_tx, entered_rx) = channel::<()>();
    let (release_tx, release_rx) = channel::<()>();
    let node = node.clone();
    let handle = std::thread::spawn(move || {
        let guard = node
            .enter(epoch, task_id, move || {
                let _ = entered_tx.send(());
                let _ = release_rx.recv();
            })
            .expect("the admission takes a slot");
        drop(guard); // implicit settle: the parked body runs HERE
    });
    Parked {
        entered: entered_rx,
        release: release_tx,
        handle,
    }
}

impl Parked {
    /// Wait until the body is inside.
    fn wait_until_inside(&self) {
        self.entered
            .recv_timeout(WAIT)
            .expect("the rollback body started");
    }

    /// Let the body return and wait for its thread.
    fn release(self) {
        let _ = self.release.send(());
        self.handle.join().expect("the worker thread finished");
    }
}

/// The hung body must be named with ITS OWN identity, not with the
/// newest body's: the pre-fix mirror overwrote `epoch`/`task_id` on
/// every `begin`, so the verdict mixed body A's age with body B's id.
#[test]
fn the_watchdog_names_the_hung_body_not_the_newest_one() {
    let node = SnubberNode::builder("phase/hung-identity")
        .max_in_flight(16)
        .rollback_budget_ms(BUDGET_MS)
        .build();

    // Body A: parks until the test releases it (it never returns on its own).
    let hung = park_body(&node, 1, 11);
    hung.wait_until_inside();

    // Body B: comes and goes while A is still parked.
    let passing = park_body(&node, 2, 22);
    passing.wait_until_inside();
    passing.release();

    // The observer: A outlived the budget the node armed.
    std::thread::sleep(Duration::from_millis(BUDGET_MS + 200));
    let stall = poll_rollback_node(&node).expect("the hung body outlived the budget");
    assert_eq!(
        (stall.epoch, stall.task_id),
        (1, 11),
        "the verdict must name the body that is actually hanging: {stall:?}"
    );
    assert!(
        stall.elapsed_ms > BUDGET_MS,
        "the verdict reports the measured age: {stall:?}"
    );

    let phase = node.rollback_phase();
    assert_eq!(
        (phase.epoch, phase.task_id),
        (1, 11),
        "the phase view agrees with the verdict: {phase:?}"
    );
    assert_eq!(
        phase.untracked, 0,
        "the registry held both bodies: {phase:?}"
    );

    hung.release();
    let calm = node.rollback_phase();
    assert!(!calm.active, "no body, no phase: {calm:?}");
    assert_eq!((calm.epoch, calm.task_id), (0, 0), "no body, no identity");
}

/// A settled body must not lend its age to the next one.
///
/// The pre-fix stamp was written once per busy period and never cleared,
/// so a body that began while another one was still alive inherited the
/// FIRST body's start — and looked stalled without ever running long.
#[test]
fn a_settled_body_does_not_lend_its_age_to_the_next_one() {
    let node = SnubberNode::builder("phase/no-inherited-age")
        .max_in_flight(16)
        .rollback_budget_ms(BUDGET_MS)
        .build();

    // Body A: the first body of the busy period. It stamps the clock.
    let first = park_body(&node, 1, 11);
    first.wait_until_inside();

    // Body K: begins while A is alive, and outlives it. It is the oldest
    // LIVE body afterwards, and it is YOUNG — the view must say so.
    std::thread::sleep(Duration::from_millis(HOLD_MS - TAIL_MS));
    let survivor = park_body(&node, 2, 22);
    survivor.wait_until_inside();

    // A settles: the busy period never reaches zero, so the pre-fix
    // stamp stayed on A's start.
    std::thread::sleep(Duration::from_millis(TAIL_MS));
    first.release();

    // Body C: begins now. Under the pre-fix mirror it inherited A's
    // stamp — A's age, C's identity, a stall that never happened.
    let newcomer = park_body(&node, 3, 33);
    newcomer.wait_until_inside();
    newcomer.release();

    let phase = node.rollback_phase();
    assert!(phase.active, "the survivor is still running: {phase:?}");
    assert_eq!(
        (phase.epoch, phase.task_id),
        (2, 22),
        "the oldest LIVE body is named: {phase:?}"
    );
    assert!(
        phase.elapsed_ms < BUDGET_MS,
        "the survivor is young — it must not inherit the settled body's age: {phase:?}"
    );
    assert_eq!(
        poll_rollback_node(&node),
        None,
        "no body is over its budget, so there is no verdict"
    );
    assert_eq!(
        poll_rollback(&node, BUDGET_MS),
        None,
        "a caller's threshold finds the same: no stall"
    );

    survivor.release();
    let calm = node.rollback_phase();
    assert!(!calm.active, "every body settled: {calm:?}");
    assert_eq!(calm.elapsed_ms, 0, "no body, no age");
    assert_eq!(
        calm.stalls, 1,
        "only the body that really ran long books an overrun — the newcomer \
         inherits nothing: {calm:?}"
    );
}

/// The clock follows the SURVIVOR: when the oldest body settles, the view
/// names the next-oldest live body — with that body's own identity and
/// that body's own (fresh) age.
#[test]
fn the_identity_follows_the_survivor() {
    let node = SnubberNode::builder("phase/follows-survivor")
        .max_in_flight(16)
        .rollback_budget_ms(BUDGET_MS)
        .build();

    let older = park_body(&node, 1, 11);
    older.wait_until_inside();
    let younger = park_body(&node, 2, 22);
    younger.wait_until_inside();

    let phase = node.rollback_phase();
    assert_eq!(
        (phase.epoch, phase.task_id),
        (1, 11),
        "the oldest live body owns the view: {phase:?}"
    );

    older.release();
    let phase = node.rollback_phase();
    assert!(phase.active, "the younger body still runs: {phase:?}");
    assert_eq!(
        (phase.epoch, phase.task_id),
        (2, 22),
        "the clock follows the survivor: {phase:?}"
    );
    assert!(
        phase.elapsed_ms < BUDGET_MS,
        "the survivor is timed from ITS OWN start: {phase:?}"
    );

    younger.release();
    let calm = node.rollback_phase();
    assert!(!calm.active, "no body, no phase: {calm:?}");
}

/// Many bodies at once: the view names ONE of them — the oldest — and
/// keeps naming it while the others come and go. The pre-fix mirror
/// named whichever body started LAST.
#[test]
fn many_concurrent_bodies_never_mix_their_identities() {
    const BODIES: usize = 8;
    let node = SnubberNode::builder("phase/many-bodies")
        .max_in_flight(16)
        .rollback_budget_ms(BUDGET_MS)
        .build();

    let mut handles = Vec::new();
    let mut entered = Vec::new();
    let mut releases = Vec::new();
    let mut go = Vec::new();
    for index in 0..BODIES {
        let node = node.clone();
        let (go_tx, go_rx) = channel::<()>();
        let (entered_tx, entered_rx) = channel::<()>();
        let (release_tx, release_rx) = channel::<()>();
        let epoch = index as u64 + 1;
        handles.push(std::thread::spawn(move || {
            let _ = go_rx.recv();
            let guard = node
                .enter(epoch, epoch, move || {
                    let _ = entered_tx.send(());
                    let _ = release_rx.recv();
                })
                .expect("the admission takes a slot");
            drop(guard);
        }));
        go.push(go_tx);
        entered.push(entered_rx);
        releases.push(release_tx);
    }

    // Admit them one at a time, so the order is known: body 1 is the
    // oldest, body 8 the newest.
    for index in 0..BODIES {
        go[index].send(()).expect("the body is waiting");
        entered[index]
            .recv_timeout(WAIT)
            .expect("the rollback body started");
    }

    let phase = node.rollback_phase();
    assert!(phase.active, "all eight bodies run: {phase:?}");
    assert_eq!(
        phase.untracked, 0,
        "the registry holds every live body: {phase:?}"
    );
    assert_eq!(
        (phase.epoch, phase.task_id),
        (1, 1),
        "the OLDEST live body is named, not the newest: {phase:?}"
    );

    // Let every body but the oldest settle: the view keeps naming the
    // oldest LIVE body.
    for release in releases.iter().skip(1) {
        let _ = release.send(());
    }
    for handle in handles.drain(1..) {
        handle.join().expect("the worker thread finished");
    }
    let phase = node.rollback_phase();
    assert!(phase.active, "the oldest body is still running: {phase:?}");
    assert_eq!(
        (phase.epoch, phase.task_id),
        (1, 1),
        "the oldest live body is still named: {phase:?}"
    );

    let _ = releases[0].send(());
    let oldest = handles.remove(0);
    oldest.join().expect("the worker thread finished");
    let calm = node.rollback_phase();
    assert!(!calm.active, "every body settled: {calm:?}");
    assert_eq!(calm.untracked, 0, "nothing was dropped from the registry");
}

/// A body that PANICS must not freeze its registry slot.
///
/// The release lives in the RAII guard, not in a line after the body:
/// `RollbackStamp::drop` calls `close()`, which frees the slot while the
/// unwind is still running. A slot frozen in `SLOT_LIVE` would keep
/// naming a settled transaction forever.
#[test]
fn a_panicking_body_releases_its_slot() {
    let node = SnubberNode::builder("phase/panic-releases")
        .max_in_flight(1)
        .rollback_budget_ms(BUDGET_MS)
        .build();

    let guard = node
        .enter(1, 1, || panic!("the rollback body panics"))
        .expect("slot free");
    // The crate swallows a panicking body under `std`; either way the
    // unwind passes the stamp, so the slot comes home.
    guard.abort("downstream failed");

    let phase = node.rollback_phase();
    assert!(
        !phase.active,
        "the slot came home with the unwind: {phase:?}"
    );
    assert!(
        node.rollback_bodies().is_empty(),
        "no body is left registered: {:?}",
        node.rollback_bodies()
    );
    assert!(
        node.bulkhead_has_room(),
        "the bulkhead slot was released too"
    );
}

/// The registry covers every body the BULKHEAD can hold: a node built
/// for sixteen in-flight transactions names all sixteen of them, so no
/// stuck body is invisible to the observer and `untracked` stays zero.
#[test]
fn the_registry_covers_every_body_the_bulkhead_can_hold() {
    const SLOTS: usize = 16;
    let node = SnubberNode::builder("phase/covers-bulkhead")
        .max_in_flight(SLOTS)
        .rollback_budget_ms(BUDGET_MS)
        .build();

    let mut handles = Vec::new();
    let mut entered = Vec::new();
    let mut releases = Vec::new();
    let mut go = Vec::new();
    for index in 0..SLOTS {
        let node = node.clone();
        let (go_tx, go_rx) = channel::<()>();
        let (entered_tx, entered_rx) = channel::<()>();
        let (release_tx, release_rx) = channel::<()>();
        let epoch = index as u64 + 1;
        handles.push(std::thread::spawn(move || {
            let _ = go_rx.recv();
            let guard = node
                .enter(epoch, epoch, move || {
                    let _ = entered_tx.send(());
                    let _ = release_rx.recv();
                })
                .expect("the admission takes a slot");
            drop(guard);
        }));
        go.push(go_tx);
        entered.push(entered_rx);
        releases.push(release_tx);
    }

    // Admit them one at a time, so the order is known.
    for index in 0..SLOTS {
        go[index].send(()).expect("the body is waiting");
        entered[index]
            .recv_timeout(WAIT)
            .expect("the rollback body started");
    }

    let phase = node.rollback_phase();
    assert_eq!(
        phase.untracked, 0,
        "the registry covers every body the bulkhead can hold: {phase:?}"
    );
    let bodies = node.rollback_bodies();
    assert_eq!(
        bodies.len(),
        SLOTS,
        "every live body is named: {} of {SLOTS}",
        bodies.len()
    );
    assert_eq!(
        (bodies[0].epoch, bodies[0].task_id),
        (1, 1),
        "the oldest body comes first: {bodies:?}"
    );
    assert_eq!(
        (bodies[SLOTS - 1].epoch, bodies[SLOTS - 1].task_id),
        (SLOTS as u64, SLOTS as u64),
        "the newest body is named too: {bodies:?}"
    );

    for release in releases.iter() {
        let _ = release.send(());
    }
    for handle in handles {
        handle.join().expect("the worker thread finished");
    }
    assert!(
        node.rollback_bodies().is_empty(),
        "every body settled, the list is empty"
    );
}

/// The multi-body view: EVERY hung body is named, each with its own task
/// id and its own age. The slot array is what makes that possible — one
/// node-global identity could only ever name the last writer.
#[test]
fn every_hung_body_is_named_apart() {
    let node = SnubberNode::builder("phase/every-hung-body")
        .max_in_flight(16)
        .rollback_budget_ms(BUDGET_MS)
        .build();

    let first = park_body(&node, 1, 11);
    first.wait_until_inside();
    let second = park_body(&node, 2, 22);
    second.wait_until_inside();

    // Both bodies outlived the budget the node armed.
    std::thread::sleep(Duration::from_millis(BUDGET_MS + 200));
    let all = poll_rollback_all_node(&node);
    assert_eq!(all.len(), 2, "both hung bodies are named: {all:?}");
    assert_eq!(
        (all[0].epoch, all[0].task_id),
        (1, 11),
        "the OLDEST body comes first: {all:?}"
    );
    assert_eq!(
        (all[1].epoch, all[1].task_id),
        (2, 22),
        "each verdict names the body it measures: {all:?}"
    );
    assert!(
        all[0].elapsed_ms >= all[1].elapsed_ms,
        "the first verdict is the oldest one: {all:?}"
    );

    // The single verdict is the OLDEST entry of the list.
    let single = poll_rollback_node(&node).expect("the oldest body is over the budget");
    assert_eq!(
        (single.epoch, single.task_id),
        (all[0].epoch, all[0].task_id),
        "one verdict and a list must agree on the oldest body: {single:?} vs {all:?}"
    );

    first.release();
    second.release();
    assert!(
        poll_rollback_all_node(&node).is_empty(),
        "no body left, no verdict"
    );
}

/// A body INSIDE its budget is not named: the list is the set of the
/// bodies that are really late, not the set of the bodies that run.
#[test]
fn a_body_inside_the_budget_is_not_named() {
    let node = SnubberNode::builder("phase/inside-budget")
        .max_in_flight(16)
        .rollback_budget_ms(BUDGET_MS)
        .build();

    let hung = park_body(&node, 1, 11);
    hung.wait_until_inside();
    std::thread::sleep(Duration::from_millis(BUDGET_MS + 200));

    // A body that starts NOW is inside its budget, whatever else is late.
    let fresh = park_body(&node, 2, 22);
    fresh.wait_until_inside();

    let all = poll_rollback_all_node(&node);
    assert_eq!(
        all.len(),
        1,
        "only the body that is really late is named: {all:?}"
    );
    assert_eq!(
        (all[0].epoch, all[0].task_id),
        (1, 11),
        "the late body is named: {all:?}"
    );
    assert_eq!(
        poll_rollback_all(&node, 0).len(),
        0,
        "no threshold, no verdict"
    );
    assert_eq!(
        poll_rollback_all(&node, BUDGET_MS * 10).len(),
        0,
        "a looser threshold names nobody"
    );

    fresh.release();
    hung.release();
}

/// The node's own list: every live body, oldest first, and a settled body
/// leaves it at once.
#[test]
fn the_node_lists_every_live_body_itself() {
    let node = SnubberNode::builder("phase/node-list")
        .max_in_flight(16)
        .rollback_budget_ms(BUDGET_MS)
        .build();

    assert!(node.rollback_bodies().is_empty(), "no body, no list");

    let first = park_body(&node, 1, 11);
    first.wait_until_inside();
    let second = park_body(&node, 2, 22);
    second.wait_until_inside();

    let bodies = node.rollback_bodies();
    assert_eq!(bodies.len(), 2, "both bodies are listed: {bodies:?}");
    assert_eq!(
        (bodies[0].epoch, bodies[0].task_id),
        (1, 11),
        "the oldest body comes first: {bodies:?}"
    );
    assert_eq!(
        (bodies[1].epoch, bodies[1].task_id),
        (2, 22),
        "each entry names its own body: {bodies:?}"
    );

    first.release();
    let bodies = node.rollback_bodies();
    assert_eq!(
        bodies.len(),
        1,
        "a settled body leaves the list: {bodies:?}"
    );
    assert_eq!(
        (bodies[0].epoch, bodies[0].task_id),
        (2, 22),
        "the survivor is the oldest live body: {bodies:?}"
    );

    second.release();
    assert!(
        node.rollback_bodies().is_empty(),
        "every body settled, the list is empty"
    );
}

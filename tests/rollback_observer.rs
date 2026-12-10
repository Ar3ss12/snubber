//! The rollback-stall observer must not walk the registry when the
//! clock is unarmed: a node built without `rollback_budget_ms` carries no
//! clock stamp, so no body can ever be late -- the observer must return
//! empty WITHOUT allocating.
//!
//! Allocation counting cannot run under Miri (same as `guard_alloc_budget`).

use snubber::watchdog::poll_rollback_all;
use snubber::SnubberNode;
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::JoinHandle;

thread_local! {
    static ALLOCS: Cell<usize> = const { Cell::new(0) };
}

fn count() {
    let _ = ALLOCS.try_with(|cell| cell.set(cell.get() + 1));
}

struct Counting;

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ptr = System.alloc(layout);
        if !ptr.is_null() {
            count();
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        System.dealloc(ptr, layout);
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let out = System.realloc(ptr, layout, new_size);
        if !out.is_null() {
            count();
        }
        out
    }
}

#[global_allocator]
static ALLOC: Counting = Counting;

fn allocs() -> usize {
    ALLOCS.with(Cell::get)
}

/// A node with a rollback body that is RUNNING: the body blocks until the
/// returned sender is fired, so the registry holds a live body while the
/// observer reads it.
fn live_body(node: &SnubberNode) -> (Receiver<()>, Sender<()>, JoinHandle<()>) {
    let (started_tx, started_rx) = mpsc::channel::<()>();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let worker_node = node.clone();
    let worker = std::thread::spawn(move || {
        let guard = worker_node
            .enter(1, 1, move || {
                let _ = started_tx.send(());
                let _ = release_rx.recv();
            })
            .expect("admit");
        // The rollback body runs HERE -- and blocks.
        drop(guard);
    });
    (started_rx, release_tx, worker)
}

#[test]
fn an_unarmed_node_makes_the_observer_allocate_nothing() {
    let node = SnubberNode::builder("obs/unarmed").build(); // no rollback_budget_ms
    let (started, release, worker) = live_body(&node);
    started.recv().expect("the body is running");

    let before = allocs();
    let late = poll_rollback_all(&node, 5_000);
    let after = allocs();

    assert!(late.is_empty(), "an unarmed node can name no late body");
    assert_eq!(
        after - before,
        0,
        "the observer must not walk the registry on an unarmed node"
    );

    release.send(()).expect("release the body");
    worker.join().expect("the worker");
}

#[test]
fn an_armed_node_makes_the_observer_walk_the_registry() {
    // The counter must SEE the allocation, or the test above proves nothing.
    let node = SnubberNode::builder("obs/armed")
        .rollback_budget_ms(1_000)
        .build();
    let (started, release, worker) = live_body(&node);
    started.recv().expect("the body is running");

    let before = allocs();
    let _ = poll_rollback_all(&node, 5_000);
    let after = allocs();

    assert!(
        after > before,
        "the observer must walk the registry when the clock is armed"
    );

    release.send(()).expect("release the body");
    worker.join().expect("the worker");
}

//! A NODE HANDLE is not a node: `clone()` shares the books.
//!
//! `SnubberNode::clone()` is one `Arc` bump -- a HANDLE, not a second
//! node. That is what makes the cheap handle possible (a worker, a
//! supervisor and a reaper can all hold the same perimeter), and it is
//! also a trap: a caller who writes
//!
//! ```rust
//! let worker = node.clone();   // "a node for the worker"
//! ```
//!
//! expecting an INDEPENDENT perimeter gets a second NAME for the SAME
//! bulkhead. Two "nodes" then share one ceiling, one breaker and one
//! set of books -- and a dashboard that registers both names shows one
//! node twice.
//!
//! The honest way to get a second perimeter is a second `build()`. These
//! tests pin the difference, because a handle that looks like a node is
//! the kind of mistake that only shows up as "the limit is not what I
//! set".

use snubber::{EnterError, SnubberNode};

#[test]
fn a_cloned_node_shares_the_bulkhead_and_the_books() {
    let node = SnubberNode::builder("handle/shared")
        .max_in_flight(1)
        .build();
    let handle = node.clone();

    // The handle admits into the SAME perimeter.
    let guard = handle.enter_auto(|| {}).expect("the handle is the node");
    assert_eq!(node.in_flight(), 1, "the handle shares the occupancy");
    assert_eq!(
        handle.in_flight(),
        1,
        "one bulkhead, two handles: the ceiling is PER NODE"
    );

    // The ceiling is the SAME ceiling: the second handle is refused.
    let err = match node.enter_auto(|| {}) {
        Ok(_) => panic!("the slot is taken: the handle must meet the same ceiling"),
        Err(err) => err,
    };
    assert_eq!(err, EnterError::BulkheadFull);

    guard.commit();
    assert_eq!(
        node.in_flight(),
        0,
        "one settle gave the slot back to BOTH handles"
    );

    // The books are shared too: the commit is visible from the original.
    assert_eq!(node.stats().committed, 1);
    assert_eq!(
        handle.stats().committed,
        1,
        "the handle reads the SAME books: it is not a second recorder"
    );
}

#[test]
fn two_built_nodes_are_independent_perimeters() {
    let first = SnubberNode::builder("handle/first")
        .max_in_flight(1)
        .build();
    let second = SnubberNode::builder("handle/second")
        .max_in_flight(1)
        .build();

    // Filling the first does NOT fill the second: two builds, two ceilings.
    let guard = first.enter_auto(|| {}).expect("the first node is admitted");
    assert_eq!(first.in_flight(), 1);
    assert_eq!(
        second.in_flight(),
        0,
        "a second BUILD is a second perimeter"
    );

    let second_guard = second
        .enter_auto(|| {})
        .expect("the second node is admitted");
    assert_eq!(second.in_flight(), 1, "the ceilings are independent");

    guard.commit();
    second_guard.commit();
    assert_eq!(first.stats().committed, 1);
    assert_eq!(second.stats().committed, 1);
    assert_ne!(
        first.name().as_str(),
        second.name().as_str(),
        "two nodes must be distinguishable in the dashboard"
    );
}

#[test]
fn a_handle_keeps_the_node_alive_after_the_original_is_dropped() {
    // The other half of the handle law: a handle is a REFCOUNT, so the
    // perimeter outlives the handle that created it. A worker that holds
    // the only remaining handle keeps the node's books alive -- and the
    // bulkhead keeps counting.
    let (tx, rx) = std::sync::mpsc::channel::<()>();
    let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
    let node = SnubberNode::builder("handle/keepalive")
        .max_in_flight(1)
        .build();
    let handle = node.clone();
    let worker = std::thread::spawn(move || {
        let guard = handle.enter_auto(|| {}).expect("admitted");
        tx.send(()).expect("the worker holds the slot");
        done_rx.recv().expect("release");
        guard.commit();
    });
    rx.recv().expect("the worker is inside");
    // The ORIGINAL handle is gone: the worker thread holds the last one,
    // so the perimeter -- and its books -- stay alive with it.
    drop(node);
    done_tx.send(()).expect("release the worker");
    worker.join().expect("the worker joins");
}

//! Visibility: what the node can SEE about the reaper's work.
//!
//! Two holes, both measured and both closed here:
//!
//! * the LEASE side -- a delivery the reaper dropped without
//!   compensating used to look EXACTLY like a compensated one (the slot
//!   came home either way). Now the reaper SAYS SO, and the node counts
//!   both outcomes;
//! * the RESOURCE side -- the hand-off loss used to live only in the
//!   sender's counter, and a resource whose teardown was still running
//!   was invisible to the shutdown barrier.

use snubber::{AsyncResource, FaultKind, LeaseChannel, ResourceChannel, ResourceSend, SnubberNode};

/// A node with a bounded reaper mailbox.
///
/// The mailbox capacity and the bulkhead are SEPARATE ceilings: the
/// mailbox holds the notices, the bulkhead holds the slots they carry.
fn node_with_lease(
    mailbox_cap: usize,
    slots: usize,
) -> (SnubberNode, snubber::LeaseSender, snubber::LeaseReceiver) {
    let (tx, rx) = LeaseChannel::pair(mailbox_cap);
    let node = SnubberNode::builder("visibility/lease")
        .max_in_flight(slots)
        .lease_sink(tx.clone())
        .build();
    (node, tx, rx)
}

#[test]
fn the_sender_sees_the_backlog() {
    let (node, tx, rx) = node_with_lease(8, 8);
    for _ in 0..3 {
        let guard = node.enter_auto(|| {}).expect("admit");
        drop(guard); // the implicit drop flies a death notice
    }
    assert_eq!(tx.pending(), 3, "the sender sees the queued notices");
    assert_eq!(rx.len(), 3, "the receiver sees the same queue");
    let one = rx.try_recv().expect("the reaper takes one");
    assert_eq!(tx.pending(), 2, "the backlog follows the reaper");
    drop(one);
}

#[test]
fn an_acknowledged_delivery_is_booked_as_compensated() {
    let (node, _tx, rx) = node_with_lease(8, 8);
    let guard = node.enter_auto(|| {}).expect("admit");
    drop(guard);

    let delivery = rx.try_recv().expect("the reaper took the notice");
    assert_eq!(
        node.in_flight(),
        1,
        "the slot is held until the compensation ends"
    );
    let _event = delivery.settle_compensated();
    assert_eq!(node.compensated_deliveries(), 1, "the reaper SAID SO");
    assert_eq!(node.uncompensated_deliveries(), 0);
    assert_eq!(
        node.in_flight(),
        0,
        "the slot came home with the acknowledgement"
    );
}

#[test]
fn a_dropped_delivery_is_booked_as_uncompensated() {
    let (node, _tx, rx) = node_with_lease(8, 8);
    let guard = node.enter_auto(|| {}).expect("admit");
    drop(guard);

    let delivery = rx.try_recv().expect("the reaper took the notice");
    drop(delivery); // the reaper gave up: no compensation was run
    assert_eq!(
        node.uncompensated_deliveries(),
        1,
        "the crate says the compensation was NOT proven"
    );
    assert_eq!(node.compensated_deliveries(), 0);
    assert_eq!(
        node.in_flight(),
        0,
        "the slot came home -- the counter is what names the hole now"
    );
}

#[test]
fn a_delivery_lost_to_a_full_mailbox_is_uncompensated() {
    let (node, tx, _rx) = node_with_lease(1, 8);
    for _ in 0..2 {
        let guard = node.enter_auto(|| {}).expect("admit");
        drop(guard);
    }
    assert_eq!(tx.dropped_full(), 1, "the loss is counted by the sender");
    assert_eq!(
        node.uncompensated_deliveries(),
        1,
        "nobody will ever compensate that transaction"
    );
    assert_eq!(
        node.reported()[FaultKind::BufferOverflow.index()],
        1,
        "and the node books the loss in its own books"
    );
}

#[test]
fn a_bound_channel_counts_the_pending_teardown() {
    let node = SnubberNode::builder("visibility/teardown")
        .max_in_flight(4)
        .build();
    let (rtx, rrx) = ResourceChannel::pair_bound::<u32>(4, &node);
    {
        let _armed = AsyncResource::new(7u32, rtx);
    } // the scope dies: the hand-off happens

    assert_eq!(node.pending_teardowns(), 1, "a teardown is OWED");
    let hand = rrx.try_recv().expect("the reaper took the resource");
    assert_eq!(
        node.pending_teardowns(),
        1,
        "the teardown is still running: the resource is still open"
    );
    assert!(
        !node.is_quiescent(),
        "the shutdown barrier does not open while a resource is open"
    );
    drop(hand); // the teardown ended
    assert_eq!(node.pending_teardowns(), 0);
    assert!(node.is_quiescent(), "now the barrier may open");
}

#[test]
fn the_barrier_waits_for_the_resource_side() {
    let node = SnubberNode::builder("visibility/barrier")
        .max_in_flight(4)
        .build();
    let (rtx, _rrx) = ResourceChannel::pair_bound::<u32>(4, &node);
    {
        let _armed = AsyncResource::new(1u32, rtx);
    }
    assert_eq!(node.in_flight(), 0, "no live transaction");
    assert!(
        !node.is_quiescent(),
        "but the resource is still open: the barrier stays shut"
    );
}

#[test]
fn a_lost_resource_handover_is_booked_in_the_node() {
    let node = SnubberNode::builder("visibility/lost")
        .max_in_flight(4)
        .build();
    let (rtx, rrx) = ResourceChannel::pair_bound::<u32>(1, &node);
    {
        let _first = AsyncResource::new(1u32, rtx.clone());
        let _second = AsyncResource::new(2u32, rtx.clone());
    }
    assert_eq!(rtx.dropped_full(), 1, "the sender counts the loss");
    assert_eq!(
        node.reported()[FaultKind::BufferOverflow.index()],
        1,
        "the NODE counts it too: the loss is not invisible any more"
    );
    assert_eq!(node.resource_handovers_lost(), 1);
    assert_eq!(
        node.pending_teardowns(),
        1,
        "the resource that made it through still owes its teardown"
    );
    let hand = rrx.try_recv().expect("the survivor");
    drop(hand);
    assert_eq!(node.pending_teardowns(), 0);
}

#[test]
fn a_dead_reaper_is_booked_as_a_disconnected_channel() {
    let node = SnubberNode::builder("visibility/disconnected")
        .max_in_flight(4)
        .build();
    let (rtx, rrx) = ResourceChannel::pair_bound::<u32>(4, &node);
    rrx.close();
    assert_eq!(rtx.send(1u32), ResourceSend::Disconnected);
    assert_eq!(
        node.reported()[FaultKind::ChannelDisconnected.index()],
        1,
        "the node knows the reaper is gone"
    );
    assert_eq!(node.resource_handovers_lost(), 1);
    assert_eq!(
        node.pending_teardowns(),
        0,
        "the resource died on the spot: no teardown was owed"
    );
}

#[test]
fn a_plain_channel_stays_invisible_to_the_node() {
    let node = SnubberNode::builder("visibility/plain")
        .max_in_flight(4)
        .build();
    let (rtx, _rrx) = ResourceChannel::pair::<u32>(1);
    assert!(!rtx.is_bound(), "the plain channel is the opt-out");
    {
        let _first = AsyncResource::new(1u32, rtx.clone());
        let _second = AsyncResource::new(2u32, rtx.clone());
    }
    assert_eq!(rtx.dropped_full(), 1, "the sender counts the loss");
    assert_eq!(
        node.reported()[FaultKind::BufferOverflow.index()],
        0,
        "an unbound channel is invisible to the node: that is the opt-in"
    );
    assert_eq!(node.resource_handovers_lost(), 0);
}

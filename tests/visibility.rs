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

use snubber::{
    find_anomalies_for_node, find_anomalies_for_snapshot, write_triage_node, AnomalyKind,
    AnomalyPolicy, AsyncResource, FaultKind, LeaseChannel, LeaseEvent, NodeSet, ResourceChannel,
    ResourceSend, SnubberNode,
};

/// A node with a bounded reaper mailbox.
///
/// The mailbox capacity and the bulkhead are SEPARATE ceilings: the
/// mailbox holds the notices, the bulkhead holds the slots they carry.
/// The builder REFUSES a mailbox that cannot hold every notice the node
/// can produce (`cap >= slots`), so the pair below is always legal.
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
    let (node, tx, _rx) = node_with_lease(1, 1);
    // The mailbox is full BEFORE the node's first death: a slot-less
    // event took the only slot. It holds no slot, so nothing bounds it
    // -- a node-bound sink cannot overflow on its own (the builder
    // refuses a mailbox that is too small).
    assert!(LeaseChannel::fire(
        &tx,
        LeaseEvent::new(9, 0, Some(FaultKind::ImplicitDrop), 0)
    ));
    {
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

/// THE NO-REAPER NODE: the columns count DELIVERIES, and there was none.
///
/// A node without a reaper compensates IN PLACE: the sync body runs at
/// the drop, the slot comes home, nobody was ever going to hear about
/// the death. There is no delivery, so NEITHER column may move.
///
/// The bug this pins: the permit that carries the slot home used to be
/// booked as an UNCOMPENSATED delivery, so an ordinary planned abort on
/// a perfectly healthy node produced the `Uncompensated` verdict and a
/// triage card that said CRIT -- a phantom incident for a transaction
/// the node compensated itself.
#[test]
fn a_node_without_a_reaper_books_no_delivery() {
    let node = SnubberNode::builder("visibility/no-reaper").build();
    {
        let guard = node.enter_auto(|| {}).expect("admit");
        // A PLANNED abort: no fault kind at all, only the explicit_aborts
        // column -- the cleanest possible exit.
        let _ = guard.abort("planned");
    }
    assert_eq!(
        node.uncompensated_deliveries(),
        0,
        "there was no delivery, so nothing can be uncompensated"
    );
    assert_eq!(
        node.compensated_deliveries(),
        0,
        "and nothing was a delivery either"
    );
    assert_eq!(node.in_flight(), 0, "the slot came home with the permit");
    let anomalies = find_anomalies_for_node(&node, &AnomalyPolicy::default());
    assert!(
        anomalies
            .iter()
            .all(|a| a.kind != AnomalyKind::Uncompensated),
        "a healthy node must not raise the uncompensated verdict: {anomalies:?}"
    );
    let mut card = String::new();
    write_triage_node(&mut card, &node).expect("card");
    assert!(
        !card.contains("verdict=CRIT"),
        "the card must not cry wolf on a node that compensated itself:\n{card}"
    );
}

/// THE TEETH: the SAME exit on a node WITH a reaper is booked.
///
/// The difference is the reaper, not the exit: with a reaper bound the
/// notice is a delivery, and a delivery nobody acknowledged is exactly
/// what the column is for.
#[test]
fn the_same_exit_with_a_reaper_is_booked() {
    let (node, _tx, rx) = node_with_lease(8, 8);
    {
        let guard = node.enter_auto(|| {}).expect("admit");
        let _ = guard.abort("planned");
    }
    let delivery = rx.try_recv().expect("the reaper took the notice");
    drop(delivery); // the reaper gave up: nobody proved the compensation
    assert_eq!(
        node.uncompensated_deliveries(),
        1,
        "with a reaper bound the delivery is real, and the loss is booked"
    );
    assert_eq!(node.in_flight(), 0, "the slot still comes home");
}

/// THE IMPLICIT DROP on a reaper-less node: the fault is booked, the
/// delivery is not.
///
/// The uncommitted exit is a bug in the caller's code and the crate says
/// so (the catastrophic fault). What it must NOT say is that a
/// compensation nobody owed went unproven.
#[test]
fn an_implicit_drop_without_a_reaper_books_the_fault_not_a_delivery() {
    let node = SnubberNode::builder("visibility/no-reaper-drop").build();
    {
        let guard = node.enter_auto(|| {}).expect("admit");
        drop(guard);
    }
    assert_eq!(
        node.uncompensated_deliveries(),
        0,
        "no reaper, no delivery, no phantom loss"
    );
    assert_eq!(node.compensated_deliveries(), 0);
    assert_eq!(node.in_flight(), 0, "the slot came home");
    assert_eq!(
        node.reported()[FaultKind::ImplicitDrop.index()],
        1,
        "the uncommitted exit is still booked as the bug it is"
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
fn an_unacknowledged_teardown_is_booked_as_unfinished() {
    let node = SnubberNode::builder("visibility/unfinished")
        .max_in_flight(4)
        .build();
    let (rtx, rrx) = ResourceChannel::pair_bound::<u32>(4, &node);
    {
        let _armed = AsyncResource::new(1u32, rtx);
    }
    let hand = rrx.try_recv().expect("the reaper took the resource");
    assert_eq!(node.pending_teardowns(), 1, "the teardown is owed");
    // No acknowledgement: the crate cannot PROVE the teardown ran (the
    // reaper may have died inside it).
    drop(hand);
    assert_eq!(node.pending_teardowns(), 0, "the resource is gone");
    assert_eq!(
        node.unfinished_teardowns(),
        1,
        "the crate says what it could not prove"
    );
}

#[test]
fn an_acknowledged_teardown_is_booked_as_finished() {
    let node = SnubberNode::builder("visibility/finished")
        .max_in_flight(4)
        .build();
    let (rtx, rrx) = ResourceChannel::pair_bound::<u32>(4, &node);
    {
        let _armed = AsyncResource::new(1u32, rtx);
    }
    let hand = rrx.try_recv().expect("the reaper took the resource");
    let value = hand.settle_teardown();
    assert_eq!(value, 1, "the resource comes back to the caller");
    assert_eq!(node.pending_teardowns(), 0, "the gauge falls");
    assert_eq!(
        node.unfinished_teardowns(),
        0,
        "the teardown was PROVEN: nothing is booked"
    );
}

#[test]
fn the_node_gate_sees_what_the_wire_frame_cannot_carry() {
    let (node, _tx, rx) = node_with_lease(8, 8);
    let guard = node.enter_auto(|| {}).expect("admit");
    // A PLANNED abort books no fault kind (the node counts only the
    // explicit_aborts column), so the wire frame has nothing to say --
    // this is the blind spot.
    let _event = guard.abort("planned");
    let delivery = rx.try_recv().expect("the reaper took the notice");
    drop(delivery); // the reaper gave up: nobody proved the compensation
    assert_eq!(node.uncompensated_deliveries(), 1);

    // The snapshot is a FIXED wire frame: it cannot carry the column, so
    // the cold scan reads clean.
    let snap = node.snapshot_v1();
    let cold = find_anomalies_for_snapshot(&node.name().label(), &snap, &AnomalyPolicy::default());
    assert!(
        cold.is_empty(),
        "the wire frame cannot see it -- that is the blindness: {cold:?}"
    );

    // The NODE-level gate can.
    let hits = find_anomalies_for_node(&node, &AnomalyPolicy::default());
    assert!(
        hits.iter().any(|h| h.kind == AnomalyKind::Uncompensated),
        "the node gate sees the broken compensation: {hits:?}"
    );
}

#[test]
fn the_node_board_sees_what_a_single_node_gate_sees() {
    let (node, _tx, rx) = node_with_lease(8, 8);
    let guard = node.enter_auto(|| {}).expect("admit");
    let _event = guard.abort("planned");
    let delivery = rx.try_recv().expect("the reaper took the notice");
    drop(delivery); // nobody proved the compensation

    // The AGGREGATED monitoring over a batch of shards must not be
    // blind: the board runs the node-level scan, not the cold one.
    let mut board = NodeSet::new();
    board.register(&node);
    let hits = board.find_all_anomalies(&AnomalyPolicy::default());
    assert!(
        hits.iter().any(|h| h.kind == AnomalyKind::Uncompensated),
        "the board sees the broken compensation: {hits:?}"
    );
}

#[test]
fn the_triage_card_says_crit_when_the_protection_broke() {
    let (node, _tx, rx) = node_with_lease(8, 8);
    let guard = node.enter_auto(|| {}).expect("admit");
    // A planned abort: no catastrophic fault, so the ONLY thing that can
    // turn this card CRIT is the live column.
    let _event = guard.abort("planned");
    let delivery = rx.try_recv().expect("the reaper took the notice");
    drop(delivery);

    let mut card = String::new();
    write_triage_node(&mut card, &node).expect("fmt::Write");
    assert!(
        card.contains("verdict=CRIT"),
        "the card must not read OK: {card}"
    );
    assert!(
        card.contains("uncompensated=1"),
        "the card names the broken compensation: {card}"
    );
}

#[test]
fn the_bulkhead_bounds_transactions_not_background_teardowns() {
    let node = SnubberNode::builder("visibility/ceilings")
        .max_in_flight(1)
        .build();
    let (rtx, _rrx) = ResourceChannel::pair_bound::<u32>(4, &node);
    {
        let _armed = AsyncResource::new(1u32, rtx);
    }
    // The resource is in the channel: its teardown is owed and the node
    // knows it.
    assert_eq!(node.pending_teardowns(), 1);
    assert_eq!(node.in_flight(), 0, "no live transaction");

    // TWO ceilings, and they are not the same one: the bulkhead bounds
    // TRANSACTIONS (a slot is held until the compensation is done), and
    // a resource whose teardown runs in the BACKGROUND reaper is a
    // DIFFERENT clock -- the slot came home with the compensation, and
    // the teardown may still be running. The barrier for that is
    // is_quiescent(), not the bulkhead.
    let guard = node
        .enter_auto(|| {})
        .expect("the bulkhead admits: it bounds transactions");
    assert_eq!(node.in_flight(), 1);
    assert!(
        !node.is_quiescent(),
        "but the shutdown barrier is still shut: a teardown is owed"
    );
    drop(guard);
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

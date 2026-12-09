//! Pattern 24: The node-level gate -- what the node cannot SEE, the node says so.
//!
//! Run: `cargo run --example 24_diagnostics_triage`
//!
//! `docs/USER_GUIDE.md` Layer 5. The snapshot is a FIXED wire frame, so a
//! node whose compensation broke reads CLEAN in the cold scan. The
//! NODE-level scan is the one that sees the live columns, and the triage
//! card is its human face:
//!
//! * `find_anomalies_for_node(&node, &policy)` -- the snapshot verdict
//!   PLUS the node's own columns (an uncompensated delivery, an
//!   unfinished teardown);
//! * `write_triage_node(&mut card, &node)` -- one ASCII verdict per
//!   node, with the `live` line the frame cannot carry. CRIT when the
//!   protection broke;
//! * `NodeSet` -- several nodes under explicit labels, never a
//!   `static`;
//! * `RankedSet` -- the ORDER of the shutdown: a higher rank stops
//!   first, and the rank lives in the TYPE, not in a field;
//! * `FlightTape<N>` -- the flight recorder in a fixed array: no
//!   allocation, and it still holds the LAST N events when the process
//!   dies on the way to an allocation failure.
//!
//! The verdict below comes from the LIVE column alone: the faults line
//! reads all zeros (a planned abort books NO fault kind), and the card
//! still says CRIT -- the protection broke, so the node says so.

use snubber::{
    diagnostic_line, find_anomalies_for_node, write_triage_node, AnomalyKind, AnomalyPolicy,
    FlightTape, LeaseChannel, NodeLabel, NodeSet, RankedNode, RankedSet, SnubberNode,
};

fn main() {
    // ---- 1. A node whose protection BROKE ---------------------------
    let (tx, rx) = LeaseChannel::pair(16);
    let node = SnubberNode::builder("payments").lease_sink(tx).build();

    {
        let guard = node.enter_auto(|| {}).expect("admitted");
        guard.commit();
    }
    {
        let mut guard = node.enter_auto(|| {}).expect("admitted");
        guard.checkpoint(2, "card_charged");
        guard.set_context(4711);
        // A PLANNED abort: it books NO fault kind (the node only counts
        // `explicit_aborts`), but the transaction still needs compensating:
        // the reaper MUST hear about it and undo up to the stage. "Planned"
        // names the FAULT KIND, not the work.
        guard.abort("planned_cancel");
    }
    // The reaper took the delivery and gave up: no acknowledgement. The
    // crate cannot prove the compensation ran, so it says so.
    let delivery = rx.recv().expect("one death notice");
    assert_eq!(
        delivery.event.context, 4711,
        "the business key travels with the notice"
    );
    drop(delivery); // no acknowledgement
    assert_eq!(node.uncompensated_deliveries(), 1);

    // ---- 2. The node-level scan -------------------------------------
    let anomalies = find_anomalies_for_node(&node, &AnomalyPolicy::default());
    assert!(
        anomalies
            .iter()
            .any(|anomaly| anomaly.kind == AnomalyKind::Uncompensated),
        "the node-level gate sees the unproven compensation"
    );
    assert!(
        !anomalies
            .iter()
            .any(|anomaly| anomaly.kind == AnomalyKind::Catastrophic),
        "a planned abort books NO fault kind: the verdict is the protection, not a crash"
    );

    // ---- 3. The triage card: one ASCII verdict per node -------------
    let mut card = String::new();
    write_triage_node(&mut card, &node).expect("the card writes");
    assert!(
        card.contains("verdict=CRIT"),
        "the protection broke, so the card says CRIT: {card}"
    );
    assert!(
        card.contains("drops=0 panics=0 timeouts=0 died=0"),
        "no fault happened: the CRIT comes from the live column: {card}"
    );
    assert!(
        card.contains("live     uncompensated=1"),
        "the card carries the columns the wire frame cannot: {card}"
    );
    print!("{card}");

    // ---- 4. A healthy node reads OK ---------------------------------
    let relay = SnubberNode::builder("relay").build();
    {
        let guard = relay.enter_auto(|| {}).expect("admitted");
        guard.commit();
    }
    let mut relay_card = String::new();
    write_triage_node(&mut relay_card, &relay).expect("the card writes");
    assert!(
        relay_card.contains("verdict=OK"),
        "a healthy node reads OK: {relay_card}"
    );

    // ---- 5. Several nodes under explicit labels ---------------------
    let mut set = NodeSet::new();
    set.register_as(NodeLabel::new("payments"), &node);
    set.register_as(NodeLabel::new("relay"), &relay);
    let all = set.find_all_anomalies(&AnomalyPolicy::default());
    assert!(!all.is_empty(), "the set finds the payments anomaly");
    let snapshot = node.snapshot_v1();
    for anomaly in &all {
        println!("{}", diagnostic_line(&anomaly.node, anomaly, &snapshot));
    }

    // ---- 6. The ORDER of the shutdown -------------------------------
    // The rank lives in the TYPE: `RankedNode::<9>` stops BEFORE
    // `RankedNode::<1>`, and the set sorts at insert -- no `Vec`, no
    // sort at read time, no allocation.
    let engine = SnubberNode::builder("engine").build();
    let log_sink = SnubberNode::builder("log_sink").build();
    let mut stop: RankedSet<'_, 4> = RankedSet::new();
    stop.insert(RankedNode::<1>::new(&log_sink))
        .expect("not full");
    stop.insert(RankedNode::<9>::new(&engine))
        .expect("not full");
    let order: Vec<String> = stop
        .iter()
        .map(|entry| entry.node().name().as_str().to_string())
        .collect();
    assert_eq!(
        order,
        vec!["engine".to_string(), "log_sink".to_string()],
        "the higher rank stops first: the sink outlives the engine"
    );
    println!("RANKED_STOP: {order:?}");

    // ---- 7. The flight recorder in a fixed array --------------------
    // 24 B per cell, `Copy`, no file, no line, no text: the code is
    // YOUR vocabulary and the crate never interprets it.
    let mut tape: FlightTape<16> = FlightTape::new();
    tape.record_code(7, 4711, 3);
    tape.record_code(7, 4711, 9);
    assert_eq!(tape.len(), 2);
    assert_eq!(
        tape.last_with_code(3).map(|entry| entry.code),
        Some(3),
        "the newest entry carrying that code -- the question an error handler asks"
    );
    assert_eq!(tape.newest().map(|entry| entry.task_id), Some(4711));

    println!("TRIAGE: the node-level gate sees what the fixed frame cannot");
}

//! The DIAGNOSTIC BLIND SPOTS: what the user CANNOT see.
//!
//! The snapshot is a FIXED 512 B wire frame. Two of the node's columns do
//! not fit in it: an UNACKNOWLEDGED compensation and an UNFINISHED
//! teardown. Every snapshot-based surface -- the cold scan, the triage
//! card, the pulse console -- therefore reads `OK` on a node whose
//! compensation broke. The node-level surfaces
//! (`find_anomalies_for_node`, `write_triage_node`, `assert_no_anomalies!`)
//! do see them.
//!
//! These tests pin BOTH halves: the hole is REAL (so it is named, not
//! accidental) and the node-level gate is the one that catches it.
//!
//! The hole is a FORMAT DECISION of v8, not a principle: an unacknowledged
//! compensation and an unfinished teardown are MONOTONIC failure counters
//! (the same kind as `total_aborted`, which DO ride in the frame), and they
//! are the first candidates for the next frame version (v9 / 0.11). Until
//! then the node-level surfaces are the ones that catch them.
//!
//! The recipe is a PLANNED abort: it flies the death notice to the reaper
//! (the transaction still needs compensating) but books no fault kind, so
//! the node has no catastrophic fault and the snapshot really does read
//! clean.

use snubber::{
    find_anomalies_for_node, find_anomalies_for_snapshot, write_health, write_triage,
    write_triage_node, AnomalyKind, AnomalyPolicy, LeaseChannel, SnubberNode,
};

/// A node whose reaper DROPPED a death notice without compensating it.
fn node_with_a_broken_compensation() -> SnubberNode {
    let (tx, rx) = LeaseChannel::pair(8);
    let node = SnubberNode::builder("blindspot/lease")
        .max_in_flight(8)
        .lease_sink(tx)
        .build();

    // A planned abort: the notice flies, no fault kind is booked.
    let guard = node.enter_auto(|| {}).expect("admit");
    guard.abort("planned");
    // The reaper takes the notice and gives up: nobody proved the
    // compensation ran.
    let delivery = rx.try_recv().expect("the notice is in the mailbox");
    drop(delivery);
    assert_eq!(
        node.uncompensated_deliveries(),
        1,
        "the reaper gave up: the node knows"
    );
    assert_eq!(
        node.stats().catastrophic_faults(),
        0,
        "a planned abort is not a catastrophe: the snapshot really is clean"
    );
    node
}

#[test]
fn the_snapshot_card_says_the_live_columns_were_not_read() {
    let node = node_with_a_broken_compensation();
    let snap = node.snapshot_v1();
    let mut card = String::new();
    write_triage(&mut card, &node.name().label(), &snap).expect("render");

    assert!(
        card.contains("verdict=OK"),
        "the snapshot card cannot see the broken compensation: {card}"
    );
    assert!(
        card.contains("live     unavailable"),
        "the card must SAY that it never looked at the live columns: {card}"
    );
}

#[test]
fn the_node_card_reads_crit_where_the_snapshot_card_reads_ok() {
    let node = node_with_a_broken_compensation();

    let mut snapshot_card = String::new();
    write_triage(
        &mut snapshot_card,
        &node.name().label(),
        &node.snapshot_v1(),
    )
    .expect("render");
    assert!(
        snapshot_card.contains("verdict=OK"),
        "the fixed frame cannot carry the live columns: {snapshot_card}"
    );

    let mut node_card = String::new();
    write_triage_node(&mut node_card, &node).expect("render");
    assert!(
        node_card.contains("verdict=CRIT"),
        "the node-level card must call a broken compensation CRIT: {node_card}"
    );
    assert!(
        node_card.contains("uncompensated=1"),
        "the node-level card names the broken compensation: {node_card}"
    );
}

#[test]
fn the_cold_scan_cannot_see_a_broken_compensation() {
    let node = node_with_a_broken_compensation();
    let policy = AnomalyPolicy::default();

    let from_snapshot =
        find_anomalies_for_snapshot(&node.name().label(), &node.snapshot_v1(), &policy);
    assert!(
        from_snapshot.is_empty(),
        "the cold scan reads a shipped artifact: the live columns are not in it"
    );

    let from_node = find_anomalies_for_node(&node, &policy);
    assert_eq!(
        from_node.len(),
        1,
        "the node-level scan is the one that sees the broken compensation"
    );
    assert_eq!(
        from_node[0].kind,
        AnomalyKind::Uncompensated,
        "the verdict names the broken compensation"
    );
}

#[test]
fn the_pulse_console_reads_zero_breaches_on_a_broken_node() {
    // The console (Filter 2 of the guide) renders a SNAPSHOT: it cannot
    // show the live columns. The hole is named here so it stays named.
    let node = node_with_a_broken_compensation();
    let mut pulse = String::new();
    write_health(
        &mut pulse,
        &node.name().label(),
        &node.snapshot_v1(),
        &AnomalyPolicy::default(),
    )
    .expect("render");
    assert!(
        pulse.contains("CRITICAL: 0 breaches"),
        "the pulse console is snapshot-only: {pulse}"
    );
}

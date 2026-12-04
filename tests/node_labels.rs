//! Layer 5 (cold): the node NAME rides the telemetry frames.
//!
//! The frames used to carry a marker (`<owned>`) for a runtime-named
//! node: 32 shards produced 32 identical anomaly rows, the metric export
//! collapsed them into one series, and a post-mortem dump lost the link
//! to the shard that died. The label is INLINE now — the name itself,
//! cut to 23 visible bytes plus a hash of the full name — and it rides
//! the 512 B snapshot frame in the 32 bytes the tape left free.

use snubber::{
    diagnostic_line, find_anomalies_for_snapshot, AnomalyPolicy, FaultKind, NodeLabel, NodeSet,
    SnapshotV1, SnubberNode, NODE_LABEL_PREFIX, SNAPSHOT_CRC_RANGE, SNAPSHOT_LABEL_LEN,
    SNAPSHOT_LABEL_OFFSET, SNAPSHOT_LEN,
};
use std::collections::HashSet;

/// A label is the name, not a marker: the reader sees the shard.
#[test]
fn a_label_carries_the_name_itself() {
    let label = NodeLabel::new("shard-17");
    assert_eq!(label.as_str(), "shard-17");
    assert_eq!(label.as_bytes(), b"shard-17");
    assert_eq!(label.prefix_len(), 8);
    assert!(!label.is_truncated(), "a short name fits whole");
    assert_eq!(label, NodeLabel::new("shard-17"));
    assert_ne!(label, NodeLabel::new("shard-18"));
}

/// The old failure mode, reproduced as a law: 32 shards must produce 32
/// DISTINCT labels, so 32 anomaly rows stay 32 rows.
#[test]
fn thirty_two_shards_are_thirty_two_labels() {
    let mut seen = HashSet::new();
    for id in 0..32u32 {
        let name = format!("shard-{id:02}");
        let label = NodeLabel::new(&name);
        assert_eq!(label.as_str(), name);
        assert!(
            seen.insert(label),
            "two shards share a label — the export would collapse them"
        );
    }
    assert_eq!(seen.len(), 32);
}

/// A long name is CUT, but two names that share the cut are still two
/// nodes: the hash covers the full name.
#[test]
fn a_cut_name_stays_unambiguous() {
    let a = NodeLabel::new("shard-17-with-a-very-long-suffix-a");
    let b = NodeLabel::new("shard-17-with-a-very-long-suffix-b");
    assert!(a.is_truncated(), "the name did not fit the visible prefix");
    assert_eq!(a.as_bytes().len(), NODE_LABEL_PREFIX);
    assert_eq!(a.as_str(), b.as_str(), "the visible prefix is shared");
    assert_ne!(a.hash(), b.hash(), "but the full-name hash separates them");
    assert!(!a.same_name(&b));
    assert!(a.same_name(&NodeLabel::new("shard-17-with-a-very-long-suffix-a")));
}

/// The cut happens on a CHARACTER boundary: a multi-byte name is never cut
/// mid-codepoint, so the visible prefix is always valid UTF-8.
#[test]
fn a_multi_byte_name_is_cut_on_a_char_boundary() {
    let label = NodeLabel::new("ааааааааааааа");
    assert!(label.is_truncated());
    assert_eq!(
        label.prefix_len() % 2,
        0,
        "a 2-byte-per-char name is cut on a char boundary"
    );
    assert!(
        std::str::from_utf8(label.as_bytes()).is_ok(),
        "the visible prefix is valid UTF-8"
    );
    assert_eq!(label.as_str().chars().count(), 11, "eleven whole chars fit");
}

/// The frame is 512 B and it now carries the name: the label occupies the
/// bytes between the flight tape and the CRC, and it survives the codec.
#[test]
fn the_frame_carries_the_node_name() {
    let node = SnubberNode::builder("shard-07").build();
    let snap = node.snapshot_v1();
    assert_eq!(snap.node_label.as_str(), "shard-07");

    let bytes = snap.encode();
    assert_eq!(bytes.len(), SNAPSHOT_LEN);
    assert_eq!(
        SNAPSHOT_LABEL_OFFSET + SNAPSHOT_LABEL_LEN,
        SNAPSHOT_CRC_RANGE,
        "the label fills the frame exactly up to the CRC"
    );
    assert_eq!(
        bytes[SNAPSHOT_LABEL_OFFSET] as usize,
        usize::from(snap.node_label.prefix_len()),
        "the frame stores the visible length"
    );
    let visible = usize::from(snap.node_label.prefix_len());
    assert_eq!(visible, 8, "the visible name is eight bytes");
    assert_eq!(
        &bytes[SNAPSHOT_LABEL_OFFSET + 1..SNAPSHOT_LABEL_OFFSET + 1 + visible],
        b"shard-07",
        "the name bytes are IN the frame"
    );

    let back = SnapshotV1::decode(&bytes).expect("the frame decodes");
    assert_eq!(back.node_label, snap.node_label, "the label round-trips");
    assert_eq!(back.node_label.as_str(), "shard-07");
}

/// The real failure this release fixes: a RUNTIME-named node used to
/// export a marker. Now its name is in the anomaly row, in the metric
/// sample and in the snapshot frame.
#[test]
fn a_runtime_named_node_is_visible_wherever_it_is_mentioned() {
    let node = SnubberNode::builder(format!("shard-{:02}", 7))
        .policy_fn(FaultKind::Panic, |p| p.metric("panic_total"))
        .build();
    node.report(FaultKind::Panic, 1, 1);

    let snap = node.snapshot_v1();
    assert_eq!(
        snap.node_label.as_str(),
        "shard-07",
        "the frame names the shard"
    );

    let anomalies = find_anomalies_for_snapshot(&snap.node_label, &snap, &AnomalyPolicy::default());
    assert!(
        !anomalies.is_empty(),
        "the reported panic must produce a verdict"
    );
    assert!(
        anomalies.iter().all(|a| a.node.as_str() == "shard-07"),
        "every anomaly names the shard"
    );

    let line = diagnostic_line(&snap.node_label, &anomalies[0], &snap);
    assert!(
        line.contains("shard-07"),
        "the diagnostic line names it: {line}"
    );
    assert!(
        !line.contains("<owned>"),
        "the marker is gone for good: {line}"
    );

    let samples = node.metric_samples();
    assert!(
        !samples.is_empty(),
        "the reported fault must reach the metric export"
    );
    assert!(
        samples.iter().all(|s| s.node.as_str() == "shard-07"),
        "the metric rows name the shard too"
    );
}

/// A node board pairs every label with ITS frame: the app can post-mortem
/// 32 shards and tell them apart.
#[test]
fn a_node_board_pairs_each_label_with_its_frame() {
    let a = SnubberNode::builder("shard-a").build();
    let b = SnubberNode::builder(format!("shard-b{}", 2)).build();
    let mut set = NodeSet::new();
    set.register(&a);
    set.register(&b);

    let snaps = set.snapshots();
    assert_eq!(snaps.len(), 2);
    assert_eq!(snaps[0].0.as_str(), "shard-a");
    assert_eq!(snaps[1].0.as_str(), "shard-b2");
    assert_eq!(snaps[0].1.node_label.as_str(), "shard-a");
    assert_eq!(snaps[1].1.node_label.as_str(), "shard-b2");
}

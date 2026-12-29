use layerfs_telemetry::timer::{TimingNode, MAX_LABEL_BYTES};
use std::time::Duration;

#[test]
fn public_labels_are_normalized_before_attachment() {
    let node = TimingNode::new("é".repeat(200), Duration::ZERO);
    assert!(node.name().len() <= MAX_LABEL_BYTES);
    assert!(node.is_incomplete());
    assert!(node.with_incomplete(false).is_incomplete());
}

#[test]
fn owned_capacity_is_not_retained() {
    let mut text = String::with_capacity(1024 * 1024);
    text.push_str("short");
    let node = TimingNode::new(text, Duration::ZERO);
    assert_eq!(node.retained_bytes(), 5);
    assert!(!node.is_incomplete());
}

#[test]
fn a_recording_budget_clips_nodes_and_never_the_result() {
    use layerfs_telemetry::timer::{RecordingLimits, Timing, NODE_CHARGE};
    let limits = RecordingLimits::new(8, 4, 2 * NODE_CHARGE).unwrap();
    assert_eq!((limits.nodes(), limits.depth()), (2, 4));
    let (result, report) = Timing::record_with_limits(limits, "operation", |root| {
        for _ in 0..20 {
            root.child("child").run(|_| Ok::<_, ()>(()))?;
        }
        Ok::<_, ()>(17)
    });
    assert_eq!(result, Ok(17));
    assert_eq!(report.node_count(), 2);
    assert!(report.is_incomplete());
    assert!(report.root().unwrap().retained_bytes() < limits.charge());
}

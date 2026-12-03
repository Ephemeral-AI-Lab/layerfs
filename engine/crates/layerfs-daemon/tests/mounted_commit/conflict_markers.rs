//! A mounted Workspace must refuse publication while its merged file still has markers.
use crate::rig::{root, Rig};
use layerfs_content::{compare::MAXIMUM_TEXT_BYTES, merge::has_markers};
use layerfs_protocol::daemon::Reply;
use std::fs;

#[test]
fn oversized_marker_file_blocks_commit_until_resolved() {
    const FILE: &str = "conflict.txt";
    const PATH: &str = "/conflict.txt";

    let rig = Rig::built("commit-oversized-markers", |source| {
        fs::write(source.join(FILE), b"base\nshared tail\n").unwrap();
    });
    let ours = rig.mount(1);
    let theirs = rig.mount(2);
    let ours_path = root(&ours).join(FILE);
    for (path, byte) in [(ours_path.clone(), b'a'), (root(&theirs).join(FILE), b'b')] {
        // Each side fits the text-merge input limit, while keeping both
        // changed lines in the conflict block exceeds it.
        let mut text = vec![byte; MAXIMUM_TEXT_BYTES as usize / 2];
        text.extend_from_slice(b"\nshared tail\n");
        assert!(text.len() as u64 <= MAXIMUM_TEXT_BYTES);
        fs::write(path, &text).unwrap();
    }
    let landed = rig.committed(theirs.token, "publish competing text");
    rig.unmount(&theirs);

    let first = rig.commit(ours.token).unwrap().reply;
    let Reply::Conflict(report) = first else {
        panic!("expected a text merge conflict: {first:?}");
    };
    assert!(!report.markers, "this Commit must have performed the merge");
    assert_eq!(report.head, Some(landed.id));
    assert_eq!(report.conflicts.len(), 1);
    assert_eq!(report.conflicts[0].path, PATH);
    let merged = fs::read_to_string(&ours_path).unwrap();
    assert!(merged.len() as u64 > MAXIMUM_TEXT_BYTES);
    assert!(has_markers(&merged));
    assert_eq!(rig.history().records[0].id, landed.id);

    let second = rig.commit(ours.token).unwrap().reply;
    let head = rig.history().records[0].id;
    let Reply::Conflict(report) = second else {
        rig.unmount(&ours);
        rig.finish();
        assert_eq!(head, landed.id, "the oversized marked file was published");
        panic!("expected a marker refusal: {second:?}");
    };
    assert!(
        report.markers,
        "the pending marker block must refuse Commit"
    );
    assert_eq!(report.conflicts.len(), 1);
    assert_eq!(report.conflicts[0].path, PATH);
    assert_eq!(head, landed.id);
    assert!(fs::read_to_string(&ours_path).unwrap() == merged);

    // Resolve the conflict by keeping both lines and deleting the delimiters.
    let resolved: String = merged
        .split_inclusive('\n')
        .filter(|line| {
            !line.starts_with("<<<<<<< ") && !line.starts_with(">>>>>>> ") && *line != "=======\n"
        })
        .collect();
    assert!(resolved.len() as u64 > MAXIMUM_TEXT_BYTES);
    assert!(!has_markers(&resolved));
    fs::write(ours_path, &resolved).unwrap();
    let published = rig.committed(ours.token, "publish resolved oversized text");
    assert_eq!(published.parent, Some(landed.id));
    assert_eq!(rig.history().records[0].id, published.id);
    let tree = rig.published(published.root);
    assert!(tree.get(FILE.as_bytes()).unwrap().payload == resolved.as_bytes());
    rig.unmount(&ours);
    rig.finish();
}

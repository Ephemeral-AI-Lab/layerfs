//! The Status record keeps its bytes within one control protocol version
//! (`LFSA\x03`, since `broken` was added, #469 steps 3–4). A CLI and a
//! Sandbox daemon of different builds meet whenever a home switches runtime
//! while Sandboxes run: a field added in the middle of this record made
//! every Status exchange with an older daemon unreadable (RF re-check N-A).
//! A change of its layout moves the protocol version, whose mismatch is
//! refused readably at Hello; this test fails when the record's layout
//! moves.
use layerfs_content::ObjectId;
use layerfs_history::{BranchId, BranchRecord, BranchSnapshot, CommitId, HistoryName, LayerId};
use layerfs_history::{LayerStackId, WorkspaceId};
use layerfs_protocol::daemon::*;

fn status(local: bool) -> WorkspaceStatus {
    let root = ObjectId::for_bytes(b"control root");
    WorkspaceStatus {
        token: WorkspaceToken {
            workspace: WorkspaceId::from_authority([3; 32]).unwrap(),
            namespace: 7,
        },
        binding: BranchSnapshot {
            branch: BranchRecord {
                forked_from: None,
                id: BranchId::from_authority([1; 16]),
                stack: LayerStackId::from_authority([2; 16]),
                name: HistoryName::new("agent").unwrap(),
                base_layer: LayerId::from_bytes([0x32; 33]).unwrap(),
                head_commit: Some(CommitId::from_bytes([0x12; 33]).unwrap()),
            },
            head_root: Some(root),
            base_root: root,
            effective_root: root,
            scope: ObjectId::for_bytes(b"scope"),
            profile: layerfs_content::filesystem::profile_id(),
        },
        activity: Activity::Committing,
        epoch: 19,
        epoch_saturated: false,
        published: None,
        local: local.then_some(LocalObservation {
            revision: 8,
            active: 3,
            captured: Some(2),
            captured_revision: None,
            base_root: root.to_bytes(),
            dirty_inodes: 11,
            dirty_directory_entries: 2,
            closed: false,
            base_readers: 1,
        }),
        local_failure: (!local).then(|| ControlRefusal {
            code: ControlCode::Failed,
            phase: "observe".into(),
            moved: None,
            published: None,
            detail: "engine row".into(),
        }),
        broken: None,
        kernel: None,
    }
}

/// The record's bytes as a digest, and their length.
fn frozen(reply: Reply) -> (String, usize) {
    let bytes = Answer { id: 2, reply }.encode().unwrap();
    (ObjectId::for_bytes(&bytes).to_string(), bytes.len())
}

#[test]
fn the_status_record_keeps_its_bytes_within_the_protocol_version() {
    let observed = [
        frozen(Reply::Status(Box::new(status(true)))),
        frozen(Reply::Status(Box::new(status(false)))),
        // Located carries the same record under its own tag
        frozen(Reply::Located(Box::new(status(true)))),
    ];
    let expected = FROZEN.map(|(digest, len)| (digest.to_owned(), len));
    assert_eq!(observed, expected, "the Status record's layout moved");
}

/// Observed with a local observation, with an engine refusal, and Located.
const FROZEN: [(&str, usize); 3] = [
    (
        "4eb5c8ae1756826994f665937e4cbeb38a95d53b67889d0e6975ca68c84c77c9",
        420,
    ),
    (
        "a62c50cd8f0127dc803c4cc9d4ceb2b870528a60b78ec0329851c86d73befe76",
        361,
    ),
    (
        "007e77a968e42774c39ce49ceb271be62ab158b507ba68520b0176047a53b7af",
        421,
    ),
];

//! The Status record keeps its bytes within one control protocol version
//! (`LFSA\x05`, caller-identified Commit requests, #470). A CLI and a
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
        published: None,
        local: local.then_some(LocalObservation {
            base_root: root.to_bytes(),
            dirty_inodes: 11,
            dirty_directory_entries: 2,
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
        // Located carries the same record under its own tag (11)
        frozen(Reply::Located(Box::new(status(true)))),
    ];
    let expected = FROZEN.map(|(digest, len)| (digest.to_owned(), len));
    assert_eq!(observed, expected, "the Status record's layout moved");
}

/// Observed with a local observation, without one (an engine refusal), and
/// Located, which shares the Status codec since #469.
const FROZEN: [(&str, usize); 3] = [
    (
        "763fb5576ae5d40e6f57eb5b54b85be946fb1b39588cb79e02104aed5e6a3851",
        377,
    ),
    (
        "43d4ef6ffe0bdcb2ce1318319bc97c080c8e500c9e2ae686d1fe73d11413612b",
        329,
    ),
    (
        "f1c864835a65f1b19c3d093c1d017f26eaac28e40689d95e6860de8edea307c7",
        377,
    ),
];

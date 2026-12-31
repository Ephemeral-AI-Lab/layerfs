//! Linux FUSE mount tests of Workspaces mounted with the kernel writeback
//! cache (`Attach { writeback: true }`), one module per topic.
#![cfg(target_os = "linux")]
#[allow(dead_code)]
#[path = "../support/complete/bytes.rs"]
mod bytes;
#[allow(dead_code)]
#[path = "../support/complete/fixture.rs"]
mod fixture;
#[path = "../support/hold_dirty.rs"]
mod hold_dirty;
#[allow(dead_code)]
#[path = "../support/installed_store.rs"]
mod installed;
#[allow(dead_code)]
#[path = "../support/rigs/namespace_model.rs"]
mod model;
#[allow(dead_code)]
#[path = "../support/mounted.rs"]
mod mounted;
#[allow(dead_code)]
#[path = "../support/mutating.rs"]
mod mutating;
#[allow(dead_code)]
#[path = "../support/gate/reply.rs"]
mod reply_gate;
#[allow(dead_code)]
#[path = "../support/mounted_commit.rs"]
mod rig;
#[allow(dead_code)]
#[path = "../support/install/host.rs"]
mod support;

mod capture;
mod drain;
mod failures;
mod in_flight;
mod killed;
mod lifecycle;
mod merge;
mod negotiation;
mod replaced;
mod semantics;
mod writer;

use layerfs_daemon::workspace::Success;
use layerfs_protocol::daemon::{Reply, WorkspaceToken};
use model::{Flat, FILE};

/// The kernel page size these tests write against.
pub const PAGE: usize = 4096;

/// The Workspace's acknowledged local mutation revision: it moves when the
/// daemon receives a write, not when the kernel caches one.
pub fn revision(rig: &rig::Rig, token: WorkspaceToken) -> i64 {
    rig.harness.local(token).revision
}
/// The payload of a regular file of a published tree.
pub fn file<'a>(flat: &'a Flat, path: &str) -> &'a [u8] {
    let seen = flat
        .get(path.as_bytes())
        .unwrap_or_else(|| panic!("missing {path}"));
    assert_eq!(seen.kind, FILE, "{path}");
    &seen.payload
}
/// Where two byte strings part, as a panic message.
pub fn same_bytes(actual: &[u8], expected: &[u8], what: &str) {
    if actual == expected {
        return;
    }
    let first = actual
        .iter()
        .zip(expected)
        .position(|(a, b)| a != b)
        .unwrap_or(actual.len().min(expected.len()));
    panic!(
        "{what}: {} bytes against {} expected, first difference at {first}",
        actual.len(),
        expected.len()
    );
}
/// The published tree of a Commit that must publish a new record.
pub fn published(rig: &rig::Rig, token: WorkspaceToken, what: &str) -> Flat {
    let record = rig.committed(token, what);
    rig.published(record.root)
}
/// The published tree of any successful Commit: a new record, a merge, or
/// the Branch already describing the Workspace.
pub fn published_any(rig: &rig::Rig, done: &Success, what: &str) -> Flat {
    use layerfs_history::CommitOutcome;
    let outcome = match &done.reply {
        Reply::Committed {
            outcome,
            merged: None,
            folded: false,
        } => outcome,
        Reply::Committed {
            outcome,
            merged: Some(_),
            folded: false,
        } => outcome,
        other => panic!("{what}: {other:?}"),
    };
    let root = match outcome {
        CommitOutcome::Committed { record, .. } => record.root,
        CommitOutcome::UpToDate { root, .. } => *root,
    };
    rig.published(root)
}

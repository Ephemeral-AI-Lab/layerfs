//! Outside-in fault injection against Workspaces mounted with the kernel
//! writeback cache (`Attach { writeback: true }`). Expectations come from
//! the documented writeback contract (drain and Commit interfaces), never from
//! the implementation's own tests. Linux FUSE mount tests, one module per topic.
#![cfg(target_os = "linux")]
#[allow(dead_code)]
#[path = "../support/complete/bytes.rs"]
mod bytes;
#[allow(dead_code)]
#[path = "../support/complete/fixture.rs"]
mod fixture;
use mounted::fusectl;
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
#[path = "../support/mounted_commit.rs"]
mod rig;
#[allow(dead_code)]
#[path = "../support/install/host.rs"]
mod support;

mod concurrency;
mod drain_paths;
mod hostile;
mod lifecycle;
mod merge;
mod nospace;
mod sizes;
mod stale;
mod unreported;

use layerfs_daemon::workspace::{Failure, Success};
use layerfs_history::CommitOutcome;
use layerfs_protocol::daemon::{Reply, WorkspaceToken};
use model::{Flat, FILE};
use std::{
    fs::{File, OpenOptions},
    os::unix::fs::{FileExt, OpenOptionsExt},
    path::Path,
    sync::mpsc,
    time::{Duration, Instant},
};

pub const PAGE: usize = 4096;

/// The published tree of a successful Commit (new record, merge or
/// up to date); panics with the failure otherwise.
pub fn tree_of(rig: &rig::Rig, done: &Success, what: &str) -> Flat {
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
        other => panic!("{what}: unexpected reply {other:?}"),
    };
    let root = match outcome {
        CommitOutcome::Committed { record, .. } => record.root,
        CommitOutcome::UpToDate { root, .. } => *root,
    };
    rig.published(root)
}
/// One Commit that must succeed; the published tree.
pub fn commit_ok(rig: &rig::Rig, token: WorkspaceToken, what: &str) -> Flat {
    let done = bounded_commit(rig, token, what).unwrap_or_else(|f| panic!("{what}: {f:?}"));
    tree_of(rig, &done, what)
}
/// One Commit on another thread, waited for at most 30 s: a drain that never
/// returns fails the test instead of hanging the binary.
pub fn bounded_commit(
    rig: &rig::Rig,
    token: WorkspaceToken,
    what: &str,
) -> Result<Success, Failure> {
    let service = rig.harness.service.clone();
    let (send, receive) = mpsc::channel();
    let started = Instant::now();
    std::thread::spawn(move || {
        let done = service.execute_control(&layerfs_protocol::daemon::Request::Commit(
            layerfs_protocol::daemon::CommitControl {
                caller: None,
                token,
                force: false,
                message: None,
                expected: None,
            },
            None,
        ));
        let _ = send.send(done);
    });
    let done = receive
        .recv_timeout(Duration::from_secs(30))
        .unwrap_or_else(|_| panic!("{what}: Commit did not return within 30 s (hang)"));
    println!(
        "WB_FAULT {what}: commit {} ms ok={}",
        started.elapsed().as_millis(),
        done.is_ok()
    );
    done
}
/// A regular file's bytes in a published tree.
pub fn file<'a>(flat: &'a Flat, path: &str) -> &'a [u8] {
    let seen = flat
        .get(path.as_bytes())
        .unwrap_or_else(|| panic!("missing {path}"));
    assert_eq!(seen.kind, FILE, "{path}");
    &seen.payload
}
pub fn absent(flat: &Flat, path: &str) {
    assert!(
        !flat.contains_key(path.as_bytes()),
        "{path} must not be committed"
    );
}
/// Byte equality reported by length and first difference.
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
/// Read-write descriptor, created when missing, never truncated.
pub fn rw(path: &Path) -> File {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o644)
        .open(path)
        .unwrap_or_else(|e| panic!("open {path:?}: {e}"))
}
pub fn put(file: &File, offset: u64, bytes: &[u8]) {
    file.write_all_at(bytes, offset).unwrap();
}
/// Deterministic bytes of a given seed.
pub fn bytes_seeded(seed: u32, length: usize) -> Vec<u8> {
    (0..length)
        .map(|n| ((n as u32).wrapping_mul(2_654_435_761) >> 13).wrapping_add(seed) as u8)
        .collect()
}
/// A Commit refusal's text.
pub fn refusal(result: Result<Success, Failure>, what: &str) -> String {
    match result {
        Ok(done) => panic!("{what}: expected a refusal, got {:?}", done.reply),
        Err(failure) => format!("{failure:?}"),
    }
}

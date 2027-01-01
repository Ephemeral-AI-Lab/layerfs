//! Second outside-in fault round against Workspaces mounted with the kernel
//! writeback cache (`Attach { writeback: true }`), aimed at the round-1
//! mechanisms: the install's reference recheck ("published, not installed"),
//! the drain by recorded kernel names, and the entry release before a
//! refusal. Expectations come from the documented writeback
//! contract, never from the implementation's own tests. Linux FUSE mount
//! tests, one module per topic. Helpers are copied from `writeback_faults`.
#![cfg(target_os = "linux")]
#[allow(dead_code)]
#[path = "../support/complete/bytes.rs"]
mod bytes;
#[allow(dead_code)]
#[path = "../support/complete/fixture.rs"]
mod fixture;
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
mod drain_hostile;
mod memory;
mod names;
mod published;
mod release;
mod signals;
mod small_commits;

use layerfs_daemon::workspace::{Failure, Success};
use layerfs_history::CommitOutcome;
use layerfs_protocol::daemon::{Reply, Request, WorkspaceToken};
use layerfs_store_service::store::CommitError;
use model::{Flat, FILE};
use std::{
    fs::{File, OpenOptions},
    io::{BufRead, BufReader},
    os::unix::{
        fs::{FileExt, OpenOptionsExt},
        process::CommandExt,
    },
    path::Path,
    process::{Child, ChildStdout, Command, Stdio},
    sync::mpsc,
    time::{Duration, Instant},
};

pub const PAGE: usize = 4096;

/// The published tree of a successful Commit (new record, merge or
/// up to date); `None` for a content conflict (nothing published).
pub fn tree_of(rig: &rig::Rig, done: &Success, what: &str) -> Option<Flat> {
    let outcome = match &done.reply {
        Reply::Committed {
            outcome,
            merged: None,
            folded: false,
        } => outcome,
        Reply::Committed {
            outcome,
            merged: Some(_),
            ..
        } => outcome,
        Reply::Conflict(_) => return None,
        other => panic!("{what}: unexpected reply {other:?}"),
    };
    let root = match outcome {
        CommitOutcome::Committed { record, .. } => record.root,
        CommitOutcome::UpToDate { root, .. } => *root,
    };
    Some(rig.published(root))
}
/// One Commit that must succeed with a publication; the published tree.
pub fn commit_ok(rig: &rig::Rig, token: WorkspaceToken, what: &str) -> Flat {
    let done = bounded_commit(rig, token, what).unwrap_or_else(|f| panic!("{what}: {}", short(&f)));
    tree_of(rig, &done, what).unwrap_or_else(|| panic!("{what}: content conflict"))
}
/// One Commit on another thread, waited for at most 30 s.
pub fn bounded_commit(
    rig: &rig::Rig,
    token: WorkspaceToken,
    what: &str,
) -> Result<Success, Failure> {
    let (done, took) = timed_commit(rig, token, what);
    println!(
        "WB2 {what}: commit {} ms -> {}",
        took.as_millis(),
        outcome(&done)
    );
    done
}
/// [`bounded_commit`] returning its wall time, printing nothing.
pub fn timed_commit(
    rig: &rig::Rig,
    token: WorkspaceToken,
    what: &str,
) -> (Result<Success, Failure>, Duration) {
    let service = rig.harness.service.clone();
    let (send, receive) = mpsc::channel();
    let started = Instant::now();
    std::thread::spawn(move || {
        let done = service.execute_control(&Request::Commit(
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
    (done, started.elapsed())
}
/// One unmount on another thread, waited for at most 30 s.
pub fn bounded_unmount(
    rig: &rig::Rig,
    token: WorkspaceToken,
    what: &str,
) -> Result<Success, Failure> {
    let service = rig.harness.service.clone();
    let (send, receive) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = send.send(service.unmount(token));
    });
    let done = receive
        .recv_timeout(Duration::from_secs(30))
        .unwrap_or_else(|_| panic!("{what}: unmount did not return within 30 s (hang)"));
    println!("WB2 {what}: unmount -> {}", outcome(&done));
    done
}
/// A bounded one-line description of a control answer.
pub fn outcome(done: &Result<Success, Failure>) -> String {
    match done {
        Ok(done) => match &done.reply {
            Reply::Committed {
                outcome: CommitOutcome::Committed { .. },
                merged: None,
                folded: false,
            } => "Committed".into(),
            Reply::Committed {
                outcome: CommitOutcome::UpToDate { .. },
                merged: None,
                folded: false,
            } => "UpToDate".into(),
            Reply::Committed {
                merged: Some(_),
                folded: false,
                ..
            } => "MergeCommitted".into(),
            Reply::Committed {
                merged: Some(_),
                folded: true,
                ..
            } => "MergeFolded".into(),
            Reply::Conflict(_) => "Conflict".into(),
            Reply::ForceUnmounted(_) => "ForceUnmounted".into(),
            other => format!("{other:?}").chars().take(400).collect(),
        },
        Err(failure) => short(failure),
    }
}
pub fn short(failure: &Failure) -> String {
    match failure {
        Failure::Commit(failed) => format!(
            "Err Commit phase={:?} error={:?} published={}",
            failed.phase,
            failed.error,
            failed.published.is_some()
        )
        .chars()
        .take(600)
        .collect(),
        Failure::Custody(refusal) => format!(
            "Err Custody code={:?} phase={} published={} detail={}",
            refusal.code,
            refusal.phase,
            refusal.published.is_some(),
            refusal.detail
        ),
        other => format!("Err {other:?}").chars().take(600).collect(),
    }
}
/// `LiveConflict`, and whether the Commit was published regardless.
pub fn live_conflict(done: &Result<Success, Failure>) -> Option<bool> {
    match done {
        Err(Failure::Commit(failed))
            if matches!(failed.error, CommitError::LiveConflict { .. }) =>
        {
            Some(failed.published.is_some())
        }
        _ => None,
    }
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
        "{what}: {} bytes against {} expected, first difference at {first}: {:?}",
        actual.len(),
        expected.len(),
        String::from_utf8_lossy(&actual[first..actual.len().min(first + 40)])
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
/// Count of non-overlapping occurrences of `needle`.
pub fn count(haystack: &[u8], needle: &[u8]) -> usize {
    haystack
        .windows(needle.len())
        .filter(|window| *window == needle)
        .count()
}
/// A helper child process (as root, the test's identity) that blocks on its
/// standard input; killed and reaped on drop.
pub struct Helper {
    child: Option<Child>,
    pub stdout: Option<BufReader<ChildStdout>>,
}
impl Helper {
    pub fn spawn(program: &str, args: &[&str], directory: &Path) -> Self {
        let mut command = Command::new(program);
        // The child keeps only its three standard streams: a hung child
        // must never keep this process's /dev/fuse descriptors alive.
        unsafe {
            command.pre_exec(|| {
                nix::libc::syscall(nix::libc::SYS_close_range, 3u32, u32::MAX, 0u32);
                Ok(())
            });
        }
        let mut child = command
            .args(args)
            .current_dir(directory)
            .env("LC_ALL", "C")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap();
        let stdout = child.stdout.take().map(BufReader::new);
        Self {
            child: Some(child),
            stdout,
        }
    }
    /// The next line of its standard output, waited for at most `wait`.
    pub fn line(&mut self, wait: Duration) -> Option<String> {
        let mut reader = self.stdout.take()?;
        let (send, receive) = mpsc::channel();
        std::thread::spawn(move || {
            let mut line = String::new();
            let read = reader.read_line(&mut line);
            let _ = send.send((reader, read.map(|n| (n, line))));
        });
        let (reader, read) = receive.recv_timeout(wait).ok()?;
        self.stdout = Some(reader);
        match read {
            Ok((0, _)) | Err(_) => None,
            Ok((_, line)) => Some(line.trim_end().to_owned()),
        }
    }
    pub fn pid(&self) -> u32 {
        self.child.as_ref().unwrap().id()
    }
    /// SIGKILL and reap.
    pub fn kill(mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
    /// Closes its standard input and waits, bounded, for it to exit.
    pub fn release(mut self) -> bool {
        let mut child = self.child.take().unwrap();
        drop(child.stdin.take());
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                return status.success();
            }
            if Instant::now() > deadline {
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}
impl Drop for Helper {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}
/// This process's resident set (the daemon runs in-process here), KiB.
pub fn vm_rss_kib() -> u64 {
    // VmRSS uses approximate counters. Their errors can exceed the margin
    // in the difference of two lookup deltas. Sum the resident mappings.
    std::fs::read_to_string("/proc/self/smaps_rollup")
        .expect("measuring lookup RSS requires Linux smaps_rollup")
        .lines()
        .find_map(|line| line.strip_prefix("Rss:"))
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|n| n.parse().ok())
        .unwrap()
}

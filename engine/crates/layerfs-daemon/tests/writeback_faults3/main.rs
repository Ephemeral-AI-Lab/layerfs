//! Third outside-in fault round against Workspaces mounted with the kernel
//! writeback cache (`AttachWith { writeback: true }`), aimed at the round-2
//! changes: the published-not-installed fold-back, stale and missing kernel
//! names, the release of many cached-only files, concurrent control calls,
//! a writeback Workspace beside a default one, a refused writeback Attach,
//! fsync'd prefixes across Commits and write-out failures during a
//! fold-back. Expectations come from the documented writeback
//! contract, never from the implementation's own tests. Linux FUSE mount
//! tests, one module per topic. Helpers are copied from `writeback_faults2`.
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

mod attach;
mod concurrency;
mod foldback;
mod fsync;
mod names;
mod release;

use layerfs_daemon::workspace::{Failure, Success};
use layerfs_history::CommitOutcome;
use layerfs_protocol::daemon::{Reply, Request, UnmountControl, WorkspaceToken};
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
        Reply::Committed(outcome) => outcome,
        Reply::MergeCommitted(merged) => &merged.outcome,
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
        "WB3 {what}: commit {} ms -> {}",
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
        let done =
            service.execute_control(&Request::Commit(layerfs_protocol::daemon::CommitControl {
                token,
                force: false,
                message: None,
                expected: None,
            }));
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
    discard: bool,
    what: &str,
) -> Result<Success, Failure> {
    let service = rig.harness.service.clone();
    let (send, receive) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = send
            .send(service.execute_control(&Request::Unmount(UnmountControl { token, discard })));
    });
    let done = receive
        .recv_timeout(Duration::from_secs(30))
        .unwrap_or_else(|_| panic!("{what}: unmount did not return within 30 s (hang)"));
    println!(
        "WB3 {what}: unmount(discard={discard}) -> {}",
        outcome(&done)
    );
    done
}
/// A bounded one-line description of a control answer.
pub fn outcome(done: &Result<Success, Failure>) -> String {
    match done {
        Ok(done) => match &done.reply {
            Reply::Committed(CommitOutcome::Committed { .. }) => "Committed".into(),
            Reply::Committed(CommitOutcome::UpToDate { .. }) => "UpToDate".into(),
            Reply::MergeCommitted(_) => "MergeCommitted".into(),
            Reply::Conflict(_) => "Conflict".into(),
            Reply::Unmounted(_) => "Unmounted".into(),
            Reply::Dirty(report) => {
                let text = format!("Dirty {report:?}");
                text.chars().take(400).collect()
            }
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
    let status = std::fs::read_to_string("/proc/self/status").unwrap();
    status
        .lines()
        .find_map(|line| line.strip_prefix("VmRSS:"))
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|n| n.parse().ok())
        .unwrap()
}

// ---- Round 3 helpers ----------------------------------------------------

/// A tree reduced to what the model checks: path -> (kind, bytes). A
/// directory's bytes are empty; the root entry is left out.
pub type Tree = std::collections::BTreeMap<String, (u8, Vec<u8>)>;
pub fn tree(flat: &Flat) -> Tree {
    flat.iter()
        .filter(|(path, _)| !path.is_empty())
        .map(|(path, seen)| {
            let bytes = if seen.kind == model::DIRECTORY {
                Vec::new()
            } else {
                seen.payload.clone()
            };
            (
                String::from_utf8_lossy(path).into_owned(),
                (seen.kind, bytes),
            )
        })
        .collect()
}
/// Every difference between `actual` and `expected`, one line each.
pub fn diff(actual: &Tree, expected: &Tree) -> Vec<String> {
    let mut out = Vec::new();
    for (path, (kind, bytes)) in expected {
        match actual.get(path) {
            None => out.push(format!("LOST {path} ({} bytes)", bytes.len())),
            Some((k, _)) if k != kind => out.push(format!("KIND {path}: {k} vs {kind}")),
            Some((_, b)) if b != bytes => out.push(format!(
                "BYTES {path}: {:?} vs expected {:?}",
                String::from_utf8_lossy(&b[..b.len().min(120)]),
                String::from_utf8_lossy(&bytes[..bytes.len().min(120)])
            )),
            _ => {}
        }
    }
    for (path, (_, bytes)) in actual {
        if !expected.contains_key(path) {
            out.push(format!(
                "EXTRA {path}: {:?}",
                String::from_utf8_lossy(&bytes[..bytes.len().min(80)])
            ));
        }
    }
    out
}
pub fn set(t: &mut Tree, path: &str, bytes: &[u8]) {
    t.insert(path.into(), (FILE, bytes.to_vec()));
}
pub fn del(t: &mut Tree, path: &str) {
    assert!(t.remove(path).is_some(), "model: {path} absent");
}
pub fn ren(t: &mut Tree, from: &str, to: &str) {
    let seen = t
        .remove(from)
        .unwrap_or_else(|| panic!("model: {from} absent"));
    t.insert(to.into(), seen);
}
/// The Branch head's tree, read through a fresh bind.
pub fn head_tree(rig: &rig::Rig) -> Tree {
    let root = rig.history().records[0].root;
    tree(&rig.published(root))
}
/// The mount's tree, read with ordinary syscalls.
pub fn view_tree(ready: &layerfs_protocol::daemon::ReadyMount) -> Tree {
    tree(&rig::host(rig::root(ready)))
}
/// The conflict report of a content Conflict, else `None`.
pub fn conflict_of(done: &Result<Success, Failure>) -> Option<String> {
    match done {
        Ok(Success {
            reply: Reply::Conflict(report),
            ..
        }) => Some(format!(
            "{:?}",
            report
                .conflicts
                .iter()
                .map(|c| (c.path.clone(), format!("{:?}", c.kind)))
                .collect::<Vec<_>>()
        )),
        _ => None,
    }
}
/// The overlay quota: the empty schema plus `room` pages.
pub fn quota(room: u32) -> layerfs_overlay::ProfileConfig {
    let path = std::env::temp_dir().join(format!("wb3-quota-{}.sqlite", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let probe =
        layerfs_overlay::Overlay::create(&path, layerfs_overlay::ProfileConfig::default()).unwrap();
    let pages = probe.pages().unwrap().0;
    probe.close_database().unwrap();
    std::fs::remove_file(&path).unwrap();
    layerfs_overlay::ProfileConfig {
        pager_kib: 2048,
        max_pages: Some(u32::try_from(pages).unwrap() + room),
    }
}
/// Deterministic bytes of a given seed.
pub fn bytes_seeded(seed: u32, length: usize) -> Vec<u8> {
    (0..length)
        .map(|n| ((n as u32).wrapping_mul(2_654_435_761) >> 13).wrapping_add(seed) as u8)
        .collect()
}

/// Files of the published-not-installed race: one per attempt.
pub const RACE: usize = 1500;
/// The race files' base bytes: three lines, so a change to the first line
/// and an append at the end merge as text.
pub const RACE_BASE: &[u8] = b"l1\nl2\nl3\n";

/// A published-not-installed writeback Workspace: its late descriptor of
/// `name` (opened read-write, append) is still open.
pub struct Deferred {
    pub a: layerfs_protocol::daemon::ReadyMount,
    pub fd: File,
    pub target: std::path::PathBuf,
    pub name: String,
    pub round: usize,
}

/// An adaptive delay window for the race (as `writeback_faults4`'s): the
/// last delay refused (opened before the held check) and the last merged
/// (opened after the install), tracking a boundary that drifts as the
/// Workspace grows.
#[derive(Default)]
struct Window {
    early: Duration,
    late: Option<Duration>,
    span: Option<Duration>,
}
impl Window {
    fn delay(&self, k: usize) -> Duration {
        let Some(span) = self.span else {
            return Duration::ZERO;
        };
        let jitter = ((k * 37) % 41) as f64 / 40.0;
        match self.late {
            Some(late) => {
                let gap = late
                    .saturating_sub(self.early)
                    .max(Duration::from_micros(400));
                self.early + gap.mul_f64(0.2 + 0.6 * jitter)
            }
            None => self.early + span.mul_f64(0.1 * (1.0 + jitter)),
        }
    }
    fn took(&mut self, took: Duration) {
        if self.span.is_none() {
            self.span = Some(took.max(Duration::from_millis(5)));
        }
    }
    fn refused(&mut self, delay: Duration) {
        self.early = delay;
        if self
            .late
            .is_some_and(|late| late <= delay + Duration::from_micros(300))
        {
            self.late = Some(delay + Duration::from_micros(1500));
        }
    }
    fn merged(&mut self, delay: Duration) {
        self.late = Some(delay);
        if self.early + Duration::from_micros(300) >= delay {
            self.early = delay.saturating_sub(Duration::from_micros(1500));
        }
    }
}

/// The published-not-installed race on one writeback Workspace A (as
/// `writeback_faults4`'s `defer_same`, which a fresh Workspace per round
/// could not match: its bind tags cap it near 110 rounds, and a run
/// sometimes met no deferral in all of them). Per attempt `k`, one race
/// file each: A makes `prepare(A's root, k)`, the default Workspace `b`
/// changes `race/fK` with `change(path)` and commits, and A commits while
/// a thread opens A's `race/fK` after an adaptive delay. Returns the first
/// attempt published but not installed, its late descriptor still open.
pub fn defer(
    rig: &rig::Rig,
    b: &layerfs_protocol::daemon::ReadyMount,
    budget: Duration,
    prepare: &dyn Fn(&Path, usize),
    change: &dyn Fn(&Path),
) -> Option<Deferred> {
    use std::sync::{Arc, Barrier};
    let started = Instant::now();
    let a = rig.mount_writeback(10);
    let mut window = Window::default();
    let (mut merged, mut refused) = (0, 0);
    for k in 0..RACE {
        if started.elapsed() > budget {
            break;
        }
        prepare(rig::root(&a), k);
        let name = format!("race/f{k:03}");
        change(&rig::root(b).join(&name));
        let (pushed, _) = timed_commit(rig, b.token, "B");
        assert!(pushed.is_ok(), "B attempt {k}: {}", outcome(&pushed));
        let target = rig::root(&a).join(&name);
        let delay = window.delay(k);
        let go = Arc::new(Barrier::new(2));
        let (send, seen) = mpsc::channel();
        let opener = {
            let (go, target) = (go.clone(), target.clone());
            std::thread::spawn(move || {
                go.wait();
                std::thread::sleep(delay);
                let _ = send.send(
                    OpenOptions::new()
                        .read(true)
                        .append(true)
                        .open(&target)
                        .unwrap(),
                );
            })
        };
        go.wait();
        let (first, took) = timed_commit(rig, a.token, "A");
        window.took(took);
        opener.join().unwrap();
        let fd = seen.recv_timeout(Duration::from_secs(5)).unwrap();
        match live_conflict(&first) {
            Some(true) => {
                println!(
                    "WB3 defer: attempt {k} published, not installed (delay {delay:?}) after {merged} merged, {refused} refused, {:?}",
                    started.elapsed()
                );
                return Some(Deferred {
                    a,
                    fd,
                    target,
                    name,
                    round: k,
                });
            }
            Some(false) => {
                refused += 1;
                window.refused(delay);
            }
            None => {
                assert!(first.is_ok(), "attempt {k}: {}", outcome(&first));
                merged += 1;
                window.merged(delay);
            }
        }
    }
    println!(
        "WB3 defer: NOT_REACHED in {:?}: merged {merged} refused {refused}",
        started.elapsed()
    );
    let _ = rig.harness.try_unmount(a.token);
    None
}
/// Commits up to `attempts` times until one answers other than
/// `LiveConflict`; every answer is returned, the last one decides.
pub fn commit_through(
    rig: &rig::Rig,
    token: WorkspaceToken,
    attempts: usize,
    what: &str,
) -> (Result<Success, Failure>, Vec<String>) {
    let mut answers = Vec::new();
    for attempt in 0..attempts {
        let done = bounded_commit(rig, token, &format!("{what} #{attempt}"));
        answers.push(outcome(&done));
        if live_conflict(&done).is_none() || attempt + 1 == attempts {
            return (done, answers);
        }
        std::thread::sleep(Duration::from_millis(150));
    }
    unreachable!()
}
/// A control answer in full: the reply's outline, or the failure's Debug.
pub fn refusal_text(done: &Result<Success, Failure>) -> String {
    match done {
        Ok(_) => format!("Ok {}", outcome(done)),
        Err(failure) => format!("{failure:?}").chars().take(1500).collect(),
    }
}

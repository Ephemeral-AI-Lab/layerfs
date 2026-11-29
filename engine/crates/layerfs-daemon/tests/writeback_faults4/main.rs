//! Fourth outside-in fault round against Workspaces mounted with the kernel
//! writeback cache, aimed at the round-3 change: the fold-back of a
//! published, not installed writeback Commit records the capture's
//! candidate root as `PendingMerge::merge_base`, and the next Commit merges
//! against it. Each scenario walks that record's lifecycle (Conflict and
//! resolution, the forced path, normal and discarding unmounts, two
//! deferrals in a row, directory renames, delete-then-recreate, `.lww`, a
//! head moving every few milliseconds) and checks the head and the view
//! against an exact model. Expectations come from the documented
//! writeback contract, never from the implementation's own tests.
//! Linux FUSE mount tests. Helpers are copied from `writeback_faults3`.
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

mod custody;
mod default_mount;
mod deferrals;
mod lifecycle;
mod shapes;
mod stream;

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
        "WB4 {what}: commit {} ms -> {}",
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
        "WB4 {what}: unmount(discard={discard}) -> {}",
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
    let path = std::env::temp_dir().join(format!("wb4-quota-{}.sqlite", std::process::id()));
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

/// Files of the published-not-installed race.
pub const RACE: usize = 110;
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

/// Round 2's adaptive race (`writeback_faults2/published.rs`), with the
/// two sides' changes given: rounds of a fresh writeback Workspace A that
/// makes `prepare(A's root, round)`, while the default Workspace `b`
/// changes `race/fNNN` with `change(path)` and commits; A commits while a
/// thread opens A's `race/fNNN` after a delay closing in on the boundary
/// between refused and merged. Returns the first round published but not
/// installed, its late descriptor still open.
pub fn defer(
    rig: &rig::Rig,
    b: &layerfs_protocol::daemon::ReadyMount,
    budget: Duration,
    prepare: &dyn Fn(&Path, usize),
    change: &dyn Fn(&Path),
) -> Option<Deferred> {
    defer_from(rig, b, budget, 0, prepare, change)
}
/// [`defer`] whose rounds start at race file (and tag offset) `start`.
pub fn defer_from(
    rig: &rig::Rig,
    b: &layerfs_protocol::daemon::ReadyMount,
    budget: Duration,
    start: usize,
    prepare: &dyn Fn(&Path, usize),
    change: &dyn Fn(&Path),
) -> Option<Deferred> {
    use std::sync::{Arc, Barrier};
    let started = Instant::now();
    let mut span = Duration::from_millis(20);
    let (mut early, mut late) = (Duration::ZERO, None::<Duration>);
    let (mut merged, mut refused) = (0, 0);
    for n in start..RACE {
        if started.elapsed() > budget {
            break;
        }
        let a = rig.mount_writeback(10 + n as u8);
        prepare(rig::root(&a), n);
        let name = format!("race/f{n:03}");
        change(&rig::root(b).join(&name));
        let (pushed, _) = timed_commit(rig, b.token, "B");
        assert!(pushed.is_ok(), "B round {n}: {}", outcome(&pushed));
        let target = rig::root(&a).join(&name);
        let open = late.unwrap_or(span.mul_f64(1.3)).saturating_sub(early);
        let delay = if n == start {
            Duration::ZERO
        } else {
            early + open.mul_f64(0.3 + ((n * 37) % 40) as f64 / 100.0)
        };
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
        if n == start {
            span = took.max(Duration::from_millis(5));
        }
        opener.join().unwrap();
        let fd = seen.recv_timeout(Duration::from_secs(5)).unwrap();
        match live_conflict(&first) {
            Some(true) => {
                println!(
                    "WB4 defer: round {n} published, not installed (delay {delay:?}, span {span:?}) after {merged} merged, {refused} refused, {:?}",
                    started.elapsed()
                );
                return Some(Deferred {
                    a,
                    fd,
                    target,
                    name,
                    round: n,
                });
            }
            Some(false) => {
                refused += 1;
                early = early.max(delay);
            }
            None => {
                assert!(first.is_ok(), "round {n}: {}", outcome(&first));
                merged += 1;
                late = Some(late.map_or(delay, |late| late.min(delay)));
            }
        }
        if let Some(bound) = late {
            if bound <= early + Duration::from_micros(100) {
                let middle = (early + bound) / 2;
                early = middle.saturating_sub(Duration::from_micros(600));
                late = Some(middle + Duration::from_micros(600));
            }
        }
        drop(fd);
        let gone = rig.harness.try_unmount(a.token);
        assert!(gone.is_ok(), "round {n} discard: {}", outcome(&gone));
    }
    println!(
        "WB4 defer: NOT_REACHED in {:?}: merged {merged} refused {refused}",
        started.elapsed()
    );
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

// ---- Round 4 helpers ----------------------------------------------------

/// Race files of the base: more than [`RACE`] rounds of fresh Workspaces,
/// for the single-Workspace race ([`defer_same`]).
pub const RACE_FILES: usize = 1500;
/// The merge-base attack's budget for the adaptive race.
pub const BUDGET: Duration = Duration::from_secs(55);
/// Line 1 of a race file as the other side changes it.
pub const B_LINE1: &[u8] = b"L1-B\nl2\nl3\n";
/// A race file after the other side's append.
pub const B_APPEND: &[u8] = b"l1\nl2\nl3\nB-append\n";
/// The deferred file after the merge's line 1 and the late append.
pub const MERGED_LATE: &[u8] = b"L1-B\nl2\nl3\nA-late\n";

/// The round-4 base: the race files, a few kept files, one deletable file
/// per round (`gone/dNNN`), `.lww` rules for `*.cfg` and two such files.
pub fn base(source: &Path) {
    for directory in ["race", "keep", "own", "cdir", "gone", "cfg"] {
        std::fs::create_dir(source.join(directory)).unwrap();
    }
    for n in 0..RACE_FILES {
        std::fs::write(source.join(format!("race/f{n:03}")), RACE_BASE).unwrap();
    }
    for n in 0..RACE {
        std::fs::write(source.join(format!("gone/d{n:03}")), format!("d{n}\n")).unwrap();
    }
    std::fs::write(source.join("keep/del.txt"), b"del\n").unwrap();
    std::fs::write(source.join("keep/ren.txt"), b"ren\n").unwrap();
    std::fs::write(source.join("keep/stay.txt"), b"stay\n").unwrap();
    std::fs::write(source.join("cdir/seed"), b"seed\n").unwrap();
    std::fs::write(source.join(".lww"), b"*.cfg\n").unwrap();
    std::fs::write(source.join("cfg/one.cfg"), b"one\n").unwrap();
    std::fs::write(source.join("cfg/two.cfg"), b"two\n").unwrap();
}
pub fn scratch(root: &Path, n: usize) {
    std::fs::write(root.join(format!("own/scratch{n:03}")), format!("s{n}\n")).unwrap();
}
pub fn line1(path: &Path) {
    std::fs::write(path, B_LINE1).unwrap();
}
pub fn append(path: &Path) {
    use std::io::Write;
    let mut f = OpenOptions::new().append(true).open(path).unwrap();
    f.write_all(b"B-append\n").unwrap();
}
/// A rig on [`base`], the default Workspace B (tag 2) and the first
/// published-not-installed round; panics `NOT_REACHED` when none came.
pub fn setup(
    label: &str,
    prepare: &dyn Fn(&Path, usize),
    change: &dyn Fn(&Path),
) -> (rig::Rig, layerfs_protocol::daemon::ReadyMount, Deferred) {
    setup_profiled(
        label,
        layerfs_overlay::ProfileConfig::default(),
        prepare,
        change,
    )
}
/// [`setup`] whose overlay files use `profile`.
pub fn setup_profiled(
    label: &str,
    profile: layerfs_overlay::ProfileConfig,
    prepare: &dyn Fn(&Path, usize),
    change: &dyn Fn(&Path),
) -> (rig::Rig, layerfs_protocol::daemon::ReadyMount, Deferred) {
    let rig = rig::Rig::profiled(label, profile, base);
    let b = rig.mount(2);
    let deferred = defer(&rig, &b, BUDGET, prepare, change)
        .unwrap_or_else(|| panic!("NOT_REACHED: no published-not-installed round"));
    (rig, b, deferred)
}
/// The new file, deletion and rename made after a deferral, applied to the
/// mount and to the model.
pub fn ordinary_changes(a: &layerfs_protocol::daemon::ReadyMount, model: &mut Tree) {
    let mount = rig::root(a);
    std::fs::write(mount.join("new.txt"), b"new\n").unwrap();
    std::fs::remove_file(mount.join("keep/del.txt")).unwrap();
    std::fs::rename(mount.join("keep/ren.txt"), mount.join("keep/renamed.txt")).unwrap();
    set(model, "new.txt", b"new\n");
    del(model, "keep/del.txt");
    ren(model, "keep/ren.txt", "keep/renamed.txt");
}
/// Appends the late bytes through the deferral's own descriptor and closes it.
pub fn late_append(fd: File, bytes: &[u8]) {
    use std::io::Write;
    let mut fd = fd;
    fd.write_all(bytes).unwrap();
    drop(fd);
}
pub fn report(what: &str, lines: &[String]) {
    println!("WB4 {what}: {} difference(s)", lines.len());
    for line in lines.iter().take(40) {
        println!("WB4 {what}:   {line}");
    }
}
/// Head and view against `model`, each difference prefixed.
pub fn check(
    rig: &rig::Rig,
    view: Option<&layerfs_protocol::daemon::ReadyMount>,
    model: &Tree,
    what: &str,
) -> Vec<String> {
    let head = diff(&head_tree(rig), model);
    report(&format!("{what} head"), &head);
    let mut out: Vec<String> = head
        .into_iter()
        .map(|l| format!("{what} head: {l}"))
        .collect();
    if let Some(view) = view {
        let seen = diff(&view_tree(view), model);
        report(&format!("{what} view"), &seen);
        out.extend(seen.into_iter().map(|l| format!("{what} view: {l}")));
    }
    out
}
/// One forced Commit on another thread, waited for at most 30 s.
pub fn force_commit(rig: &rig::Rig, token: WorkspaceToken, what: &str) -> Result<Success, Failure> {
    let service = rig.harness.service.clone();
    let (send, receive) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = send.send(service.execute_control(&Request::Commit(
            layerfs_protocol::daemon::CommitControl {
                token,
                force: true,
                message: None,
                expected: None,
            },
        )));
    });
    let done = receive
        .recv_timeout(Duration::from_secs(30))
        .unwrap_or_else(|_| panic!("{what}: forced Commit did not return within 30 s (hang)"));
    println!("WB4 {what}: forced commit -> {}", outcome(&done));
    done
}
/// A clean (not conflicted) successful Commit.
pub fn clean(done: &Result<Success, Failure>) -> bool {
    done.is_ok() && conflict_of(done).is_none()
}
/// One round of the second-stage race on an existing writeback Workspace
/// `a`: B changes `race/fK` with `change` and publishes; `a` commits while
/// a thread opens `a`'s `race/fK` (read, append) after `delay`. Returns the
/// answer, its wall time and the descriptor.
pub fn race_round(
    rig: &rig::Rig,
    a: &layerfs_protocol::daemon::ReadyMount,
    b: &layerfs_protocol::daemon::ReadyMount,
    k: usize,
    delay: Duration,
    change: &dyn Fn(&Path),
) -> (Result<Success, Failure>, Duration, File) {
    use std::sync::{Arc, Barrier};
    let name = format!("race/f{k:03}");
    change(&rig::root(b).join(&name));
    let (pushed, _) = timed_commit(rig, b.token, "B");
    assert!(pushed.is_ok(), "B stage-2 {k}: {}", outcome(&pushed));
    let target = rig::root(a).join(&name);
    let go = Arc::new(Barrier::new(2));
    let (send, seen) = mpsc::channel();
    let opener = {
        let go = go.clone();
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
    let (done, took) = timed_commit(rig, a.token, "A stage-2");
    opener.join().unwrap();
    let fd = seen.recv_timeout(Duration::from_secs(5)).unwrap();
    (done, took, fd)
}

/// An adaptive delay window for the single-Workspace race: the last delay
/// refused (opened before the held check) and the last merged (opened after
/// the install), tracking a boundary that drifts as the Workspace grows.
#[derive(Default)]
pub struct Window {
    early: Duration,
    late: Option<Duration>,
    span: Option<Duration>,
}
impl Window {
    pub fn delay(&self, k: usize) -> Duration {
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
    pub fn took(&mut self, took: Duration) {
        if self.span.is_none() {
            self.span = Some(took.max(Duration::from_millis(5)));
        }
    }
    pub fn refused(&mut self, delay: Duration) {
        self.early = delay;
        if self
            .late
            .is_some_and(|late| late <= delay + Duration::from_micros(300))
        {
            self.late = Some(delay + Duration::from_micros(1500));
        }
    }
    pub fn merged(&mut self, delay: Duration) {
        self.late = Some(delay);
        if self.early + Duration::from_micros(300) >= delay {
            self.early = delay.saturating_sub(Duration::from_micros(1500));
        }
    }
}
/// The first published-not-installed round of the existing writeback
/// Workspace `a`, one race file per attempt from `*next` (advanced), each
/// attempt preceded by `before(k)`. Returns the late descriptor and `k`.
pub fn defer_same(
    rig: &rig::Rig,
    a: &layerfs_protocol::daemon::ReadyMount,
    b: &layerfs_protocol::daemon::ReadyMount,
    window: &mut Window,
    next: &mut usize,
    deadline: Instant,
    before: &dyn Fn(usize),
) -> Option<(File, usize)> {
    let (mut merged, mut refused) = (0, 0);
    while *next < RACE_FILES && Instant::now() < deadline {
        let k = *next;
        *next += 1;
        before(k);
        let delay = window.delay(k);
        let (done, took, fd) = race_round(rig, a, b, k, delay, &line1);
        window.took(took);
        match live_conflict(&done) {
            Some(true) => {
                println!(
                    "WB4 defer_same: {k} published, not installed (delay {delay:?}) after {merged} merged, {refused} refused"
                );
                return Some((fd, k));
            }
            Some(false) => {
                refused += 1;
                window.refused(delay);
            }
            None => {
                assert!(
                    done.is_ok() && conflict_of(&done).is_none(),
                    "defer_same {k}: {}",
                    outcome(&done)
                );
                merged += 1;
                window.merged(delay);
            }
        }
    }
    println!("WB4 defer_same: NOT_REACHED after {merged} merged, {refused} refused");
    None
}

//! Design D's trigger (#848 §5.B, §6.4, §7.13): the one scan a
//! `sandbox create`/`remove` (and the explicit `sandbox gc --trigger`) can
//! start, and the detached process that runs it.
//!
//! `sandbox create` and `sandbox remove` never scan in their own thread: the
//! caller of a scan is the detached `layerfs sandbox gc --trigger` process.
//! The create/remove side only **claims a spawn window** in
//! `sandbox/.reconcile/last-spawn` (under the non-blocking `spawn.lock`), so
//! the number of spawned scans stays O(calls) and a burst of creates shares
//! one scan: the window is `{pid, at_ms, nonce, child?}` and is stale when it
//! is older than [`SCAN_BUDGET`] or more than one budget in the future (a
//! clock step back must not pin a window forever). A fresh window merges the
//! call — no spawn, no `left` line. `create` does not claim a window while
//! `sandbox/<name>` already exists (it answers `Exists` anyway).
//!
//! The scan process takes `sandbox/.reconcile/lock` (non-blocking `flock`),
//! writes `lock.owner` atomically, runs [`crate::lifecycle::collect::records`]
//! once and exits. Its observable contract is exactly one terminating line:
//!
//! - the winner: exit 0 and exactly one `kind:"scan"` line (that line is
//!   written by `records`, whatever the counts are; an empty scan is still a
//!   scan);
//! - a side that did not scan (the lock is held, `lock.owner` cannot be
//!   written, `.reconcile` cannot be made): exit 0 and exactly one
//!   `kind:"left"` line with its reason, no `scan` line;
//! - no `sandbox gc --trigger` word at all: the caller's `USAGE` == 2 path,
//!   which never reaches this module;
//! - neither line can be written (the log cannot be opened): exit 125, the
//!   preflight refuses before any effect.
//!
//! The log preflight is the first thing the scan process does: `log/` is made
//! and `log/sweep.jsonl` is opened and closed (no line written), so a home
//! without `log/` gets the file (and a later append never meets ENOENT) and a
//! log that cannot be opened refuses before any record was touched. A failed
//! write inside the scan is reported by `records` returning `Err`: the scan
//! line is the completion record, and no completion line means no success.
//!
//! Residual: the executor probe and the detached process are Unix only, like
//! the rest of the lifecycle; on a platform without them no scan is spawned
//! and the failure is one `left(executor-unavailable)` line.
use crate::lifecycle::collect::{records, MARKER_DIR};
use crate::lifecycle::create::BuildId;
use layerfs_home::disk::{self, paths};
use layerfs_home::lock::flock;
use layerfs_home::reply::outcome::failed;
use layerfs_protocol::sdk::{hex, SdkRefusal, SdkValue};
use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

/// The hard wall-clock bound of one scan (`SCAN_BUDGET`, §6.2(4)): the spawn
/// window expires after it, and the detached process is given this long
/// before its watchdog ends it. The current scan has no unbounded step, so
/// the budget bounds the window, not a blocking stop.
pub const SCAN_BUDGET: Duration = Duration::from_secs(30);

/// The setting a deterministic test target sets to `0`/`off` to skip the
/// trigger entirely (no executor probe, no window, no `left` line): without
/// it every in-process create of a target that has no build identity would
/// write one `executor-unavailable` line.
pub const TEST_SWITCH: &str = "LAYERFS_TEST_RECONCILE";

/// The spawn window beside the markers.
pub const LAST_SPAWN: &str = "last-spawn";
const SPAWN_LOCK: &str = "spawn.lock";
const SCAN_LOCK: &str = "lock";
const OWNER: &str = "lock.owner";
/// `log/sweep.jsonl`, the line file shared with the run-root sweep.
const SWEEP_LOG: &str = "sweep.jsonl";

/// How one `sandbox gc --trigger` ended, for the CLI's exit code.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Run {
    /// The caller took the lock and ran the scan: one `scan` line was written.
    Scanned,
    /// The caller did not scan: one `left` line says why.
    Left,
    /// Not even that line could be written: `REFUSED` (125).
    Refused,
}

/// The spawn window: who claimed it, when, and the child it spawned.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Window {
    /// The claiming process.
    pub pid: u32,
    /// When it claimed, in milliseconds since the epoch.
    pub at_ms: i64,
    /// The claim's nonce: a later writer only knows the window is still its
    /// own if this value is unchanged.
    pub nonce: String,
    /// The spawned process, once it is known (diagnostic only).
    pub child: Option<u32>,
}

fn marker_dir(home: &Path) -> PathBuf {
    home.join("sandbox").join(MARKER_DIR)
}

fn setting_off() -> bool {
    matches!(
        std::env::var(TEST_SWITCH).as_deref(),
        Ok("0" | "off" | "false")
    )
}

/// The LayerFS root that holds `home`: the home itself when it holds
/// `layerfs.json`, else its parent while that holds a `home/`.
#[must_use]
pub fn root_of(home: &Path) -> PathBuf {
    if home.join("layerfs.json").is_file() {
        return home.to_owned();
    }
    match home.parent() {
        Some(parent) if home.file_name().is_some_and(|name| name == "home") => parent.to_owned(),
        _ => home.to_owned(),
    }
}

/// The log preflight: make `log/` and open `log/sweep.jsonl` for append,
/// writing nothing. The scan must fail here, before any effect, when the log
/// cannot be written.
///
/// # Errors
///
/// The home's own refusal when `log/` cannot be made or the file cannot be
/// opened.
pub fn preflight(home: &Path) -> Result<(), SdkRefusal> {
    let dir = paths::log_dir(home);
    disk::private_dir(&dir)?;
    OpenOptions::new()
        .append(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(dir.join(SWEEP_LOG))
        .map(drop)
        .map_err(failed)
}

/// Appends one `left` line of the trigger itself (no per-Sandbox name): the
/// side that did not scan, or the create/remove that could not resolve an
/// executor.
fn log_left(home: &Path, reason: &str) -> Result<(), SdkRefusal> {
    let value = SdkValue::map([
        ("at", SdkValue::Int(disk::now_ms())),
        ("pid", SdkValue::Int(i64::from(std::process::id()))),
        ("kind", SdkValue::text("left")),
        ("path", SdkValue::text(home.display().to_string())),
        ("reason", SdkValue::text(reason)),
        ("message", SdkValue::text(left_reason(reason))),
    ]);
    layerfs_home::log::lines::log_line(home, SWEEP_LOG, &value)
}

fn left_reason(reason: &str) -> &'static str {
    match reason {
        "scan-running" => "another scan holds the lock, so this run did not scan",
        "scan-overdue" => {
            "the scan that holds the lock is past its deadline, so this run did not scan"
        }
        "scan-owner-write" => {
            "the lock was taken but its owner could not be written, so this run did not scan"
        }
        "reconcile-unavailable" => "the marker folder cannot be made, so this run did not scan",
        "executor-unavailable" => {
            "no layerfs executable with this build's identity is available, so no scan was started"
        }
        "executor-mismatch" => {
            "the layerfs executable on PATH is not this build, so no scan was started"
        }
        "executor-spawn" => "the scan process could not be started",
        _ => "this run did not scan",
    }
}

/// Opens `dir/name` for a `flock`.
fn open_lock(dir: &Path, name: &str) -> Result<File, SdkRefusal> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(dir.join(name))
        .map_err(failed)
}

fn read_window(dir: &Path) -> Option<Window> {
    let value = disk::read_record(&dir.join(LAST_SPAWN)).ok().flatten()?;
    Some(Window {
        pid: u32::try_from(value.get_int("pid")?).ok()?,
        at_ms: value.get_int("at_ms")?,
        nonce: value.get_text("nonce")?.to_owned(),
        child: value
            .get_int("child")
            .and_then(|pid| u32::try_from(pid).ok()),
    })
}

fn write_window(dir: &Path, window: &Window) -> Result<(), SdkRefusal> {
    let mut fields = vec![
        ("pid", SdkValue::Int(i64::from(window.pid))),
        ("at_ms", SdkValue::Int(window.at_ms)),
        ("nonce", SdkValue::text(&window.nonce)),
    ];
    if let Some(child) = window.child {
        fields.push(("child", SdkValue::Int(i64::from(child))));
    }
    let fields = fields
        .into_iter()
        .map(|(name, value)| (name.to_owned(), value))
        .collect();
    disk::write_entity(&dir.join(LAST_SPAWN), &SdkValue::Map(fields))
}

/// Whether `window` has expired at `now`: older than the scan budget, or more
/// than one budget in the future (a clock step back; the owner's liveness is
/// irrelevant to both).
#[must_use]
pub fn expired(window: &Window, now: i64) -> bool {
    let budget = i64::try_from(SCAN_BUDGET.as_millis()).unwrap_or(30_000);
    now.saturating_sub(window.at_ms) > budget || window.at_ms.saturating_sub(now) > budget
}

/// Claims the spawn window of `home`, or answers `None` when one is fresh (the
/// caller's scan is merged) or another claimer holds `spawn.lock`. The claim
/// is a read-decide-write under the non-blocking lock, followed by a read-back
/// of the nonce: only a writer that reads its own nonce back claimed it.
pub fn claim(home: &Path) -> Option<Window> {
    let dir = marker_dir(home);
    if disk::private_dir(&dir).is_err() {
        return None;
    }
    let lock = open_lock(&dir, SPAWN_LOCK).ok()?;
    match flock::try_lock(&lock, true) {
        Ok(true) => {}
        _ => return None,
    }
    let now = disk::now_ms();
    if let Some(window) = read_window(&dir) {
        if !expired(&window, now) {
            flock::unlock(&lock);
            return None;
        }
    }
    let nonce = match layerfs_home::record::token::random() {
        Ok(bytes) => hex(&bytes),
        Err(_) => {
            flock::unlock(&lock);
            return None;
        }
    };
    let window = Window {
        pid: std::process::id(),
        at_ms: now,
        nonce,
        child: None,
    };
    if write_window(&dir, &window).is_err() {
        flock::unlock(&lock);
        return None;
    }
    let mine = read_window(&dir).is_some_and(|back| back.nonce == window.nonce);
    flock::unlock(&lock);
    mine.then_some(window)
}

/// Drops a claim the caller no longer wants (a spawn that failed): only while
/// the window is still the claimant's own nonce.
fn revoke(home: &Path, window: &Window) {
    let dir = marker_dir(home);
    let Ok(lock) = open_lock(&dir, SPAWN_LOCK) else {
        return;
    };
    if !matches!(flock::try_lock(&lock, true), Ok(true)) {
        return;
    }
    if read_window(&dir).is_some_and(|now| now.nonce == window.nonce) {
        let _ = std::fs::remove_file(dir.join(LAST_SPAWN));
    }
    flock::unlock(&lock);
}

/// Records the spawned child in the claimant's own window (diagnostic only;
/// a claim that lost the window meanwhile writes nothing).
fn record_child(home: &Path, window: &Window, child: u32) {
    let dir = marker_dir(home);
    let Ok(lock) = open_lock(&dir, SPAWN_LOCK) else {
        return;
    };
    if !matches!(flock::try_lock(&lock, true), Ok(true)) {
        return;
    }
    if let Some(mut now) = read_window(&dir).filter(|now| now.nonce == window.nonce) {
        now.child = Some(child);
        let _ = write_window(&dir, &now);
    }
    flock::unlock(&lock);
}

/// The executor a detached scan can be started from: this executable when the
/// process is the `layerfs` CLI, else the CLI `layerfs-machine` resolves on
/// `PATH` after this build's probe accepts it.
enum Executor {
    SelfExe(PathBuf),
    Candidate(PathBuf),
}

impl Executor {
    fn path(&self) -> &Path {
        match self {
            Self::SelfExe(path) | Self::Candidate(path) => path,
        }
    }
}

/// The executor, resolved once per (process, home): a failure writes one
/// `left` line and is remembered, so a burst of calls cannot fill the log.
fn executor(home: &Path, build: Option<&BuildId>) -> Option<Executor> {
    /// One resolved executor per (process, home, expected build): an SDK
    /// process calls create/remove many times, and the probe (which runs a
    /// child) must happen once.
    type Memo = OnceLock<Mutex<HashMap<(u32, PathBuf, Option<(String, bool)>), Option<Executor>>>>;
    static RESOLVED: Memo = OnceLock::new();
    let memo = RESOLVED.get_or_init(|| Mutex::new(HashMap::new()));
    let expected = build.map(|build| (build.commit.clone().unwrap_or_default(), build.dirty));
    let key = (std::process::id(), home.to_owned(), expected);
    let mut resolved = memo.lock().unwrap_or_else(|error| error.into_inner());
    if let Some(found) = resolved.get(&key) {
        return found.as_ref().map(|executor| match executor {
            Executor::SelfExe(path) => Executor::SelfExe(path.clone()),
            Executor::Candidate(path) => Executor::Candidate(path.clone()),
        });
    }
    let found = match layerfs_machine::host_executor() {
        Ok(layerfs_machine::HostExecutor::SelfExe(path)) => Some(Executor::SelfExe(path)),
        Ok(layerfs_machine::HostExecutor::Candidate { path, .. }) => match probe(&path, build) {
            Ok(()) => Some(Executor::Candidate(path)),
            Err(reason) => {
                let _ = log_left(home, reason);
                None
            }
        },
        Err(_) => {
            let _ = log_left(home, "executor-unavailable");
            None
        }
    };
    let answer = found.as_ref().map(|executor| match executor {
        Executor::SelfExe(path) => Executor::SelfExe(path.clone()),
        Executor::Candidate(path) => Executor::Candidate(path.clone()),
    });
    resolved.insert(key, found);
    answer
}

/// Runs the candidate's `layerfs --version --json` and checks its commit,
/// dirty flag and `machine` feature against `build` (this library's identity,
/// which the API layer mapped into [`BuildId`]). No expected build is no
/// proof: an SDK process that names none starts no scan.
fn probe(path: &Path, build: Option<&BuildId>) -> Result<(), &'static str> {
    let output = Command::new(path)
        .args(["--version", "--json"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .map_err(|_| "executor-unavailable")?;
    if !output.status.success() {
        return Err("executor-mismatch");
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let value = layerfs_home::json::parse(text.trim()).map_err(|_| "executor-mismatch")?;
    let Some(build) = build else {
        return Err("executor-unavailable");
    };
    let expected_dirty = if build.dirty { "true" } else { "false" };
    let expected_commit = build.commit.as_deref().filter(|commit| !commit.is_empty());
    if expected_commit.is_none() {
        return Err("executor-unavailable");
    }
    if value.get_text("commit") != expected_commit
        || value.get_text("dirty") != Some(expected_dirty)
    {
        return Err("executor-mismatch");
    }
    let machine = value
        .get("features")
        .and_then(|features| match features {
            SdkValue::List(items) => Some(items),
            _ => None,
        })
        .is_some_and(|items| {
            items.iter().any(|item| match item {
                SdkValue::Text(name) => name == "machine",
                other => other.get_text("self") == Some("machine"),
            })
        });
    if !machine {
        return Err("executor-mismatch");
    }
    Ok(())
}

/// Starts the detached scan for `window` and records its pid. The child is
/// never waited on by the calling create (it must not block on a scan); the
/// CLI process that spawned it exits, and the scan is reparented.
fn start(home: &Path, window: &Window, executor: &Executor) -> bool {
    let mut child = match Command::new(executor.path())
        .args(["sandbox", "gc", "--trigger"])
        .env(layerfs_home::disk::root::ROOT_ENV, root_of(home))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
    {
        Ok(child) => child,
        Err(_) => {
            revoke(home, window);
            let _ = log_left(home, "executor-spawn");
            return false;
        }
    };
    let child_pid = child.id();
    // Reap the child without blocking the calling create: a detached thread
    // waits; a process that exits first leaves the scan to init.
    let _ = std::thread::Builder::new()
        .name("lfs-scan-reaper".to_owned())
        .spawn(move || {
            let _ = child.wait();
        });
    record_child(home, window, child_pid);
    true
}

/// The opportunistic trigger of a `sandbox create`/`remove` (design D §5.B):
/// claim the window and start one detached scan, or merge into the running
/// one. It never scans in this thread and never fails the call.
///
/// `creates` says the caller is a `sandbox create`: a name whose folder
/// already exists is not a claim (the create answers `Exists` anyway).
pub fn opportunistic(home: &Path, name: &str, creates: bool, build: Option<&BuildId>) {
    if setting_off() {
        return;
    }
    if creates && paths::sandbox_dir(home, name).exists() {
        return;
    }
    // The executor is resolved and probed in this process, *before* the window
    // is claimed: a build it cannot vouch for must not start a window (and so
    // must not delay another caller's scan behind a spawn that never happens).
    let Some(executor) = executor(home, build) else {
        return;
    };
    let Some(window) = claim(home) else {
        return;
    };
    start(home, &window, &executor);
}

/// One `sandbox gc --trigger` invocation: the preflight, the scan lock, its
/// owner, one scan, and the owner's removal. Exactly one terminating line is
/// written (`scan` when this call scanned, one `left` when it did not), or
/// the invocation refuses before any effect (125).
pub fn run(home: &Path) -> Run {
    if preflight(home).is_err() {
        return Run::Refused;
    }
    let dir = marker_dir(home);
    if disk::private_dir(&dir).is_err() {
        return completed(home, "reconcile-unavailable");
    }
    let Ok(lock) = open_lock(&dir, SCAN_LOCK) else {
        return completed(home, "scan-running");
    };
    match flock::try_lock(&lock, true) {
        Ok(true) => {}
        _ => {
            let reason = loser_reason(&dir);
            flock::unlock(&lock);
            return completed(home, reason);
        }
    }
    if write_owner(&dir).is_err() {
        flock::unlock(&lock);
        return completed(home, "scan-owner-write");
    }
    let scanned = records(home);
    let _ = std::fs::remove_file(dir.join(OWNER));
    flock::unlock(&lock);
    match scanned {
        Ok(_) => Run::Scanned,
        Err(_) => Run::Refused,
    }
}

/// A side that did not scan: one `left` line, exit 0 — unless even that line
/// cannot be written, in which case the invocation refuses (125).
fn completed(home: &Path, reason: &str) -> Run {
    match log_left(home, reason) {
        Ok(()) => Run::Left,
        Err(_) => Run::Refused,
    }
}

/// The `left` reason of a caller that met a held scan lock: overdue only when
/// the owner recorded a deadline that has passed.
fn loser_reason(dir: &Path) -> &'static str {
    let Some(owner) = disk::read_record(&dir.join(OWNER)).ok().flatten() else {
        return "scan-running";
    };
    match owner.get_int("deadline") {
        Some(deadline) if deadline < disk::now_ms() => "scan-overdue",
        _ => "scan-running",
    }
}

/// Writes `lock.owner` atomically: `{pid, at_ms, deadline}`. A failure
/// releases the caller's lock (it did not scan) but is not a refusal: the
/// caller exits 0 with one `left(scan-owner-write)`.
fn write_owner(dir: &Path) -> Result<(), SdkRefusal> {
    let budget = i64::try_from(SCAN_BUDGET.as_millis()).unwrap_or(30_000);
    disk::write_entity(
        &dir.join(OWNER),
        &SdkValue::map([
            ("pid", SdkValue::Int(i64::from(std::process::id()))),
            ("at_ms", SdkValue::Int(disk::now_ms())),
            (
                "deadline",
                SdkValue::Int(disk::now_ms().saturating_add(budget)),
            ),
        ]),
    )
}

//! LayerFS removes what interrupted operations left behind itself (spec
//! v20, owner 2026-11-19: `home leftovers` and `home prune` are gone). This
//! module is the run root's part: a Sandbox run folder no record names, and
//! an empty private root `<name>.root` whose run folder is gone. One side
//! sweeps its own run root (`paths::run_root`: `machine/<host machine>/run`
//! under the home on `native`, `run` under the worker's root on a machine):
//!
//! - a worker when it starts serving (`machine start`), and before each
//!   `sandbox create` it runs;
//! - this process before a `sandbox create` on `native` starts its daemon.
//!
//! An entry is removed only where nothing can own it. A run folder: no
//! Sandbox record of this side names it, and none of its Sandbox names no
//! run folder yet (a create in flight); its `owner` marker is there and was
//! written more than a minute ago (a start writes it just before its
//! record); the record folder that marker names is this side's and has no
//! live daemon (its pid, start time and boot), or is gone; the mount table
//! lists nothing at or under it or its private root. It is removed entry by
//! entry through no link, only on its own device, its `owner` marker last,
//! so a removal a bound stopped is found and finished by the next sweep. An
//! empty private root: its run folder is gone and it is not a mount point;
//! `rmdir` only. Anything that cannot be proven free is kept.
//!
//! A worker starting to serve ([`worker_start`]) first closes every
//! Sandbox of its machine's previous worker (one root, one build,
//! 2026-12-09): a new worker process means the old one's runtimes are gone
//! or orphaned, and the `machine start` that started it removed the home's
//! records of them. For each Sandbox folder of its root whose record reads,
//! under that folder's guard: each process its records name that still
//! runs (each Store's daemon, then the environment; each matched by its
//! pid, start time and boot) is killed, then its run folder and its empty
//! private root go ([`close_run`]: whole, outside the bounds below) and its
//! record folder goes. A Sandbox an earlier build recorded (another records
//! layout) is never signalled: it is closed the same way when both init
//! stages its record names are proven gone, and kept and logged otherwise.
//! No daemon or command outlives the inner one, PID 1 of the namespace they
//! run in. What it
//! cannot tell is a Sandbox's (a folder with no record, or one whose record
//! cannot be read) it keeps, never deletes, and logs (`kept`); unknown
//! folders in the run root are kept by the rules above.
//!
//! A sweep is one attempt inside [`BOUNDS`] (20,000 directory entries or
//! 2 s, the bounded walk the leftover listing used), and it never fails the
//! call it rides on: what it removed, and each removal that failed, is a
//! line of `log/sweep.jsonl` under the side's root (the home's log on
//! `native`, the machine's beside `worker.log`), and what is left waits for
//! the next sweep. The Workspace mount points of a run folder
//! (`workspaces/`) are never entered while it is only listed.
use crate::record::SandboxRecord;
use layerfs_home::disk::{log_swept, paths};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

/// Where a sweep stops: after this many directory entries, or this long,
/// whichever comes first.
#[derive(Clone, Copy, Debug)]
pub struct Bounds {
    /// Directory entries listed or removed.
    pub entries: usize,
    /// Wall time.
    pub within: Duration,
}

/// The bounds every sweep runs in.
pub const BOUNDS: Bounds = Bounds {
    entries: 20_000,
    within: Duration::from_secs(2),
};

/// How long a run folder's `owner` marker must have been there: a start
/// writes it just before its record.
pub const OWNER_QUIET: Duration = Duration::from_secs(60);

/// A run folder's marker naming the record folder that owns it.
const OWNER: &str = "owner";

/// What one sweep is still allowed to do.
pub struct Budget {
    left: usize,
    deadline: Instant,
}

impl Budget {
    /// A fresh budget of `bounds`.
    pub fn new(bounds: Bounds) -> Self {
        Self {
            left: bounds.entries,
            deadline: Instant::now() + bounds.within,
        }
    }

    /// Counts one more entry; `false` once a bound is reached.
    pub fn more(&mut self) -> bool {
        if self.left == 0 || Instant::now() >= self.deadline {
            self.left = 0;
            return false;
        }
        self.left -= 1;
        true
    }

    /// The time left, zero once a bound is reached.
    pub fn time_left(&self) -> Duration {
        match self.left {
            0 => Duration::ZERO,
            _ => self.deadline.saturating_duration_since(Instant::now()),
        }
    }
}

/// What one sweep did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Swept {
    /// The entries removed, by path.
    pub removed: Vec<PathBuf>,
    /// The entries whose removal failed or stopped at the bound, with why.
    pub failed: Vec<(PathBuf, String)>,
    /// Whether the sweep ended before a bound did.
    pub complete: bool,
}

impl Swept {
    fn note(
        &mut self,
        root: &Path,
        kind: &str,
        path: PathBuf,
        outcome: Result<Option<u64>, String>,
    ) {
        log_swept(root, kind, &path, &outcome);
        match outcome {
            Ok(_) => self.removed.push(path),
            Err(why) => self.failed.push((path, why)),
        }
    }

    /// Adds what `other` removed and failed to remove (each already logged).
    fn absorb(&mut self, other: Swept) {
        self.removed.extend(other.removed);
        self.failed.extend(other.failed);
    }
}

/// Where the removal of a closed Sandbox's own run folder stops
/// ([`close_run`]): nowhere a real folder reaches. A closed Sandbox's run
/// folder left half removed would refuse a create of the same name
/// ("namespaces Sandbox path exists"), and the next sweep that would go on
/// with it is bounded again.
const UNBOUNDED: Bounds = Bounds {
    entries: usize::MAX,
    within: Duration::from_secs(24 * 60 * 60),
};

/// Closes the run folder of the Sandbox whose record folder is `folder`
/// and whose environment `daemon` records, in side root `root`'s run root:
/// a Sandbox closed by a worker's start ([`worker_start`]), by its records
/// on the side that ran it (`lifecycle::machine_stop`), or reclaimed once
/// its environment was found gone (`lifecycle::serve::reclaim`). Only its
/// own goes: the run folder of the name its record gives, in this side's
/// run root, when that folder's `owner` marker names `folder` (call this before `folder`
/// goes), removed whole, through no link and on its own device only
/// ([`remove_tree`], unbounded); then, once that folder is gone, the
/// private root beside it, `<run folder>.root`, when it is empty and not a
/// mount point. A run folder another Sandbox owns, and anything that cannot
/// be removed, stays; each removal and each failure is a line of
/// `log/sweep.jsonl`.
pub fn close_run(root: &Path, folder: &Path, daemon: &crate::record::DaemonRecord) -> Swept {
    let mut swept = Swept::default();
    let run_root = paths::run_root(root);
    let Some(run) = recorded_run(&run_root, daemon) else {
        return swept;
    };
    match owned_device(&run, folder) {
        Ok(Some(device)) => {
            let outcome = remove_tree(&run, device, &mut Budget::new(UNBOUNDED));
            swept.note(root, "run_folder", run.clone(), outcome);
        }
        Ok(None) => {}
        Err(why) => {
            swept.note(root, "run_folder", run, Err(why));
            return swept;
        }
    }
    #[cfg(feature = "sandbox-fault")]
    crate::lifecycle::destroy::gate::reach("destroy:RunFolderDeleted");
    if let Err(why) = absent(&run) {
        swept.note(root, "run_folder", run, Err(why));
        return swept;
    }
    let private = private_root(&run);
    if let Some(outcome) = empty_root(&run_root, &private) {
        swept.note(root, "empty_root", private.clone(), outcome);
    }
    if let Err(why) = absent(&private) {
        swept.note(root, "empty_root", private, Err(why));
    }
    swept
}

/// The run folder of the name `daemon` records, in run root `run_root`
/// (whether it is there or another side's is the caller's to tell: its
/// `owner` marker, [`owned_device`]).
fn recorded_run(run_root: &Path, daemon: &crate::record::DaemonRecord) -> Option<PathBuf> {
    Some(run_root.join(Path::new(daemon.directory()?).file_name()?))
}

/// The private root beside a recorded run folder.
fn private_root(run: &Path) -> PathBuf {
    let mut private = run.as_os_str().to_owned();
    private.push(".root");
    PathBuf::from(private)
}

/// Sweeps the run root of side root `root` inside [`BOUNDS`].
pub fn run_root(root: &Path) -> Swept {
    run_root_within(root, BOUNDS)
}

/// A worker's sweep of its root `root` when it starts serving: every
/// Sandbox of the previous worker closed, then [`run_root`] (see the
/// module).
pub fn worker_start(root: &Path) -> Swept {
    let mut swept = Swept::default();
    for name in paths::names(&root.join("sandbox")).unwrap_or_default() {
        let folder = paths::sandbox_dir(root, &name);
        let Ok(_guard) = crate::record::discovery::guard(&folder) else {
            layerfs_home::disk::log_kept(root, "record", &folder, "its guard was not taken");
            continue;
        };
        let record = match SandboxRecord::read(root, &name) {
            Ok(Some(record)) => record,
            Ok(None) => {
                let why = "it holds no Sandbox record";
                layerfs_home::disk::log_kept(root, "record", &folder, why);
                continue;
            }
            Err(error) => {
                let why = format!("its record could not be read: {}", error.message);
                layerfs_home::disk::log_kept(root, "record", &folder, &why);
                continue;
            }
        };
        // An earlier-layout record is not this binary's to signal (#1732
        // layout 5): its Sandbox is closed only once nothing of it runs.
        let runtime = if record.outdated() {
            let Some(runtime) = ended_earlier(&record) else {
                let why = "an earlier layout's record, not proven ended";
                layerfs_home::disk::log_kept(root, "record", &folder, why);
                continue;
            };
            Some(runtime)
        } else {
            end_processes(&folder, &record);
            record.daemon().cloned()
        };
        if let Some(daemon) = &runtime {
            let closed = close_run(root, &folder, daemon);
            let failed = !closed.failed.is_empty();
            swept.absorb(closed);
            if failed {
                continue;
            }
        }
        let outcome = std::fs::remove_dir_all(&folder).map(|()| None);
        let outcome = outcome.map_err(|error| format!("{}: {error}", folder.display()));
        swept.note(root, "record", folder, outcome);
    }
    let run = run_root(root);
    swept.removed.extend(run.removed);
    swept.failed.extend(run.failed);
    swept.complete = run.complete;
    swept
}

/// [`run_root`] inside `bounds`.
pub fn run_root_within(root: &Path, bounds: Bounds) -> Swept {
    let mut budget = Budget::new(bounds);
    let mut swept = Swept::default();
    let run = paths::run_root(root);
    let listed = list(&run, &mut budget);
    let records = records(root);
    for (name, directory) in &listed {
        if !directory || name == "images" || name.starts_with('.') {
            continue;
        }
        if let Some(base) = name.strip_suffix(".root") {
            if listed.iter().any(|(other, _)| other == base) {
                continue;
            }
            let path = run.join(name);
            if let Some(outcome) = empty_root(&run, &path) {
                swept.note(root, "empty_root", path, outcome);
            }
            continue;
        }
        let path = run.join(name);
        if !free(root, &path, &records) {
            continue;
        }
        let device = match std::fs::symlink_metadata(&path) {
            Ok(found) if found.is_dir() => found.dev(),
            _ => continue,
        };
        let outcome = remove_tree(&path, device, &mut budget);
        swept.note(root, "run_folder", path, outcome);
    }
    swept.complete = budget.more();
    swept
}

/// The entries of real directory `dir` (a link is not entered; an absent
/// one is empty): each name and whether it is a directory, sorted.
fn list(dir: &Path, budget: &mut Budget) -> Vec<(String, bool)> {
    let mut listed = Vec::new();
    if !std::fs::symlink_metadata(dir).is_ok_and(|found| found.is_dir()) {
        return listed;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return listed;
    };
    for entry in entries.flatten() {
        if !budget.more() {
            break;
        }
        let directory = entry.file_type().is_ok_and(|kind| kind.is_dir());
        if let Ok(name) = entry.file_name().into_string() {
            listed.push((name, directory));
        }
    }
    listed.sort();
    listed
}

/// Lowercase hex digits only.
fn hex(text: &str) -> bool {
    text.bytes()
        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// The record folder a run folder's `owner` marker names: read through no
/// link, at most 4096 bytes.
pub fn owner(folder: &Path) -> Option<PathBuf> {
    use std::io::Read;
    use std::os::unix::ffi::OsStringExt;
    use std::os::unix::fs::OpenOptionsExt;
    let mut marker = Vec::new();
    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(folder.join(OWNER))
        .and_then(|file| file.take(4096).read_to_end(&mut marker))
        .ok()?;
    let path = PathBuf::from(std::ffi::OsString::from_vec(marker));
    path.is_absolute().then_some(path)
}

/// The Sandbox name a run folder belongs to: the folder its `owner` marker
/// names (`<root>/sandbox/<name>`), else what follows the prefix LayerFS
/// gives run folders (`layerfs-<8 hex>-`).
pub fn sandbox_of(folder: &Path) -> Option<String> {
    if let Some(owner) = owner(folder) {
        let named = owner.file_name()?.to_str()?.to_owned();
        let parent = owner.parent()?.file_name()?;
        return (parent == "sandbox").then_some(named);
    }
    let name = folder.file_name()?.to_str()?;
    let rest = name.strip_prefix("layerfs-")?;
    let (home, sandbox) = (rest.get(..8)?, rest.get(8..)?.strip_prefix('-')?);
    (hex(home) && !sandbox.is_empty()).then(|| sandbox.to_owned())
}

/// One Sandbox folder of a side: its name, and the name of the run folder
/// its record's daemon holds; `Err` when its record could not be read.
type Recorded = (String, Result<Option<String>, ()>);

/// The Sandbox folders of side root `root`, as a sweep reads them.
fn records(root: &Path) -> Vec<Recorded> {
    let names = paths::names(&root.join("sandbox")).unwrap_or_default();
    (names.into_iter())
        .map(|name| {
            let run = match SandboxRecord::read(root, &name) {
                Ok(Some(record)) => Ok((record.daemon())
                    .and_then(|daemon| daemon.directory())
                    .and_then(|directory| Path::new(directory).file_name()?.to_str())
                    .map(str::to_owned)),
                // a folder with no record yet is a create claiming its name
                Ok(None) => Ok(None),
                Err(_) => Err(()),
            };
            (name, run)
        })
        .collect()
}

/// Whether run folder `folder` under `root` can be proven to belong to no
/// one (see the module).
fn free(root: &Path, folder: &Path, records: &[Recorded]) -> bool {
    let name = folder.file_name().and_then(|name| name.to_str());
    // a record names it, or a record that could not be read might
    if (records.iter()).any(|(_, run)| match run {
        Ok(run) => run.as_deref().is_some() && run.as_deref() == name,
        Err(()) => true,
    }) {
        return false;
    }
    // its Sandbox has a folder here that names no run folder yet
    if sandbox_of(folder).is_some_and(|sandbox| {
        (records.iter()).any(|(record, run)| *record == sandbox && matches!(run, Ok(None)))
    }) {
        return false;
    }
    let written = match std::fs::symlink_metadata(folder.join(OWNER)) {
        Ok(found) if found.is_file() => found.modified(),
        _ => return false,
    };
    let quiet = written
        .ok()
        .and_then(|at| SystemTime::now().duration_since(at).ok())
        .is_some_and(|age| age >= OWNER_QUIET);
    if !quiet || !daemonless(root, folder) {
        return false;
    }
    let mut private_root = folder.as_os_str().to_owned();
    private_root.push(".root");
    let unmounted =
        |point: &Path| crate::spawn::mounts_under(point).is_ok_and(|mounts| mounts.is_empty());
    unmounted(folder) && unmounted(Path::new(&private_root))
}

/// Whether the record folder run folder `folder`'s `owner` marker names
/// is this side's and has no live daemon, or is gone.
fn daemonless(root: &Path, folder: &Path) -> bool {
    let Some(owner) = owner(folder) else {
        return false;
    };
    let Ok(records) = std::fs::canonicalize(root.join("sandbox")) else {
        // no Sandbox folder at all on this side: no record holds a daemon
        return !root.join("sandbox").exists();
    };
    if owner.parent() != Some(records.as_path()) {
        return false;
    }
    if !owner.exists() {
        return true;
    }
    let Some(name) = owner.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    match SandboxRecord::read_in(&owner, name) {
        Ok(Some(record)) => match record.daemon() {
            None => true,
            Some(daemon) => alive(daemon) == Some(false),
        },
        Ok(None) => true,
        Err(_) => false,
    }
}

/// The runtime earlier-layout `record` names, once nothing of its Sandbox
/// runs, as after the stop a `machine start` makes before its new worker
/// (#1939): both its init stages are proven gone. The kernel ends every
/// daemon and command of the Sandbox with the inner one, PID 1 of their
/// namespace, so no daemon record is asked. `None` while a stage runs or
/// cannot be told, and for the retired docker backend, whose container is
/// not on this side.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn ended_earlier(record: &SandboxRecord) -> Option<crate::record::DaemonRecord> {
    let (docker, runtime) = record.obsolete_worker();
    let outer = crate::record::reopen::recorded_process(&runtime).ok()?;
    let (pid, start) = runtime.inner()?;
    let inner = layerfs_os::process::LocalProcess {
        pid,
        start,
        ..outer
    };
    (!docker && outer.gone() && inner.gone()).then_some(runtime)
}

/// Elsewhere nothing can be told.
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn ended_earlier(_record: &SandboxRecord) -> Option<crate::record::DaemonRecord> {
    None
}

/// Kills each process the records of Sandbox folder `folder` name that
/// still runs: each Store's daemon, then the environment (`record`'s), each
/// matched by its recorded pid, start time and boot, so a reused pid is
/// never signalled. Best effort: what cannot be told is left alone.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn end_processes(folder: &Path, record: &SandboxRecord) {
    let stores = crate::record::discovery::daemon_stores(folder).unwrap_or_default();
    let daemons = (stores.iter())
        .filter_map(|store| crate::record::discovery::daemon_record(folder, store).ok()?);
    for daemon in daemons.chain(record.daemon().cloned()) {
        if let Ok(process) = crate::record::reopen::recorded_process(&daemon) {
            let _ = process.signal(nix::sys::signal::Signal::SIGKILL);
        }
    }
}

/// Elsewhere nothing can be told.
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn end_processes(_folder: &Path, _record: &SandboxRecord) {}

// A skipped private root (for instance a mount) is not a completed removal.
fn absent(path: &Path) -> Result<(), String> {
    match std::fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.to_string()),
        Ok(_) => Err("runtime root still exists after cleanup".to_owned()),
    }
}

fn owned_device(run: &Path, folder: &Path) -> Result<Option<u64>, String> {
    let found = match std::fs::symlink_metadata(run) {
        Ok(found) if found.is_dir() => found,
        Ok(_) => return Err("run root is not a directory".to_owned()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.to_string()),
    };
    let marked = owner(run).ok_or("cannot read run-folder owner")?;
    let canonical = |path: &Path| std::fs::canonicalize(path).map_err(|e| e.to_string());
    if canonical(&marked)? != canonical(folder)? {
        return Err("run folder belongs to another Sandbox".to_owned());
    }
    Ok(Some(found.dev()))
}

/// Whether the daemon a record names lives; `None` when it cannot be told.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn alive(daemon: &crate::record::DaemonRecord) -> Option<bool> {
    let process = crate::record::reopen::recorded_process(daemon).ok()?;
    Some(process.alive())
}

/// Elsewhere it cannot be told.
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn alive(_daemon: &crate::record::DaemonRecord) -> Option<bool> {
    None
}

/// An empty private root `path` in run root `run` whose run folder is gone:
/// `rmdir`, never of a mount point. `None` when it is kept (not empty, or
/// a mount point).
fn empty_root(run: &Path, path: &Path) -> Option<Result<Option<u64>, String>> {
    let device = |at: &Path| std::fs::symlink_metadata(at).map(|found| found.dev());
    let (own, parent) = (device(path).ok()?, device(run).ok()?);
    let listed = crate::spawn::mounts_under(path).ok()?;
    if own != parent || !listed.is_empty() {
        return None;
    }
    if !std::fs::read_dir(path).is_ok_and(|mut entries| entries.next().is_none()) {
        return None;
    }
    match std::fs::remove_dir(path) {
        Ok(()) => Some(Ok(Some(0))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) if error.kind() == std::io::ErrorKind::DirectoryNotEmpty => None,
        Err(error) => Some(Err(error.to_string())),
    }
}

/// Removes directory `top` and all it holds, through no link, its `owner`
/// marker last: a link is unlinked, never followed, and a directory is
/// entered only while it is on `device`, `top`'s own. Answers the bytes of
/// the files it removed; an entry another remover took first is gone
/// already. Stops at `budget`'s bound, saying so.
fn remove_tree(top: &Path, device: u64, budget: &mut Budget) -> Result<Option<u64>, String> {
    let io = |at: &Path, error: std::io::Error| format!("{}: {error}", at.display());
    let absent = |error: &std::io::Error| error.kind() == std::io::ErrorKind::NotFound;
    let mut bytes = 0u64;
    let mut pending = vec![(top.to_owned(), false)];
    while let Some((dir, emptied)) = pending.pop() {
        if emptied {
            if dir == top {
                match std::fs::remove_file(top.join(OWNER)) {
                    Err(error) if !absent(&error) => return Err(io(&top.join(OWNER), error)),
                    _ => {}
                }
            }
            match std::fs::remove_dir(&dir) {
                Err(error) if !absent(&error) => return Err(io(&dir, error)),
                _ => continue,
            }
        }
        let found = match std::fs::symlink_metadata(&dir) {
            Ok(found) => found,
            Err(error) if absent(&error) => continue,
            Err(error) => return Err(io(&dir, error)),
        };
        if found.dev() != device {
            return Err(format!(
                "{} is on another filesystem than its run folder (a mount); the removal stopped there",
                dir.display()
            ));
        }
        // a copied mode may close a directory to its own owner
        if found.permissions().mode() & 0o700 != 0o700 {
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))
                .map_err(|error| io(&dir, error))?;
        }
        pending.push((dir.clone(), true));
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(error) if absent(&error) => continue,
            Err(error) => return Err(io(&dir, error)),
        };
        for entry in entries {
            if !budget.more() {
                return Err(format!(
                    "the sweep's bound ({} entries or {} s) ended the removal; the next sweep goes on",
                    BOUNDS.entries,
                    BOUNDS.within.as_secs()
                ));
            }
            let at = entry.map_err(|error| io(&dir, error))?.path();
            if dir == top && at.file_name().is_some_and(|name| name == OWNER) {
                continue;
            }
            let found = match std::fs::symlink_metadata(&at) {
                Ok(found) => found,
                Err(error) if absent(&error) => continue,
                Err(error) => return Err(io(&at, error)),
            };
            if found.is_dir() {
                pending.push((at, false));
                continue;
            }
            match std::fs::remove_file(&at) {
                Ok(()) => bytes = bytes.saturating_add(found.len()),
                Err(error) if absent(&error) => {}
                Err(error) => return Err(io(&at, error)),
            }
        }
    }
    Ok(Some(bytes))
}

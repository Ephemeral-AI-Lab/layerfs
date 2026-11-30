//! Where a Files view starts and what it keeps private
//! (layerfs-project#178 "Sandbox files", security rule 5).
//!
//! [`sandbox`] is the no-path answer of `sandbox.files`: the Sandbox's
//! roots, each with a `role`. Its Workspaces come from the Workspace
//! records and are never `stat`ed, so a stopped daemon's mount cannot hang
//! the answer; `home` and `log` are entries of the run folder; `/` is the
//! root of a Sandbox that has one of its own.
//!
//! [`machine`] is the no-path answer of `machine.files`: the machine's
//! LayerFS folders ([`folders`]) ranked by role, then `/`.
//!
//! [`kept`] is the one place a path is judged against LayerFS's own
//! layout: every listing and every read asks it, for the path and for each
//! folder above it.
use super::walk::{entry, refusal, CALL};
use layerfs_home::disk::paths;
use layerfs_home::reply::outcome::{refused, Outcome};
use layerfs_protocol::sdk::SdkValue;
use layerfs_sandbox::backend::confined::{Base, Kind, View};
use layerfs_sandbox::deploy::Side;
use layerfs_sandbox::record::{DaemonRecord, SandboxRecord};
use layerfs_sandbox::{SANDBOX_DAEMON, SANDBOX_HOME};
use std::ffi::OsStr;
use std::path::{Component, Path, PathBuf};

/// The commands' `HOME` in a run folder (the backends' `tmp`); a
/// namespaces Sandbox's root has it at `SANDBOX_HOME`.
pub(super) const HOME: &str = "tmp";
/// The folder of a run folder that holds its commands' output files.
pub(super) const OUTPUTS: &str = "exec";
/// The daemon's log in a run folder.
pub(super) const LOG: &str = "daemon.log";
/// A run folder's Store daemons' folders, `daemon/<store>/` (records layout 4).
const DAEMONS: &str = "daemon";
/// The folder of a run folder that holds its Workspace mounts.
const WORKSPACES: &str = "workspaces";
/// The uid a Sandbox's commands run as when its record names none.
const COMMAND_UID: u32 = 501;
/// The most Workspaces a request sends.
pub(crate) const MOST: usize = 1024;
/// The folder beside a worker's root that holds its secret and its pid.
const STATE: &str = "state";

/// What LayerFS keeps of a path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Kept {
    /// Nothing: it is listed and read as it is.
    Open,
    /// It holds a secret, a database or a lock: listed with its name and
    /// size, never entered or read.
    Restricted,
    /// A log a `logs` call reads by cursor: listed, not read here.
    Log,
    /// A Workspace mount, or a path inside one: listed as a mount from the
    /// Workspace records, never `stat`ed, entered or read.
    Workspace,
}

/// What LayerFS keeps of `path` on the side whose root is `root` (a home,
/// or a worker's root), from the path alone. A read asks this of the path
/// and of every folder above it.
///
/// - A Store's database and its companions, `store.sqlite*`, wherever
///   they are.
/// - A namespaces Sandbox's `/layerfs/daemon` and everything in it: its
///   run folder as its root names it.
/// - In a run folder (`run/<name>/` of a worker's root, or
///   `machine/<folder>/run/<name>/` whatever the machine folder is named:
///   the side's own run root, or one another build left): `config/` (the
///   daemon's private key and Store), `overlay/` (the
///   Workspaces' databases) and `rootfs/` (the writable layer of a
///   namespaces root) are restricted, `daemon.log` is a log, and
///   what is under `workspaces/` is a Workspace mount. Its `tmp/` is the
///   commands' home: theirs, open.
/// - What is under a Sandbox's `sandbox/<name>/workspaces/` is a Workspace
///   mount: a process Sandbox's daemon mounts there (#846).
/// - Elsewhere under `root`: `control.json` and `worker.json` (keys),
///   `lock` and `*.lock` (locks), a Store's `open/` (its leases), and
///   `log/worker.log` with `worker.1.log` (logs).
///
/// Beside a worker's root (`/layerfs/data`), `state/secret`: the secret
/// its callers prove themselves with.
pub(super) fn kept(root: &Path, path: &Path) -> Kept {
    let inside = path.strip_prefix(root).ok();
    let names: Vec<&OsStr> = (inside.unwrap_or(path).components())
        .filter_map(|component| match component {
            Component::Normal(name) => Some(name),
            _ => None,
        })
        .collect();
    let starts =
        |name: &OsStr, prefix: &str| name.as_encoded_bytes().starts_with(prefix.as_bytes());
    if names.iter().any(|name| starts(name, "store.sqlite")) || path.starts_with(SANDBOX_DAEMON) {
        return Kept::Restricted;
    }
    if inside.is_none() {
        // the worker's secret, in the folder beside a worker's root
        let state = root.parent().map(|layerfs| layerfs.join(STATE));
        let secret = state.is_some_and(|state| path.strip_prefix(state) == Ok(Path::new("secret")));
        return match secret {
            true => Kept::Restricted,
            false => Kept::Open,
        };
    }
    let named = |at: usize, name: &str| names.get(at).is_some_and(|found| *found == name);
    // where the run folder's name stands: in a worker's root's `run/`, or
    // under any machine folder. Privacy does not depend on which run root
    // this build reads
    let folder = match () {
        () if named(0, "run") => Some(1),
        () if named(0, "machine") && named(2, "run") => Some(3),
        () => None,
    };
    if let Some(at) = folder.filter(|at| names.len() > at + 1) {
        return match names[at + 1].to_str() {
            Some("config" | "overlay" | "rootfs") => Kept::Restricted,
            Some(LOG) if names.len() == at + 2 => Kept::Log,
            // records layout 4: one Store daemon's folder, `daemon/<store>/`,
            // holds that daemon's setup, overlays and log
            Some(DAEMONS) if names.len() > at + 3 => match names[at + 3].to_str() {
                Some("config" | "overlay") => Kept::Restricted,
                Some(LOG) if names.len() == at + 4 => Kept::Log,
                _ => Kept::Open,
            },
            Some(WORKSPACES) if names.len() > at + 2 => Kept::Workspace,
            // the image cache's own locks, beside its unpacked images
            Some(lock)
                if names.len() == at + 2 && named(at, "images") && lock.ends_with(".lock") =>
            {
                Kept::Restricted
            }
            _ => Kept::Open,
        };
    }
    // a process Sandbox's mount home beside its records (#846)
    if named(0, "sandbox") && named(2, WORKSPACES) && names.len() > 3 {
        return Kept::Workspace;
    }
    if named(0, "store") && named(2, "open") {
        return Kept::Restricted;
    }
    if named(0, "log") && names.len() == 2 && (named(1, "worker.log") || named(1, "worker.1.log")) {
        return Kept::Log;
    }
    let ends = |name: &OsStr, suffix: &str| name.as_encoded_bytes().ends_with(suffix.as_bytes());
    match names.last() {
        Some(name) if *name == "control.json" || *name == "worker.json" => Kept::Restricted,
        Some(name) if *name == "lock" || ends(name, ".lock") => Kept::Restricted,
        _ => Kept::Open,
    }
}

/// The daemon record of Sandbox `name` on `side`, read as a file.
pub(super) fn daemon(side: &Side<'_>, name: &str) -> Option<DaemonRecord> {
    let (Side::Home(root) | Side::Worker(root)) = side;
    let record = SandboxRecord::read_in(&paths::sandbox_dir(root, name), name);
    record.ok().flatten()?.daemon().cloned()
}

/// The uid the commands of the Sandbox `daemon` records run as: the
/// numeric id the record names, else 501. It is never looked up in an
/// image's `/etc/passwd`.
pub(super) fn uid_of(daemon: Option<&DaemonRecord>) -> u32 {
    (daemon.and_then(DaemonRecord::uid))
        .and_then(|uid| u32::try_from(uid).ok())
        .unwrap_or(COMMAND_UID)
}

/// [`uid_of`] the daemon record of Sandbox `name` on `side`.
pub(super) fn command_uid(side: &Side<'_>, name: &str) -> u32 {
    uid_of(daemon(side, name).as_ref())
}

/// The Workspace records of the Sandbox folder `directory`, as a request
/// carries them from the side that keeps them to the side that has the run
/// folder: `[{ id, path, workspace }]`, `workspace` its handle
/// (`<sandbox>:<name>`, or `<sandbox>:<path>` with no name), the folder's
/// name being the Sandbox's.
pub(crate) fn recorded(directory: &Path) -> Outcome {
    let sandbox = (directory.file_name())
        .and_then(|name| name.to_str())
        .unwrap_or("");
    let mut sent = Vec::new();
    for (_, record) in layerfs_sandbox::record::discovery::workspaces(directory)? {
        let handle = layerfs_sandbox::status::list::handle(sandbox, &record);
        if let (Some(id), Some(path), Some(handle)) = (record.id(), record.path(), handle) {
            sent.push(SdkValue::map([
                ("id", SdkValue::text(id)),
                ("path", SdkValue::text(path)),
                ("workspace", SdkValue::Text(handle)),
            ]));
        }
    }
    Ok(SdkValue::List(sent))
}

/// The Workspace records of every Sandbox recorded under `root`, as
/// [`recorded`] answers one Sandbox's; a folder that cannot be read has
/// none.
pub(super) fn recorded_under(root: &Path) -> SdkValue {
    let names = paths::names(&root.join("sandbox")).unwrap_or_default();
    let mut all = Vec::new();
    for name in names {
        if let Ok(SdkValue::List(items)) = recorded(&paths::sandbox_dir(root, &name)) {
            all.extend(items);
        }
    }
    SdkValue::List(all)
}

/// The LayerFS folders of the machine `side` serves, in the order a
/// client shows them, each with its role. On a worker's root
/// (`/layerfs/data`): the root itself (`data`), in it `store` (`stores`),
/// `sandbox` (`sandbox_records`), `run` (`run_folders`)
/// with its `images` (`images`), `incoming` (`staging`) and `log`
/// (`logs`), then beside it `state` (`state`), `bundle` (`bundle`) and
/// `image` (`image`). In a home, which is its owner's own computer:
/// `store`, `sandbox`, the run root `machine/<host machine>/run` and `log`
/// only.
pub(crate) fn folders(side: &Side<'_>) -> Vec<(PathBuf, &'static str)> {
    let (Side::Home(root) | Side::Worker(root)) = side;
    let run = paths::run_root(root);
    let mut folders = vec![
        (root.join("store"), "stores"),
        (root.join("sandbox"), "sandbox_records"),
        (run.clone(), "run_folders"),
    ];
    match side {
        Side::Home(_) => folders.push((paths::log_dir(root), "logs")),
        Side::Worker(_) => {
            folders.insert(0, (root.to_path_buf(), "data"));
            folders.push((run.join("images"), "images"));
            folders.push((root.join("incoming"), "staging"));
            folders.push((paths::log_dir(root), "logs"));
            if let Some(layerfs) = root.parent() {
                folders.push((layerfs.join(STATE), "state"));
                folders.push((layerfs.join("bundle"), "bundle"));
                folders.push((layerfs.join("image"), "image"));
            }
        }
    }
    folders
}

/// The roots of the machine `side` serves, the no-path answer of
/// `machine.files`: each LayerFS folder that is there, with its `role`
/// (`data` with `free_bytes`, what its filesystem has left), then on a
/// worker's side `/` (`machine`). Each is opened as a folder and `stat`ed
/// through its descriptor, whatever filesystem it is on; one that is a
/// link or no folder is left out. The answer is a folder page that is
/// never continued.
pub(crate) fn machine(side: &Side<'_>) -> Outcome {
    let mut listed = folders(side);
    if let Side::Worker(_) = side {
        listed.push((PathBuf::from("/"), "machine"));
    }
    let mut entries = Vec::new();
    for (folder, role) in listed {
        let opened =
            Base::open(&folder, View::Beneath).and_then(|base| base.open_at(Path::new("")));
        let Ok(opened) = opened else { continue };
        let mut root = entry(&folder.to_string_lossy(), 1, "folder", Some(&opened.stat));
        root.push(("role".to_owned(), SdkValue::text(role)));
        if role == "data" {
            let free = layerfs_home::disk::filesystem(&folder).ok();
            let free = free.and_then(|disk| i64::try_from(disk.free).ok());
            root.push((
                "free_bytes".to_owned(),
                free.map_or(SdkValue::Null, SdkValue::Int),
            ));
        }
        entries.push(SdkValue::Map(root));
    }
    Ok(page_of(entries))
}

/// A folder page that is never continued.
fn page_of(entries: Vec<SdkValue>) -> SdkValue {
    SdkValue::map([
        ("kind", SdkValue::text("folder")),
        ("entries", SdkValue::List(entries)),
        ("next", SdkValue::Null),
        ("has_more", SdkValue::Bool(false)),
    ])
}

/// The roots of Sandbox `name`, whose run folder on `side` is `run`: one
/// `workspace` per Workspace record (those `sent` with the request, else
/// this side's own), then `home` and `log` when the run folder has them,
/// then, for a Sandbox with a root of its own (`rooted`: a namespaces
/// Sandbox, whose `home` is named as that root has it), `/` with role
/// `root`. That entry is from the record alone:
/// nothing of the root is opened, so a stopped Sandbox lists it too, and a
/// read of it then says why it cannot be read. The answer is a folder page
/// that is never continued.
pub(super) fn sandbox(
    side: &Side<'_>,
    name: &str,
    run: &Path,
    sent: Option<&SdkValue>,
    rooted: bool,
) -> Outcome {
    let (Side::Home(root) | Side::Worker(root)) = side;
    let own;
    let recorded = match sent {
        Some(SdkValue::List(items)) if items.len() <= MOST => items,
        Some(_) => {
            return Err(refused(
                "InvalidInput",
                format!("{CALL}: `workspaces` is a list of at most {MOST} Workspace records"),
            ))
        }
        None => {
            own = recorded(&paths::sandbox_dir(root, name))?;
            match &own {
                SdkValue::List(items) => items,
                _ => unreachable!("recorded answers a list"),
            }
        }
    };
    // each Workspace by its handle; a record sent by a caller of a build
    // before handles names it by its id
    let mut mounts: Vec<(&str, &str)> = (recorded.iter())
        .filter_map(|item| {
            let handle = item.get_text("workspace").or(item.get_text("id"))?;
            Some((item.get_text("path")?, handle))
        })
        .collect();
    // `workspaces/2` before `workspaces/10`
    mounts.sort_by_key(|(path, _)| (path.len(), *path));
    let mut entries: Vec<SdkValue> = (mounts.into_iter())
        .map(|(path, handle)| {
            let mut mount = entry(path, 1, "mount", None);
            mount.push(("role".to_owned(), SdkValue::text("workspace")));
            mount.push(("workspace".to_owned(), SdkValue::text(handle)));
            SdkValue::Map(mount)
        })
        .collect();
    // the run folder is LayerFS's own; its two entries are `stat`ed as
    // entries, nothing is followed
    let base = Base::open(run, View::Beneath).map_err(|why| refusal(CALL, run, why))?;
    let folder = (base.open_at(Path::new(""))).map_err(|why| refusal(CALL, run, why))?;
    for (name, kind, shown, role) in [
        (HOME, Kind::Folder, "folder", "home"),
        (LOG, Kind::File, "file", "log"),
    ] {
        let Ok(stat) = folder.stat_of(OsStr::new(name)) else {
            continue;
        };
        if stat.kind == kind {
            let path = match name {
                HOME if rooted => PathBuf::from(SANDBOX_HOME),
                _ => run.join(name),
            };
            let mut root = entry(&path.to_string_lossy(), 1, shown, Some(&stat));
            root.push(("role".to_owned(), SdkValue::text(role)));
            entries.push(SdkValue::Map(root));
        }
    }
    // records layout 4: each Store daemon's own log, `daemon/<store>/daemon.log`
    entries.extend(daemon_logs(&base, run));
    if rooted {
        let mut root = entry("/", 1, "folder", None);
        root.push(("role".to_owned(), SdkValue::text("root")));
        entries.push(SdkValue::Map(root));
    }
    Ok(page_of(entries))
}

/// A `log` entry, with its `store`, for the log of each Store daemon whose
/// folder run folder `base` (at `run`) holds; names are listed, nothing
/// is followed, and a folder that cannot be read lists none.
fn daemon_logs(base: &Base, run: &Path) -> Vec<SdkValue> {
    let Ok(daemons) = base.open_at(Path::new(DAEMONS)) else {
        return Vec::new();
    };
    let mut stores = Vec::new();
    let _ = daemons.names(&mut |name| {
        stores.extend(std::str::from_utf8(name).ok().map(str::to_owned));
        stores.len() < MOST
    });
    stores.sort();
    (stores.into_iter())
        .filter_map(|store| {
            let own = base.open_at(&Path::new(DAEMONS).join(&store)).ok()?;
            let stat = own.stat_of(OsStr::new(LOG)).ok()?;
            let path = run.join(DAEMONS).join(&store).join(LOG);
            let mut log = (stat.kind == Kind::File)
                .then(|| entry(&path.to_string_lossy(), 1, "file", Some(&stat)))?;
            log.push(("role".to_owned(), SdkValue::text("log")));
            log.push(("store".to_owned(), SdkValue::text(store)));
            Some(SdkValue::Map(log))
        })
        .collect()
}

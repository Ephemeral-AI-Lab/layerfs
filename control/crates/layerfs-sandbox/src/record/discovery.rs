//! Private, permission-authorized Sandbox records on the side that runs a
//! Sandbox (records layout 5, #536 §5, §6; project records are
//! `layerfs-store` `project/discovery.rs`): each Sandbox's folder
//! `<root>/sandbox/<name>/` holds its record (`record.json`, with what
//! reopens its environment under `environment`), one folder per daemon
//! (`daemon/<store>/`: its record `record.json` and its keys
//! `control.json`) and one record per Workspace (`workspace/<id>.json`,
//! naming its project and Store). No mutation replay.
#[cfg(target_os = "linux")]
use crate::backend::select::NAMESPACES;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use crate::backend::select::{LOCAL, NATIVE};
use crate::lifecycle::registry::SandboxState;
use crate::record::reopen::gone;
use crate::record::{DaemonRecord, Local, SandboxRecord, WorkspaceRecord};
use crate::route::machine::Host;
use crate::{internal::workspace, MountedWorkspace};
use crate::{CommandIdentity, Daemon, Sandbox};
use layerfs_home::disk::{paths, read_record, write_entity};
use layerfs_home::reply::outcome::{failed, refused};
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use layerfs_store::data::project::record::discovery::{home_of, private};
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    sync::Arc,
};
type Result<T> = std::result::Result<T, SdkRefusal>;

/// Whether a refresh found the daemon still owning one `workspace/<id>.json`
/// record's entry: an answered `status`, at any kernel phase (including
/// `Unattached` without a `ready`), is [`EntryPresence::Present`]; a
/// `status` refused `Missing` or a record file gone is
/// [`EntryPresence::Missing`] (#538 item 1).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EntryPresence {
    Present,
    Missing,
}

/// This process's effective uid and gid: a native Sandbox's command
/// identity (its commands run as this user).
pub fn user() -> (u32, u32) {
    (
        layerfs_home::lock::flock::euid(),
        layerfs_home::lock::flock::egid(),
    )
}
/// The folder of the Sandbox a call names (`sandbox`, its name):
/// `<root>/sandbox/<name>/`, in the home on `native` and under a worker's
/// root on every other machine.
pub fn sandbox_dir(host: &Host) -> Result<PathBuf> {
    let name = layerfs_home::names::SandboxName::parse(host.sandbox()?)?;
    Ok(paths::sandbox_dir(&home_of(Some(&host.home))?, &name))
}

pub use super::turn::{guard, guard_soon, turn_path};

/// What reopens the environment of the Sandbox recorded in `directory`
/// (its record's `environment`), or `None` before its start recorded one.
/// A record of an earlier layout (3: one project, one daemon) is refused
/// with a recreate message ([`crate::record::reopen::layout_3`]).
pub fn started(directory: &Path) -> Result<Option<DaemonRecord>> {
    let Some(record) = SandboxRecord::read_in(directory, "")? else {
        return Ok(None);
    };
    if record.outdated() && !record.retired() {
        let name = directory.file_name().and_then(|n| n.to_str()).unwrap_or("");
        return Err(crate::record::reopen::layout_3(name));
    }
    Ok(record.environment().cloned())
}
/// The Sandbox record in `directory` when it is of an earlier layout (3)
/// or of the retired docker backend: what `sandbox remove` forgets.
pub fn outdated(directory: &Path) -> Result<Option<SandboxRecord>> {
    let record = SandboxRecord::read_in(directory, "")?;
    Ok(record.filter(|record| record.outdated() || record.retired()))
}
/// The folder of the daemon of Store `store` in Sandbox folder `directory`.
pub fn daemon_dir(directory: &Path, store: &str) -> PathBuf {
    directory.join("daemon").join(store)
}
/// The record of the daemon of Store `store` in Sandbox folder
/// `directory`, if one started.
pub fn daemon_record(directory: &Path, store: &str) -> Result<Option<DaemonRecord>> {
    let value = read_record(&daemon_dir(directory, store).join("record.json"))?;
    Ok(value.as_ref().and_then(DaemonRecord::decode))
}
/// Whether a daemon of Store `store` is recorded in Sandbox folder
/// `directory` by a record this build reads: `false` when none is recorded or
/// its record is not one this build reads. An unreadable record is not process
/// evidence and never authorizes reclamation.
pub fn daemon_recorded(directory: &Path, store: &str) -> bool {
    matches!(daemon_record(directory, store), Ok(Some(_)))
}
/// The Stores whose daemons Sandbox folder `directory` records.
pub fn daemon_stores(directory: &Path) -> Result<Vec<String>> {
    let entries = match fs::read_dir(directory.join("daemon")) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        other => other.map_err(failed)?,
    };
    let mut stores = Vec::new();
    for entry in entries {
        let entry = entry.map_err(failed)?;
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if !name.starts_with('.') && entry.path().join("record.json").is_file() {
            stores.push(name);
        }
    }
    stores.sort();
    Ok(stores)
}
/// Removes the records of the daemon of Store `store` in Sandbox folder
/// `directory` (its process is gone or stopped).
pub fn forget_daemon(directory: &Path, store: &str) -> Result<()> {
    match fs::remove_dir_all(daemon_dir(directory, store)) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(failed(error)),
        _ => Ok(()),
    }
}

/// The incarnation of the daemon of Store `store` recorded now in Sandbox
/// folder `directory`, from its keys: another start has another. `None` when
/// none is recorded, or its keys cannot be read.
pub fn recorded_instance(directory: &Path, store: &str) -> Option<[u8; 32]> {
    let keys = layerfs_home::secret::keys::daemon_keys(&daemon_dir(directory, store));
    layerfs_home::secret::keys::key(&keys.ok()??, "instance").ok()
}

/// Whether the exact local process a daemon record names is proven gone:
/// no process has its id, or the one that has is another incarnation (its
/// start time or boot differs). Both native and namespaces daemons record a
/// host-visible local process, so both use the same identity check. A live,
/// stopped, missing or unreadable process record is not proof of death.
pub fn process_gone(value: &DaemonRecord) -> bool {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        value.pid().is_some()
            && crate::record::reopen::recorded_process(value).is_ok_and(|process| process.gone())
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = value;
        false
    }
}

/// Records started environment `runtime` of Sandbox `id` (runtime name
/// `name`) in its folder `directory`: what reopens it in its record
/// (`environment`, with its backend, route and runtime id and `platform`,
/// which `create` checked before any effect, #529), the record's other
/// fields kept, and its place in the same write ([`write_started`]).
pub fn save_environment(
    directory: &Path,
    runtime: &Sandbox,
    (id, name, identity): (&str, &str, CommandIdentity),
    (host, platform, place): (&Host, &str, Option<&(String, String)>),
) -> Result<()> {
    let platform = platform.to_owned();
    let run = crate::lifecycle::boot::directory(host.deploy(), id, name, None)?;
    let environment = match runtime {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        Sandbox::Process(env) => DaemonRecord::local(Local {
            platform,
            name: name.to_owned(),
            container: env.identity().to_string(),
            runtime: NATIVE,
            uid: identity.uid,
            gid: identity.gid,
            directory: run.display().to_string(),
            process: None,
            port: None,
            image: LOCAL.to_owned(),
            labels: env.labels().to_vec(),
            network: None,
        }),
        #[cfg(target_os = "linux")]
        Sandbox::Namespaces(env) => {
            let Some(crate::SandboxRecord::Namespaces(record)) = env.record() else {
                return Err(refused("Failed", "namespace Sandbox has no init process"));
            };
            let init = record.local();
            let boot = init
                .boot
                .ok_or_else(|| refused("Failed", "local Sandbox init has no boot id"))?;
            let inner = record
                .inner
                .ok_or_else(|| refused("Failed", "namespace Sandbox has no inner init stage"))?;
            DaemonRecord::local(Local {
                platform,
                name: name.to_owned(),
                container: env.identity().to_string(),
                runtime: NAMESPACES,
                uid: identity.uid,
                gid: identity.gid,
                directory: run.display().to_string(),
                process: Some((init.pid, init.start_time, format!("{boot:032x}"))),
                port: None,
                image: record.image().as_str().to_owned(),
                labels: init.labels.clone(),
                network: record.network().map(str::to_owned),
            })
            .with_inner(inner.0, inner.1)
        }
    };
    let facts = [
        crate::backend::select::kind(runtime).to_owned(),
        route(runtime).to_owned(),
        runtime.identity().to_string(),
    ];
    let worker = layerfs_home::disk::guest::is_root(&host.home);
    write_started(directory, id, (facts, environment), (place, worker))
}

/// Records started daemon `state` in its folder `daemon/<store>/` of its
/// Sandbox's folder: its keys in `control.json` first, then what reopens
/// it (`record.json`, naming its Store and the Workspaces it holds at
/// most). A daemon folder with a record is a started daemon.
pub fn save_daemon(
    state: &SandboxState,
    (platform, image): (&str, &str),
    (secret, peer, instance): ([u8; 32], [u8; 32], [u8; 32]),
) -> Result<()> {
    let daemon = state
        .daemon
        .as_deref()
        .ok_or_else(|| refused("Failed", "a daemon this process did not start"))?;
    let record = daemon
        .local_record()
        .ok_or_else(|| refused("Failed", "local Sandbox has no daemon process"))?;
    let boot = record
        .boot
        .ok_or_else(|| refused("Failed", "local Sandbox daemon has no boot id"))?;
    let folder = daemon_dir(&state.directory, &state.store);
    layerfs_home::disk::private_dir(&folder)?;
    layerfs_home::secret::keys::save_daemon_keys(
        &folder,
        &SdkValue::map([
            (
                "endpoint",
                SdkValue::opt_text(daemon.endpoint().ok().map(|e| e.to_string())),
            ),
            ("secret", SdkValue::Bytes(secret.to_vec())),
            ("peer", SdkValue::Bytes(peer.to_vec())),
            ("instance", SdkValue::Bytes(instance.to_vec())),
        ]),
    )?;
    let runtime = match daemon {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        Daemon::Process(_) => NATIVE,
        #[cfg(target_os = "linux")]
        Daemon::Namespaces(_) => NAMESPACES,
    };
    let value = DaemonRecord::local(Local {
        platform: platform.to_owned(),
        name: state.name.clone(),
        container: daemon.identity().to_string(),
        runtime,
        uid: state.identity.uid,
        gid: state.identity.gid,
        directory: daemon.directory().display().to_string(),
        process: Some((record.pid, record.start_time, format!("{boot:032x}"))),
        port: Some(record.port),
        image: image.to_owned(),
        labels: record.labels,
        network: None,
    })
    .of_store(&state.store, state.workspaces)
    .with_mount_protocol(state.mount_protocol);
    let _sandbox = crate::record::lock_in(&state.directory, &state.id)?;
    write_entity(&folder.join("record.json"), &value.to_record())
}

/// Writes the record of Sandbox `name` in `directory` once its environment
/// started: its backend, route and runtime id (`facts`) and `environment`
/// ([`SandboxRecord::with_start`]), with its place in the same write, so a
/// mount never reads a place from another write (#783 gap 1). `place` is
/// the machine and generation the caller's home minted; the caller's values
/// always win. A worker's own record (`worker`) keeps no other place: a
/// record an interrupted removal left behind may name an older generation,
/// which the home's newer record would prove retired, so without `place`
/// it names none (missing evidence is never death, wrong evidence is).
/// On `native` the record is the home's own, which names its place already.
/// Changed under the Sandbox lock (#536 §8), its other fields kept (its
/// `op` among them).
pub fn write_started(
    directory: &Path,
    name: &str,
    (facts, environment): ([String; 3], DaemonRecord),
    (place, worker): (Option<&(String, String)>, bool),
) -> Result<()> {
    let _sandbox = crate::record::lock_in(directory, name)?;
    let record = SandboxRecord::read_in(directory, name)?
        .unwrap_or_else(|| SandboxRecord::from_record(name, SdkValue::Null))
        .with_start(facts, environment);
    match (place, worker) {
        (Some((machine, generation)), _) => record.with_place(machine, generation),
        (None, true) => record.without_place(),
        (None, false) => record,
    }
    .write_in(directory)
}

/// The kernel route a running Sandbox's Workspaces use: loopback NFS for a
/// process one on macOS, FUSE through `fusermount3` for the host
/// environment on Linux (`fuse-user`), FUSE for every other.
pub fn route(runtime: &Sandbox) -> &'static str {
    match runtime {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        Sandbox::Process(_) if cfg!(target_os = "linux") => "fuse-user",
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        Sandbox::Process(_) => "nfs",
        #[cfg(target_os = "linux")]
        Sandbox::Namespaces(_) => "fuse",
    }
}

/// Reopens the environment of the Sandbox a call names from its record,
/// observed running once.
pub fn reopen_environment(host: &Host) -> Result<Sandbox> {
    let directory = sandbox_dir(host)?;
    reopen_environment_with(host, &directory, None)
}

pub(crate) fn reopen_environment_with(
    host: &Host,
    directory: &Path,
    saved: Option<&DaemonRecord>,
) -> Result<Sandbox> {
    let id = host.sandbox()?;
    let owned;
    let value = match saved {
        Some(value) => value,
        None => {
            let Some(loaded) = started(directory)? else {
                return Err(refused(
                    "NoSuchSandbox",
                    format!("no Sandbox {id} runs on this machine"),
                ));
            };
            private(directory, true)?;
            owned = loaded;
            &owned
        }
    };
    let container = layerfs_home::reply::values::required(value.container(), "container")?;
    crate::record::reopen::recorded(host, id, value)?
        .reopen()
        .map(|runtime| *runtime)
        .map_err(|failure| {
            if failure.container_stopped() {
                gone(id, container, true)
            } else {
                crate::route::daemon::refusal::wire(failure)
            }
        })
}

/// Reopens the daemon of Store `store` in the Sandbox a call names from its
/// folder: its exact recorded process, its record and keys, then an ordinary
/// control connection and its Workspace records. Only exact-process evidence
/// classifies it as gone; a live daemon that refuses the operation's
/// connection returns that refusal and is never reclaimed. A Sandbox with no daemon
/// of that Store is `NoSuchDaemon`'s `NotMounted`: nothing of that Store is
/// mounted there. Its first connection waits at most `wait` to be
/// admitted, and so do the status probes of its Workspace records together:
/// the ordinary admission wait for an operation, a read's short bound for
/// a read.
pub fn reopen(host: &Host, store: &str, wait: std::time::Duration) -> Result<Arc<SandboxState>> {
    reopen_with_pool(host, store, Some(wait))
}

/// Rebuild only the local records for a one-shot recovery call. Its
/// authenticated Hello checks the incarnation on the operation's socket.
pub(crate) fn reopen_with_pool(
    host: &Host,
    store: &str,
    wait: Option<std::time::Duration>,
) -> Result<Arc<SandboxState>> {
    let id = host.sandbox()?;
    let directory = sandbox_dir(host)?;
    let Some(environment) = started(&directory)? else {
        return Err(refused(
            "NoSuchSandbox",
            format!("no Sandbox {id} runs on this machine"),
        ));
    };
    private(&directory, true)?;
    let Some(value) = daemon_record(&directory, store)? else {
        return Err(refused(
            "NotMounted",
            format!("Sandbox {id} runs no daemon of Store {store}"),
        ));
    };
    let container = layerfs_home::reply::values::required(value.container(), "container")?;
    if process_gone(&value) {
        return Err(gone(id, container, true));
    }
    let owner = crate::record::reopen::recorded_daemon(host, id, &value)?;
    open_recorded(host, store, &environment, &value, &owner, wait)
}

/// Open exactly the daemon that admission validated, including on a cold close.
pub(crate) fn open_recorded(
    host: &Host,
    store: &str,
    environment: &DaemonRecord,
    value: &DaemonRecord,
    owner: &crate::record::reopen::RecordedDaemon,
    wait: Option<std::time::Duration>,
) -> Result<Arc<SandboxState>> {
    let id = host.sandbox()?;
    let directory = sandbox_dir(host)?;
    let container = layerfs_home::reply::values::required(value.container(), "container")?;
    let folder = daemon_dir(&directory, store);
    let keys = layerfs_home::secret::keys::daemon_keys(&folder)?.ok_or_else(|| {
        refused(
            "NoSuchSandbox",
            format!("Sandbox {id}'s daemon of Store {store} has no keys"),
        )
    })?;
    let runtime =
        crate::lifecycle::registry::environment_with(host, &directory, Some(environment))?;
    let daemon = owner.reopen().map_err(|failure| {
        if failure.container_stopped() {
            gone(id, container, true)
        } else {
            crate::route::daemon::refusal::wire(failure)
        }
    })?;
    let endpoint = daemon
        .endpoint()
        .map_err(crate::route::daemon::refusal::wire)?;
    let dial = crate::route::daemon::channel::pool::Dial {
        endpoint,
        secret: layerfs_home::secret::keys::key(&keys, "secret")?,
        peer: layerfs_home::secret::keys::key(&keys, "peer")?,
        instance: layerfs_home::secret::keys::key(&keys, "instance")?,
    };
    let control = wait.map(|wait| dial.open_waiting(wait)).transpose()?;
    let state = Arc::new(SandboxState {
        id: id.to_owned(),
        store: store.to_owned(),
        name: environment.name().unwrap_or_default().to_owned(),
        directory,
        runtime: Some(runtime),
        daemon: Some(Box::new(daemon)),
        workspaces: value
            .workspaces()
            .unwrap_or(crate::lifecycle::serve::WORKSPACES),
        mount_protocol: value.mount_protocol().unwrap_or(1),
        identity: recorded_identity(value),
        controls: crate::route::daemon::channel::pool::Controls::new(control, dial),
    });
    Ok(state)
}
/// The command identity a Sandbox record names: a native Sandbox's is the
/// user who started it (`uid`, `gid`); every other runs as 501:20.
fn recorded_identity(value: &DaemonRecord) -> CommandIdentity {
    let id = |n: Option<i64>| n.and_then(|n| u32::try_from(n).ok());
    match (id(value.uid()), id(value.gid())) {
        (Some(uid), Some(gid)) => CommandIdentity { uid, gid },
        _ => CommandIdentity { uid: 501, gid: 20 },
    }
}
/// Probes which recorded Workspaces of `state.store` the daemon still owns,
/// bounded by `wait` (used by non-forced `sandbox close` only).
pub fn present_within(
    state: &SandboxState,
    wait: std::time::Duration,
) -> Result<BTreeMap<String, EntryPresence>> {
    let deadline = std::time::Instant::now() + wait;
    let mut presence = BTreeMap::new();
    for (file, value) in workspaces(&state.directory)? {
        if value.store() != Some(state.store.as_str()) {
            continue;
        }
        let path = layerfs_home::reply::values::required(value.path(), "path")?.to_owned();
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if value.namespace().is_none() {
            let wsid = layerfs_home::reply::values::required(value.id(), "id")?;
            let state_now = match resolve_pending_mount(state, wsid, remaining)? {
                PendingMount::Absent => EntryPresence::Missing,
                PendingMount::Binding | PendingMount::Bound(_) => EntryPresence::Present,
            };
            presence.insert(path, state_now);
            continue;
        }
        let token = token_of(&value)?;
        match workspace(&mut *state.controls.lend_within(remaining)?).status(token) {
            Ok(_) => {}
            Err(failure) if absent(&failure) => {
                presence.insert(path, EntryPresence::Missing);
                continue;
            }
            Err(failure) => return Err(crate::route::daemon::refusal::failure(failure)),
        };
        if !file.exists() {
            presence.insert(path, EntryPresence::Missing);
            continue;
        }
        presence.insert(path, EntryPresence::Present);
    }
    Ok(presence)
}
pub use super::lookup::{
    count_store_candidates, discovery_counts, find_workspace_by_field, find_workspace_by_name,
    mount_inventory, reset_discovery_counts, workspace_at, workspace_by_id, MountInventory,
};

/// The token of the Workspace record at `path` in this daemon's Store: the
/// dial token for an entry whose status is `Present` without a `ready`
/// mount (an `Unattached` entry a force may still close) (#538 item 1).
pub fn workspace_token(
    state: &SandboxState,
    path: &str,
) -> Result<Option<layerfs_protocol::daemon::WorkspaceToken>> {
    let Some(record) = workspace_at(&state.directory, path)? else {
        return Ok(None);
    };
    if record.store() != Some(state.store.as_str()) {
        return Ok(None);
    }
    Ok(Some(token_of(&record)?))
}
/// Forgets Workspace `path` (its path or its name) of Store `host.store`
/// in the Sandbox `host` names, when that Sandbox runs no daemon of the
/// Store: none is recorded (it ended), or its exact recorded process is
/// proven gone, and
/// every mount it served ended with it. No daemon can unmount such a
/// Workspace, and its records and overlay are all that is left: it is
/// closed (Workspaces are ephemeral: a leftover is never resumed), as an
/// unmount does it, under the Sandbox folder's guard:
///
/// - an unmount that holds the binding inode refuses concurrent cleanup
///   ([`forget_settled`]);
/// - its commands are cancelled before its mount point is cleared
///   ([`clear_point`]). A point reused by another Workspace ([`used_since`])
///   is left alone;
/// - then, under the Sandbox lock, its commands' output files go, the
///   overlay the gone daemon left of it (`overlay/<namespace>.sqlite` in
///   its run folder: discarded whatever it holds, no daemon can commit it),
///   and its records ([`forget_records`]), last.
///
/// The mount folder itself is left (a host `--path` folder is the
/// caller's), and so are any mount rows the daemon left in a PostgreSQL
/// Store (`layerfs store repair-mount-holders` clears them). The daemon's
/// own record is not reclaimed here: the next placement of its Store does
/// that (`reclaim_daemon`), or, in the host environment, a Store call once
/// it holds the Store no longer (`built_ins::forget_gone`). True when a
/// record went; false when the Store's daemon answers, or no record of
/// that Store names `path`.
pub fn forget_orphan(host: &Host, path: &str) -> Result<bool> {
    let directory = sandbox_dir(host)?;
    let turn = guard(&directory)?;
    forget_orphan_held(host, path, &directory, &turn)
}

/// [`forget_orphan`] under its caller's Sandbox discovery turn.
#[doc(hidden)]
pub fn forget_orphan_held(
    host: &Host,
    path: &str,
    directory: &Path,
    _turn: &layerfs_store::data::project::record::discovery::Guard,
) -> Result<bool> {
    let id = host.sandbox()?;
    if daemon_runs(directory, &host.store)? {
        return Ok(false);
    }
    let records = workspaces(directory)?;
    let found = records.iter().find(|(_, record)| {
        record.store() == Some(host.store.as_str())
            && (record.path() == Some(path) || record.name() == Some(path))
    });
    let Some((json, record)) = found else {
        return Ok(false);
    };
    forget_settled((id, directory), (json, record))?;
    let overlay = overlay_file(directory, &host.store, record)?;
    if let Some(point) = record.path().filter(|_| !used_since(&records, record)) {
        let name = record.name().or(record.id()).unwrap_or(point);
        clear_point(host, (id, directory), (name, Path::new(point)))?;
    }
    let runtime = crate::lifecycle::registry::environment(host).ok();
    if let Some(wsid) = record.id() {
        cleanup_commands(runtime.as_deref(), wsid)?;
    }
    let _sandbox = crate::record::lock_in(directory, id)?;
    if let Some(overlay) = &overlay {
        remove_overlay(overlay)?;
    }
    forget_records(json)?;
    Ok(true)
}

/// Finish per-generation resources outside the Sandbox lock. The private
/// JSON record must remain discoverable until both removals succeed.
pub(crate) fn cleanup_commands(runtime: Option<&crate::Sandbox>, wsid: &str) -> Result<()> {
    if let Some(runtime) = runtime {
        crate::exec::output::remove(&crate::backend::select::scratch(runtime), wsid)?;
        runtime.forget_workspace(wsid).map_err(failed)?;
    }
    Ok(())
}
/// The overlay file of Workspace `record` in the run folder of Sandbox
/// folder `directory`'s daemon of Store `store`, when it is there. The run
/// folder is the daemon record's, or, with none, `daemon/<store>/` in the
/// environment's run folder.
fn overlay_file(
    directory: &Path,
    store: &str,
    record: &WorkspaceRecord,
) -> Result<Option<PathBuf>> {
    let Some(namespace) = record.namespace() else {
        return Ok(None);
    };
    let run = match daemon_record(directory, store)? {
        Some(value) => value.directory().map(PathBuf::from),
        None => (started(directory)?)
            .and_then(|environment| environment.directory().map(PathBuf::from))
            .map(|run| run.join("daemon").join(store)),
    };
    let Some(run) = run else {
        return Ok(None);
    };
    let overlay = run.join("overlay").join(format!("{namespace}.sqlite"));
    match fs::symlink_metadata(&overlay) {
        Ok(_) => Ok(Some(overlay)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(failed(error)),
    }
}
/// Removes overlay file `overlay` and its SQLite journal files beside it
/// (`-wal`, `-shm`); ones already gone are no failure.
fn remove_overlay(overlay: &Path) -> Result<()> {
    for suffix in ["", "-wal", "-shm"] {
        let mut file = overlay.as_os_str().to_owned();
        file.push(suffix);
        match fs::remove_file(PathBuf::from(file)) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                return Err(failed(error))
            }
            _ => {}
        }
    }
    Ok(())
}
/// Whether the daemon of Store `store` recorded in Sandbox folder
/// `directory` may still run. No record means none; otherwise only its exact
/// process decides. An unreadable record or process remains custody and
/// blocks orphan cleanup rather than being guessed gone.
fn daemon_runs(directory: &Path, store: &str) -> Result<bool> {
    Ok(daemon_record(directory, store)?.is_some_and(|value| !process_gone(&value)))
}
/// Refuse concurrent cleanup of the same binding before cancelling its commands.
pub(crate) fn forget_settled(
    (sandbox, directory): (&str, &Path),
    (json, record): (&Path, &WorkspaceRecord),
) -> Result<()> {
    crate::record::unmount_guard::in_flight(json)?;
    let Some(wsid) = record.id() else {
        return Ok(());
    };
    crate::exec::settle::close_workspace_default(directory, sandbox, wsid)
}
/// Detach a lost mount in the host or the Sandbox's own mount namespace
/// after settling its commands, as `reclaim_daemon` does.
fn clear_point(
    host: &Host,
    (sandbox, directory): (&str, &Path),
    (name, point): (&str, &Path),
) -> Result<()> {
    let points = [point.to_path_buf()];
    let process = cfg!(target_os = "macos") || crate::record::built_ins::is_host(sandbox);
    if !process {
        return crate::lifecycle::serve::clear_inside(host, (sandbox, directory), &points);
    }
    let left = crate::Daemon::mounted(&points).map_err(failed)?;
    if left.is_empty() {
        return Ok(());
    }
    crate::Daemon::clear_mounts(&points, Some(&directory.join("workspaces"))).map_err(|error| {
        refused(
            "Failed",
            format!("clearing the mount of Workspace {sandbox}:{name}: {error}"),
        )
    })
}
/// Removes the records of forgotten Workspace record `json`
/// (`workspace/<id>.json`): remove auxiliary files first,
/// including any pending release, legacy files and its folder
/// `workspace/<id>/` with any command record left in it, then the record
/// itself, last, so a failure leaves it to be forgotten again. Under the
/// Sandbox lock, which the caller holds.
pub fn forget_records(json: &Path) -> Result<()> {
    crate::record::unmount_guard::in_flight(json)?;
    let gone = |result: std::io::Result<()>| match result {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(failed(error)),
        _ => Ok(()),
    };
    gone(fs::remove_file(json.with_extension("release")))?;
    gone(fs::remove_file(json.with_extension("unmount")))?;
    gone(fs::remove_file(json.with_extension("unmount-lock")))?;
    gone(fs::remove_dir_all(json.with_extension("")))?;
    unlink_workspace(json)
}

/// Advance the generation only when this caller removed the Workspace record.
pub(crate) fn unlink_workspace(json: &Path) -> Result<()> {
    match fs::remove_file(json) {
        Ok(()) => layerfs_home::record::generation::moved_above(json),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(failed(error)),
    }
    Ok(())
}
/// The Workspace records in Sandbox folder `directory`
/// (`workspace/<id>.json`), each with its file; one its owner removed after
/// the listing is left out (#352 F-017), and so is one this build cannot
/// read (skipped, kept on disk).
pub fn workspaces(directory: &Path) -> Result<Vec<(PathBuf, WorkspaceRecord)>> {
    let mut found = Vec::new();
    let entries = match fs::read_dir(directory.join("workspace")) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(found),
        other => other.map_err(failed)?,
    };
    for item in entries {
        let path = item.map_err(failed)?.path();
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or(".");
        if name.starts_with('.') || !name.ends_with(".json") {
            continue;
        }
        // a record this build cannot read (old junk, a torn write) is
        // skipped, never a reason to refuse, and never removed here
        if let Ok(Some(value)) = WorkspaceRecord::read(&path) {
            found.push((path, value));
        }
    }
    Ok(found)
}
/// Whether a newer one of `records` names the folder `record` names: that
/// one was mounted there after this one's mount was gone (a host `--path`
/// folder of two Stores), so what is mounted there now is not this one's.
/// Newer is by the machine's clock when each was mounted: one set back in
/// between makes the order wrong.
pub(crate) fn used_since(records: &[(PathBuf, WorkspaceRecord)], record: &WorkspaceRecord) -> bool {
    (records.iter())
        .any(|(_, other)| other.path() == record.path() && other.created() > record.created())
}
/// A Workspace record's token: its id (64 hex digits) and namespace.
pub fn token_of(value: &WorkspaceRecord) -> Result<layerfs_protocol::daemon::WorkspaceToken> {
    let id = layerfs_home::reply::values::required(value.id(), "id")?;
    let bytes: Vec<u8> = (0..id.len())
        .step_by(2)
        .map(|i| {
            id.get(i..i + 2)
                .and_then(|b| u8::from_str_radix(b, 16).ok())
        })
        .collect::<Option<_>>()
        .filter(|b: &Vec<u8>| b.len() == 32)
        .ok_or_else(|| refused("InvalidInput", "Workspace record id"))?;
    Ok(layerfs_protocol::daemon::WorkspaceToken {
        workspace: layerfs_history::WorkspaceId::from_slice(&bytes).map_err(failed)?,
        namespace: value
            .namespace()
            .ok_or_else(|| refused("InvalidInput", "namespace"))?,
    })
}
/// Resolve a crashed or unanswered force without borrowing ordinary
/// capacity. Only a definite Missing answer proves the daemon let go.
pub fn missing_for_recovery(
    state: &SandboxState,
    token: layerfs_protocol::daemon::WorkspaceToken,
    wait: std::time::Duration,
) -> Result<bool> {
    Ok(recovery_status(state, token, wait)?.is_none())
}

/// One exact-incarnation observation. Missing proves departure; no
/// timeout or unrelated daemon may stand in for it.
pub fn recovery_status(
    state: &SandboxState,
    token: layerfs_protocol::daemon::WorkspaceToken,
    wait: std::time::Duration,
) -> Result<Option<layerfs_protocol::daemon::WorkspaceStatus>> {
    let result = state
        .controls
        .dial()
        .recovery(wait, |control| workspace(control).status(token))?;
    match result {
        Ok(status) => Ok(Some(status)),
        Err(error) if absent(&error) => Ok(None),
        Err(error) => Err(crate::route::daemon::refusal::failure(error)),
    }
}

fn absent(failure: &crate::OperationFailure) -> bool {
    matches!(&failure.cause, crate::OperationCause::Remote(refusal)
        if refusal.code == layerfs_protocol::daemon::ControlCode::Missing)
}
/// The record of the Workspace `token` names: `workspace/<id>.json`.
pub fn workspace_file(
    state: &SandboxState,
    token: layerfs_protocol::daemon::WorkspaceToken,
) -> PathBuf {
    state.directory.join("workspace").join(format!(
        "{}.json",
        layerfs_protocol::sdk::hex(&token.workspace.to_bytes())
    ))
}
/// Records the Workspace `mount` mounted of `branch` of `project` (in its
/// daemon's Store), with its `name` if it has one: `{ v, id, name?,
/// project, store, branch, path, namespace, created, instance }`, after the mount
/// succeeded, under the Sandbox lock (#536 §8).
pub fn save_workspace(
    state: &SandboxState,
    mount: &MountedWorkspace,
    (project, branch): (&str, &str),
    name: Option<&str>,
    caller: Option<&str>,
) -> Result<()> {
    let token = mount.bound.token;
    let id = layerfs_protocol::sdk::hex(&token.workspace.to_bytes());
    let base_layer = layerfs_protocol::sdk::hex(mount.bound.binding.branch.base_layer.as_slice());
    let record = WorkspaceRecord::mounted_by(
        id,
        name,
        (project, &state.store),
        (branch, &mount.ready.directory),
        token.namespace,
        caller,
    )
    .with_mount_facts(base_layer, mount.writeback());
    let _sandbox = crate::record::lock_in(&state.directory, &state.id)?;
    record.write_for(
        &workspace_file(state, token),
        &state.controls.dial().instance,
    )
}

/// Writes a pending Workspace record (`workspace/<id>.json`) before sending
/// `Request::Mount`, under the short Sandbox record lock. If the mount answer
/// is lost (`Unknown`), `workspace unmount` finds this record and resolves its
/// daemon namespace via `resolve_pending_mount`.
pub fn save_pending_workspace(
    state: &SandboxState,
    id: layerfs_history::WorkspaceId,
    (project, branch): (&str, &str),
    path: &str,
    name: Option<&str>,
    writeback: bool,
    caller: Option<&str>,
) -> Result<PathBuf> {
    let hex = layerfs_protocol::sdk::hex(&id.to_bytes());
    let file = state
        .directory
        .join("workspace")
        .join(format!("{hex}.json"));
    let record = WorkspaceRecord::pending_by(
        hex,
        name,
        (project, &state.store),
        (branch, path),
        writeback,
        caller,
    );
    let _sandbox = crate::record::lock_in(&state.directory, &state.id)?;
    record.write_for(&file, &state.controls.dial().instance)?;
    Ok(file)
}

/// Removes a pending Workspace record after a definite mount refusal proved
/// nothing remained mounted or bound in the daemon.
pub fn remove_pending_workspace(
    state: &SandboxState,
    id: layerfs_history::WorkspaceId,
) -> Result<()> {
    let hex = layerfs_protocol::sdk::hex(&id.to_bytes());
    let file = state
        .directory
        .join("workspace")
        .join(format!("{hex}.json"));
    let _sandbox = crate::record::lock_in(&state.directory, &state.id)?;
    forget_records(&file)
}

/// What the daemon's registry reports for a pending Workspace record whose
/// mount answer was lost.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PendingMount {
    /// Still binding inside the daemon; unmount refuses Busy.
    Binding,
    /// Bound (or mounted/revoked/broken) with this exact daemon namespace.
    Bound(i64),
    /// Not present in the daemon (never arrived, or rolled back cleanly).
    Absent,
}

/// Looks up a pending Workspace record (`namespace == None`) in its daemon's
/// registry on the reserved recovery connection so `workspace unmount` can
/// detach and clear it after a lost mount answer.
pub fn resolve_pending_mount(
    state: &SandboxState,
    wsid: &str,
    wait: std::time::Duration,
) -> Result<PendingMount> {
    let args = SdkValue::map([("workspace", SdkValue::text(wsid))]);
    let value = state
        .controls
        .dial()
        .recovery(wait, |control| {
            crate::route::daemon::channel::operator::call(
                control,
                crate::route::daemon::channel::operator::HELD,
                args,
            )
        })?
        .map_err(crate::route::daemon::refusal::sdk_error)?;
    let Some(SdkValue::List(rows)) = value.get("workspaces") else {
        return Ok(PendingMount::Absent);
    };
    let Some(row) = rows
        .iter()
        .find(|row| row.get_text("workspace") == Some(wsid))
    else {
        return Ok(PendingMount::Absent);
    };
    if row.get_text("activity") == Some("binding") {
        return Ok(PendingMount::Binding);
    }
    match row.get_int("namespace") {
        Some(ns) => Ok(PendingMount::Bound(ns)),
        None => Ok(PendingMount::Binding),
    }
}

/// Returns the matching Workspace record (file and parsed record) for `path`
/// in `state`'s Sandbox belonging to `state.store`, including a pending mount
/// record whose `namespace` is not yet set.
pub fn workspace_record(
    state: &SandboxState,
    path: &str,
) -> Result<Option<(PathBuf, WorkspaceRecord)>> {
    let store = state.store.as_str();
    if layerfs_home::names::is_workspace_id(path) {
        return Ok(workspace_by_id(&state.directory, path)?
            .filter(|(_, record)| record.store() == Some(store)));
    }
    if path.starts_with('/') {
        return find_workspace_by_field(&state.directory, "path", path, |record| {
            record.store() == Some(store) && record.path() == Some(path)
        });
    }
    find_workspace_by_field(&state.directory, "name", path, |record| {
        record.store() == Some(store) && record.name() == Some(path)
    })
}

/// Preserve the exact generation for explicit cleanup, even when a failed
/// attach left a stopped mount without a Ready receipt.
pub fn save_binding(
    state: &SandboxState,
    token: layerfs_protocol::daemon::WorkspaceToken,
    (project, branch): (&str, &str),
    path: &str,
    name: Option<&str>,
    caller: Option<&str>,
) -> Result<()> {
    let id = layerfs_protocol::sdk::hex(&token.workspace.to_bytes());
    let record = WorkspaceRecord::mounted_by(
        id,
        name,
        (project, &state.store),
        (branch, path),
        token.namespace,
        caller,
    );
    let _sandbox = crate::record::lock_in(&state.directory, &state.id)?;
    record.write_for(
        &workspace_file(state, token),
        &state.controls.dial().instance,
    )
}

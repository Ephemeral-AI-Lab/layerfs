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
use crate::lifecycle::registry::{Mount, SandboxState};
use crate::record::reopen::gone;
use crate::record::{DaemonRecord, Local, SandboxRecord, WorkspaceRecord};
use crate::route::machine::Host;
use crate::{internal::workspace, BoundWorkspace, MountedWorkspace};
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
/// A daemon record this build cannot read names no daemon to dial: [`answer`]
/// reads it as gone, and a mount's folder turn treats it as no recorded
/// daemon.
pub const UNREADABLE_RECORD: &str = "its record is not one this build reads";
/// Whether a daemon of Store `store` is recorded in Sandbox folder
/// `directory` by a record this build reads: `false` when none is recorded or
/// its record is not one this build reads ([`answer`] reads that as gone;
/// [`daemon_record`]'s error is taken the same way here).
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

/// What the daemon of Store `store` recorded in Sandbox folder `directory`
/// answers on its recorded endpoint (one-root §3.4a: gone only on a
/// definitive answer): one Hello with its recorded keys and incarnation,
/// inside `within`, nothing retried. `None` when no daemon of that Store is
/// recorded there. A record without keys or an endpoint, or one whose keys
/// cannot be read, names nothing to dial: [`Heard::Gone`]. An answer that
/// is not definitive ([`Heard::Busy`]) is gone only when the recorded
/// process is proven gone ([`busy_or_gone`]).
///
/// [`Heard::Gone`]: crate::route::daemon::channel::pool::Heard::Gone
/// [`Heard::Busy`]: crate::route::daemon::channel::pool::Heard::Busy
pub fn answer(
    directory: &Path,
    store: &str,
    within: std::time::Duration,
) -> Result<Option<crate::route::daemon::channel::pool::Heard>> {
    use crate::route::daemon::channel::pool::{Dial, Heard};
    let gone = |why: &str| Ok(Some(Heard::Gone(why.to_owned())));
    // a record this build cannot read names no endpoint to dial
    let value = match daemon_record(directory, store) {
        Ok(Some(value)) => value,
        Ok(None) => return Ok(None),
        Err(_) => return gone(UNREADABLE_RECORD),
    };
    let folder = daemon_dir(directory, store);
    let keys = match layerfs_home::secret::keys::daemon_keys(&folder) {
        Ok(Some(keys)) => keys,
        Ok(None) => return gone("its keys are not recorded"),
        Err(refusal) => return gone(&refusal.message),
    };
    let recorded = keys.get_text("endpoint").and_then(|e| e.parse().ok());
    let port = value.port().and_then(|port| u16::try_from(port).ok());
    let endpoint = match (recorded, port) {
        (Some(endpoint), _) => endpoint,
        (None, Some(port)) if port != 0 => {
            std::net::SocketAddr::from((std::net::Ipv4Addr::LOCALHOST, port))
        }
        _ => return gone("its endpoint is not recorded"),
    };
    let key = |name| layerfs_home::secret::keys::key(&keys, name);
    let (Ok(secret), Ok(peer), Ok(instance)) = (key("secret"), key("peer"), key("instance")) else {
        return gone("its keys are malformed");
    };
    let dial = Dial {
        endpoint,
        secret,
        peer,
        instance,
    };
    Ok(Some(busy_or_gone(&value, dial.hello_once(within))))
}

/// `heard`, except that no definitive answer ([`Heard::Busy`]) from a
/// daemon whose own process `value` records (a `process` daemon: the host
/// environment's, and every macOS Sandbox's) is [`Heard::Gone`] once that
/// process is proven gone: no process has its id, or the one that has is
/// another (its start time or boot differs). A process that runs, or one
/// that cannot be read, proves nothing, and the answer stays busy.
///
/// [`Heard::Busy`]: crate::route::daemon::channel::pool::Heard::Busy
/// [`Heard::Gone`]: crate::route::daemon::channel::pool::Heard::Gone
pub fn busy_or_gone(
    value: &DaemonRecord,
    heard: crate::route::daemon::channel::pool::Heard,
) -> crate::route::daemon::channel::pool::Heard {
    use crate::route::daemon::channel::pool::Heard;
    match heard {
        Heard::Busy(why) if process_gone(value) => {
            Heard::Gone(format!("{why}, and its recorded process is gone"))
        }
        other => other,
    }
}

/// Whether the daemon `value` records runs as its own recorded process
/// (`runtime` `process`) and that process is proven gone
/// ([`LocalProcess::gone`]).
fn process_gone(value: &DaemonRecord) -> bool {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        value.runtime() == Some(NATIVE)
            && value.pid().is_some()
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
    .of_store(&state.store, state.workspaces);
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
    let id = host.sandbox()?;
    let directory = sandbox_dir(host)?;
    let Some(value) = started(&directory)? else {
        return Err(refused(
            "NoSuchSandbox",
            format!("no Sandbox {id} runs on this machine"),
        ));
    };
    private(&directory, true)?;
    let container = layerfs_home::reply::values::required(value.container(), "container")?;
    crate::record::reopen::recorded(host, id, &value)?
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
/// folder: its record and keys, one answer on its endpoint (one-root
/// §3.4a: a definitive answer that it is not there is gone, `reopen::gone`;
/// no answer in time is `Busy`, `place::no_answer`), then a control
/// connection and its Workspace records. A Sandbox with no daemon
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
    let folder = daemon_dir(&directory, store);
    let keys = layerfs_home::secret::keys::daemon_keys(&folder)?.ok_or_else(|| {
        refused(
            "NoSuchSandbox",
            format!("Sandbox {id}'s daemon of Store {store} has no keys"),
        )
    })?;
    let runtime = crate::lifecycle::registry::environment(host)?;
    let container = layerfs_home::reply::values::required(value.container(), "container")?;
    let daemon = crate::record::reopen::recorded_daemon(host, id, &value)?
        .reopen()
        .map_err(|failure| {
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
    let control = if let Some(wait) = wait {
        // one look at its endpoint first (one-root §3.4a): gone only on a
        // definitive answer; a daemon that answers but admits no connection yet
        // is waited for below
        use crate::route::daemon::channel::pool::{Heard, ANSWER_WAIT};
        // its connection, when it answered ready, is the pool's first: a
        // reopen takes one control slot
        let control = match dial.hello_kept(ANSWER_WAIT.min(wait)) {
            (Heard::Answered(_), Some(control)) => control,
            (Heard::Answered(_), None) => dial.open_waiting(wait)?,
            (Heard::Unreadable, _) => return Err(crate::route::daemon::refusal::unreadable_hello()),
            (heard, _) => match busy_or_gone(&value, heard) {
                Heard::Busy(why) => {
                    return Err(crate::route::place::no_answer(&directory, store, &why))
                }
                _ => return Err(gone(id, container, true)),
            },
        };
        Some(control)
    } else {
        None
    };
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
        identity: recorded_identity(&value),
        controls: crate::route::daemon::channel::pool::Controls::new(control, dial),
        mounts: Default::default(),
    });
    if let Some(wait) = wait {
        refresh_within(&state, wait)?;
    }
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
/// Refresh shared executor/mount metadata without repeating an operation.
pub fn refresh(state: &SandboxState) -> Result<BTreeMap<String, EntryPresence>> {
    refresh_except(state, &[])
}
/// [`refresh`], waiting at most `wait` in total for all status probes. An
/// unmount uses a short bound so a refusing daemon returns its exact refusal
/// instead of blocking behind the folder guard (#540).
pub fn refresh_within(
    state: &SandboxState,
    wait: std::time::Duration,
) -> Result<BTreeMap<String, EntryPresence>> {
    refresh_except_within(state, &[], wait)
}
/// Explicit Sandbox close may dispose retained unmounts without asking their
/// daemon for a Ready receipt that no longer exists. Other records still
/// undergo the ordinary refresh and MountsActive admission.
pub fn refresh_except(
    state: &SandboxState,
    retained: &[String],
) -> Result<BTreeMap<String, EntryPresence>> {
    refresh_except_within(
        state,
        retained,
        crate::route::daemon::channel::pool::ADMISSION_WAIT,
    )
}
/// [`refresh_except`], waiting at most `wait` in total for all Workspace
/// status probes. One deadline is shared by every Workspace, so N records
/// cannot multiply the wait (#540). An explicit close uses a short wait so its
/// `op` intent is not held for the whole admission wait while the daemon
/// refuses connections.
pub fn refresh_except_within(
    state: &SandboxState,
    retained: &[String],
    wait: std::time::Duration,
) -> Result<BTreeMap<String, EntryPresence>> {
    let deadline = std::time::Instant::now() + wait;
    let mut mounts = std::collections::BTreeMap::new();
    let mut presence = BTreeMap::new();
    for (file, value) in workspaces(&state.directory)? {
        if value.store() != Some(state.store.as_str()) {
            continue;
        }
        let path = layerfs_home::reply::values::required(value.path(), "path")?.to_owned();
        if retained.iter().any(|kept| *kept == path) {
            continue;
        }
        let token = token_of(&value)?;
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        let status = match workspace(&mut *state.controls.lend_within(remaining)?).status(token) {
            Ok(status) => status,
            // The daemon no longer owns this entry. It is the one fact a
            // terminal call may act on (#538); the owner removes the record.
            Err(failure) if absent(&failure) => {
                presence.insert(path, EntryPresence::Missing);
                continue;
            }
            // its refusal, never the raw failure (an unreadable answer
            // from a daemon of another build is a public refusal with a fix)
            Err(failure) => return Err(crate::route::daemon::refusal::failure(failure)),
        };
        // A record removed while the probe ran names a Workspace this daemon
        // no longer owns, whatever its answer was.
        if !file.exists() {
            presence.insert(path, EntryPresence::Missing);
            continue;
        }
        presence.insert(path.clone(), EntryPresence::Present);
        // A Ready receipt is the mount table's entry; `Unattached` (and any
        // other phase without one) is still an entry the daemon owns, so it
        // is `Present` without being dialable from the mount table.
        let Some(ready) = status.kernel.and_then(|k| k.ready) else {
            continue;
        };
        if ready.directory != path {
            return Err(refused("StaleSandbox", "mount path mismatch"));
        }
        mounts.insert(
            path,
            Mount {
                workspace: MountedWorkspace {
                    bound: BoundWorkspace {
                        token,
                        binding: status.binding,
                    },
                    ready,
                },
                branch: layerfs_home::reply::values::required(value.branch(), "branch")?.to_owned(),
            },
        );
    }
    *layerfs_home::lock::mutex::lock(&state.mounts)? = mounts;
    Ok(presence)
}
/// The Workspace record in Sandbox folder `directory` whose path or name
/// is `path` (a name when it is not absolute), if any.
pub fn workspace_at(directory: &Path, path: &str) -> Result<Option<WorkspaceRecord>> {
    let named = !path.starts_with('/');
    Ok((workspaces(directory)?.into_iter())
        .map(|(_, record)| record)
        .find(|record| match named {
            true => record.name() == Some(path),
            false => record.path() == Some(path),
        }))
}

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
/// Store: none is recorded (it ended), or the recorded one is gone by one
/// look at its endpoint (one-root §3.4a; a busy one runs), and
/// every mount it served ended with it. No daemon can unmount such a
/// Workspace, and its records and overlay are all that is left: it is
/// closed (Workspaces are ephemeral: a leftover is never resumed), as an
/// unmount does it, under the Sandbox folder's guard:
///
/// - an unmount of it that is still in flight answers as its record says
///   ([`forget_settled`]);
/// - its commands refuse it `Busy`, or with `force` are cancelled first
///   (D-10, [`crate::exec::settle::settle`]);
/// - its mount point ([`clear_point`]): on a process Sandbox (every macOS
///   one, and the host environment on Linux, as `reclaim_daemon` decides),
///   one still in this kernel's mount table refuses it `Busy`, or with
///   `force` is forced off as `reclaim_daemon` does; on a namespaces
///   Sandbox, whose mounts this process cannot see, it is detached inside
///   the environment, as `reclaim_daemon` does; one a newer Workspace uses
///   ([`used_since`]) is left alone;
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
pub fn forget_orphan(host: &Host, path: &str, force: bool) -> Result<bool> {
    let directory = sandbox_dir(host)?;
    let turn = guard(&directory)?;
    forget_orphan_held(host, path, force, &directory, &turn)
}

/// [`forget_orphan`] under its caller's Sandbox discovery turn.
#[doc(hidden)]
pub fn forget_orphan_held(
    host: &Host,
    path: &str,
    force: bool,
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
    forget_settled((id, directory), (json, record), force)?;
    let overlay = overlay_file(directory, &host.store, record)?;
    if let Some(point) = record.path().filter(|_| !used_since(&records, record)) {
        let name = record.name().or(record.id()).unwrap_or(point);
        clear_point(host, (id, directory), (name, Path::new(point)), force)?;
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
/// `directory` runs ([`answer`], one look; one-root §3.4a): it does unless
/// it is gone. None recorded does not; one that gave no definitive answer
/// (busy) runs, and so does one that answers in a form this build cannot
/// read (a daemon of another build).
fn daemon_runs(directory: &Path, store: &str) -> Result<bool> {
    use crate::route::daemon::channel::pool::{Heard, ANSWER_WAIT};
    Ok(match answer(directory, store, ANSWER_WAIT)? {
        None | Some(Heard::Gone(_)) => false,
        Some(Heard::Answered(_) | Heard::Unreadable | Heard::Busy(_)) => true,
    })
}
/// What must hold before Workspace record `json` (`record`) of a daemon
/// that no longer runs is forgotten in Sandbox `sandbox`'s folder
/// `directory`, as before its unmount: an unmount of it still in flight
/// (its `.unmount` record `Unmounting`, its lease held) refuses as that
/// record says, and its commands refuse `Busy`, or with `force` are
/// cancelled first ([`crate::exec::settle::settle`], which takes the
/// Sandbox lock for each step). The caller holds the folder's guard.
pub(crate) fn forget_settled(
    (sandbox, directory): (&str, &Path),
    (json, record): (&Path, &WorkspaceRecord),
    force: bool,
) -> Result<()> {
    crate::record::unmount_guard::in_flight(&json.with_extension("unmount"))?;
    let Some(wsid) = record.id() else {
        return Ok(());
    };
    crate::exec::settle::settle(directory, sandbox, Some(wsid), force)
}
/// Clears mount point `point` of Workspace `name` of a daemon that no
/// longer runs in Sandbox `sandbox`'s folder `directory`. A process
/// Sandbox's (every macOS one, and the host environment on Linux: the rule
/// `reclaim_daemon` uses) stays in this kernel's mount table until taken
/// off: one still there refuses `Busy` (a process may still use its
/// folder), or with `force` is taken off ([`crate::Daemon::clear_mounts`]:
/// forced off on macOS, its connection ended and detached lazily on Linux).
/// A namespaces Sandbox's is in its own mount namespace, where this process
/// cannot look: it is forced off there, as `reclaim_daemon` does (its
/// commands were settled first).
fn clear_point(
    host: &Host,
    (sandbox, directory): (&str, &Path),
    (name, point): (&str, &Path),
    force: bool,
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
    if !force {
        let shown = point.display();
        let refusal = refused(
            "Busy",
            format!(
                "Workspace {sandbox}:{name} is still mounted at {shown}, though no daemon serves \
                 it: a process may still use it; nothing was removed"
            ),
        );
        let refusal = layerfs_home::reply::outcome::with_next(
            refusal,
            "mounted",
            SdkValue::text(shown.to_string()),
        );
        return Err(layerfs_home::reply::outcome::with_fix(
            refusal,
            format!(
                "layerfs workspace unmount {}",
                layerfs_home::reply::outcome::shell_word(&format!("{sandbox}:{name}"))
            ),
        ));
    }
    crate::Daemon::clear_mounts(&points, Some(&directory.join("workspaces"))).map_err(|error| {
        refused(
            "Failed",
            format!("clearing the mount of Workspace {sandbox}:{name}: {error}"),
        )
    })
}
/// Removes the records of forgotten Workspace record `json`
/// (`workspace/<id>.json`): the unmount record and its lease beside it
/// (`<id>.unmount`, `<id>.unmount-lock`, as `reclaim_daemon` removes the
/// unmount record, #538: a stale one would answer a later Workspace at the
/// same path and keep `sandbox remove` refused), its folder
/// `workspace/<id>/` with any command record left in it, then the record
/// itself, last, so a failure leaves it to be forgotten again. Under the
/// Sandbox lock, which the caller holds.
pub(crate) fn forget_records(json: &Path) -> Result<()> {
    crate::record::unmount_guard::in_flight(&json.with_extension("unmount"))?;
    let gone = |result: std::io::Result<()>| match result {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(failed(error)),
        _ => Ok(()),
    };
    gone(fs::remove_file(json.with_extension("unmount")))?;
    gone(fs::remove_file(json.with_extension("unmount-lock")))?;
    gone(fs::remove_dir_all(json.with_extension("")))?;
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
pub(crate) fn token_of(
    value: &WorkspaceRecord,
) -> Result<layerfs_protocol::daemon::WorkspaceToken> {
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
/// project, store, branch, path, namespace, created }`, after the mount
/// succeeded, under the Sandbox lock (#536 §8).
pub fn save_workspace(
    state: &SandboxState,
    mount: &MountedWorkspace,
    (project, branch): (&str, &str),
    name: Option<&str>,
    caller: Option<&str>,
) -> Result<()> {
    save_binding(
        state,
        mount.bound.token,
        (project, branch),
        &mount.ready.directory,
        name,
        caller,
    )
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
    record.write(&workspace_file(state, token))
}

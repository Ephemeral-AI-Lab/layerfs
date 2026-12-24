//! Private, permission-authorized Sandbox records on the side that runs a
//! Sandbox (records layout 4, #536 §5, §6; project records are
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
    Ok(answer_within(directory, store, within, false)?.map(|(heard, _)| heard))
}

type KeptAnswer = Option<(
    crate::route::daemon::channel::pool::Heard,
    Option<crate::internal::Control>,
)>;

/// [`answer`], keeping the daemon's control connection when `keep` is true
/// and Hello answered ready: the placement hands it to its reopen as the
/// pool's first connection, with no second connection or Hello.
pub(crate) fn answer_within(
    directory: &Path,
    store: &str,
    within: std::time::Duration,
    keep: bool,
) -> Result<KeptAnswer> {
    use crate::route::daemon::channel::pool::{Dial, Heard};
    let gone = |why: &str| Ok(Some((Heard::Gone(why.to_owned()), None)));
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
    let (heard, kept) = if keep {
        dial.hello_kept(within)
    } else {
        (dial.hello_once(within), None)
    };
    Ok(Some((busy_or_gone(&value, heard), kept)))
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
    reopen_with(host, store, wait, None)
}

/// Ends a kept control connection's session when it is not taken as a
/// state's first pooled connection.
struct Kept(Option<crate::internal::Control>);
impl Drop for Kept {
    fn drop(&mut self) {
        if let Some(control) = self.0.take() {
            crate::route::daemon::channel::pool::end_kept(control);
        }
    }
}

/// [`reopen`], taking `kept` (from [`answer_within`]) as its first pooled
/// control connection when given instead of dialing and asking Hello again.
pub(crate) fn reopen_with(
    host: &Host,
    store: &str,
    wait: std::time::Duration,
    kept: Option<crate::internal::Control>,
) -> Result<Arc<SandboxState>> {
    let mut kept = Kept(kept);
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
    // one look at its endpoint first (one-root §3.4a): gone only on a
    // definitive answer; a daemon that answers but admits no connection yet
    // is waited for below
    use crate::route::daemon::channel::pool::{Heard, ANSWER_WAIT};
    // its connection, when it answered ready, is the pool's first: a
    // reopen takes one control slot
    let control = match kept.0.take() {
        Some(control) => control,
        None => match dial.hello_kept(ANSWER_WAIT.min(wait)) {
            (Heard::Answered(_), Some(control)) => control,
            (Heard::Answered(_), None) => dial.open_waiting(wait)?,
            (Heard::Unreadable, _) => return Err(crate::route::daemon::refusal::unreadable_hello()),
            (heard, _) => match busy_or_gone(&value, heard) {
                Heard::Busy(why) => {
                    return Err(crate::route::place::no_answer(&directory, store, &why))
                }
                _ => return Err(gone(id, container, true)),
            },
        },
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
    if let Err(failure) = refresh_probe(&state, &[], wait) {
        return Err(match failure {
            RefreshFailure::Unanswered(refusal) => {
                let heard = busy_or_gone(
                    &value,
                    state.controls.dial().hello_once(ANSWER_WAIT.min(wait)),
                );
                match heard {
                    Heard::Gone(_) => gone(id, container, true),
                    Heard::Unreadable => crate::route::daemon::refusal::unreadable_hello(),
                    _ => refusal,
                }
            }
            RefreshFailure::Refused(refusal) => refusal,
        });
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
enum RefreshFailure {
    Unanswered(SdkRefusal),
    Refused(SdkRefusal),
}

impl From<SdkRefusal> for RefreshFailure {
    fn from(refusal: SdkRefusal) -> Self {
        Self::Refused(refusal)
    }
}

pub fn refresh_except_within(
    state: &SandboxState,
    retained: &[String],
    wait: std::time::Duration,
) -> Result<BTreeMap<String, EntryPresence>> {
    refresh_probe(state, retained, wait).map_err(|failure| match failure {
        RefreshFailure::Unanswered(refusal) | RefreshFailure::Refused(refusal) => refusal,
    })
}

fn refresh_probe(
    state: &SandboxState,
    retained: &[String],
    wait: std::time::Duration,
) -> std::result::Result<BTreeMap<String, EntryPresence>, RefreshFailure> {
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
        let mut control = state.controls.lend_within(remaining).map_err(|refusal| {
            if refusal.detail.get_text("observed").is_some() {
                RefreshFailure::Unanswered(refusal)
            } else {
                RefreshFailure::Refused(refusal)
            }
        })?;
        let status = match workspace(&mut control).status(token) {
            Ok(status) => status,
            // The daemon no longer owns this entry. It is the one fact a
            // terminal call may act on (#538); the owner removes the record.
            Err(failure) if absent(&failure) => {
                presence.insert(path, EntryPresence::Missing);
                continue;
            }
            // its refusal, never the raw failure (an unreadable answer
            // from a daemon of another build is a public refusal with a fix)
            Err(failure) => {
                let unanswered = matches!(
                    &failure.cause,
                    crate::OperationCause::Exchange(ex)
                        if matches!(
                            ex.cause,
                            crate::route::daemon::channel::internal::ControlCause::Channel(_)
                        )
                );
                let refusal = crate::route::daemon::refusal::failure(failure);
                return Err(if unanswered {
                    RefreshFailure::Unanswered(refusal)
                } else {
                    RefreshFailure::Refused(refusal)
                });
            }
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
            return Err(refused("StaleSandbox", "mount path mismatch").into());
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
pub use super::orphan::forget_orphan;
pub(crate) use super::orphan::forget_records;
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
/// A Workspace record's token: its id (64 hex digits) and namespace.
fn token_of(value: &WorkspaceRecord) -> Result<layerfs_protocol::daemon::WorkspaceToken> {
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
    let token = mount.bound.token;
    let id = layerfs_protocol::sdk::hex(&token.workspace.to_bytes());
    let record = WorkspaceRecord::mounted_by(
        id,
        name,
        (project, &state.store),
        (branch, &mount.ready.directory),
        token.namespace,
        caller,
    );
    let _sandbox = crate::record::lock_in(&state.directory, &state.id)?;
    crate::record::unmount_guard::clear_for_mount(&state.directory, &mount.ready.directory, name)?;
    record.write(&workspace_file(state, token))
}

//! Workspace calls straight to a Sandbox's daemon (#535 G4, §7.2). Where
//! a machine's adapter carries a daemon's port to this host
//! (`layerfs_machine::platform::forward`: an `ssh -L` on `lima`), the
//! caller keeps the forward in its record's daemon entry (records layout
//! 4: `daemons[].forward`, one per Store). No call of this build opens one
//! yet: a layout 4 Sandbox's calls go through its worker, and this route
//! serves a record that names a forward. The home's folder then serves
//! the Sandbox like `native`'s: `workspace.mount`, `commit`, `unmount`,
//! `status` and `sandbox.get`'s Workspace list dial the daemon from this
//! process, with the Workspace records, unmount guards and turns in that
//! folder. A Branch lookup or head read goes the Store's own route.
//! `workspace.exec` runs `bash -c` through the Sandbox's runtime, which is
//! in the machine: it still goes through the worker, with the directory
//! checked here. Create, close and a machine with no forward use the
//! worker as before.
use super::super::record::{DaemonRecord, Forward, SandboxRecord};
use crate::lifecycle::registry::{self, SandboxState};
use crate::record::unmount_guard;
use crate::route::machine::{Call, Host, Message};
use crate::{record::discovery, route::machine::dispatch};
use layerfs_home::disk;
use layerfs_home::disk::paths;
use layerfs_home::reply::outcome::shell_word;
use layerfs_home::reply::outcome::{refused, Outcome};
use layerfs_machine::route::Unreached;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use layerfs_store::admin::route::resolve::Target;
use std::net::SocketAddr;
use std::path::Path;

type Result<T> = std::result::Result<T, SdkRefusal>;

/// The host address a Sandbox record's `daemon` reaches its daemon at, when
/// its port is forwarded to this host.
pub fn forward_of(daemon: &DaemonRecord) -> Option<SocketAddr> {
    daemon.forward()?.address()
}

/// Whether the home reaches a daemon of Sandbox `record` directly.
pub fn forwarded(record: &SandboxRecord) -> bool {
    (record.daemons().iter()).any(|entry| entry.forward().and_then(Forward::address).is_some())
}

/// Refuses Sandbox `id` of `home` (its record's `daemon`) while its
/// machine is stopped (it records no worker: nothing starts it, #535 D11),
/// and when the process that forwards its daemon's port has ended, matched
/// by id, start time and boot (never by id alone). A port nothing carries
/// has no process to check.
pub fn check(home: &Path, id: &str, daemon: &DaemonRecord) -> Result<()> {
    let Some(forward) = daemon.forward() else {
        return Ok(());
    };
    let machine = forward.machine().unwrap_or("");
    if !paths::worker_record(home, machine).exists() {
        let refusal = refused(
            "Unavailable",
            format!(
                "machine {machine}, which runs Sandbox {id}, is not running; start it with `layerfs machine start {machine}`"
            ),
        );
        let fix = format!(
            "layerfs machine start {machine}",
            machine = shell_word(machine)
        );
        return Err(layerfs_home::reply::outcome::with_fix(refusal, fix));
    }
    if forward.pid().is_none() || forward.alive() {
        return Ok(());
    }
    Err(refused(
        "Unavailable",
        format!(
            "the forward to Sandbox {id}'s daemon (pid {}) has ended: machine {machine} \
             stopped or the forward was ended. Start the machine if it is stopped \
             (`layerfs machine start {machine}`), then `layerfs sandbox remove {id}`",
            forward.pid().unwrap_or(0)
        ),
    ))
}

/// [`check`] of live Sandbox `state`, from its record.
pub fn live(state: &SandboxState) -> Result<()> {
    let home = (state.directory.parent())
        .and_then(Path::parent)
        .ok_or_else(|| refused("Failed", "a Sandbox folder is in a home"))?;
    match discovery::started(&state.directory)? {
        Some(daemon) => check(home, &state.id, &daemon),
        None => Err(refused(
            "NoSuchSandbox",
            format!("Sandbox {} was closed", state.id),
        )),
    }
}

/// The refusal of a forwarded Sandbox `id` whose daemon did not answer a
/// new connection: `Unavailable`, naming the calls that say why. A busy
/// daemon's `Busy` and a restarted one's `StaleSandbox` stay as they are.
///
/// A `Capacity` refusal keeps its structured `detail` (#649): the
/// pre-handshake `LAYERFS-CAPACITY` notice is the only place the counts
/// exist while the pool is full, and `sandbox.get` shows them as its
/// partial `down` model. The surviving `Unavailable` detail carries the
/// underlying `code` so the get can tell it from a refusal that never had
/// counts.
pub fn unanswered(id: &str, daemon: &DaemonRecord, refusal: SdkRefusal) -> SdkRefusal {
    if matches!(refusal.code.as_str(), "Busy" | "StaleSandbox") {
        return refusal;
    }
    let at = forward_of(daemon)
        .map(|a| a.to_string())
        .unwrap_or_default();
    let message = format!(
        "Sandbox {id}'s daemon does not answer at {at}: {}; `layerfs sandbox get {id}` \
         shows whether it runs, `layerfs sandbox remove {id}` removes it",
        refusal.message
    );
    SdkRefusal {
        code: "Unavailable".to_owned(),
        message,
        detail: down_detail(refusal.code.as_str(), refusal.detail),
    }
}

/// The detail an unanswered get keeps from the refusal that made it
/// (#649): a `Capacity` refusal's notice counts, tagged with the refusal
/// code it came from. Every other refusal keeps nothing: a legacy EOF, a
/// malformed record, or a remote refusal collapsed to `{phase}` has no
/// counts, and inventing zeros would be false. A worker or local route's
/// notice carries the same counts without the tag, so `get` tags it here.
pub(crate) fn down_detail(code: &str, detail: SdkValue) -> SdkValue {
    match code {
        "Capacity" => disk::with_field(detail, "code", SdkValue::text("Capacity")),
        _ => SdkValue::Null,
    }
}

/// Ends forward `forward`, if it still is that process
/// (`layerfs_machine::platform::forward_close` checks its command line too).
fn end(home: &Path, machine: &str, forward: &Forward) {
    let Some(pid) = forward.pid().and_then(|p| u32::try_from(p).ok()) else {
        return;
    };
    if !forward.alive() {
        return;
    }
    #[cfg(feature = "machine")]
    {
        let Some(address) = forward.address() else {
            return;
        };
        let spec = layerfs_machine::record::machine::MachineRecord::of(home, machine)
            .and_then(|record| layerfs_machine::machine_spec(home, &record));
        if let Ok(spec) = spec {
            let forward = layerfs_machine::platform::Forward {
                address,
                pid: Some(pid),
            };
            layerfs_machine::platform::forward_close(&spec, &forward);
        }
    }
    #[cfg(not(feature = "machine"))]
    let _ = (home, machine, pid);
}

/// After Sandbox `record` closed (or was found gone): this process forgets
/// it and its forward is ended. Its folder is the caller's to remove.
pub fn release(home: &Path, record: &SandboxRecord) {
    let _ = registry::forget(&record.dir(home));
    for entry in record.daemons() {
        if let Some(forward) = entry.forward() {
            end(home, record.machine(), forward);
        }
    }
}

/// The host request of a direct call on Sandbox `record` of `target`, with
/// `message`: the home is its serving side, with no Store record, path or
/// deployment.
pub fn host(home: &Path, record: &SandboxRecord, target: &Target, message: Message) -> Host {
    Host {
        home: home.to_path_buf(),
        store: target.store.clone(),
        project: target.project.clone(),
        sandbox: Some(record.name().to_owned()),
        store_record: None,
        store_path: None,
        deploy: None,
        postgresql: None,
        message,
        started: None,
        reach_hint: None,
        others: Vec::new(),
    }
}

/// `sandbox.get`'s Workspace list of forwarded Sandbox `record`: a daemon
/// that cannot be reached is [`Unreached`], which the get reports as down.
/// The commands `running` in each Workspace come from this home's exec
/// records. Each `overlay_bytes` comes from the Sandbox's machine, where
/// its run folder is, and so do the daemon process fields (`daemon`,
/// `usage`, `usage_reason`; layerfs-project#164) and each Workspace's
/// cgroup `usage`: one bounded inspect
/// request to that machine's worker ([`crate::inspect::overlay_sizes`], no
/// lease, no daemon), sent for a Sandbox with no Workspace too, put on the
/// list with [`crate::status::run_folder::merged`]. A worker that refuses or does
/// not answer leaves the sizes null and the process not observed; the list
/// is answered either way.
pub fn list(home: &Path, record: &SandboxRecord) -> std::result::Result<Outcome, Unreached> {
    match served(home, record, Call::ListWorkspaces { path: None }) {
        Err(refusal) if refusal.code == "Unavailable" => Err(Unreached(refusal)),
        Err(refusal) => Ok(Err(refusal)),
        Ok(listed) => {
            let workspaces = crate::status::run_folder::sized(&listed);
            let read = crate::status::overlay::overlay_sizes(
                home,
                record.machine(),
                record.name(),
                &workspaces,
            )
            .unwrap_or_else(|_| crate::status::run_folder::not_observed());
            Ok(Ok(crate::status::run_folder::merged(listed, Some(&read))))
        }
    }
}

/// The daemon's control-capacity read model of forwarded Sandbox `record`
/// (#540), on the connection the Workspace list lent from this process's
/// pool for it (#543). A refused or unanswered read is the caller's to omit.
pub fn capacity(home: &Path, record: &SandboxRecord) -> Outcome {
    served(home, record, Call::Capacity)
}

/// Host `call` on forwarded Sandbox `record` in this process (the Sandbox
/// half of `workspace::direct::call`). Both calls it serves are
/// `sandbox.get`'s reads, which ask only the daemon: it takes no Store
/// lease, opens no Store and writes nothing (layerfs-project#181).
fn served(home: &Path, record: &SandboxRecord, call: Call) -> Outcome {
    let home = home.to_path_buf();
    if let Some(machine) =
        layerfs_machine::record::machine::MachineRecord::read(&home, record.machine())?
    {
        machine.not_held()?;
    }
    let target = daemon_store(&home, record)?;
    dispatch::unclosing(host(&home, record, &target, Message::Absent), call)
}

/// The Store of forwarded Sandbox `record`'s first daemon, with no project.
fn daemon_store(home: &Path, record: &SandboxRecord) -> Result<Target> {
    let store = record.stores().into_iter().next().unwrap_or_default();
    let found = layerfs_store::admin::record::store::StoreRecord::read(home, &store)?
        .ok_or_else(|| refused("NoSuchStore", format!("no Store named {store}")))?;
    Ok(Target {
        store,
        project: String::new(),
        store_ref: found.store_ref()?.clone(),
        record: found,
    })
}

/// The Workspaces forwarded Sandbox `record` holds, which its close sends
/// its worker (`held`): those its daemon still has, checked under the
/// folder's turn with no unmount in progress; when the daemon cannot be
/// reached, every Workspace recorded in the home folder.
pub fn held(home: &Path, record: &SandboxRecord) -> Result<Vec<String>> {
    let target = daemon_store(home, record)?;
    let host = host(home, record, &target, Message::Absent);
    let Ok(state) = registry::sandbox_live(&host) else {
        return (discovery::workspaces(&record.dir(home))?.iter())
            .map(|(_, workspace)| {
                Ok(layerfs_home::reply::values::required(workspace.path(), "path")?.to_owned())
            })
            .collect();
    };
    let _guard = layerfs_store::data::project::record::discovery::guard(&state.directory)?;
    // `dialable` is the close's business (`serve::close` unions it into the
    // mounts it reports); this enumeration is the home's `.json` records.
    let (recoverable, _) = unmount_guard::check_all(&state)?;
    discovery::refresh_except(&state, &recoverable)?;
    let mounted = layerfs_home::lock::mutex::lock(&state.mounts)?
        .keys()
        .filter(|path| !recoverable.contains(path))
        .cloned()
        .collect();
    Ok(mounted)
}

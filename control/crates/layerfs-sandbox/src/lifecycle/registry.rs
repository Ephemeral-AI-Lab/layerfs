//! What this process owns: its live Sandboxes' environments and daemons. A
//! project itself is only its home entry, so a project deleted there can be
//! initialized again (under another name, until a compaction frees the name).
//!
//! A Sandbox (records layout 4) is an environment (`runtime`: folders on
//! macOS, namespaces with their init stage on Linux) bound to no project,
//! known by its name, with at most one daemon per Store, started by the
//! first mount from that Store (`route::place`). Its environment runs
//! commands directly; each daemon's control connections (`pool`) each
//! carry one exchange at a time, and concurrent calls take separate
//! connections. A [`SandboxState`] is one daemon of one Sandbox.
use crate::route::machine::Host;
use crate::CommandIdentity;
use crate::MountedWorkspace;
use layerfs_home::lock::mutex::lock;
use layerfs_home::reply::outcome::refused;
use layerfs_protocol::daemon::WorkspaceToken;
use layerfs_protocol::sdk::SdkRefusal;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, LazyLock, Mutex};

/// One mounted Workspace.
pub struct Mount {
    pub workspace: MountedWorkspace,
    pub branch: String,
}

/// One live daemon: the daemon of Store `store` in Sandbox `id`.
pub struct SandboxState {
    pub id: String,
    /// The Store its daemon serves.
    pub store: String,
    /// Its Sandbox's runtime name, `<prefix><id>` (its run directory's name).
    pub name: String,
    /// Its Sandbox's folder, `<root>/sandbox/<id>/`.
    pub directory: PathBuf,
    /// Its Sandbox's environment, observed where it runs; `None` for a
    /// daemon this process reaches only through its forwarded port (#535
    /// G4), whose environment is in its machine.
    pub runtime: Option<Arc<crate::Sandbox>>,
    /// Its daemon process, observed where it runs.
    pub daemon: Option<Box<crate::Daemon>>,
    /// The Workspaces it holds at most (K).
    pub workspaces: u32,
    pub identity: CommandIdentity,
    pub controls: crate::route::daemon::channel::pool::Controls,
    pub mounts: Mutex<BTreeMap<String, Mount>>,
}

/// A live daemon's key: its Sandbox's folder and its Store.
pub type DaemonKey = (PathBuf, String);

/// This process's live daemons, by their Sandbox's folder and Store.
pub static SANDBOXES: LazyLock<Mutex<BTreeMap<DaemonKey, Arc<SandboxState>>>> =
    LazyLock::new(Default::default);

/// This process's live environments, by their Sandbox's folder.
pub static ENVIRONMENTS: LazyLock<Mutex<BTreeMap<PathBuf, Arc<crate::Sandbox>>>> =
    LazyLock::new(Default::default);

/// Forgets everything this process holds of the Sandbox in `directory`.
pub fn forget(directory: &std::path::Path) -> Result<(), SdkRefusal> {
    lock(&SANDBOXES)?.retain(|(folder, _), _| folder != directory);
    lock(&ENVIRONMENTS)?.remove(directory);
    Ok(())
}

/// Forgets this process's daemon of Store `store` in `directory`.
pub fn forget_daemon(directory: &std::path::Path, store: &str) -> Result<(), SdkRefusal> {
    lock(&SANDBOXES)?.remove(&(directory.to_path_buf(), store.to_owned()));
    Ok(())
}

/// This process's state of the daemon `key` names while that daemon is the
/// one recorded now (its incarnation, read from the recorded keys; nothing is
/// asked of it). Another process, or an earlier call of this one, may have
/// ended the daemon this process reached and started another: a state of the
/// earlier one says nothing of what runs, so it is forgotten and the caller
/// reopens the daemon from its records.
fn known(key: &DaemonKey) -> Result<Option<Arc<SandboxState>>, SdkRefusal> {
    let Some(state) = lock(&SANDBOXES)?.get(key).cloned() else {
        return Ok(None);
    };
    let recorded = crate::record::discovery::recorded_instance(&key.0, &key.1);
    if recorded == Some(state.controls.dial().instance) {
        return Ok(Some(state));
    }
    forget_state(key, &state)?;
    Ok(None)
}

/// This process's state of the daemon of Store `store` recorded now in Sandbox
/// folder `directory` ([`known`]), when it runs on this side: one whose
/// connections a look at that daemon can use.
pub(crate) fn held(
    directory: &std::path::Path,
    store: &str,
) -> Result<Option<Arc<SandboxState>>, SdkRefusal> {
    let state = known(&(directory.to_owned(), store.to_owned()))?;
    Ok(state.filter(|state| {
        let daemon = state.daemon.as_ref();
        daemon.is_some_and(|daemon| daemon.endpoint().is_ok())
    }))
}

/// Forgets `state` of the daemon `key` names, unless another took its place.
fn forget_state(key: &DaemonKey, state: &Arc<SandboxState>) -> Result<(), SdkRefusal> {
    let mut known = lock(&SANDBOXES)?;
    if known.get(key).is_some_and(|held| Arc::ptr_eq(held, state)) {
        known.remove(key);
    }
    Ok(())
}

/// The environment of the Sandbox `host` names while it runs: this
/// process's, checked once, or reopened from its record. One found stopped
/// is the refusal of `reopen::gone`, and this process forgets it.
pub fn environment(host: &Host) -> Result<Arc<crate::Sandbox>, SdkRefusal> {
    let directory = crate::record::discovery::sandbox_dir(host)?;
    let known = lock(&ENVIRONMENTS)?.get(&directory).cloned();
    let runtime = match known {
        Some(runtime) => runtime,
        None => {
            let runtime = Arc::new(crate::record::discovery::reopen_environment(host)?);
            lock(&ENVIRONMENTS)?.insert(directory.clone(), runtime.clone());
            return Ok(runtime);
        }
    };
    if let Err(failure) = runtime.live() {
        forget(&directory)?;
        return Err(if failure.container_stopped() {
            crate::record::reopen::gone(host.sandbox()?, &runtime.identity().to_string(), true)
        } else {
            crate::route::daemon::refusal::wire(failure)
        });
    }
    Ok(runtime)
}

/// The daemon of the call's Store (`host.store`) in the Sandbox it names, as
/// recorded now ([`known`]), with this process's mount and process tables as
/// they stand: no daemon call (#352 F-029). A call that names a mount checks
/// just that mount (`SandboxState::token`, `directory`); one that needs every
/// mount or process another process may have changed takes
/// `discovery::refresh`.
pub fn sandbox(host: &Host) -> Result<Arc<SandboxState>, SdkRefusal> {
    daemon(host, &host.store)
}

/// The daemon of Store `store` in the Sandbox `host` names ([`sandbox`]).
pub fn daemon(host: &Host, store: &str) -> Result<Arc<SandboxState>, SdkRefusal> {
    daemon_within(
        host,
        store,
        crate::route::daemon::channel::pool::ADMISSION_WAIT,
        None,
    )
}

/// [`daemon`], reopening it within `wait` and handing `kept` to a new
/// reopen's first control slot.
fn daemon_within(
    host: &Host,
    store: &str,
    wait: std::time::Duration,
    kept: Option<crate::internal::Control>,
) -> Result<Arc<SandboxState>, SdkRefusal> {
    let key = (
        crate::record::discovery::sandbox_dir(host)?,
        store.to_owned(),
    );
    match known(&key)? {
        Some(state) => {
            if let Some(control) = kept {
                crate::route::daemon::channel::pool::end_kept(control);
            }
            Ok(state)
        }
        None => {
            let state = crate::record::discovery::reopen_with(host, store, wait, kept)?;
            let mut table = lock(&SANDBOXES)?;
            match table.entry(key) {
                std::collections::btree_map::Entry::Occupied(mut existing) => {
                    if existing.get().controls.dial().instance == state.controls.dial().instance {
                        Ok(existing.get().clone())
                    } else {
                        *existing.get_mut() = state.clone();
                        Ok(state)
                    }
                }
                std::collections::btree_map::Entry::Vacant(slot) => {
                    slot.insert(state.clone());
                    Ok(state)
                }
            }
        }
    }
}

/// The daemon of the call's Store in the Sandbox `host` names when it
/// still runs ([`daemon_live`]).
pub fn sandbox_live(host: &Host) -> Result<Arc<SandboxState>, SdkRefusal> {
    daemon_live(host, &host.store)
}

/// The daemon of Store `store` in the Sandbox `host` names when it still
/// runs: this process's state of the one recorded now ([`known`]), checked by
/// one answer on its endpoint (`Controls::answers`, one-root §3.4a), or
/// reopened from its records (which asks it too). A definitive answer that it is not there makes this
/// process forget the state and reopen the daemon from its records as they
/// are now; only their daemon, found gone too, is the refusal of
/// `reopen::gone`. The next placement of its Store closes its Workspaces and
/// starts another. No answer in time is `Busy` (`place::no_answer`), never gone.
pub fn daemon_live(host: &Host, store: &str) -> Result<Arc<SandboxState>, SdkRefusal> {
    daemon_live_within(
        host,
        store,
        crate::route::daemon::channel::pool::ADMISSION_WAIT,
    )
}

/// [`daemon_live`] for a read: a daemon this process has not reached yet is
/// reopened within `wait` (its first connection and its Workspaces' status
/// probes), so one that refuses every connection is reported in that time
/// rather than after the ordinary admission wait.
pub fn daemon_live_within(
    host: &Host,
    store: &str,
    wait: std::time::Duration,
) -> Result<Arc<SandboxState>, SdkRefusal> {
    daemon_live_kept_within(host, store, wait, None)
}

/// [`daemon_live`], handing `kept` to a new reopen's first control slot.
pub(crate) fn daemon_live_with_control(
    host: &Host,
    store: &str,
    kept: Option<crate::internal::Control>,
) -> Result<Arc<SandboxState>, SdkRefusal> {
    daemon_live_kept_within(
        host,
        store,
        crate::route::daemon::channel::pool::ADMISSION_WAIT,
        kept,
    )
}

fn daemon_live_kept_within(
    host: &Host,
    store: &str,
    wait: std::time::Duration,
    kept: Option<crate::internal::Control>,
) -> Result<Arc<SandboxState>, SdkRefusal> {
    let key = (
        crate::record::discovery::sandbox_dir(host)?,
        store.to_owned(),
    );
    let Some(state) = known(&key)? else {
        return daemon_within(host, store, wait, kept);
    };
    if let Some(control) = kept {
        crate::route::daemon::channel::pool::end_kept(control);
    }
    let Some(daemon) = &state.daemon else {
        // a forwarded daemon: its forward must still run (#535 G4)
        if let Err(refusal) = crate::route::direct::live(&state) {
            forget_state(&key, &state)?;
            return Err(refusal);
        }
        return Ok(state);
    };
    if let Err(failure) = daemon.endpoint() {
        forget_state(&key, &state)?;
        return match failure.container_stopped() {
            true => daemon_within(host, store, wait, None),
            false => Err(crate::route::daemon::refusal::wire(failure)),
        };
    }
    // one look at its endpoint (one-root §3.4a), on an idle pooled
    // connection when there is one: gone only on a definitive answer, busy
    // (refused, kept in the table) when none came in time
    use crate::route::daemon::channel::pool::{Heard, ANSWER_WAIT};
    let heard = state.controls.answers(ANSWER_WAIT.min(wait));
    let heard = match crate::record::discovery::daemon_record(&state.directory, &state.store) {
        Ok(Some(value)) => crate::record::discovery::busy_or_gone(&value, heard),
        _ => heard,
    };
    match heard {
        Heard::Answered(_) => Ok(state),
        Heard::Busy(why) => Err(crate::route::place::no_answer(
            &state.directory,
            &state.store,
            &why,
        )),
        Heard::Unreadable => {
            forget_state(&key, &state)?;
            Err(crate::route::daemon::refusal::unreadable_hello())
        }
        // what this process held says no more than that: the records as they
        // are now say whether a daemon of its Store runs
        Heard::Gone(_) => {
            forget_state(&key, &state)?;
            daemon_within(host, store, wait, None)
        }
    }
}

/// How long ending a process's idle daemon sessions may take in all when it
/// is about to exit: a daemon that does not answer in time is left a dropped
/// connection, as before.
pub const SESSION_END: std::time::Duration = std::time::Duration::from_millis(250);

/// Ends the idle daemon sessions of every Sandbox this process reached
/// (`Controls::end_idle`), all inside `within`: what a one-shot process does
/// when its call is over, so its exit is not a dropped connection in each
/// daemon's log. It takes no record lock, never fails and sends nothing
/// twice. Answers how many sessions ended.
pub fn end_idle_sessions(within: std::time::Duration) -> usize {
    let deadline = std::time::Instant::now() + within;
    // the table is held only for single steps, and is whole after a
    // holder's panic (layerfs-project#177)
    let live: Vec<Arc<SandboxState>> = SANDBOXES
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .values()
        .cloned()
        .collect();
    live.iter()
        .map(|state| state.controls.end_idle(deadline))
        .sum()
}

impl SandboxState {
    /// Its Sandbox's environment; a forwarded daemon's is its machine's,
    /// which this process does not run (its commands go through the worker).
    pub fn runtime(&self) -> Result<&crate::Sandbox, SdkRefusal> {
        self.runtime.as_deref().ok_or_else(|| {
            refused(
                "Failed",
                format!(
                    "Sandbox {}'s runtime is in its machine; this process reaches only its daemon",
                    self.id
                ),
            )
        })
    }

    /// The token of the Workspace mounted at `path`.
    pub fn token(&self, path: &str) -> Result<WorkspaceToken, SdkRefusal> {
        crate::record::unmount_guard::check(self, path)?;
        self.mounted(path, |mount| mount.workspace.bound.token)
    }

    /// The token of the Workspace at `path` after unmount admission checked it.
    pub fn unmount_token(&self, path: &str) -> Result<WorkspaceToken, SdkRefusal> {
        self.mounted(path, |mount| mount.workspace.bound.token)
    }

    /// The Workspace mounted at `path`: its binding and Ready receipt.
    pub fn workspace(&self, path: &str) -> Result<MountedWorkspace, SdkRefusal> {
        crate::record::unmount_guard::check(self, path)?;
        self.mounted(path, |mount| mount.workspace.clone())
    }

    /// The kernel directory of the Workspace mounted at `path`.
    pub fn directory(&self, path: &str) -> Result<String, SdkRefusal> {
        crate::record::unmount_guard::check(self, path)?;
        self.mounted(path, |mount| mount.workspace.ready.directory.clone())
    }

    /// `pick` from the mount at `path`. A mount this process knows is used
    /// while its shared record exists. Otherwise (an unknown path, or a
    /// known one another process unmounted) the shared records are read
    /// once, for whatever is mounted there now; the full refresh replaces
    /// the table, so a stale entry goes with it.
    fn mounted<T>(&self, path: &str, pick: impl Fn(&Mount) -> T) -> Result<T, SdkRefusal> {
        let known = lock(&self.mounts)?
            .get(path)
            .map(|mount| (mount.workspace.bound.token, pick(mount)));
        match known {
            Some((token, value))
                if crate::record::discovery::workspace_file(self, token).exists() =>
            {
                return Ok(value)
            }
            _ => {
                crate::record::discovery::refresh(self)?;
            }
        }
        lock(&self.mounts)?
            .get(path)
            .map(pick)
            .ok_or_else(|| refused("NotMounted", format!("{}:{path} is not mounted", self.id)))
    }
}

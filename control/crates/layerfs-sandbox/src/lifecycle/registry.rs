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

/// One live daemon: the daemon of Store `store` in Sandbox `id`.
pub struct SandboxState {
    pub id: String,
    /// The Store its daemon serves.
    pub store: String,
    /// Its Sandbox's runtime name, `<prefix><id>` (its run directory's name).
    pub name: String,
    /// Its Sandbox's folder, `<root>/sandbox/<id>/`.
    pub directory: PathBuf,
    /// Its Sandbox's environment, observed where it runs.
    pub runtime: Option<Arc<crate::Sandbox>>,
    /// Its daemon process, observed where it runs.
    pub daemon: Option<Box<crate::Daemon>>,
    /// The Workspaces it holds at most (K).
    pub workspaces: u32,
    /// Mount protocol version recorded when this daemon was started (1 = legacy,
    /// 2 = combined single Mount request).
    pub mount_protocol: i64,
    pub identity: CommandIdentity,
    pub controls: crate::route::daemon::channel::pool::Controls,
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
pub(super) fn known(key: &DaemonKey) -> Result<Option<Arc<SandboxState>>, SdkRefusal> {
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
    environment_with(host, &directory, None)
}

pub(crate) fn environment_with(
    host: &Host,
    directory: &std::path::Path,
    saved: Option<&crate::record::DaemonRecord>,
) -> Result<Arc<crate::Sandbox>, SdkRefusal> {
    let known = lock(&ENVIRONMENTS)?.get(directory).cloned();
    let runtime = match known {
        Some(runtime) => runtime,
        None => {
            let runtime = Arc::new(crate::record::discovery::reopen_environment_with(
                host, directory, saved,
            )?);
            lock(&ENVIRONMENTS)?.insert(directory.to_path_buf(), runtime.clone());
            return Ok(runtime);
        }
    };
    if let Err(failure) = runtime.live() {
        forget(directory)?;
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

/// State for one recovery call. Do not cache a cold reopen before its
/// caller authenticates, or wait for a pooled connection or mount scan.
pub fn recovery(host: &Host) -> Result<Arc<SandboxState>, SdkRefusal> {
    let directory = crate::record::discovery::sandbox_dir(host)?;
    match known(&(directory, host.store.clone()))? {
        Some(state) => Ok(state),
        None => crate::record::discovery::reopen_with_pool(host, &host.store, None),
    }
}

/// The daemon of Store `store` in the Sandbox `host` names ([`sandbox`]).
pub fn daemon(host: &Host, store: &str) -> Result<Arc<SandboxState>, SdkRefusal> {
    daemon_within(
        host,
        store,
        crate::route::daemon::channel::pool::ADMISSION_WAIT,
    )
}

/// [`daemon`], reopening it within `wait`.
fn daemon_within(
    host: &Host,
    store: &str,
    wait: std::time::Duration,
) -> Result<Arc<SandboxState>, SdkRefusal> {
    let key = (
        crate::record::discovery::sandbox_dir(host)?,
        store.to_owned(),
    );
    match known(&key)? {
        Some(state) => Ok(state),
        None => {
            let state = crate::record::discovery::reopen(host, store, wait)?;
            lock(&SANDBOXES)?.insert(key, state.clone());
            Ok(state)
        }
    }
}

/// The daemon of the call's Store in the Sandbox `host` names when it
/// still runs ([`daemon_live`]).
pub fn sandbox_live(host: &Host) -> Result<Arc<SandboxState>, SdkRefusal> {
    daemon_live(host, &host.store)
}

/// The daemon of Store `store` in the Sandbox `host` names when its exact
/// recorded process is not proven gone: this process's state of the one
/// recorded now ([`known`]), or one reopened from its records. A proven-gone
/// process makes this process forget the state and reopen from the records,
/// whose process check returns `reopen::gone`. The next placement of its Store
/// closes its Workspaces and starts another. No endpoint answer participates
/// in this judgment.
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
    let key = (
        crate::record::discovery::sandbox_dir(host)?,
        store.to_owned(),
    );
    let Some(state) = known(&key)? else {
        return daemon_within(host, store, wait);
    };
    if state.daemon.is_none() {
        return Ok(state);
    }
    match crate::record::discovery::daemon_record(&state.directory, &state.store)? {
        Some(value) if !crate::record::discovery::process_gone(&value) => Ok(state),
        // What this process held says no more than that: the records as they
        // are now decide whether a daemon of its Store runs.
        _ => {
            forget_state(&key, &state)?;
            daemon_within(host, store, wait)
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
    /// Its Sandbox's environment.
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

    /// The token of the Workspace mounted at `path`, reading only its own
    /// record and never probing other Workspaces in the Sandbox.
    pub fn token(&self, path: &str) -> Result<WorkspaceToken, SdkRefusal> {
        let token = self.unmount_token(path)?;
        crate::record::unmount_guard::check_token(self, token)?;
        Ok(token)
    }

    /// The token of the Workspace `record` names (without re-scanning disk),
    /// checked against in-flight unmount/release guards.
    pub fn token_of_record(
        &self,
        record: &crate::record::WorkspaceRecord,
    ) -> Result<WorkspaceToken, SdkRefusal> {
        let token = crate::record::discovery::token_of(record)?;
        crate::record::unmount_guard::check_token(self, token)?;
        Ok(token)
    }

    /// The token of the Workspace at `path` after unmount admission checked it.
    pub fn unmount_token(&self, path: &str) -> Result<WorkspaceToken, SdkRefusal> {
        crate::record::discovery::workspace_token(self, path)?
            .ok_or_else(|| refused("NotMounted", format!("{}:{path} is not mounted", self.id)))
    }

    /// The Workspace mounted at `path`: its binding and Ready receipt, asked
    /// once of its own daemon (never probing other Workspaces).
    pub fn workspace(&self, path: &str) -> Result<MountedWorkspace, SdkRefusal> {
        let token = self.token(path)?;
        let status = crate::internal::workspace(&mut *self.controls.lend()?)
            .status(token)
            .map_err(|failure| {
                if matches!(
                    &failure.cause,
                    crate::OperationCause::Remote(r)
                        if r.code == layerfs_protocol::daemon::ControlCode::Missing
                ) {
                    refused("NotMounted", format!("{}:{path} is not mounted", self.id))
                } else {
                    crate::route::daemon::refusal::failure(failure)
                }
            })?;
        let Some(ready) = status.kernel.and_then(|k| k.ready) else {
            return Err(refused(
                "NotMounted",
                format!("{}:{path} is not mounted", self.id),
            ));
        };
        if ready.directory != path {
            return Err(refused("StaleSandbox", "mount path mismatch"));
        }
        Ok(MountedWorkspace {
            bound: crate::BoundWorkspace {
                token,
                binding: status.binding,
            },
            ready,
        })
    }

    /// The kernel directory of the Workspace mounted at `path`.
    pub fn directory(&self, path: &str) -> Result<String, SdkRefusal> {
        let _ = self.token(path)?;
        Ok(path.to_owned())
    }
}

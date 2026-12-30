//! Closed template and a bounded roster of independently served Workspace files.
use super::{
    super::{
        jobs::{Owner, OwnerClient, OwnerConfig, OwnerError},
        reclaim::drainer::Reclaimer,
        state::Shared,
    },
    backing::Backing,
};
use crate::OwnerWork;
use layerfs_overlay::{Overlay, OverlayError, ProfileConfig};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Instant,
};

enum Slot {
    Starting([u8; 32]),
    Live {
        owner: Arc<Mutex<Option<Owner>>>,
        incarnation: [u8; 32],
    },
    Retiring {
        incarnation: [u8; 32],
        failure: Option<Arc<OwnerError>>,
    },
}
pub(super) enum CleanupTarget {
    Client(OwnerClient),
    Queued,
    Gone,
}
struct State {
    slots: BTreeMap<i64, Slot>,
    next: i64,
    stopping: bool,
    retired: OwnerWork,
}

pub struct Workspaces {
    template: PathBuf,
    profile: ProfileConfig,
    config: OwnerConfig,
    template_bytes: u64,
    template_file: Mutex<layerfs_overlay::ClosedFile>,
    template_origin: layerfs_overlay::AllocationWork,
    /// The one thread that drains every Workspace's queued maintenance.
    reclaimer: Arc<Reclaimer>,
    state: Mutex<State>,
}

pub(crate) fn start(path: &Path, profile: ProfileConfig, config: OwnerConfig) -> crate::OwnerStart {
    let started = Instant::now();
    let mut startup = Arc::new(layerfs_overlay::CreationWork::default());
    let mut reported = false;
    let result = (|| {
        if config.namespaces == 0 || profile.pager_kib == 0 {
            return Err(OwnerError::InvalidAdmission);
        }
        let created = Overlay::create_observed(path, profile);
        startup = Arc::new(created.work);
        reported = true;
        let db = created.result.map_err(OwnerError::Overlay)?;
        let actual = db.profile().clone();
        #[cfg(not(windows))]
        let allocation = db.allocation().map_err(OwnerError::Overlay)?;
        #[cfg(not(windows))]
        let template_bytes = allocation.logical_bytes;
        #[cfg(windows)]
        let template_bytes = db.logical_bytes().map_err(OwnerError::Overlay)?;
        let receipt = Arc::get_mut(&mut startup).expect("unshared startup receipt");
        receipt.sql = db.diagnostics();
        receipt.allocation = db.allocation_work();
        #[cfg(not(windows))]
        {
            receipt.allocation_state = Some(Ok(allocation));
        }
        let template_file = db.close_database_file().map_err(OwnerError::Overlay)?;
        let template_origin = template_file.allocation_work();
        let reclaimer = Reclaimer::start().map_err(OwnerError::Io)?;
        let pool = Arc::new(Workspaces {
            reclaimer,
            template: path.to_owned(),
            profile,
            config,
            template_bytes,
            template_file: Mutex::new(template_file),
            template_origin,
            state: Mutex::new(State {
                slots: BTreeMap::new(),
                next: 1,
                stopping: false,
                retired: OwnerWork::default(),
            }),
        });
        Ok(Owner {
            client: OwnerClient {
                context: super::super::jobs::Context::Roster(pool),
            },
            profile: actual,
        })
    })();
    if let (true, Err(cause)) = (reported, &result) {
        // A later start makes the file again.
        remove_unopened(path, cause);
    }
    crate::OwnerStart {
        result,
        startup,
        creation_reported: reported,
        elapsed_ns: started.elapsed().as_nanos().min(u64::MAX as u128) as u64,
    }
}

/// Deletes the file of an open that failed with `cause`: nothing uses it.
/// False when a file stays: `path` was taken before, or the deletion failed.
#[cfg(not(windows))]
fn remove_unopened(path: &Path, cause: &OwnerError) -> bool {
    use std::io::ErrorKind;
    let taken = matches!(cause, OwnerError::Overlay(OverlayError::Io(error))
        if error.kind() == ErrorKind::AlreadyExists);
    !taken
        && std::fs::remove_file(path)
            .or_else(|error| match error.kind() {
                ErrorKind::NotFound => Ok(()),
                _ => Err(error),
            })
            .is_ok()
}

// On Windows even a path rejected before create can name a pre-existing
// stream. Without a verified handle an error cannot confer deletion rights.
#[cfg(windows)]
fn remove_unopened(_path: &Path, _cause: &OwnerError) -> bool {
    false
}

impl Workspaces {
    pub fn configuration(&self) -> OwnerConfig {
        self.config
    }
    pub fn client(&self, namespace: i64) -> Result<OwnerClient, OwnerError> {
        let state = self.state.lock().map_err(|_| OwnerError::Stopped)?;
        if state.stopping {
            return Err(OwnerError::Stopped);
        }
        match state.slots.get(&namespace) {
            Some(Slot::Live { owner, .. }) => owner
                .lock()
                .map_err(|_| OwnerError::Stopped)?
                .as_ref()
                .map(Owner::client)
                .ok_or(OwnerError::Stopped),
            _ => Err(OwnerError::Overlay(OverlayError::Stale)),
        }
    }
    /// A refused close or unlink retains its slot and original file custody.
    /// Only proven deletion can answer Gone for an admitted Workspace.
    fn fail(&self, namespace: i64, cause: OwnerError) -> OwnerError {
        // The independent Windows launcher can exit while this service
        // still owns a binding. Losing its stderr reader must not unwind
        // Backing::drop or interrupt recording retained file custody.
        #[cfg(windows)]
        {
            use std::io::Write;
            let _ = writeln!(
                std::io::stderr().lock(),
                "LAYERFS_OVERLAY_KEPT namespace {namespace}: {cause}"
            );
        }
        #[cfg(not(windows))]
        eprintln!("LAYERFS_OVERLAY_KEPT namespace {namespace}: {cause}");
        let cause = Arc::new(cause);
        if let Ok(mut state) = self.state.lock() {
            match state.slots.get_mut(&namespace) {
                Some(Slot::Retiring { failure, .. }) => *failure = Some(cause.clone()),
                Some(Slot::Starting(_)) => {
                    state.slots.remove(&namespace);
                }
                _ => {}
            }
        }
        OwnerError::Retained(cause)
    }
    /// No route was issued. Log retained files, including all failed
    /// Windows opens, without adopting a name that may predate the call.
    fn unopened(&self, namespace: i64, path: &Path, cause: OwnerError) -> OwnerError {
        if !remove_unopened(path, &cause) {
            return self.fail(namespace, cause);
        }
        if let Ok(mut state) = self.state.lock() {
            state.slots.remove(&namespace);
        }
        OwnerError::Retained(Arc::new(cause))
    }
    pub(super) fn open(self: &Arc<Self>, incarnation: [u8; 32]) -> Result<OwnerClient, OwnerError> {
        if incarnation == [0; 32] {
            return Err(OwnerError::Overlay(OverlayError::Invalid(
                "zero incarnation",
            )));
        }
        let bytes = {
            let file = self.template_file.lock().map_err(|_| OwnerError::Stopped)?;
            #[cfg(windows)]
            let bytes = file.logical_bytes().map_err(OwnerError::Overlay)?;
            #[cfg(not(windows))]
            let bytes = file
                .allocation()
                .map_err(OwnerError::Overlay)?
                .logical_bytes;
            bytes
        };
        if bytes != self.template_bytes {
            return Err(OwnerError::Overlay(OverlayError::Invalid("template size")));
        }
        let namespace = {
            let mut state = self.state.lock().map_err(|_| OwnerError::Stopped)?;
            if state.stopping {
                return Err(OwnerError::Stopped);
            }
            if state.slots.values().any(|slot| match slot {
                Slot::Starting(stored)
                | Slot::Live {
                    incarnation: stored,
                    ..
                }
                | Slot::Retiring {
                    incarnation: stored,
                    ..
                } => *stored == incarnation,
            }) {
                return Err(OwnerError::Overlay(OverlayError::Invalid(
                    "duplicate incarnation",
                )));
            }
            if state.slots.len() >= self.config.namespaces {
                return Err(OwnerError::AdmissionFull);
            }
            let namespace = state.next;
            state.next = namespace
                .checked_add(1)
                .ok_or(OwnerError::IdentityExhausted)?;
            state.slots.insert(namespace, Slot::Starting(incarnation));
            namespace
        };
        let path = self
            .template
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join(format!("{namespace}.sqlite"));
        // Pin an unused private name before the Overlay's create_new.
        // No failed open, template or previous service file can be bound.
        #[cfg(windows)]
        let slot = layerfs_os::windows_store::WorkspaceSlot::prepare(&path, namespace)
            .map_err(|cause| self.unopened(namespace, &path, OwnerError::Io(cause)))?;
        let shared = Arc::new(Shared::new(namespace, self.reclaimer.clone()));
        let owner =
            match Owner::start_copy(&path, &self.template, self.profile, shared.clone()).result {
                Ok(owner) => owner,
                Err(cause) => return Err(self.unopened(namespace, &path, cause)),
            };
        let backing = match Backing::new(
            path.clone(),
            namespace,
            incarnation,
            Arc::downgrade(self),
            #[cfg(windows)]
            slot,
        ) {
            Ok(backing) => Arc::new(backing),
            Err(cause) => {
                drop(owner);
                return Err(self.unopened(namespace, &path, OwnerError::Io(cause)));
            }
        };
        shared
            .state
            .lock()
            .map_err(|_| OwnerError::Stopped)?
            .backing = Some(backing);
        let client = owner.client();
        self.state
            .lock()
            .map_err(|_| OwnerError::Stopped)?
            .slots
            .insert(
                namespace,
                Slot::Live {
                    owner: Arc::new(Mutex::new(Some(owner))),
                    incarnation,
                },
            );
        Ok(client)
    }
    pub(super) fn cleanup(
        &self,
        namespace: i64,
        incarnation: [u8; 32],
    ) -> Result<CleanupTarget, OwnerError> {
        let state = self.state.lock().map_err(|_| OwnerError::Stopped)?;
        if state.stopping {
            return Err(OwnerError::Stopped);
        }
        if namespace <= 0 || namespace >= state.next || incarnation == [0; 32] {
            return Err(OwnerError::Overlay(OverlayError::Stale));
        }
        match state.slots.get(&namespace) {
            Some(Slot::Live {
                owner,
                incarnation: stored,
            }) if *stored == incarnation => owner
                .lock()
                .map_err(|_| OwnerError::Stopped)?
                .as_ref()
                .map(Owner::client)
                .map(CleanupTarget::Client)
                .ok_or(OwnerError::Stopped),
            Some(Slot::Retiring {
                incarnation: stored,
                failure,
            }) if *stored == incarnation => match failure {
                Some(cause) => Err(OwnerError::Retained(cause.clone())),
                None => Ok(CleanupTarget::Queued),
            },
            None => Ok(CleanupTarget::Gone),
            _ => Err(OwnerError::Overlay(OverlayError::Stale)),
        }
    }
    fn clients(&self) -> Result<Vec<OwnerClient>, OwnerError> {
        let state = self.state.lock().map_err(|_| OwnerError::Stopped)?;
        state
            .slots
            .values()
            .filter_map(|slot| match slot {
                Slot::Live { owner, .. } => Some(
                    owner
                        .lock()
                        .map_err(|_| OwnerError::Stopped)
                        .and_then(|owner| {
                            owner.as_ref().map(Owner::client).ok_or(OwnerError::Stopped)
                        }),
                ),
                _ => None,
            })
            .collect()
    }
    pub fn diagnostics(&self) -> Result<OwnerWork, OwnerError> {
        let mut total = self.state.lock().map_err(|_| OwnerError::Stopped)?.retired;
        for client in self.clients()? {
            let mut work = client.diagnostics()?;
            // The pool's terminal count is the successful file deletion, not
            // reclamation of a namespace row inside a private connection.
            work.closed_namespaces = 0;
            total.accumulate(&work);
        }
        total.allocation_foreground.accumulate(
            self.template_file
                .lock()
                .map_err(|_| OwnerError::Stopped)?
                .allocation_work()
                .since(self.template_origin),
        );
        Ok(total)
    }
    pub fn maintenance_failure(&self) -> Result<Option<Arc<OverlayError>>, OwnerError> {
        for client in self.clients()? {
            if let Some(cause) = client.maintenance_failure()? {
                return Ok(Some(cause));
            }
        }
        Ok(None)
    }
    pub fn retire(&self, namespace: i64) -> Result<(), OwnerError> {
        self.retire_with(namespace, true)
    }
    pub(in crate::workspace::owner) fn retire_with(
        &self,
        namespace: i64,
        terminal: bool,
    ) -> Result<(), OwnerError> {
        let owner = {
            let mut state = self.state.lock().map_err(|_| OwnerError::Stopped)?;
            let Some(Slot::Live { owner, incarnation }) = state.slots.get(&namespace) else {
                return Err(OwnerError::Stopped);
            };
            let incarnation = *incarnation;
            let owner = owner
                .lock()
                .map_err(|_| OwnerError::Stopped)?
                .take()
                .ok_or(OwnerError::Stopped)?;
            state.slots.insert(
                namespace,
                Slot::Retiring {
                    incarnation,
                    failure: None,
                },
            );
            owner
        };
        // The exact owner is ours. No other namespace waits for this lock.
        let client = owner.client();
        if terminal {
            let shared = client.connection()?;
            let state = shared.state.lock().map_err(|_| OwnerError::Stopped)?;
            let backing = state.backing.as_ref().ok_or(OwnerError::Stopped)?;
            #[cfg(windows)]
            {
                // A shutdown, a broken connection or an unfinished logical
                // close cannot be converted into a successful unmount.
                if shared.broken.get().is_none()
                    && state.db.as_ref().is_some_and(|db| {
                        matches!(
                            db.cleanup_state(),
                            Ok(layerfs_overlay::CleanupState::Queued)
                        )
                    })
                {
                    backing.terminal();
                } else {
                    drop(state);
                    self.fail(namespace, OwnerError::InvalidAdmission);
                }
            }
            #[cfg(not(windows))]
            backing.terminal();
        }
        let result = owner.stop();
        let mut observed = client.diagnostics()?;
        observed.closed_namespaces = 0;
        self.state
            .lock()
            .map_err(|_| OwnerError::Stopped)?
            .retired
            .accumulate(&observed);
        match result {
            Ok(()) => Ok(()),
            Err(cause) => Err(self.fail(namespace, cause)),
        }
    }
    pub fn deleted(&self, namespace: i64, incarnation: [u8; 32], result: Result<(), OwnerError>) {
        match result {
            Ok(()) => {
                if let Ok(mut state) = self.state.lock() {
                    if !matches!(
                        state.slots.get(&namespace),
                        Some(Slot::Retiring { incarnation: id, failure: None }) if *id == incarnation
                    ) {
                        return;
                    }
                    state.slots.remove(&namespace);
                    state.retired.closed_namespaces =
                        state.retired.closed_namespaces.saturating_add(1);
                }
            }
            Err(cause) => {
                self.fail(namespace, cause);
            }
        }
    }
    pub fn stop(&self) -> Result<(), OwnerError> {
        let namespaces = {
            let mut state = self.state.lock().map_err(|_| OwnerError::Stopped)?;
            if state.stopping {
                return Ok(());
            }
            state.stopping = true;
            state
                .slots
                .iter()
                .filter_map(|(namespace, slot)| {
                    matches!(slot, Slot::Live { .. }).then_some(*namespace)
                })
                .collect::<Vec<_>>()
        };
        let mut first = None;
        for namespace in namespaces {
            if let Err(cause) = self.retire_with(namespace, false) {
                first.get_or_insert(cause);
            }
        }
        self.reclaimer.stop();
        match first {
            Some(cause) => Err(cause),
            None => Ok(()),
        }
    }
}

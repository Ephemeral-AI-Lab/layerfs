//! Short control admission over bounded daemon-owned Workspace routes.
use super::{
    kernel::{Kernel, KernelServing},
    Failure,
};
use layerfs_history::{BranchSnapshot, CommitOutcome, WorkspaceId};
use layerfs_protocol::daemon::{Activity, ControlCode, MountPhase, TeardownStage, WorkspaceToken};
use layerfs_store_service::{
    store::{BoundWorkspace, Store},
    Owner, OwnerClient,
};
use std::{
    collections::BTreeMap,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Condvar, Mutex,
    },
    time::Duration,
};
pub(crate) struct Binding {
    pub kernel: Kernel,
    pub workspace: Arc<BoundWorkspace>,
    pub snapshot: BranchSnapshot,
    pub activity: Activity,
    /// The phase of the admitted operation `activity` names (`attach`;
    /// `flush`, `drain`, `publish`, `invalidate`; `close`), empty when none
    /// runs.
    pub phase: &'static str,
    /// When `activity` began, in ms since the epoch.
    pub since_ms: i64,
    pub epoch: u64,
    pub published: Option<CommitOutcome>,
    /// The last admitted Attach asked for the kernel writeback cache: its
    /// Commits, status and normal unmount drain first.
    pub writeback: bool,
    /// A kernel connection or export ever served this binding: until then
    /// its overlay holds only what its bind wrote.
    pub attached: bool,
    /// The explicit mount point its attach holds, released when its kernel
    /// is known detached (Unattached) or the binding goes.
    pub target: Option<super::kernel::Reserved>,
}
impl Binding {
    /// Enters `activity` at its first phase; its start time moves only when
    /// the activity changes.
    pub(super) fn enter(&mut self, activity: Activity) {
        if self.activity != activity {
            self.since_ms = now_ms();
        }
        self.activity = activity;
        self.phase = match activity {
            Activity::Attaching => "attach",
            Activity::Committing => "flush",
            Activity::Closing => "close",
            _ => "",
        };
    }
}
/// This moment in ms since the epoch (0 before it).
pub(super) fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| {
            i64::try_from(since.as_millis()).unwrap_or(i64::MAX)
        })
}
pub(super) enum Entry {
    Binding,
    Bound(Box<Binding>),
}
/// One daemon's kernel control owner. Whole operations run outside its registry mutex.
pub struct Service {
    pub(crate) store: Arc<Store>,
    pub(super) owner: OwnerClient,
    pub(super) capacity: usize,
    pub(super) entries: Mutex<BTreeMap<WorkspaceId, Entry>>,
    /// Absent for a control-only Service: Attach is then refused before effects.
    pub(super) kernel: Option<Arc<KernelServing>>,
    /// NFS serving (native route); when present, Attach serves NFS.
    pub(super) export: Option<Arc<super::nfs::export::ExportServing>>,
    /// What the last stopped export gave back, for diagnostics.
    pub(super) released: Mutex<Option<(WorkspaceToken, layerfs_nfs::Released)>>,
    /// Each registry admission and departure, for the opt-in idle ending.
    pub(super) changes: Changes,
    /// Set once, under the registry lock, by [`Service::close_if_idle`]:
    /// every later bind is refused before any Store effect.
    pub(super) ending: AtomicBool,
    /// Explicit mount points held by this daemon's Workspaces.
    pub(super) targets: super::kernel::Targets,
}
/// A count of registry admissions and departures that a waiter can sleep on.
/// It is moved after the registry changed, so a waiter that read the count
/// before reading the registry sees every later change.
#[derive(Debug, Default)]
pub struct Changes {
    count: Mutex<u64>,
    moved: Condvar,
}
impl Changes {
    pub(super) fn bump(&self) {
        if let Ok(mut count) = self.count.lock() {
            *count = count.wrapping_add(1);
            self.moved.notify_all();
        }
    }
    /// The current count; `None` when poisoned.
    pub fn count(&self) -> Option<u64> {
        self.count.lock().ok().map(|count| *count)
    }
    /// Sleeps until the count is no longer `seen`, however long that takes.
    pub fn wait_moved(&self, seen: u64) {
        if let Ok(count) = self.count.lock() {
            drop(self.moved.wait_while(count, |count| *count == seen));
        }
    }
    /// Sleeps until the count is no longer `seen` or `wait` passed: true
    /// when it moved (or the lock is poisoned).
    pub fn moved(&self, seen: u64, wait: Duration) -> bool {
        let Ok(count) = self.count.lock() else {
            return true;
        };
        match self
            .moved
            .wait_timeout_while(count, wait, |count| *count == seen)
        {
            Ok((count, _)) => *count != seen,
            Err(_) => true,
        }
    }
}
impl Service {
    /// Binds control to the already initialized owner and its configured capacity.
    pub fn new(store: Arc<Store>, owner: &Owner) -> Self {
        Self {
            store,
            owner: owner.client(),
            capacity: owner.configuration().namespaces,
            entries: Mutex::new(BTreeMap::new()),
            kernel: None,
            export: None,
            released: Mutex::new(None),
            changes: Changes::default(),
            ending: AtomicBool::new(false),
            targets: super::kernel::Targets::default(),
        }
    }
    /// Binds control and NFS serving (the native route's mount entry) to the
    /// same Store and overlay owner.
    pub fn with_export(
        store: Arc<Store>,
        owner: &Owner,
        export: Arc<super::nfs::export::ExportServing>,
    ) -> Self {
        Self {
            export: Some(export),
            ..Self::new(store, owner)
        }
    }
    /// Whether Attach serves NFS rather than FUSE.
    pub fn serves_nfs(&self) -> bool {
        self.export.is_some()
    }
    /// Binds control and kernel serving to the same Store and overlay owner.
    pub fn with_kernel(store: Arc<Store>, owner: &Owner, kernel: Arc<KernelServing>) -> Self {
        Self {
            kernel: Some(kernel),
            ..Self::new(store, owner)
        }
    }
    /// Retains the selected binding for ordinary local projection/operations.
    /// Terminal admission prevents new transfers; stale tokens never redirect.
    pub fn operation(
        &self,
        token: WorkspaceToken,
    ) -> Result<crate::store::StoreOperation, Failure> {
        let workspace = {
            let entries = self.entries.lock().map_err(|_| Failure::Poisoned)?;
            let value = bound(&entries, token)?;
            if value.activity == Activity::Closing {
                return Err(Failure::Rejected(ControlCode::Busy, "Workspace is closing"));
            }
            value.workspace.clone()
        };
        workspace.operation().map_err(Failure::Workspace)
    }
    /// Workspaces bound or binding; None when the registry is poisoned.
    pub fn workspaces(&self) -> Option<usize> {
        self.entries.lock().ok().map(|entries| entries.len())
    }
    /// The registry's admissions and departures.
    pub fn changes(&self) -> &Changes {
        &self.changes
    }
    /// The idle ending's decision, atomic with every bind: under the
    /// registry lock, when the registry is empty and [`Changes`] still
    /// counts `seen`, the Service is marked ending and true is returned.
    /// From then on every bind is refused `Busy` at `mount:ending` before
    /// any Store effect. Otherwise nothing changes. Never undone.
    pub fn close_if_idle(&self, seen: u64) -> bool {
        let Ok(entries) = self.entries.lock() else {
            return false;
        };
        if !entries.is_empty() || self.changes.count() != Some(seen) {
            return false;
        }
        self.ending.store(true, Ordering::Release);
        true
    }
    /// Whether [`Self::close_if_idle`] ended this Service. Read under the
    /// registry lock by a bind's admission.
    pub(super) fn is_ending(&self) -> bool {
        self.ending.load(Ordering::Acquire)
    }
    /// The admission a Commit needs: no retained kernel custody, no admitted
    /// operation, and a kernel route that still serves what it captures.
    pub(super) fn admit_commit(
        &self,
        token: WorkspaceToken,
    ) -> Result<Arc<BoundWorkspace>, Failure> {
        let mut entries = self.entries.lock().map_err(|_| Failure::Poisoned)?;
        let value = bound_mut(&mut entries, token)?;
        retained_kernel(&value.kernel, token)?;
        idle(value)?;
        check_live_kernel(&value.kernel)?;
        value.enter(Activity::Committing);
        value.epoch = value.epoch.saturating_add(1);
        Ok(value.workspace.clone())
    }
    /// Whether an admitted Commit may still capture: its kernel route kept
    /// serving while the Commit drained, and retained no request since.
    pub(super) fn check_commit_kernel(&self, token: WorkspaceToken) -> Result<(), Failure> {
        let entries = self.entries.lock().map_err(|_| Failure::Poisoned)?;
        let value = bound(&entries, token)?;
        check_binding_kernel(&value.kernel, token)
    }
}
pub(super) fn bound(
    entries: &BTreeMap<WorkspaceId, Entry>,
    token: WorkspaceToken,
) -> Result<&Binding, Failure> {
    let value = match entries.get(&token.workspace) {
        Some(Entry::Bound(value)) => value,
        Some(Entry::Binding) => {
            return Err(Failure::Rejected(
                ControlCode::Busy,
                "Workspace binding retained",
            ))
        }
        None => return Err(Failure::Rejected(ControlCode::Missing, "Workspace absent")),
    };
    check(value, token)?;
    Ok(value)
}
pub(super) fn bound_mut(
    entries: &mut BTreeMap<WorkspaceId, Entry>,
    token: WorkspaceToken,
) -> Result<&mut Binding, Failure> {
    let value = match entries.get_mut(&token.workspace) {
        Some(Entry::Bound(value)) => value,
        Some(Entry::Binding) => {
            return Err(Failure::Rejected(
                ControlCode::Busy,
                "Workspace binding retained",
            ))
        }
        None => return Err(Failure::Rejected(ControlCode::Missing, "Workspace absent")),
    };
    check(value, token)?;
    Ok(value)
}
fn check(value: &Binding, token: WorkspaceToken) -> Result<(), Failure> {
    if value.workspace.route().namespace() != token.namespace {
        return Err(Failure::Rejected(
            ControlCode::Invalid,
            "stale Workspace namespace",
        ));
    }
    Ok(())
}

impl Service {
    /// A daemon that ends normally gives every bound Workspace back before
    /// its process goes: the unmount path releases the Store-side mount
    /// intent, so a stopped daemon cannot leave a permanent `MountsActive`.
    /// The registry lock is released before any Workspace is touched, and
    /// the Store's producer handle returns its kept ordinals last.
    pub(crate) fn close_bound(&self) {
        let taken = match self.entries.lock() {
            Ok(mut entries) => std::mem::take(&mut *entries),
            Err(_) => BTreeMap::new(),
        };
        self.changes.bump();
        for (_, entry) in taken {
            let Entry::Bound(binding) = entry else {
                continue;
            };
            let Binding {
                kernel, workspace, ..
            } = *binding;
            self.close_binding(kernel, workspace);
        }
        // Their last producer handle returns its kept ordinals (#768).
        self.store.release_producer();
    }
    /// An export that stopped has its engine mount revoked and, once that
    /// succeeded, its Workspace closed; one whose mount the revoke did not
    /// release keeps its Workspace, as teardown's Revoke stage does, and so
    /// does a Workspace that stage already kept. One still serving a call
    /// keeps both: the kernel is given back when that call ends, and the
    /// mount record stays for the Store's call `store.repair_mount_holders`.
    fn close_binding(&self, kernel: Kernel, workspace: Arc<BoundWorkspace>) {
        match kernel {
            Kernel::Exported(exported) => self.close_export(*exported, workspace),
            Kernel::ExportKept(kept) => {
                if let Some(exported) = kept.exported {
                    self.close_export(*exported, workspace);
                }
            }
            kernel => {
                drop(kernel);
                let _ = workspace.close();
            }
        }
    }
    fn close_export(
        &self,
        exported: super::nfs::custody::Exported,
        workspace: Arc<BoundWorkspace>,
    ) {
        let super::nfs::custody::Exported { server, mount, .. } = exported;
        match server.try_shutdown() {
            Ok(_released) => {
                let revoked = self.job(workspace.route(), |client: &crate::OwnerClient, route| {
                    client.kernel_revoke(route, mount)
                });
                // A mount the revoke did not release keeps its Workspace open.
                if revoked.is_ok() {
                    let _ = workspace.close();
                }
            }
            // Still running or release failed; keep the handle without revoking or closing.
            Err(_err) => drop(server),
        }
    }
    #[cfg(target_os = "linux")]
    pub(crate) fn retain_panicked_kernel(
        &self,
        token: WorkspaceToken,
        mut kept: super::fuse::dispatcher::Kept,
    ) {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        let Ok(binding) = bound_mut(&mut entries, token) else {
            return;
        };
        if let Kernel::Leaving(leaving) = &binding.kernel {
            if kept.ready.is_none() {
                kept.ready = Some(leaving.ready.clone());
            }
            if kept.observer.is_none() {
                kept.observer = Some(leaving.observer.clone());
            }
        }
        binding.kernel = Kernel::Retained(Box::new(kept));
        let activity = if binding.published.is_some() {
            Activity::LocalFailure
        } else {
            Activity::Uncertain
        };
        binding.enter(activity);
        binding.epoch = binding.epoch.saturating_add(1);
    }

    pub(super) fn guard_custody<T>(&self, token: WorkspaceToken, run: impl FnOnce() -> T) -> T {
        let mut custody = CustodyGuard::arm(self, token);
        let outcome = run();
        custody.disarm();
        outcome
    }
    /// Ensures an entry that entered a transient `Activity` (`Committing`,
    /// `Attaching`, `Closing`) or leaving kernel state does not stay busy if
    /// an operation unwinds before settling it.
    pub(super) fn recover_custody(&self, token: WorkspaceToken) {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        let Ok(binding) = bound_mut(&mut entries, token) else {
            return;
        };
        #[cfg(target_os = "linux")]
        if matches!(binding.kernel, Kernel::Leaving(_)) {
            let Kernel::Leaving(leaving) =
                std::mem::replace(&mut binding.kernel, Kernel::Attaching)
            else {
                unreachable!();
            };
            let stage = if matches!(leaving.phase, MountPhase::Draining) {
                TeardownStage::Close
            } else {
                TeardownStage::Detach
            };
            binding.kernel = Kernel::Retained(Box::new(super::fuse::dispatcher::Kept {
                ready: Some(leaving.ready),
                stage,
                detail: "teardown panicked".into(),
                observer: Some(leaving.observer),
                evidence: super::fuse::dispatcher::Evidence::Other(Box::new("teardown panicked")),
                forced: None,
            }));
        }
        if matches!(binding.kernel, Kernel::ExportLeaving(_)) {
            let Kernel::ExportLeaving(leaving) =
                std::mem::replace(&mut binding.kernel, Kernel::Attaching)
            else {
                unreachable!();
            };
            let stage = if matches!(leaving.phase, MountPhase::Draining) {
                TeardownStage::Revoke
            } else {
                TeardownStage::Detach
            };
            binding.kernel = Kernel::ExportKept(Box::new(super::nfs::custody::ExportKept {
                ready: Some(leaving.ready),
                stage,
                detached: matches!(leaving.phase, MountPhase::Draining),
                detail: "export teardown panicked".into(),
                work: Some(leaving.work),
                exported: None,
                evidence: Box::new("export teardown panicked"),
                forced: None,
            }));
        }
        if matches!(
            binding.activity,
            Activity::Committing | Activity::Attaching | Activity::Closing
        ) {
            // Forced admission requires `(LocalFailure, Some(published))` or
            // `(Uncertain, _)`: never set `LocalFailure` without publication.
            let activity = if binding.published.is_some() {
                Activity::LocalFailure
            } else {
                Activity::Uncertain
            };
            binding.enter(activity);
            binding.epoch = binding.epoch.saturating_add(1);
        }
    }
}

/// Restores retained/uncertain custody when an admitted operation unwinds
/// before settling its registry entry.
pub(super) struct CustodyGuard<'a> {
    service: &'a Service,
    token: WorkspaceToken,
    armed: bool,
}

impl<'a> CustodyGuard<'a> {
    pub(super) fn arm(service: &'a Service, token: WorkspaceToken) -> Self {
        Self {
            service,
            token,
            armed: true,
        }
    }

    pub(super) fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for CustodyGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.service.recover_custody(self.token);
        }
    }
}

pub(super) fn idle(value: &Binding) -> Result<(), Failure> {
    match value.activity {
        Activity::Idle => Ok(()),
        Activity::Uncertain | Activity::LocalFailure => Err(Failure::Custody(Box::new(
            layerfs_protocol::daemon::ControlRefusal {
                code: ControlCode::Unknown,
                phase: "admission".into(),
                moved: None,
                published: value.published.clone(),
                detail: "original Commit custody retained".into(),
            },
        ))),
        _ => Err(Failure::Rejected(
            ControlCode::Busy,
            "Workspace control operation active",
        )),
    }
}

/// Retained kernel custody answers before ordinary activity admission: the
/// kernel half keeps exactly what its last operation left.
pub(super) fn retained_kernel(kernel: &Kernel, token: WorkspaceToken) -> Result<(), Failure> {
    match kernel {
        Kernel::ExportKept(kept) => Err(Failure::Retained(Box::new(kept.custody(token)))),
        #[cfg(target_os = "linux")]
        Kernel::Retained(kept) => Err(Failure::Retained(Box::new(kept.custody(token)))),
        _ => Ok(()),
    }
}
/// Combined retained-custody and live-route check under the registry lock.
pub(super) fn check_binding_kernel(kernel: &Kernel, token: WorkspaceToken) -> Result<(), Failure> {
    retained_kernel(kernel, token)?;
    check_live_kernel(kernel)
}
/// Whether the kernel route of `kernel` holds a request a Commit cannot
/// capture behind: one it retained (a failed or a panicked one) or, for an
/// export, a ticket whose reply attempt is still owed. A FUSE mount that
/// merely ended, with every request it received answered and released, does
/// not refuse: nothing of it is held.
fn check_live_kernel(kernel: &Kernel) -> Result<(), Failure> {
    #[cfg(target_os = "linux")]
    const FUSE_RETAINED: &str = "retains a failed or panicked request";
    let failed = |route: &str, failure: &str| {
        Failure::kernel(
            ControlCode::Failed,
            "commit:kernel",
            format!("{route} {failure}"),
        )
    };
    match kernel {
        Kernel::Exported(exported) if exported.server.commit_refused() => Err(failed(
            "NFS export",
            "panicked a call or retains a request that owes its reply",
        )),
        #[cfg(target_os = "linux")]
        Kernel::Ready(attached) => match attached.session.facts().work {
            Err(_) => Err(failed("mounted FUSE session", FUSE_RETAINED)),
            Ok(work) if work.retained > 0 => Err(failed("mounted FUSE session", FUSE_RETAINED)),
            Ok(_) => Ok(()),
        },
        _ => Ok(()),
    }
}

/// The admission a kernel Attach needs: no retained custody, no admitted
/// operation and no kernel connection. A second Attach is refused here,
/// with no side effect.
pub(super) fn attachable(token: WorkspaceToken, value: &Binding) -> Result<(), Failure> {
    retained_kernel(&value.kernel, token)?;
    idle(value)?;
    if !matches!(value.kernel, Kernel::Unattached) {
        return Err(Failure::kernel(
            ControlCode::Invalid,
            "attach:admission",
            "Workspace already owns a kernel connection",
        ));
    }
    Ok(())
}

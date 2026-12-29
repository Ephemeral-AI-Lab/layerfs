//! Short control admission over bounded daemon-owned Workspace routes.
use super::{
    kernel::{Kernel, KernelServing},
    Failure, Success,
};
use layerfs_history::{BranchSnapshot, CommitOutcome, WorkspaceId};
use layerfs_protocol::daemon::{
    Activity, CommitKnowledge, ControlCode, MountPhase, TeardownStage, WorkspaceToken,
};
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
type ReleasedExport = Option<(WorkspaceToken, layerfs_nfs::Released)>;
type Finish = Box<dyn FnOnce(&Service) -> Result<Success, Failure> + Send>;

/// Until detach, only a running Commit can inherit the close. Once
/// scheduled, exactly one owner (that Commit or a worker) takes it.
#[derive(Default)]
enum Cleanup {
    #[default]
    Ready,
    Committing,
    Pending(Finish),
}

/// A revoked binding retains its existing capacity slot until final close.
/// Only the admitted Commit can inherit teardown, never a later caller.
#[derive(Default)]
pub(crate) struct Retirement {
    cleanup: Cleanup,
    /// Public revocation always has a nonzero ticket, even after detach
    /// consumes the staged knowledge. Internal closes can finish inline.
    pub(crate) ticket: u64,
    pub(crate) staged: Option<CommitKnowledge>,
    pub(crate) detached: Option<Box<layerfs_protocol::daemon::Reply>>,
    pub(crate) failure: Option<String>,
}

/// The kernel identifies an Attach. Only Commit has subphases. Failure
/// provenance affects diagnostics, never admission: even a conflict with
/// no publication can fail locally while invalidating the mounted view.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Work {
    Idle,
    Commit(&'static str),
    Mount,
    Broken { local: bool },
}

pub(crate) struct Binding {
    pub retirement: Option<Retirement>,
    pub kernel: Kernel,
    pub workspace: Arc<BoundWorkspace>,
    pub snapshot: BranchSnapshot,
    pub(super) work: Work,
    pub since_ms: i64,
    pub epoch: u64,
    pub published: Option<CommitOutcome>,
    /// The last admitted Attach asked for the kernel writeback cache: its
    /// Commit and status drain first.
    pub writeback: bool,
    /// A kernel connection or export ever served this binding: until then
    /// its overlay holds only what its bind wrote.
    pub attached: bool,
    /// The explicit mount point its attach holds, released when its kernel
    /// is known detached (Unattached) or the binding goes.
    pub target: Option<super::kernel::Reserved>,
}
/// The phase of a refusal for a broken Workspace (`Binding::broken`).
pub(crate) const BROKEN: &str = "workspace:broken";
/// The refusal of an ordinary operation on a broken Workspace: its detail is
/// the cause alone, which the caller's answer quotes.
pub(super) fn broken(cause: String) -> Failure {
    Failure::Kernel(Box::new(super::receipts::KernelFailure {
        code: ControlCode::Failed,
        phase: BROKEN,
        detail: cause,
        evidence: None,
    }))
}
impl Binding {
    /// Checked with the registry lock held through the movement of the
    /// kernel owner and revoke(), which consumes the staged ticket.
    pub(crate) fn check_detach(&self, ticket: u64) -> Result<CommitKnowledge, Failure> {
        let staged = self
            .retirement
            .as_ref()
            .filter(|r| r.ticket == ticket)
            .and_then(|r| r.staged.as_ref())
            .ok_or(Failure::Rejected(
                ControlCode::Invalid,
                "stale detach ticket",
            ))?;
        // The original Commit can report publication while custody is
        // retained or between exchanges. Only this generation's own
        // outcome can resolve Unknown, never a later Branch head.
        Ok(match (staged, &self.published) {
            (CommitKnowledge::Unknown, Some(done)) => {
                CommitKnowledge::Published(Box::new(done.clone()))
            }
            _ => staged.clone(),
        })
    }

    pub(crate) fn revoke(&mut self) -> &mut Retirement {
        self.workspace.revoke_publication();
        let committing = matches!(self.work, Work::Commit(_));
        self.enter(Work::Mount);
        self.epoch = self.epoch.saturating_add(1);
        let retired = self.retirement.get_or_insert(Retirement {
            cleanup: if committing {
                Cleanup::Committing
            } else {
                Cleanup::Ready
            },
            ..Retirement::default()
        });
        retired.staged = None;
        retired
    }

    pub(super) fn retain_custody(&mut self) {
        self.enter(Work::Broken {
            local: self.published.is_some(),
        });
        self.epoch = self.epoch.saturating_add(1);
    }

    /// Why this Workspace is broken, if it is: a failed kernel request
    /// stopped its FUSE mount, or its overlay failed for good.
    pub(crate) fn broken(&self) -> Option<String> {
        if let Some(retired) = &self.retirement {
            if retired.failure.is_some()
                && retired.detached.is_some()
                && self.workspace.release_pending()
            {
                return Some(layerfs_protocol::daemon::RELEASE_PENDING.into());
            }
            let retryable = match &self.kernel {
                #[cfg(target_os = "linux")]
                Kernel::Retained(kept) => kept.retryable(),
                Kernel::ExportKept(kept) => kept.restartable(),
                _ => false,
            };
            if retryable {
                return Some(layerfs_protocol::daemon::DETACH_RETRYABLE.into());
            }
            if retired.staged.is_some() {
                return Some(layerfs_protocol::daemon::REVOKED_BEFORE_DETACH.into());
            }
            return Some(
                retired
                    .failure
                    .clone()
                    .unwrap_or_else(|| "Workspace revoked".into()),
            );
        }
        self.kernel.stopped_by().or_else(|| self.workspace.broken())
    }
    pub(super) fn enter(&mut self, work: Work) {
        if self.work != work {
            self.since_ms = now_ms();
        }
        self.work = work;
    }

    pub(super) fn activity(&self) -> Activity {
        match self.work {
            Work::Idle => Activity::Idle,
            Work::Commit(_) => Activity::Committing,
            Work::Mount if matches!(self.kernel, Kernel::Attaching) => Activity::Attaching,
            Work::Mount => Activity::Closing,
            Work::Broken { local: true } => Activity::LocalFailure,
            Work::Broken { local: false } => Activity::Uncertain,
        }
    }

    pub(super) fn phase(&self) -> &'static str {
        match self.work {
            Work::Commit(phase) => phase,
            Work::Mount if matches!(self.kernel, Kernel::Attaching) => "attach",
            Work::Mount => "close",
            _ => "",
        }
    }
}
/// This moment in ms since the epoch (0 before it).
pub(super) use layerfs_os::clock::now_ms;
pub(super) enum Entry {
    Binding,
    Bound(Box<Binding>),
}
/// One daemon's kernel control owner. Whole operations run outside its registry mutex.
#[derive(Clone)]
pub struct Service {
    pub(crate) store: Arc<Store>,
    pub(super) owner: OwnerClient,
    pub(super) capacity: usize,
    pub(super) entries: Arc<Mutex<BTreeMap<WorkspaceId, Entry>>>,
    /// Absent for a control-only Service: Attach is then refused before effects.
    pub(super) kernel: Option<Arc<KernelServing>>,
    /// NFS serving (native route); when present, Attach serves NFS.
    pub(super) export: Option<Arc<super::nfs::export::ExportServing>>,
    /// What the last stopped export gave back, for diagnostics.
    pub(super) released: Arc<Mutex<ReleasedExport>>,
    /// Each registry admission and departure, for the opt-in idle ending.
    pub(super) changes: Arc<Changes>,
    /// Set once, under the registry lock, by [`Service::close_if_idle`]:
    /// every later bind is refused before any Store effect.
    pub(super) ending: Arc<AtomicBool>,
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
    /// Refuses an ordinary operation on `token`'s Workspace when it is
    /// broken; any other state of the entry is its operation's to answer.
    pub(super) fn refuse_broken(&self, token: WorkspaceToken) -> Result<(), Failure> {
        let entries = self.entries.lock().map_err(|_| Failure::Poisoned)?;
        match bound(&entries, token).ok().and_then(Binding::broken) {
            Some(cause) => Err(broken(cause)),
            None => Ok(()),
        }
    }
    /// Binds control to the already initialized owner and its configured capacity.
    pub fn new(store: Arc<Store>, owner: &Owner) -> Self {
        Self {
            store,
            owner: owner.client(),
            capacity: owner.configuration().namespaces,
            entries: Arc::default(),
            kernel: None,
            export: None,
            released: Arc::default(),
            changes: Arc::default(),
            ending: Arc::default(),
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
            if value.retirement.is_some() || value.activity() == Activity::Closing {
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
    pub(super) fn admit_commit(
        &self,
        token: WorkspaceToken,
    ) -> Result<Arc<BoundWorkspace>, Failure> {
        let mut entries = self.entries.lock().map_err(|_| Failure::Poisoned)?;
        let value = bound_mut(&mut entries, token)?;
        if let Some(cause) = value.broken() {
            return Err(broken(cause));
        }
        idle(value)?;
        value.enter(Work::Commit("flush"));
        value.epoch = value.epoch.saturating_add(1);
        Ok(value.workspace.clone())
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
    /// intent, so a stopped daemon cannot leave a permanent `MountsActive`,
    /// and the Store's producer handle returns its kept ordinals. One that
    /// waits for a silent Store connection holds no other's
    /// ([`Store::close_workspaces`]).
    pub(crate) fn close_bound(&self) {
        // A live Commit owns its capture even across application shutdown,
        // and an admitted teardown owns the only close. Drop kernel receipts
        // and targets outside the registry mutex.
        let closing = {
            let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
            let mut closing = std::mem::take(&mut *entries);
            closing.retain(|id, entry| {
                let keep = matches!(entry, Entry::Bound(binding)
                if matches!(binding.work, Work::Commit(_))
                    || binding.retirement.as_ref().is_some_and(|r| {
                        matches!(r.cleanup, Cleanup::Committing) || r.detached.is_some()
                    }));
                if keep {
                    entries.insert(*id, std::mem::replace(entry, Entry::Binding));
                }
                !keep
            });
            closing
        };
        let workspaces = closing
            .into_values()
            .filter_map(|entry| match entry {
                Entry::Bound(binding) => Some(binding.workspace),
                Entry::Binding => None,
            })
            .collect();
        self.changes.bump();
        // Their last producer handle returns its kept ordinals (#768).
        self.store.close_workspaces(workspaces);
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
        binding.retain_custody();
    }

    /// After confirmed detach, give the terminal operation to the Commit
    /// if it is still using this generation. Otherwise finish here.
    pub(crate) fn after_detach(
        &self,
        token: WorkspaceToken,
        inline: bool,
        pending: Success,
        finish: impl FnOnce(&Service) -> Result<Success, Failure> + Send + 'static,
    ) -> Result<Success, Failure> {
        let mut entries = self.entries.lock().map_err(|_| Failure::Poisoned)?;
        let binding = bound_mut(&mut entries, token)?;
        let Some(retired) = binding.retirement.as_mut() else {
            drop(entries);
            return finish(self);
        };
        let inherited = matches!(retired.cleanup, Cleanup::Committing);
        // The FUSE session already released the directory. Retain a path
        // reservation while a Commit might still perform path-based I/O.
        // NFS releases it itself after its export has shut down.
        #[cfg(target_os = "linux")]
        if !inherited && matches!(binding.kernel, Kernel::Leaving(_)) {
            binding.target = None;
        }
        retired
            .detached
            .get_or_insert_with(|| Box::new(pending.reply.clone()));
        if inline && !inherited && !binding.workspace.cleanup_may_block() {
            drop(entries);
            return finish(self)
                .inspect_err(|err| self.retirement_failed(token, err.wire().detail));
        }
        retired.cleanup = Cleanup::Pending(Box::new(finish));
        drop(entries);
        if !inherited {
            // A running maintenance step can own the overlay mutex. At most
            // one closer per charged namespace, never a waiter for Commit.
            let service = self.clone();
            if std::thread::Builder::new()
                .name("layerfs-retire".into())
                .spawn(move || service.finish_retirement(token))
                .is_err()
            {
                // Thread exhaustion must not lose the owner or its cleanup.
                self.finish_retirement(token);
            }
        }
        Ok(pending)
    }

    /// Only a new explicit request may resume the refused intent release.
    /// Keep the original receipt and never repeat detach or reader close.
    pub(crate) fn resume_release(&self, token: WorkspaceToken) -> Result<Success, Failure> {
        let mut entries = self.entries.lock().map_err(|_| Failure::Poisoned)?;
        let binding = bound_mut(&mut entries, token)?;
        let pending = binding
            .retirement
            .as_mut()
            .filter(|r| r.failure.is_some() && binding.workspace.release_pending())
            .and_then(|r| {
                let reply = r.detached.as_deref()?.clone();
                r.failure = None;
                Some(reply)
            })
            .ok_or(Failure::Rejected(
                ControlCode::Busy,
                "no refused Store release",
            ))?;
        let workspace = binding.workspace.clone();
        drop(entries);
        self.after_detach(
            token,
            false,
            Success::reply(pending.clone()),
            move |service| {
                workspace.close().map_err(|error| match error {
                    crate::store::CloseError::Intent(error) => Failure::History(error),
                    _ => Failure::Rejected(ControlCode::Failed, "release ownership changed"),
                })?;
                service.depart(token, Success::reply(pending), true)
            },
        )
    }

    fn finish_retirement(&self, token: WorkspaceToken) {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        let Ok(binding) = bound_mut(&mut entries, token) else {
            return;
        };
        let Some(retired) = &mut binding.retirement else {
            // Only an unsettled Commit can arrive before revocation.
            binding.retain_custody();
            return;
        };
        let Cleanup::Pending(finish) = std::mem::take(&mut retired.cleanup) else {
            // Commit ended first. Detach now owns the close.
            return;
        };
        #[cfg(target_os = "linux")]
        if matches!(binding.kernel, Kernel::Leaving(_)) {
            binding.target = None;
        }
        drop(entries);
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.guard_custody(token, || finish(self))
        }));
        let detail = match result {
            Ok(Ok(_)) => return,
            Ok(Err(error)) => error.wire().detail,
            Err(_) => "deferred cleanup panicked".into(),
        };
        self.retirement_failed(token, detail);
    }

    fn retirement_failed(&self, token: WorkspaceToken, detail: String) {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        if let Ok(binding) = bound_mut(&mut entries, token) {
            if let Some(retired) = &mut binding.retirement {
                if !binding.workspace.release_pending() {
                    retired.detached = None;
                }
                retired.failure = Some(detail);
            }
        }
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
                detail: "export teardown panicked".into(),
                work: Some(leaving.work),
                exported: None,
                evidence: Box::new("export teardown panicked"),
                forced: None,
                helper_ended: false,
            }));
        }
        if matches!(binding.work, Work::Commit(_) | Work::Mount) {
            binding.retain_custody();
        }
    }
}

/// An unsettled Commit may hand back only its own activity. After
/// revocation it must leave the terminal operation's custody untouched.
pub(super) struct CommitGuard<'a> {
    pub service: &'a Service,
    pub token: WorkspaceToken,
    pub armed: bool,
}

impl Drop for CommitGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.service.finish_retirement(self.token);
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
    match value.work {
        Work::Idle => Ok(()),
        Work::Broken { .. } => Err(Failure::Custody(Box::new(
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

/// The admission a kernel Attach needs: no retained custody, no admitted
/// operation and no kernel connection. A second Attach is refused here,
/// with no side effect.
pub(super) fn attachable(token: WorkspaceToken, value: &Binding) -> Result<(), Failure> {
    #[cfg(target_os = "linux")]
    if let Kernel::Retained(kept) = &value.kernel {
        return Err(Failure::Retained(Box::new(kept.custody(token))));
    }
    #[cfg(not(target_os = "linux"))]
    let _ = token;
    if let Some(cause) = value.broken() {
        return Err(broken(cause));
    }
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

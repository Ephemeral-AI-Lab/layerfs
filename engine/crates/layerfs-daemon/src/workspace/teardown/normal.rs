//! Normal terminal unmount: reversible probe, complete drain, then Close.
use super::super::{
    kernel::Kernel,
    registry::{bound_mut, idle, Binding, CustodyGuard},
    Failure, KernelEvidence, Service, Success,
};
use crate::store::BoundWorkspace;
use layerfs_protocol::daemon::{
    Activity, CommitKnowledge, ForcedFacts, Reply, UnmountControl, WorkspaceToken,
};
use std::sync::Arc;

impl Binding {
    /// Copy the original outcome under the admission lock, before Closing
    /// replaces the activity. Never infer a publication from a later head.
    pub(super) fn closing_commit(&self) -> CommitKnowledge {
        match (self.activity, &self.published) {
            (Activity::LocalFailure, Some(done)) => {
                CommitKnowledge::Published(Box::new(done.clone()))
            }
            (Activity::Uncertain | Activity::LocalFailure, _) => CommitKnowledge::Unknown,
            _ => CommitKnowledge::Absent,
        }
    }
}

/// Original kernel connection receipt carried to Close.
type Receipt = Option<Box<KernelEvidence>>;

/// What terminal admission took out of the registry entry.
pub(super) enum Departure {
    /// No kernel mount is owned: logical Close is the whole operation.
    Unattached,
    #[cfg(target_os = "linux")]
    Session(Box<super::super::fuse::dispatcher::Attached>),
    /// NFS route: the export and the client mount of it.
    Export(Box<super::super::nfs::export::Exported>),
}
/// Where a Close failure left the mount from the caller's point of view.
fn close_phase(detached: bool) -> &'static str {
    if detached {
        "force:detached"
    } else {
        "force:close"
    }
}
impl Service {
    /// Refuses uncommitted changes with their paths unless `discard`.
    pub(crate) fn unmount(&self, control: UnmountControl) -> Result<Success, Failure> {
        let token = control.token;
        // A forced detach the kernel refused `EBUSY` is asked again before
        // the retained custody would answer: its holder may be gone (#538).
        #[cfg(target_os = "linux")]
        if let Some(retry) = self.take_retryable(token)? {
            let mut custody = CustodyGuard::arm(self, token);
            let _hold = self.hold_maintenance(token);
            let outcome = self
                .retry_detach(token, retry)
                .and_then(|retried| self.unmount_retried(token, retried));
            custody.disarm();
            return outcome;
        }
        if !control.discard {
            // A broken Workspace has lost its changes: only a discarding or
            // forced unmount ends it.
            self.refuse_broken(token)?;
            // A writeback Commit published and not installed gets its one
            // resolution first, after the drain; a discard drops it with the
            // rest.
            let unflushed = self.drain_for_resolution(token, "unmount:drain")?;
            self.refuse_unflushed(token, unflushed, "unmount:drain")?;
            self.resolve_published(token)?;
            // A writeback mount's dirty pages are changes too; discard and
            // forced teardown drop them instead.
            self.drain(token, "unmount:drain")?;
            // NFS route: so are the writes the host's client still holds.
            if let Some(report) = self.flush_for_unmount(token)? {
                return Ok(Success::reply(Reply::Dirty(Box::new(report))));
            }
        }
        // The reclamation a Commit left queued goes with the Workspace's file:
        // neither the reclaim thread nor this unmount's jobs, nor the kernel's
        // FORGETs and reply attempts meanwhile, run it (#679). Without a hold
        // (no live owner for the route) the unmount runs as it would otherwise.
        // Dropping the hold hands a Workspace that stays (a refusal or a
        // failure before Close) back to the reclaim thread, so a failed
        // Commit's fold and parked captures do not wait for some later job.
        // A closed Workspace is already retired; nothing runs. The hold starts
        // after a writeback mount's drain: the kernel's write-out is ordinary
        // mutation of a live Workspace, which may need that queue's pages on a
        // full device.
        let _hold = self.hold_maintenance(token);
        if !control.discard {
            if let Some(report) = self.dirty(token)? {
                return Ok(Success::reply(Reply::Dirty(Box::new(report))));
            }
            // A writeback mount's refused write-out that no Commit reported:
            // the mount holds its only record.
            self.refuse_unreported(token)?;
        }
        let (workspace, departure, prior, commit) = self.admit_unmount(token, control.discard)?;
        let mut custody = CustodyGuard::arm(self, token);
        enum Guarded<'a> {
            Unattached,
            Export(super::super::nfs::export::ExportGuard<'a>),
            #[cfg(target_os = "linux")]
            Session(super::kernel_detach::SessionGuard<'a>),
        }
        let guarded = match departure {
            Departure::Unattached => Guarded::Unattached,
            Departure::Export(exported) => Guarded::Export(
                super::super::nfs::export::ExportGuard::new(self, token, *exported, None),
            ),
            #[cfg(target_os = "linux")]
            Departure::Session(attached) => Guarded::Session(
                super::kernel_detach::SessionGuard::new(self, token, attached),
            ),
        };
        #[cfg(not(target_os = "linux"))]
        let _ = prior;
        #[cfg(feature = "daemon-fault")]
        crate::workspace::fault::hit(crate::workspace::fault::FaultPoint::TeardownClose);
        let outcome = match guarded {
            Guarded::Unattached => self.close(token, &workspace, None, None, false, commit),
            Guarded::Export(export_guard) => {
                self.unmount_export(token, workspace, export_guard, prior, commit)
            }
            #[cfg(target_os = "linux")]
            Guarded::Session(session_guard) => {
                self.unmount_kernel(token, workspace, session_guard, prior, commit)
            }
        };
        custody.disarm();
        outcome
    }
    fn hold_maintenance(
        &self,
        token: WorkspaceToken,
    ) -> Option<layerfs_store_service::MaintenanceHold> {
        let route = {
            let entries = self.entries.lock().ok()?;
            super::super::registry::bound(&entries, token)
                .ok()?
                .workspace
                .route()
        };
        self.owner.hold_maintenance(route).ok()
    }
    /// One short registry step: no effect unless the entry is idle and its
    /// kernel half is either absent or a serving connection with no request.
    /// On a writeback mount a discard also admits a Commit published and
    /// not installed: the publication stays in the Branch, and only the
    /// local changes go. A default mount keeps refusing it. The activity the
    /// entry had is returned: an unmount the kernel refuses restores it.
    fn admit_unmount(
        &self,
        token: WorkspaceToken,
        discard: bool,
    ) -> Result<(Arc<BoundWorkspace>, Departure, Activity, CommitKnowledge), Failure> {
        let mut entries = self.entries.lock().map_err(|_| Failure::Poisoned)?;
        let value = bound_mut(&mut entries, token)?;
        // Retained custody answers before ordinary activity admission.
        if let Kernel::ExportKept(kept) = &value.kernel {
            return Err(Failure::Retained(Box::new(kept.custody(token))));
        }
        #[cfg(target_os = "linux")]
        if let Kernel::Retained(kept) = &value.kernel {
            return Err(Failure::Retained(Box::new(kept.custody(token))));
        }
        let published = value.activity == Activity::LocalFailure && value.published.is_some();
        // A discard also ends a broken Workspace over the Commit custody it
        // kept: its local changes are lost, and the publication, if any,
        // stays in the Branch.
        let failed = matches!(value.activity, Activity::Uncertain | Activity::LocalFailure);
        let broken = failed && value.broken().is_some();
        if !(discard && (value.writeback && published || broken)) {
            idle(value)?;
        }
        let departure = match value.kernel {
            Kernel::Unattached => Departure::Unattached,
            Kernel::Exported(_) | Kernel::ExportLeaving(_) | Kernel::ExportKept(_) => {
                Departure::Export(Box::new(super::super::nfs::export::take(
                    &mut value.kernel,
                    layerfs_protocol::daemon::MountPhase::Probing,
                )?))
            }
            Kernel::Attaching => {
                return Err(Failure::kernel(
                    layerfs_protocol::daemon::ControlCode::Unknown,
                    "unmount:admission",
                    "original Attach outcome retained",
                ))
            }
            #[cfg(target_os = "linux")]
            _ => Departure::Session(super::kernel_detach::take(
                &mut value.kernel,
                layerfs_protocol::daemon::MountPhase::Probing,
            )?),
        };
        let prior = value.activity;
        let commit = if broken {
            value.closing_commit()
        } else {
            CommitKnowledge::Absent
        };
        value.enter(Activity::Closing);
        value.epoch = value.epoch.saturating_add(1);
        Ok((value.workspace.clone(), departure, prior, commit))
    }
    /// Revokes a kernel mount's references in the Workspace's overlay. A
    /// broken Workspace refuses the job: its references go with its file,
    /// which its Close deletes, so the teardown goes on.
    pub(crate) fn revoke_kernel(
        &self,
        workspace: &BoundWorkspace,
        mount: layerfs_overlay::KernelMount,
    ) -> Result<(), Failure> {
        match self.job(workspace.route(), |client: &crate::OwnerClient, route| {
            client.kernel_revoke(route, mount)
        }) {
            Err(_) if workspace.broken().is_some() => Ok(()),
            revoked => revoked,
        }
    }
    /// Logical Close and routing removal, after every kernel owner is revoked.
    pub(crate) fn close(
        &self,
        token: WorkspaceToken,
        workspace: &BoundWorkspace,
        kernel: Receipt,
        forced: Option<ForcedFacts>,
        detached: bool,
        commit: CommitKnowledge,
    ) -> Result<Success, Failure> {
        let kernel = self.closed(token, workspace, kernel, forced, detached, &commit)?;
        // A retirement failure still carries this exact original receipt.
        let reply = match commit {
            CommitKnowledge::Absent => Reply::Unmounted(token),
            _ => Reply::UnmountedWithCommit(token, commit),
        };
        self.depart(
            token,
            Success {
                reply,
                commit: None,
                observation_failure: None,
                kernel,
            },
            detached,
        )
    }
    /// The one logical Close. Acknowledged, it hands back its completion with
    /// the receipts it was given; otherwise the entry keeps them.
    pub(crate) fn closed(
        &self,
        token: WorkspaceToken,
        workspace: &BoundWorkspace,
        kernel: Receipt,
        forced: Option<ForcedFacts>,
        detached: bool,
        commit: &CommitKnowledge,
    ) -> Result<Receipt, Failure> {
        #[cfg(target_os = "linux")]
        let mut kernel_guard = kernel.map(|drained| {
            super::kernel_detach::DrainedGuard::new(
                self,
                token,
                layerfs_protocol::daemon::TeardownStage::Close,
                drained,
                forced.as_ref(),
                commit,
            )
        });
        let result = workspace.close();
        #[cfg(target_os = "linux")]
        let kernel = kernel_guard
            .as_mut()
            .map(super::kernel_detach::DrainedGuard::disarm);
        #[cfg(target_os = "linux")]
        drop(kernel_guard);
        match result {
            Ok(()) => Ok(kernel),
            Err(error) => {
                let failure = match error {
                    crate::store::CloseError::Owner(cause) => Failure::Owner(cause),
                    crate::store::CloseError::Intent(cause) => Failure::History(cause),
                    crate::store::CloseError::Reader(cause) => {
                        Failure::Workspace(layerfs_vfs::WorkspaceError::Service(Box::new(cause)))
                    }
                };
                Err(self.unclosed(token, failure, kernel, forced, detached, commit))
            }
        }
    }
    /// Routing removal after an acknowledged Close; the reply is already known.
    pub(crate) fn depart(
        &self,
        token: WorkspaceToken,
        success: Success,
        detached: bool,
    ) -> Result<Success, Failure> {
        if self
            .entries
            .lock()
            .map(|mut entries| entries.remove(&token.workspace))
            .is_err()
        {
            // The entry is past the kernel teardown when `detached` says so;
            // the poison itself is still the deciding failure, but its phase
            // must not make the machine restore a record it cannot dial.
            return Err(Failure::After {
                phase: close_phase(detached),
                cause: Box::new(Failure::Poisoned),
                original: Box::new(success),
            });
        }
        self.changes.bump();
        if let Err(cause) = self.owner.retire_namespace(token.namespace) {
            // The entry has departed. Report the owner failure while the
            // caller records a terminal mount and keeps the original receipt.
            return Err(Failure::After {
                phase: close_phase(true),
                cause: Box::new(Failure::Owner(cause)),
                original: Box::new(success),
            });
        }
        Ok(success)
    }
    /// Close was not acknowledged. Without a connection the entry returns to
    /// its prior usable state; after a detach it keeps the exact custody.
    fn unclosed(
        &self,
        token: WorkspaceToken,
        failure: Failure,
        kernel: Receipt,
        forced: Option<ForcedFacts>,
        detached: bool,
        commit: &CommitKnowledge,
    ) -> Failure {
        #[cfg(target_os = "linux")]
        if kernel.is_some() {
            let detail = super::kernel_detach::commit_detail(commit, failure.wire().detail);
            return self.retain(
                token,
                layerfs_protocol::daemon::TeardownStage::Close,
                detail,
                None,
                Box::new((failure, kernel)),
                forced,
            );
        }
        #[cfg(not(target_os = "linux"))]
        let _ = (kernel, forced);
        if let Ok(mut entries) = self.entries.lock() {
            if let Ok(binding) = bound_mut(&mut entries, token) {
                // A failure releasing the mount says nothing about the
                // earlier Commit. A retry must report the original outcome.
                binding.enter(match commit {
                    CommitKnowledge::Published(_) => Activity::LocalFailure,
                    CommitKnowledge::Unknown => Activity::Uncertain,
                    CommitKnowledge::Absent if failure.uncertain() => Activity::Uncertain,
                    CommitKnowledge::Absent
                        if binding.published.is_some() && binding.workspace.has_retained() =>
                    {
                        Activity::LocalFailure
                    }
                    CommitKnowledge::Absent => Activity::Idle,
                });
                binding.epoch = binding.epoch.saturating_add(1);
            }
        }
        // Pre-detach (`Unattached`) a Close failure leaves a Workspace the
        // next call can reach; post-detach it is past the kernel's ownership,
        // and only a detached terminal may be written.
        let mut refusal = failure.wire();
        refusal.phase = close_phase(detached).into();
        Failure::Custody(Box::new(refusal))
    }
    /// FUSE Attach is a Linux capability; elsewhere only NFS serving attaches.
    /// Neither the writeback cache nor `allow_other` (#1207) is served here:
    /// each is refused `Unsupported` with its bind released, so a caller that
    /// asked for one never gets a mount without it.
    #[cfg(not(target_os = "linux"))]
    pub(crate) fn attach(
        &self,
        token: WorkspaceToken,
        name: Option<&str>,
        (writeback, allow_other): (bool, bool),
        target: Option<&str>,
        _timing: &layerfs_telemetry::timer::TimingScope<'_, layerfs_telemetry::timer::Active>,
    ) -> Result<Success, Failure> {
        if writeback {
            return self.refuse_writeback(
                token,
                "the kernel writeback cache requires a FUSE mount, which requires Linux",
            );
        }
        if allow_other {
            return self.refuse_attach(token, "attach:allow-other", Self::ALLOW_OTHER_OFF_ROUTE);
        }
        if let Some(export) = self.export.clone() {
            return self.attach_export(&export, token, (name, target));
        }
        Err(Failure::Rejected(
            layerfs_protocol::daemon::ControlCode::Invalid,
            "kernel serving requires Linux",
        ))
    }
}

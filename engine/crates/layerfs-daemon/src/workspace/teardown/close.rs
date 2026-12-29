//! Logical retirement and receipt delivery after revocation.
use super::super::{
    registry::{bound_mut, Binding},
    Failure, KernelEvidence, Service, Success,
};
use crate::store::BoundWorkspace;
use crate::workspace::registry::Work;
use layerfs_overlay::CleanupState;
use layerfs_protocol::daemon::{
    CommitKnowledge, ControlCode, ForceUnmounted, ForcedCleanup, ForcedFacts, ForcedOutcome,
    MountWork, Reply, WorkspaceToken,
};

impl Binding {
    /// Copy the original outcome under the admission lock, before Closing
    /// replaces the activity. Never infer a publication from a later head.
    pub(super) fn closing_commit(&self) -> CommitKnowledge {
        match (self.work, &self.published) {
            (Work::Commit(_) | Work::Broken { local: true }, Some(done)) => {
                CommitKnowledge::Published(Box::new(done.clone()))
            }
            (Work::Commit(_) | Work::Broken { .. }, _) => CommitKnowledge::Unknown,
            _ => CommitKnowledge::Absent,
        }
    }
}

/// Original kernel connection receipt carried to Close.
type Receipt = Option<Box<KernelEvidence>>;

/// Where a Close failure left the mount from the caller's point of view.
fn close_phase(detached: bool) -> &'static str {
    if detached {
        "force:detached"
    } else {
        "force:close"
    }
}

impl Success {
    /// The detach acknowledgement precedes logical Close and cleanup observation.
    pub(crate) fn detached(token: WorkspaceToken, facts: &ForcedFacts, work: MountWork) -> Self {
        Self::reply(Reply::ForceUnmounted(Box::new(ForceUnmounted {
            token,
            outcome: ForcedOutcome {
                facts: facts.clone(),
                work,
                cleanup: ForcedCleanup::Held,
            },
        })))
    }
}

impl Service {
    /// Both kernel routes supply their final counters after teardown. Keep
    /// the original receipt even when cleanup cannot be observed.
    pub(crate) fn close_forced(
        &self,
        token: WorkspaceToken,
        workspace: &BoundWorkspace,
        kernel: Receipt,
        facts: ForcedFacts,
        work: MountWork,
    ) -> Result<Success, Failure> {
        let forced = Some(facts.clone());
        let kernel = self.closed(token, workspace, kernel, forced, true, &facts.commit)?;
        let (cleanup, observation_failure) = match self
            .owner
            .observe_cleanup(None, token.namespace, token.workspace.to_bytes())
            .map_err(Failure::Owner)
        {
            Ok(CleanupState::Held) => (ForcedCleanup::Held, None),
            Ok(CleanupState::Queued) => (ForcedCleanup::Queued, None),
            Ok(CleanupState::Gone) => (ForcedCleanup::Gone, None),
            Ok(CleanupState::Live) => (
                ForcedCleanup::Unobserved,
                Some(Box::new(Failure::Rejected(
                    ControlCode::Unknown,
                    "closed Workspace remains live",
                ))),
            ),
            Err(error) => (ForcedCleanup::Unobserved, Some(Box::new(error))),
        };
        self.depart(
            token,
            Success {
                reply: Reply::ForceUnmounted(Box::new(ForceUnmounted {
                    token,
                    outcome: ForcedOutcome {
                        facts,
                        work,
                        cleanup,
                    },
                })),
                commit: None,
                observation_failure,
                kernel,
            },
            true,
        )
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
    /// A logical binding has no kernel owner or detach evidence.
    pub(super) fn close_logical(
        &self,
        token: WorkspaceToken,
        workspace: &BoundWorkspace,
        commit: CommitKnowledge,
    ) -> Result<Success, Failure> {
        self.closed(token, workspace, None, None, false, &commit)?;
        let reply = match commit {
            CommitKnowledge::Absent => Reply::Unmounted(token),
            _ => Reply::UnmountedWithCommit(token, commit),
        };
        self.depart(token, Success::reply(reply), false)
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
        #[cfg(feature = "daemon-fault")]
        crate::workspace::fault::hit(crate::workspace::fault::FaultPoint::TeardownClose);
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
        // Keep the generation visible until Store close and checked
        // namespace retirement finish. Remaining file pins are observable
        // through the owner's exact (namespace, incarnation) cleanup slot.
        let retirement = self.owner.retire_namespace(token.namespace);
        let departed =
            self.entries
                .lock()
                .map_err(|_| Failure::Poisoned)
                .and_then(|mut entries| {
                    let binding = bound_mut(&mut entries, token)?;
                    if retirement.is_err()
                        && binding.retirement.as_ref().is_some_and(|r| r.ticket != 0)
                    {
                        return Ok(None);
                    }
                    Ok(entries.remove(&token.workspace))
                });
        let removed = match departed {
            Ok(removed) => removed,
            Err(cause) => {
                return Err(Failure::After {
                    phase: close_phase(detached),
                    cause: Box::new(cause),
                    original: Box::new(success),
                });
            }
        };
        if removed.is_some() {
            drop(removed);
            self.changes.bump();
        }
        if let Err(cause) = retirement {
            return Err(Failure::After {
                phase: close_phase(true),
                cause: Box::new(Failure::Owner(cause)),
                original: Box::new(success),
            });
        }
        Ok(success)
    }
    /// A failed Close never restores admission. Keep its original custody.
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
                if let Some(retired) = &mut binding.retirement {
                    // A refused Attach closes synchronously, without a detach
                    // worker. Save its receipt only for a proven intent refusal.
                    if retired.ticket == 0 {
                        if binding.workspace.release_pending() {
                            retired.detached =
                                Some(Box::new(Reply::UnmountPending(token, commit.clone())));
                        }
                        retired.failure = Some(failure.wire().detail);
                    }
                }
                binding.enter(
                    if matches!(commit, CommitKnowledge::Absent) && !failure.uncertain() {
                        Work::Idle
                    } else {
                        Work::Broken {
                            local: matches!(commit, CommitKnowledge::Published(_)),
                        }
                    },
                );
                binding.epoch = binding.epoch.saturating_add(1);
            }
        }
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
            ControlCode::Invalid,
            "kernel serving requires Linux",
        ))
    }
}

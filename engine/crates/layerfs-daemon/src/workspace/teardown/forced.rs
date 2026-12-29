//! Forced unmount revokes this generation before detach. A held Commit
//! inherits final cleanup, never the mount or permission to publish again.
use super::super::{
    kernel::Kernel,
    receipts::KernelFailure,
    registry::{bound_mut, Binding, CustodyGuard},
    Failure, Service, Success,
};
#[cfg(target_os = "linux")]
use super::{
    super::fuse::dispatcher::{work, Attached},
    kernel_detach::{abort_disposition, still_mounted_refusal},
};
#[cfg(target_os = "linux")]
use crate::store::BoundWorkspace;
#[cfg(target_os = "linux")]
use layerfs_fuse::session::SessionFacts;
#[cfg(target_os = "linux")]
use layerfs_overlay::CleanupState;
use layerfs_protocol::daemon::{
    Activity, CommitKnowledge, ControlCode, ForcedFacts, WorkspaceToken,
};
#[cfg(target_os = "linux")]
use layerfs_protocol::daemon::{
    DetachDisposition, ForceUnmounted, ForcedCleanup, ForcedOutcome, MountPhase, Reply,
};
#[cfg(target_os = "linux")]
use std::sync::Arc;

const ADMISSION: &str = "force:admission";

fn refused(code: ControlCode, phase: &'static str, detail: &'static str) -> Failure {
    Failure::Kernel(Box::new(KernelFailure {
        code,
        phase,
        detail: detail.into(),
        evidence: None,
    }))
}
/// The whole before-effect decision, made under the registry lock and in this
/// order. A refusal changes nothing. Admitted, it returns the Commit knowledge
/// the receipt will carry: copied here, never settled by a later read.
pub(crate) fn guard(
    value: &Binding,
    token: WorkspaceToken,
    _relinquish_unknown: bool,
) -> Result<(CommitKnowledge, Option<ForcedFacts>), Failure> {
    // A previously authorized dispatch can finish while the original
    // detach is failing. Carry its result into this generation's retry.
    let latest = |commit: &CommitKnowledge| match (commit, &value.published) {
        (CommitKnowledge::Unknown, Some(done)) => {
            CommitKnowledge::Published(Box::new(done.clone()))
        }
        _ => commit.clone(),
    };
    if let Kernel::ExportKept(kept) = &value.kernel {
        if kept.forceable() {
            return Ok((CommitKnowledge::Absent, None));
        }
        // A forced attempt stopped at its one client unmount: `take` will
        // consume the export, so the Commit custody and fence its receipt
        // must carry come back here, from the prior facts (#538).
        if kept.restartable() {
            let mut prior = kept
                .forced
                .clone()
                .expect("restartable custody carries its facts");
            prior.commit = latest(&prior.commit);
            return Ok((prior.commit.clone(), Some(prior)));
        }
        return Err(Failure::Retained(Box::new(kept.custody(token))));
    }
    if let Some(retired) = &value.retirement {
        if let Some(commit) = &retired.staged {
            return Ok((latest(commit), None));
        }
        #[cfg(target_os = "linux")]
        if let (Kernel::Ready(_), Some(commit)) = (&value.kernel, &retired.retry) {
            return Ok((latest(commit), None));
        }
    }
    if matches!(value.activity, Activity::Attaching | Activity::Closing) {
        return Err(refused(
            ControlCode::Busy,
            ADMISSION,
            "Workspace control operation active",
        ));
    }
    match &value.kernel {
        Kernel::Unattached => Err(refused(
            ControlCode::Invalid,
            ADMISSION,
            "Workspace owns no kernel connection",
        )),
        Kernel::Attaching => Err(refused(
            ControlCode::Unknown,
            ADMISSION,
            "original Attach outcome retained",
        )),
        #[cfg(target_os = "linux")]
        Kernel::Leaving(_) => Err(refused(
            ControlCode::Busy,
            ADMISSION,
            "terminal unmount already admitted",
        )),
        #[cfg(target_os = "linux")]
        Kernel::Ready(_) => Ok((value.closing_commit(), None)),
        Kernel::Exported(_) => Ok((value.closing_commit(), None)),
        Kernel::ExportLeaving(_) | Kernel::ExportKept(_) => Err(refused(
            ControlCode::Busy,
            ADMISSION,
            "terminal unmount already admitted",
        )),
    }
}
impl Service {
    /// A refused Attach has no discovery record to own pending cleanup.
    /// Claim only an idle logical binding and wait for Close before replying.
    pub(crate) fn release_unattached(&self, token: WorkspaceToken) -> Result<Success, Failure> {
        let mut entries = self.entries.lock().map_err(|_| Failure::Poisoned)?;
        let value = bound_mut(&mut entries, token)?;
        if !matches!(value.kernel, Kernel::Unattached)
            || value.activity != Activity::Idle
            || value.retirement.is_some()
        {
            return Err(refused(ControlCode::Busy, ADMISSION, "binding in use"));
        }
        let workspace = value.workspace.clone();
        let commit = value.closing_commit();
        value.revoke();
        drop(entries);
        let mut custody = CustodyGuard::arm(self, token);
        let result = self.close(token, &workspace, None, None, false, commit);
        custody.disarm();
        result
    }

    /// First exchange of destructive unmount. Revoke publication before
    /// attempting detach, leaving command settlement until after detach.
    /// Lost replies can be reconciled with the same generation only.
    pub(crate) fn revoke_for_unmount(&self, token: WorkspaceToken) -> Result<Success, Failure> {
        let mut entries = self.entries.lock().map_err(|_| Failure::Poisoned)?;
        let value = bound_mut(&mut entries, token)?;
        // A delayed phase two from an earlier connection must never claim
        // the new attempt. Rotate only an unused ticket or a proven refusal.
        let previous = value.retirement.as_ref().map_or(0, |r| r.ticket);
        let ticket = previous
            .checked_add(1)
            .ok_or_else(|| refused(ControlCode::Failed, ADMISSION, "detach ticket exhausted"))?;
        let commit = match &value.retirement {
            Some(retired) if retired.staged.is_some() => retired.staged.clone().expect("staged"),
            #[cfg(target_os = "linux")]
            Some(retired)
                if retired.retry.is_some() && matches!(value.kernel, Kernel::Ready(_)) =>
            {
                retired.retry.clone().expect("retryable")
            }
            Some(_) => match &value.kernel {
                Kernel::ExportKept(kept) if kept.restartable() => {
                    kept.forced.as_ref().expect("restartable").commit.clone()
                }
                _ => {
                    return Err(refused(
                        ControlCode::Busy,
                        ADMISSION,
                        "detach already admitted",
                    ))
                }
            },
            None if matches!(value.kernel, Kernel::Unattached) => {
                if matches!(value.activity, Activity::Attaching | Activity::Closing) {
                    return Err(refused(
                        ControlCode::Busy,
                        ADMISSION,
                        "Workspace control operation active",
                    ));
                }
                value.closing_commit()
            }
            None => guard(value, token, true)?.0,
        };
        value.revoke();
        let retired = value.retirement.as_mut().expect("revoked");
        #[cfg(target_os = "linux")]
        {
            retired.retry = None;
        }
        retired.ticket = ticket;
        retired.staged = Some(commit);
        retired.deferred = true;
        Ok(Success::reply(layerfs_protocol::daemon::Reply::Revoked(
            token, ticket,
        )))
    }

    /// Close a logical binding without inventing abort or detach facts.
    /// An active kernel connection must instead pass the full force guard.
    pub(crate) fn close_unattached(
        &self,
        token: WorkspaceToken,
        ticket: Option<u64>,
    ) -> Result<Option<Success>, Failure> {
        let mut entries = self.entries.lock().map_err(|_| Failure::Poisoned)?;
        let value = bound_mut(&mut entries, token)?;
        value.check_detach(ticket)?;
        // A concurrent call for the same generation can observe the
        // confirmed detach without repeating any kernel or Store effect.
        if let Some(detached) = value
            .retirement
            .as_ref()
            .and_then(|r| r.detached.as_deref())
        {
            return Ok(Some(Success::reply(detached.clone())));
        }
        if !matches!(value.kernel, Kernel::Unattached) {
            return Ok(None);
        }
        let staged = value.retirement.as_ref().and_then(|r| r.staged.clone());
        if staged.is_none() && matches!(value.activity, Activity::Attaching | Activity::Closing) {
            return Err(refused(
                ControlCode::Busy,
                ADMISSION,
                "Workspace control operation active",
            ));
        }
        let workspace = value.workspace.clone();
        let commit = staged.unwrap_or_else(|| value.closing_commit());
        value.revoke();
        drop(entries);
        let mut custody = CustodyGuard::arm(self, token);
        let pending = Success::reply(layerfs_protocol::daemon::Reply::UnmountPending(
            token,
            commit.clone(),
        ));
        let outcome = self.after_detach(token, pending, move |service| {
            service.close(token, &workspace, None, None, false, commit)
        });
        custody.disarm();
        outcome.map(Some)
    }
}
#[cfg(not(target_os = "linux"))]
impl Service {
    /// The same guard as on Linux; no entry here can pass it.
    pub(crate) fn force_unmount(
        &self,
        token: WorkspaceToken,
        relinquish_unknown: bool,
        ticket: Option<u64>,
    ) -> Result<Success, Failure> {
        if self.export.is_some() {
            return self.force_export(token, relinquish_unknown, ticket);
        }
        if let Some(done) = self.close_unattached(token, ticket)? {
            return Ok(done);
        }
        let mut entries = self.entries.lock().map_err(|_| Failure::Poisoned)?;
        let _ = guard(bound_mut(&mut entries, token)?, token, relinquish_unknown)?;
        Err(refused(
            ControlCode::Invalid,
            ADMISSION,
            "kernel serving requires Linux",
        ))
    }
}
/// What forced admission took out of the registry entry.
#[cfg(target_os = "linux")]
struct Admitted {
    workspace: Arc<BoundWorkspace>,
    attached: Box<Attached>,
    commit: CommitKnowledge,
}
#[cfg(target_os = "linux")]
impl Service {
    pub(crate) fn force_unmount(
        &self,
        token: WorkspaceToken,
        relinquish_unknown: bool,
        ticket: Option<u64>,
    ) -> Result<Success, Failure> {
        if self.export.is_some() {
            return self.force_export(token, relinquish_unknown, ticket);
        }
        if let Some(done) = self.close_unattached(token, ticket)? {
            return Ok(done);
        }
        let admitted = self.admit_force(token, relinquish_unknown, ticket)?;
        let mut custody = CustodyGuard::arm(self, token);
        let outcome = self.force_admitted(token, admitted);
        custody.disarm();
        outcome
    }
    /// One short registry step. Admission is the first effect: the entry is
    /// `Stopping` and closing before the lock is released.
    fn admit_force(
        &self,
        token: WorkspaceToken,
        relinquish_unknown: bool,
        ticket: Option<u64>,
    ) -> Result<Admitted, Failure> {
        let mut entries = self.entries.lock().map_err(|_| Failure::Poisoned)?;
        let value = bound_mut(&mut entries, token)?;
        value.check_detach(ticket)?;
        let (commit, _) = guard(value, token, relinquish_unknown)?;
        let attached = super::kernel_detach::take(&mut value.kernel, MountPhase::Stopping)?;
        value.revoke();
        value.retirement.as_mut().expect("revoked").retry = None;
        Ok(Admitted {
            workspace: value.workspace.clone(),
            attached,
            commit,
        })
    }

    fn force_admitted(
        &self,
        token: WorkspaceToken,
        admitted: Admitted,
    ) -> Result<Success, Failure> {
        let Admitted {
            workspace,
            attached,
            commit,
        } = admitted;
        let mount = attached.session.mount();
        let observer = attached.session.observer();
        let Attached { session, ready } = *attached;
        let mut drained = match session.force_unmount() {
            Ok(drained) => drained,
            Err(still_mounted) => {
                let detail = still_mounted.to_string();
                let restored = Box::new(Attached {
                    session: still_mounted.session,
                    ready,
                });
                // Keep both the target reservation and revocation. Only a
                // later force may take this stopped session for a new detach.
                let mut entries = self.entries.lock().map_err(|_| Failure::Poisoned)?;
                let value = bound_mut(&mut entries, token)?;
                value.retirement.as_mut().expect("revoked").retry = Some(commit);
                value.kernel = Kernel::Ready(restored);
                return Err(still_mounted_refusal(detail));
            }
        };
        let facts = ForcedFacts {
            abort: abort_disposition(drained.forced.and_then(|forced| forced.abort)),
            detach: DetachDisposition::Detached,
            commit,
            fenced: drained.forced.map_or(0, |forced| forced.terminal_replies),
        };
        self.leaving(token, MountPhase::Draining);
        if drained.pending.is_some() {
            self.defer_drain(token)?;
        }
        // The mount is released, so its last counters come from the receipt.
        let work = work(&SessionFacts {
            work: Ok(drained.work),
            opcodes: drained.opcodes,
            ..observer.facts()
        });
        let pending = Success::reply(Reply::ForceUnmounted(Box::new(ForceUnmounted {
            token,
            outcome: ForcedOutcome {
                facts: facts.clone(),
                work,
                cleanup: ForcedCleanup::Held,
            },
        })));
        self.after_detach(token, pending, move |service| {
            if let Some(pending) = drained.pending.take() {
                pending.finish();
            }
            service.revoke_kernel(&workspace, mount)?;
            let kernel = service.closed(
                token,
                &workspace,
                Some(drained),
                Some(facts.clone()),
                true,
                &facts.commit,
            )?;
            // One observation of the closed namespace; a failed one claims no
            // state. Its completion is read and dropped here.
            let (cleanup, observation_failure) = match service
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
            service.depart(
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
        })
    }
}

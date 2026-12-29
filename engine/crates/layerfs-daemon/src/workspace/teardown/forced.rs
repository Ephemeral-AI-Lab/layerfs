//! Destructive terminal unmount: revoke this generation before detach.
//! FUSE uses one abort + lazy detach path; NFS uses one forced client unmount.
//! A held Commit inherits final cleanup, never the mount or permission to publish again.
use super::super::{
    kernel::Kernel,
    receipts::KernelFailure,
    registry::{bound_mut, Binding},
    Failure, Service, Success,
};
#[cfg(target_os = "linux")]
use super::{
    super::fuse::dispatcher::{work, Attached},
    kernel_detach::{abort_disposition, still_mounted_refusal},
};
#[cfg(target_os = "linux")]
use crate::store::BoundWorkspace;
use crate::workspace::registry::Work;
#[cfg(target_os = "linux")]
use layerfs_fuse::session::SessionFacts;
use layerfs_protocol::daemon::{CommitKnowledge, ControlCode, WorkspaceToken};
#[cfg(target_os = "linux")]
use layerfs_protocol::daemon::{DetachDisposition, ForcedFacts, MountPhase};
#[cfg(target_os = "linux")]
use std::sync::Arc;

const ADMISSION: &str = "force:admission";
/// Phase of a detach that did not establish the mount gone: a FUSE mount
/// still in `/proc/self/mountinfo`, or an NFS client unmount that did not
/// detach. The mount stays with the entry, revoked.
pub(crate) const STILL_MOUNTED: &str = "unmount:still_mounted";

fn refused(code: ControlCode, phase: &'static str, detail: &'static str) -> Failure {
    Failure::Kernel(Box::new(KernelFailure {
        code,
        phase,
        detail: detail.into(),
        evidence: None,
    }))
}

/// Decide fresh admission under the registry lock, before revocation.
/// An unknown Attach outcome takes precedence even over an active mount.
fn fresh_commit(value: &Binding) -> Result<CommitKnowledge, Failure> {
    match &value.kernel {
        // Its mount helper was killed at its deadline: no unmount helper runs.
        Kernel::Exported(exported) if !exported.settled => Err(refused(
            ControlCode::Unknown,
            ADMISSION,
            "original Attach outcome retained",
        )),
        _ if matches!(value.work, Work::Mount) => Err(refused(
            ControlCode::Busy,
            ADMISSION,
            "Workspace control operation active",
        )),
        Kernel::Attaching => Err(refused(
            ControlCode::Unknown,
            ADMISSION,
            "original Attach outcome retained",
        )),
        #[cfg(target_os = "linux")]
        Kernel::Ready(_) => Ok(value.closing_commit()),
        // Logical release needs no abort. NFS aborts by forced client unmount.
        Kernel::Unattached | Kernel::Exported(_) => Ok(value.closing_commit()),
        #[cfg(target_os = "linux")]
        Kernel::Leaving(_) => Err(refused(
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
        let workspace = self.claim_unattached(token, false)?;
        self.finish_unattached(token, workspace)
    }

    pub(crate) fn claim_unattached(
        &self,
        token: WorkspaceToken,
        refused_attach: bool,
    ) -> Result<std::sync::Arc<crate::store::BoundWorkspace>, Failure> {
        let mut entries = self.entries.lock().map_err(|_| Failure::Poisoned)?;
        let value = bound_mut(&mut entries, token)?;
        if refused_attach {
            super::super::registry::attachable(token, value)?;
            if value.attached {
                return Err(refused(
                    ControlCode::Busy,
                    ADMISSION,
                    "previously served binding",
                ));
            }
        }
        if !matches!(value.kernel, Kernel::Unattached)
            || value.work != Work::Idle
            || value.retirement.is_some()
        {
            return Err(refused(ControlCode::Busy, ADMISSION, "binding in use"));
        }
        let workspace = value.workspace.clone();
        value.revoke();
        Ok(workspace)
    }

    pub(crate) fn finish_unattached(
        &self,
        token: WorkspaceToken,
        workspace: std::sync::Arc<crate::store::BoundWorkspace>,
    ) -> Result<Success, Failure> {
        self.guard_custody(token, || {
            self.close_logical(token, &workspace, CommitKnowledge::Absent)
        })
    }

    /// First exchange of destructive unmount. Revoke publication before
    /// attempting detach, leaving command settlement until after detach.
    /// Lost replies can be reconciled with the same generation only.
    pub(crate) fn revoke_for_unmount(&self, token: WorkspaceToken) -> Result<Success, Failure> {
        let ticket = self.stage_unmount(token)?;
        Ok(Success::reply(layerfs_protocol::daemon::Reply::Revoked(
            token, ticket,
        )))
    }

    pub(crate) fn stage_unmount(&self, token: WorkspaceToken) -> Result<u64, Failure> {
        let mut entries = self.entries.lock().map_err(|_| Failure::Poisoned)?;
        let value = bound_mut(&mut entries, token)?;
        // A delayed phase two from an earlier connection must never claim
        // the new attempt. Rotate only an unused ticket or a proven refusal.
        let previous = value.retirement.as_ref().map_or(0, |r| r.ticket);
        let ticket = previous
            .checked_add(1)
            .ok_or_else(|| refused(ControlCode::Failed, ADMISSION, "detach ticket exhausted"))?;
        // A previously authorized dispatch can finish while the original
        // detach is failing. Carry its result into this generation's retry.
        let latest = |commit: &CommitKnowledge| match (commit, &value.published) {
            (CommitKnowledge::Unknown, Some(done)) => {
                CommitKnowledge::Published(Box::new(done.clone()))
            }
            _ => commit.clone(),
        };
        let commit = match &value.retirement {
            Some(retired) if retired.staged.is_some() => {
                latest(retired.staged.as_ref().expect("staged"))
            }
            Some(retired) if retired.retry.is_some() && value.kernel.mounted() => {
                latest(retired.retry.as_ref().expect("retryable"))
            }
            Some(retired) => match &value.kernel {
                // An interrupted logical release never owned a kernel mount.
                Kernel::Unattached
                    if retired.ticket == 0 && matches!(value.work, Work::Broken { .. }) =>
                {
                    value.closing_commit()
                }
                // A client unmount whose outcome is unknown is never resent.
                Kernel::Exported(_) if matches!(value.work, Work::Broken { .. }) => {
                    return Err(refused(
                        ControlCode::Unknown,
                        ADMISSION,
                        "forced client unmount outcome unknown",
                    ))
                }
                _ => {
                    return Err(refused(
                        ControlCode::Busy,
                        ADMISSION,
                        "detach already admitted",
                    ))
                }
            },
            None => fresh_commit(value)?,
        };
        let retired = value.revoke();
        retired.retry = None;
        retired.ticket = ticket;
        retired.staged = Some(commit);
        Ok(ticket)
    }

    /// Check the generation and ticket before taking any owner. No kernel
    /// or Close work runs under the registry lock.
    pub(crate) fn detach_revoked(
        &self,
        token: WorkspaceToken,
        inline: bool,
        ticket: u64,
    ) -> Result<Success, Failure> {
        let mut entries = self.entries.lock().map_err(|_| Failure::Poisoned)?;
        let value = bound_mut(&mut entries, token)?;
        let commit = value.check_detach(ticket)?;
        if matches!(value.kernel, Kernel::Unattached) {
            let workspace = value.workspace.clone();
            value.revoke();
            drop(entries);
            return self.guard_custody(token, || {
                let pending = Success::reply(layerfs_protocol::daemon::Reply::UnmountPending(
                    token,
                    commit.clone(),
                ));
                self.after_detach(token, inline, pending, move |service| {
                    service.close_logical(token, &workspace, commit)
                })
            });
        }
        if self.export.is_some() {
            drop(entries);
            // The export owner rechecks the ticket when taking custody.
            return self.force_export(token, inline, ticket);
        }
        #[cfg(target_os = "linux")]
        {
            let attached = super::kernel_detach::take(&mut value.kernel)?;
            let retired = value.revoke();
            retired.retry = None;
            let workspace = value.workspace.clone();
            drop(entries);
            self.guard_custody(token, || {
                self.force_admitted(token, inline, workspace, attached, commit)
            })
        }
        #[cfg(not(target_os = "linux"))]
        Err(refused(
            ControlCode::Invalid,
            ADMISSION,
            "kernel serving requires Linux",
        ))
    }
}

#[cfg(target_os = "linux")]
impl Service {
    fn force_admitted(
        &self,
        token: WorkspaceToken,
        inline: bool,
        workspace: Arc<BoundWorkspace>,
        attached: Box<Attached>,
        commit: CommitKnowledge,
    ) -> Result<Success, Failure> {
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
                // later unmount may take this stopped session for a new detach.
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
        let pending_drain = drained.pending.is_some();
        // The mount is released, so its last counters come from the receipt.
        let work = work(&SessionFacts {
            work: Ok(drained.work),
            opcodes: drained.opcodes,
            ..observer.facts()
        });
        let pending = Success::detached(token, &facts, work);
        self.after_detach(token, inline && !pending_drain, pending, move |service| {
            if let Some(pending) = drained.pending.take() {
                pending.finish();
            }
            service.revoke_kernel(&workspace, mount)?;
            service.close_forced(token, &workspace, Some(drained), facts, work)
        })
    }
}

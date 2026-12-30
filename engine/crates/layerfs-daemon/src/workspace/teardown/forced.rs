//! Destructive terminal unmount: revoke this generation before detach.
//! FUSE uses one abort + lazy detach path; NFS uses one forced client unmount.
//! A held Commit inherits final cleanup, never the mount or permission to publish again.
use super::super::{
    kernel::Kernel,
    registry::{bound_mut, Binding},
    Failure, Service, Success,
};
#[cfg(target_os = "linux")]
use super::{
    super::fuse::dispatcher::work,
    kernel_detach::{abort_disposition, still_mounted_refusal},
};
#[cfg(target_os = "linux")]
use crate::store::BoundWorkspace;
use crate::workspace::registry::Work;
#[cfg(target_os = "linux")]
use layerfs_fuse::session::{KernelSession, SessionFacts};
use layerfs_protocol::daemon::{CommitKnowledge, ControlCode, WorkspaceToken};
#[cfg(target_os = "linux")]
use layerfs_protocol::daemon::{DetachDisposition, ForcedFacts};
#[cfg(target_os = "linux")]
use std::sync::Arc;

const ADMISSION: &str = "force:admission";
/// Phase of a detach that did not establish the mount gone: a FUSE mount
/// still in `/proc/self/mountinfo`, or an NFS client unmount that did not
/// detach. The mount stays with the entry, revoked.
pub(crate) const STILL_MOUNTED: &str = "unmount:still_mounted";

/// Decide fresh admission under the registry lock, before revocation.
fn fresh_commit(value: &Binding) -> Result<CommitKnowledge, Failure> {
    if matches!(value.work, Work::Mount) {
        return Err(Failure::kernel(
            ControlCode::Busy,
            ADMISSION,
            "Workspace control operation active",
        ));
    }
    if value.attaching() {
        return Err(Failure::kernel(
            ControlCode::Unknown,
            ADMISSION,
            "original Attach outcome retained",
        ));
    }
    Ok(value.closing_commit())
}

#[cfg(windows)]
fn windows_dirty_refusal() -> Failure {
    Failure::kernel(
        ControlCode::Busy,
        "windows:dirty",
        "uncommitted changes remain in this Windows Workspace",
    )
}

impl Service {
    /// A refused Attach has no discovery record to own pending cleanup.
    /// Claim only an idle logical binding and wait for Close before replying.
    pub(crate) fn release_unattached(&self, token: WorkspaceToken) -> Result<Success, Failure> {
        let workspace = self.claim_unattached(
            token,
            false,
            #[cfg(windows)]
            None,
        )?;
        self.finish_unattached(token, workspace)
    }

    pub(crate) fn claim_unattached(
        &self,
        token: WorkspaceToken,
        refused_attach: bool,
        #[cfg(windows)] unc: Option<u64>,
    ) -> Result<std::sync::Arc<crate::store::BoundWorkspace>, Failure> {
        let mut entries = self.entries.lock().map_err(|_| Failure::Poisoned)?;
        let value = bound_mut(&mut entries, token)?;
        #[cfg(windows)]
        if unc.is_some_and(|id| !value.windows.owns_unc(id)) {
            return Err(Failure::Rejected(
                ControlCode::Invalid,
                "Windows UNC export not current",
            ));
        }
        if refused_attach {
            super::super::registry::attachable(token, value)?;
            #[cfg(windows)]
            if value.windows.served {
                return Err(Failure::kernel(
                    ControlCode::Busy,
                    ADMISSION,
                    "previously served binding",
                ));
            }
            if value.attach_started {
                return Err(Failure::kernel(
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
            // A live UNC export can explain the refusal, never grant release.
            // Recheck its owner after the unlocked scan in case it closed
            // or a Commit started. Even a clean observation stays Busy.
            #[cfg(windows)]
            if let Some(mount) = value.windows_unc_writer() {
                let epoch = value.epoch;
                let workspace = value.workspace.clone();
                drop(entries);
                let dirty = self.windows_dirty(&workspace);
                let entries = self.entries.lock().map_err(|_| Failure::Poisoned)?;
                let current = super::super::registry::bound(&entries, token)?;
                if epoch != u64::MAX
                    && current.epoch == epoch
                    && std::sync::Arc::ptr_eq(&workspace, &current.workspace)
                    && current.windows_unc_writer() == Some(mount)
                    && dirty?
                {
                    return Err(windows_dirty_refusal());
                }
            }
            return Err(Failure::kernel(
                ControlCode::Busy,
                ADMISSION,
                "binding in use",
            ));
        }
        #[cfg(windows)]
        if unc.is_some() && unc != value.windows.closed_unc {
            return Err(Failure::kernel(
                ControlCode::Busy,
                ADMISSION,
                "export not closed",
            ));
        }
        // Only the exact, positively closed UNC generation grants destructive
        // unmount. Generic release and failed Attach retain their old guards.
        #[cfg(windows)]
        let value = if unc.is_none() && !refused_attach && value.windows.served {
            let epoch = value.epoch;
            let workspace = value.workspace.clone();
            drop(entries);
            if self.windows_dirty(&workspace)? {
                return Err(windows_dirty_refusal());
            }
            entries = self.entries.lock().map_err(|_| Failure::Poisoned)?;
            let current = bound_mut(&mut entries, token)?;
            if epoch == u64::MAX
                || current.epoch != epoch
                || !std::sync::Arc::ptr_eq(&workspace, &current.workspace)
                || !matches!(current.kernel, Kernel::Unattached)
                || current.work != Work::Idle
                || current.retirement.is_some()
            {
                return Err(Failure::kernel(
                    ControlCode::Busy,
                    ADMISSION,
                    "binding changed",
                ));
            }
            current
        } else {
            value
        };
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
        let ticket = previous.checked_add(1).ok_or_else(|| {
            Failure::kernel(ControlCode::Failed, ADMISSION, "detach ticket exhausted")
        })?;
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
                    return Err(Failure::kernel(
                        ControlCode::Unknown,
                        ADMISSION,
                        "forced client unmount outcome unknown",
                    ))
                }
                _ => {
                    return Err(Failure::kernel(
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
            let Kernel::Ready(attached) = &mut value.kernel else {
                return Err(Failure::kernel(
                    ControlCode::Busy,
                    ADMISSION,
                    "no FUSE session",
                ));
            };
            let session = attached.session.take().ok_or_else(|| {
                Failure::kernel(
                    ControlCode::Busy,
                    ADMISSION,
                    "terminal unmount already admitted",
                )
            })?;
            value.revoke().retry = None;
            let workspace = value.workspace.clone();
            drop(entries);
            self.guard_custody(token, || {
                self.force_admitted(token, inline, workspace, session, commit)
            })
        }
        #[cfg(not(target_os = "linux"))]
        Err(Failure::kernel(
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
        session: KernelSession,
        commit: CommitKnowledge,
    ) -> Result<Success, Failure> {
        let mount = session.mount();
        let observer = session.observer();
        let mut drained = match session.force_unmount() {
            Ok(drained) => drained,
            Err(still_mounted) => {
                let detail = still_mounted.to_string();
                // Keep both the target reservation and revocation. Only a
                // later unmount may take this stopped session for a new detach.
                let mut entries = self.entries.lock().map_err(|_| Failure::Poisoned)?;
                let value = bound_mut(&mut entries, token)?;
                let Kernel::Ready(attached) = &mut value.kernel else {
                    unreachable!("detach owns this binding")
                };
                attached.session = Some(still_mounted.session);
                value.retirement.as_mut().expect("revoked").retry = Some(commit);
                return Err(still_mounted_refusal(detail));
            }
        };
        let facts = ForcedFacts {
            abort: abort_disposition(drained.forced.and_then(|forced| forced.abort)),
            detach: DetachDisposition::Detached,
            commit,
            fenced: drained.forced.map_or(0, |forced| forced.terminal_replies),
        };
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

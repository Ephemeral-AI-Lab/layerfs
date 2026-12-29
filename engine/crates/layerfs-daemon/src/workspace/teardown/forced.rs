//! Forced terminal unmount: a before-effect guard, one abort write, the local
//! drain with its one plain detach, then Revoke and Close. Nothing is repeated.
//! NFS uses a forced client unmount. Retry only an established detach refusal.
use super::super::{
    kernel::Kernel,
    receipts::KernelFailure,
    registry::{bound_mut, Binding},
    Failure, Service, Success,
};
#[cfg(target_os = "linux")]
use super::{
    super::fuse::dispatcher::{stage, work, Attached, Evidence},
    detach_retry::Retried,
};
#[cfg(target_os = "linux")]
use crate::store::BoundWorkspace;
use crate::workspace::registry::Work;
#[cfg(target_os = "linux")]
use layerfs_fuse::{
    mount::AbortWrite,
    session::{DetachAttempt, Drained, SessionFacts, SessionObserver, Undrained},
};
#[cfg(target_os = "linux")]
use layerfs_overlay::{CleanupState, KernelMount};
#[cfg(target_os = "linux")]
use layerfs_protocol::daemon::ForcedFacts;
#[cfg(target_os = "linux")]
use layerfs_protocol::daemon::{
    AbortDisposition, DetachDisposition, ForceUnmounted, ForcedCleanup, ForcedOutcome, MountPhase,
    Reply, TeardownStage,
};
use layerfs_protocol::daemon::{CommitKnowledge, ControlCode, WorkspaceToken};
#[cfg(target_os = "linux")]
use nix::errno::Errno;
#[cfg(target_os = "linux")]
use std::sync::Arc;

const ADMISSION: &str = "force:admission";
const CAPABILITY: &str = "force:capability";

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
fn guard(value: &Binding, token: WorkspaceToken) -> Result<CommitKnowledge, Failure> {
    if let Kernel::ExportKept(kept) = &value.kernel {
        return Err(Failure::Retained(Box::new(kept.custody(token))));
    }
    #[cfg(target_os = "linux")]
    if let Kernel::Retained(kept) = &value.kernel {
        return Err(Failure::Retained(Box::new(kept.custody(token))));
    }
    if matches!(value.work, Work::Mount) {
        return Err(refused(
            ControlCode::Busy,
            ADMISSION,
            "Workspace control operation active",
        ));
    }
    let abort_bound = connection(&value.kernel)?;
    if !abort_bound {
        return Err(refused(
            ControlCode::Failed,
            CAPABILITY,
            "no abort control is bound to this connection",
        ));
    }
    Ok(value.closing_commit())
}
/// Only a serving connection can be forced; answers whether its abort control
/// is bound. Outside Linux no entry ever owns a connection.
fn connection(kernel: &Kernel) -> Result<bool, Failure> {
    match kernel {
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
        // A terminal operation owns the connection; its activity or stored
        // custody answered above.
        #[cfg(target_os = "linux")]
        Kernel::Leaving(_) | Kernel::Retained(_) => Err(refused(
            ControlCode::Busy,
            ADMISSION,
            "terminal unmount already admitted",
        )),
        #[cfg(target_os = "linux")]
        Kernel::Ready(attached) => Ok(attached.session.abort_bound()),
        // The forced client unmount is the export's abort.
        Kernel::Exported(_) => Ok(true),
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
            self.close(
                token,
                &workspace,
                None,
                None,
                false,
                CommitKnowledge::Absent,
            )
        })
    }

    /// First exchange of destructive unmount. The machine can now end
    /// commands holding the mount before it asks for the actual detach.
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
        let commit = match &value.retirement {
            Some(retired) if retired.staged.is_some() => retired.staged.clone().expect("staged"),
            Some(retired) => match &value.kernel {
                // An interrupted logical release never owned a kernel mount.
                Kernel::Unattached
                    if retired.ticket == 0 && matches!(value.work, Work::Broken { .. }) =>
                {
                    value.closing_commit()
                }
                #[cfg(target_os = "linux")]
                Kernel::Retained(kept) if kept.retryable() => {
                    kept.forced.as_ref().expect("retryable").commit.clone()
                }
                Kernel::ExportKept(kept) if kept.restartable() => {
                    kept.forced.as_ref().expect("restartable").commit.clone()
                }
                #[cfg(target_os = "linux")]
                Kernel::Retained(kept) => {
                    return Err(Failure::Retained(Box::new(kept.custody(token))))
                }
                Kernel::ExportKept(kept) => {
                    return Err(Failure::Retained(Box::new(kept.custody(token))))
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
                if matches!(value.work, Work::Mount) {
                    return Err(refused(
                        ControlCode::Busy,
                        ADMISSION,
                        "Workspace control operation active",
                    ));
                }
                value.closing_commit()
            }
            None => guard(value, token)?,
        };
        let retired = value.revoke();
        retired.ticket = ticket;
        retired.staged = Some(commit);
        Ok(ticket)
    }

    /// Close a logical binding without inventing abort or detach facts.
    /// An active kernel connection must instead pass the full force guard.
    pub(crate) fn close_unattached(
        &self,
        token: WorkspaceToken,
        inline: bool,
        ticket: u64,
    ) -> Result<Option<Success>, Failure> {
        let mut entries = self.entries.lock().map_err(|_| Failure::Poisoned)?;
        let value = bound_mut(&mut entries, token)?;
        let staged = value.check_detach(ticket)?;
        if !matches!(value.kernel, Kernel::Unattached) {
            return Ok(None);
        }
        let workspace = value.workspace.clone();
        let commit = staged.clone();
        value.revoke();
        drop(entries);
        self.guard_custody(token, || {
            let pending = Success::reply(layerfs_protocol::daemon::Reply::UnmountPending(
                token,
                commit.clone(),
            ));
            self.after_detach(token, inline, pending, move |service| {
                service.close(token, &workspace, None, None, false, commit)
            })
            .map(Some)
        })
    }
}
#[cfg(not(target_os = "linux"))]
impl Service {
    pub(crate) fn detach_revoked(
        &self,
        token: WorkspaceToken,
        inline: bool,
        ticket: u64,
    ) -> Result<Success, Failure> {
        if self.export.is_some() {
            return self.force_export(token, inline, ticket);
        }
        if let Some(done) = self.close_unattached(token, inline, ticket)? {
            return Ok(done);
        }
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
fn detach(attempt: DetachAttempt) -> DetachDisposition {
    match attempt {
        DetachAttempt::NotAttempted => DetachDisposition::NotAttempted,
        DetachAttempt::Detached => DetachDisposition::Detached,
        // Aborted and still mounted: never the reversible normal answer.
        DetachAttempt::Failed(Errno::EBUSY) => DetachDisposition::Busy,
        DetachAttempt::Failed(_) => DetachDisposition::Failed,
    }
}
#[cfg(target_os = "linux")]
impl Service {
    pub(crate) fn detach_revoked(
        &self,
        token: WorkspaceToken,
        inline: bool,
        ticket: u64,
    ) -> Result<Success, Failure> {
        if self.export.is_some() {
            return self.force_export(token, inline, ticket);
        }
        if let Some(done) = self.close_unattached(token, inline, ticket)? {
            return Ok(done);
        }
        // A forced detach the kernel refused `EBUSY`: its holder may be gone.
        if let Some(retry) = self.take_retryable(token, ticket)? {
            return self.guard_custody(token, || {
                self.retry_detach(token, retry)
                    .and_then(|retried| self.force_completed(token, inline, retried))
            });
        }
        let admitted = self.admit_force(token, ticket)?;
        self.guard_custody(token, || self.force_admitted(token, inline, admitted))
    }
    /// One short registry step. Admission is the first effect: the entry is
    /// `Stopping` and closing before the lock is released.
    fn admit_force(&self, token: WorkspaceToken, ticket: u64) -> Result<Admitted, Failure> {
        let mut entries = self.entries.lock().map_err(|_| Failure::Poisoned)?;
        let value = bound_mut(&mut entries, token)?;
        let commit = value.check_detach(ticket)?.clone();
        let attached = super::kernel_detach::take(&mut value.kernel, MountPhase::Stopping)?;
        value.revoke();
        Ok(Admitted {
            workspace: value.workspace.clone(),
            attached,
            commit,
        })
    }
    /// Each step is made once. A step that is not established keeps the exact
    /// owner in the entry with the facts as they stood; no fallback, second
    /// write, second detach or wait on a caller process follows.
    fn force_admitted(
        &self,
        token: WorkspaceToken,
        inline: bool,
        admitted: Admitted,
    ) -> Result<Success, Failure> {
        let Admitted {
            workspace,
            attached,
            commit,
        } = admitted;
        let mount = attached.session.mount();
        let observer = attached.session.observer();
        let mut facts = ForcedFacts {
            abort: AbortDisposition::Written,
            detach: DetachDisposition::NotAttempted,
            commit,
            fenced: 0,
        };
        let panic_facts = ForcedFacts {
            abort: AbortDisposition::Failed,
            ..facts.clone()
        };
        let mut session_guard =
            super::kernel_detach::SessionGuard::forced(self, token, attached, panic_facts.clone());
        let aborted = session_guard.attached_mut().session.abort();
        let written = match aborted {
            Ok(written) => written,
            Err(refusal) => {
                let Attached { session, .. } = *session_guard.disarm();
                return Err(self.retain(
                    token,
                    TeardownStage::Abort,
                    format!("abort refused after revocation: {refusal:?}"),
                    Some(observer),
                    Box::new(session),
                    Some(panic_facts),
                ));
            }
        };
        // A write that was not accepted whole attempts nothing further and
        // stops no request service, so no terminal reply was made.
        let unwritten = match written {
            AbortWrite::Written => None,
            AbortWrite::Short(count) => Some((
                AbortDisposition::Short,
                format!("abort write returned {count} of 1 byte; nothing further attempted"),
            )),
            AbortWrite::Failed(errno) => Some((
                AbortDisposition::Failed,
                format!("abort write: {errno}; nothing further attempted"),
            )),
        };
        if let Some((abort, detail)) = unwritten {
            facts.abort = abort;
            let Attached { session, .. } = *session_guard.disarm();
            return Err(self.retain(
                token,
                TeardownStage::Abort,
                detail,
                Some(observer),
                Box::new(session),
                Some(facts),
            ));
        }
        let Attached { session, .. } = *session_guard.disarm();
        let drained = match session.force_drain() {
            Ok(drained) => drained,
            Err(undrained) => {
                return Err(self.keep_forced(token, "forced drain", observer, undrained, facts))
            }
        };
        self.force_completed(
            token,
            inline,
            Retried {
                workspace,
                mount,
                observer,
                drained,
                facts,
            },
        )
    }
    /// Keeps a forced connection whose drain stopped, typed so that a later
    /// terminal call can ask again for the one detach the kernel refused.
    pub(super) fn keep_forced(
        &self,
        token: WorkspaceToken,
        what: &str,
        observer: SessionObserver,
        undrained: Box<Undrained>,
        mut facts: ForcedFacts,
    ) -> Failure {
        let attempt = undrained
            .forced
            .map_or(DetachAttempt::NotAttempted, |forced| forced.detach);
        facts.detach = detach(attempt);
        facts.fenced = undrained.forced.map_or(0, |forced| forced.terminal_replies);
        self.keep(
            token,
            stage(undrained.stage),
            format!(
                "{what} stopped at {:?}: detach {attempt:?}, loops {:?}, work {:?}",
                undrained.stage, undrained.loops, undrained.work
            ),
            Some(observer),
            Evidence::Forced(undrained),
            Some(facts),
        )
    }
    /// Revoke once a forced connection's one detach held. Read and dropped
    /// at once: its Lifecycle slot returns before Close. A failed Revoke
    /// keeps the drained receipt in the entry.
    pub(super) fn revoke(
        &self,
        token: WorkspaceToken,
        workspace: &BoundWorkspace,
        mount: KernelMount,
        observer: &SessionObserver,
        drained: Box<Drained>,
        facts: &ForcedFacts,
    ) -> Result<Box<Drained>, Failure> {
        self.leaving(token, MountPhase::Draining);
        let mut drained_guard = super::kernel_detach::DrainedGuard::new(
            self,
            token,
            TeardownStage::Revoke,
            drained,
            Some(facts),
            &facts.commit,
        )
        .with_context(None, observer.clone());
        let revoked = self.revoke_kernel(workspace, mount);
        let drained = drained_guard.disarm();
        match revoked {
            Ok(()) => Ok(drained),
            Err(failure) => Err(self.retain(
                token,
                TeardownStage::Revoke,
                failure.wire().detail,
                Some(observer.clone()),
                Box::new((failure, drained)),
                Some(facts.clone()),
            )),
        }
    }
    /// The forced teardown after its one detach held: Revoke, Close, one
    /// cleanup observation and routing removal.
    fn force_completed(
        &self,
        token: WorkspaceToken,
        inline: bool,
        retried: Retried,
    ) -> Result<Success, Failure> {
        let Retried {
            workspace,
            mount,
            observer,
            drained,
            mut facts,
        } = retried;
        facts.detach = DetachDisposition::Detached;
        facts.fenced = drained.forced.map_or(0, |forced| forced.terminal_replies);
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
        self.after_detach(token, inline, pending, move |service| {
            let drained = service.revoke(token, &workspace, mount, &observer, drained, &facts)?;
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

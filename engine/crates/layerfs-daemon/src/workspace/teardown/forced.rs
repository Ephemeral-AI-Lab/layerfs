//! Forced terminal unmount: a before-effect guard, one abort write, the local
//! drain with its one plain detach, then Revoke and Close. Nothing is repeated.
//! A normal unmount stalled at Join is forced the same way, its plain detach
//! counting as the one detach; on the NFS route the one forced client unmount
//! is the abort. A detach the kernel refused is asked again only by a later
//! terminal call ([`super::retry`]).
use super::super::{
    kernel::Kernel,
    receipts::KernelFailure,
    registry::{bound_mut, Binding, CustodyGuard},
    Failure, Service, Success,
};
#[cfg(target_os = "linux")]
use super::{
    super::fuse::dispatcher::{stage, work, Attached, Evidence, Leaving},
    detach_retry::Retried,
};
#[cfg(target_os = "linux")]
use crate::store::BoundWorkspace;
#[cfg(target_os = "linux")]
use layerfs_fuse::{
    mount::AbortWrite,
    session::{DetachAttempt, Drained, SessionFacts, SessionObserver, Undrained},
};
#[cfg(target_os = "linux")]
use layerfs_overlay::{CleanupState, KernelMount};
#[cfg(target_os = "linux")]
use layerfs_protocol::daemon::{
    AbortDisposition, DetachDisposition, ForceUnmounted, ForcedCleanup, ForcedOutcome, MountPhase,
    Reply, TeardownStage,
};
use layerfs_protocol::daemon::{
    Activity, CommitKnowledge, ControlCode, ForcedFacts, WorkspaceToken,
};
#[cfg(target_os = "linux")]
use nix::errno::Errno;
#[cfg(target_os = "linux")]
use std::sync::Arc;

const ADMISSION: &str = "force:admission";
const CUSTODY: &str = "force:custody";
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
pub(crate) fn guard(
    value: &Binding,
    token: WorkspaceToken,
    relinquish_unknown: bool,
) -> Result<(CommitKnowledge, Option<ForcedFacts>), Failure> {
    // Stored custody answers first: no second abort or detach ever follows
    // it. Three shapes are the exception, each admitted with nothing further
    // aborted or detached: an export whose client unmount is not established
    // (`ExportKept` at `Detach`, export still held, see
    // `ExportKept::forceable`), where the one forced client unmount is the
    // abort; a forced attempt stopped at that same `Detach` with its abort
    // written and its client unmount answered `Busy` (#538) or failed
    // (#1230) with its own exit status (`ExportKept::restartable`), whose
    // only remaining step is that detach again; and a normal unmount
    // stalled at Join, admitted idle with no Commit custody, whose abort
    // control is still unused. A forced detach
    // the kernel refused is taken out before this guard and asked again
    // (`Kept::retryable`, #538); its abort is never repeated.
    if let Kernel::ExportKept(kept) = &value.kernel {
        if kept.forceable() {
            return Ok((CommitKnowledge::Absent, None));
        }
        // A forced attempt stopped at its one client unmount: `take` will
        // consume the export, so the Commit custody and fence its receipt
        // must carry come back here, from the prior facts (#538).
        if kept.restartable() {
            let prior = kept
                .forced
                .clone()
                .expect("restartable custody carries its facts");
            return Ok((prior.commit.clone(), Some(prior)));
        }
        return Err(Failure::Retained(Box::new(kept.custody(token))));
    }
    #[cfg(target_os = "linux")]
    if let Kernel::Retained(kept) = &value.kernel {
        if kept.interrupted() {
            // Interrupted pre-detach teardown keeps Commit custody in
            // activity/published; check Commit custody and capability below.
        } else if kept.forceable() {
            return Ok((CommitKnowledge::Absent, None));
        } else {
            return Err(Failure::Retained(Box::new(kept.custody(token))));
        }
    }
    if let Some(commit) = value.retirement.as_ref().and_then(|r| r.staged.as_ref()) {
        return Ok((commit.clone(), None));
    }
    if matches!(value.activity, Activity::Attaching | Activity::Closing) {
        return Err(refused(
            ControlCode::Busy,
            ADMISSION,
            "Workspace control operation active",
        ));
    }
    let abort_bound = connection(&value.kernel)?;
    // A broken Workspace keeps no Commit custody worth keeping: what it
    // could not settle is relinquished and reported unknown.
    let broken = value.broken().is_some();
    let commit = match (value.activity, &value.published) {
        (Activity::Idle, _) => CommitKnowledge::Absent,
        // A known publication is forced with its original outcome.
        (Activity::Committing | Activity::LocalFailure, Some(published)) => {
            CommitKnowledge::Published(Box::new(published.clone()))
        }
        (Activity::Committing, _) => CommitKnowledge::Unknown,
        (Activity::Uncertain, _) if relinquish_unknown || broken => CommitKnowledge::Unknown,
        (Activity::LocalFailure, None) if relinquish_unknown || broken => CommitKnowledge::Unknown,
        (Activity::LocalFailure, None) => {
            return Err(refused(
                ControlCode::Unknown,
                CUSTODY,
                "retained Commit custody without its publication",
            ))
        }
        _ => {
            return Err(refused(
                ControlCode::Unknown,
                CUSTODY,
                "original Commit custody retained and not relinquished",
            ))
        }
    };
    if !abort_bound {
        return Err(refused(
            ControlCode::Failed,
            CAPABILITY,
            "no abort control is bound to this connection",
        ));
    }
    Ok((commit, None))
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
        Kernel::Retained(kept) if kept.interrupted() => Ok(true),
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

    /// First exchange of destructive unmount. The machine can now end
    /// commands holding the mount before it asks for the actual detach.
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
            Some(_) => match &value.kernel {
                #[cfg(target_os = "linux")]
                Kernel::Retained(kept) if kept.retryable() => {
                    kept.forced.as_ref().expect("retryable").commit.clone()
                }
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
    /// The facts a restartable custody handed back: its `commit`/`fenced`.
    carried: Option<ForcedFacts>,
    /// Taken from a normal unmount stalled at Join: already detached.
    stalled: bool,
}
/// Moves a forceable retained FUSE session (`Stalled` or pre-detach `Interrupted`)
/// out of its retained custody into the forced teardown's own first phase.
#[cfg(target_os = "linux")]
fn take_retained(kernel: &mut Kernel) -> (Box<Attached>, bool) {
    let Kernel::Retained(kept) = std::mem::replace(kernel, Kernel::Attaching) else {
        unreachable!("checked retained custody")
    };
    let kept = *kept;
    let (Some(ready), Some(observer)) = (kept.ready, kept.observer) else {
        unreachable!("checked retained custody")
    };
    let (session, stalled) = match kept.evidence {
        Evidence::Stalled(undrained) => (undrained.session, true),
        Evidence::Interrupted(session) => (*session, false),
        _ => unreachable!("checked forceable retained custody"),
    };
    *kernel = Kernel::Leaving(Box::new(Leaving {
        ready: ready.clone(),
        observer,
        phase: MountPhase::Stopping,
    }));
    (Box::new(Attached { session, ready }), stalled)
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
        // A forced detach the kernel refused `EBUSY`: its holder may be gone.
        if let Some(retry) = self.take_retryable(token, ticket)? {
            let mut custody = CustodyGuard::arm(self, token);
            let outcome = self
                .retry_detach(token, retry)
                .and_then(|retried| self.force_completed(token, retried));
            custody.disarm();
            return outcome;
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
        let (commit, carried) = guard(value, token, relinquish_unknown)?;
        let (attached, stalled) = if matches!(value.kernel, Kernel::Retained(_)) {
            take_retained(&mut value.kernel)
        } else {
            (
                super::kernel_detach::take(&mut value.kernel, MountPhase::Stopping)?,
                false,
            )
        };
        value.revoke();
        Ok(Admitted {
            workspace: value.workspace.clone(),
            attached,
            commit,
            carried,
            stalled,
        })
    }
    /// Each step is made once. A step that is not established keeps the exact
    /// owner in the entry with the facts as they stood; no fallback, second
    /// write, second detach or wait on a caller process follows.
    fn force_admitted(
        &self,
        token: WorkspaceToken,
        admitted: Admitted,
    ) -> Result<Success, Failure> {
        let Admitted {
            workspace,
            attached,
            commit,
            carried,
            stalled,
        } = admitted;
        let mount = attached.session.mount();
        let observer = attached.session.observer();
        let mut facts = ForcedFacts {
            abort: AbortDisposition::Written,
            detach: if stalled {
                DetachDisposition::Detached
            } else {
                DetachDisposition::NotAttempted
            },
            commit: carried
                .as_ref()
                .map_or(commit, |facts| facts.commit.clone()),
            fenced: carried.as_ref().map_or(0, |facts| facts.fenced),
        };
        let panic_facts = ForcedFacts {
            abort: AbortDisposition::Failed,
            ..facts.clone()
        };
        let mut session_guard =
            super::kernel_detach::SessionGuard::forced(self, token, attached, panic_facts.clone());
        let aborted = {
            let session = &mut session_guard.attached_mut().session;
            if stalled {
                session.abort_detached()
            } else {
                session.abort()
            }
        };
        let written = match aborted {
            Ok(written) => written,
            // Admitted under the lock with its control bound and unused, so
            // this cannot happen; the detached owner is kept, never released.
            Err(refusal) if stalled => {
                let Attached { session, .. } = *session_guard.disarm();
                return Err(self.retain(
                    token,
                    TeardownStage::Join,
                    format!("abort refused before any effect: {refusal:?}"),
                    Some(observer),
                    Box::new(session),
                    None,
                ));
            }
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
    fn force_completed(&self, token: WorkspaceToken, retried: Retried) -> Result<Success, Failure> {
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
        self.after_detach(token, pending, move |service| {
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

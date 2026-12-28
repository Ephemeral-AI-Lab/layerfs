//! Linux half of normal unmount: plain detach once, then the drain barrier.
//! A drain that stops at `Join` makes the one abort write a forced unmount
//! would and drains again, so a connection that outlived its mount is ended
//! rather than kept (#426, #460).
use super::super::{
    fuse::dispatcher::{stage, Attached, Evidence, Kept, Leaving},
    kernel::Kernel,
    registry::bound_mut,
    Failure, Service, Success,
};
use layerfs_fuse::{
    mount::AbortWrite,
    session::{Detach, DrainStage, Drained, Forced, SessionObserver},
};
use layerfs_protocol::daemon::{
    AbortDisposition, Activity, CommitKnowledge, ControlCode, DetachDisposition, ForcedFacts,
    MountPhase, ReadyMount, TeardownStage, WorkspaceToken,
};
use layerfs_store_service::store::BoundWorkspace;
use std::{fmt, sync::Arc};

/// A discard may carry a broken Workspace's original Commit outcome even
/// when the abort only happened after the plain detach.
fn detached_abort_facts(forced: Option<Forced>, commit: &CommitKnowledge) -> Option<ForcedFacts> {
    forced.map(|forced| ForcedFacts {
        abort: match forced.abort {
            AbortWrite::Written => AbortDisposition::Written,
            AbortWrite::Short(_) => AbortDisposition::Short,
            AbortWrite::Failed(_) => AbortDisposition::Failed,
        },
        detach: DetachDisposition::Detached,
        commit: commit.clone(),
        fenced: forced.terminal_replies,
    })
}

/// Terminal admission over a connection-owning entry. No daemon-side request
/// count refuses here: the kernel's own reversible answer is the fence, because
/// every blocked caller, descriptor, working directory and mapping holds a
/// mount reference. Work the kernel does not count (asynchronous releases and
/// lookup decrements, or a replied request's last bookkeeping) is waited out
/// by the drain barrier after a known detach. Forced admission takes the
/// session the same way, into its own first phase.
pub(super) fn take(kernel: &mut Kernel, phase: MountPhase) -> Result<Box<Attached>, Failure> {
    match kernel {
        Kernel::Ready(_) => {}
        Kernel::Leaving(_) => {
            return Err(Failure::kernel(
                ControlCode::Busy,
                "unmount:admission",
                "terminal unmount already admitted",
            ))
        }
        Kernel::Unattached
        | Kernel::Attaching
        | Kernel::Retained(_)
        | Kernel::Exported(_)
        | Kernel::ExportLeaving(_)
        | Kernel::ExportKept(_) => {
            unreachable!("handled by terminal admission")
        }
    }
    let Kernel::Ready(attached) = std::mem::replace(kernel, Kernel::Attaching) else {
        unreachable!("checked serving connection")
    };
    *kernel = Kernel::Leaving(Box::new(Leaving {
        ready: attached.ready.clone(),
        observer: attached.session.observer(),
        phase,
    }));
    Ok(attached)
}
/// Retains a live `Attached` kernel session in `Kernel::Retained` if teardown
/// unwinds before `session.detach()` or `session.abort()` finishes disposing it.
pub(super) struct SessionGuard<'a> {
    service: &'a Service,
    token: WorkspaceToken,
    attached: Option<Box<Attached>>,
    detach_attempted: bool,
    forced: Option<ForcedFacts>,
}

impl<'a> SessionGuard<'a> {
    pub(super) fn new(
        service: &'a Service,
        token: WorkspaceToken,
        attached: Box<Attached>,
    ) -> Self {
        Self {
            service,
            token,
            attached: Some(attached),
            detach_attempted: false,
            forced: None,
        }
    }

    pub(super) fn forced(
        service: &'a Service,
        token: WorkspaceToken,
        attached: Box<Attached>,
        forced: ForcedFacts,
    ) -> Self {
        Self {
            service,
            token,
            attached: Some(attached),
            detach_attempted: true,
            forced: Some(forced),
        }
    }

    pub(super) fn attached_mut(&mut self) -> &mut Attached {
        self.attached.as_mut().expect("session still guarded")
    }

    pub(super) fn mark_detach_attempted(&mut self) {
        self.detach_attempted = true;
    }

    pub(super) fn disarm(&mut self) -> Box<Attached> {
        self.attached.take().expect("session already disarmed")
    }
}

impl Drop for SessionGuard<'_> {
    fn drop(&mut self) {
        if let Some(attached) = self.attached.take() {
            let observer = attached.session.observer();
            let facts = observer.facts();
            let evidence = if !self.detach_attempted && self.forced.is_none() && !facts.detached {
                Evidence::Interrupted(Box::new(attached.session))
            } else {
                Evidence::Other(Box::new(attached.session))
            };
            self.service.retain_panicked_kernel(
                self.token,
                Kept {
                    ready: Some(attached.ready),
                    stage: TeardownStage::Detach,
                    detail: "teardown panicked".into(),
                    observer: Some(observer),
                    evidence,
                    forced: self.forced.take(),
                },
            );
        }
    }
}

/// Plain detach has no abort facts. Prefix the outcome so it survives
/// truncation and repeated reads of custody, including after unwinding.
pub(super) fn commit_detail(commit: &CommitKnowledge, detail: String) -> String {
    match commit {
        CommitKnowledge::Absent => detail,
        CommitKnowledge::Unknown => {
            format!("Commit outcome unknown, it may have landed. {detail}")
        }
        CommitKnowledge::Published(done) => match done.as_ref() {
            layerfs_history::CommitOutcome::Committed { record, .. } => {
                let id = layerfs_protocol::sdk::hex(record.id.as_slice());
                format!("Commit {id} published. {detail}")
            }
            layerfs_history::CommitOutcome::UpToDate { .. } => {
                format!("Commit was up to date. {detail}")
            }
        },
    }
}

/// Retains a drained `KernelEvidence` (`Drained`) in `Kernel::Retained` if
/// `kernel_revoke` or `workspace.close()` unwinds before settling it.
pub(super) struct DrainedGuard<'a> {
    service: &'a Service,
    token: WorkspaceToken,
    stage: TeardownStage,
    ready: Option<ReadyMount>,
    observer: Option<SessionObserver>,
    drained: Option<Box<Drained>>,
    forced: Option<&'a ForcedFacts>,
    commit: &'a CommitKnowledge,
}

impl<'a> DrainedGuard<'a> {
    pub(super) fn new(
        service: &'a Service,
        token: WorkspaceToken,
        stage: TeardownStage,
        drained: Box<Drained>,
        forced: Option<&'a ForcedFacts>,
        commit: &'a CommitKnowledge,
    ) -> Self {
        Self {
            service,
            token,
            stage,
            ready: None,
            observer: None,
            drained: Some(drained),
            forced,
            commit,
        }
    }

    pub(super) fn with_context(
        mut self,
        ready: Option<ReadyMount>,
        observer: SessionObserver,
    ) -> Self {
        self.ready = ready;
        self.observer = Some(observer);
        self
    }

    pub(super) fn disarm(&mut self) -> Box<Drained> {
        self.drained.take().expect("drained already disarmed")
    }
}

impl Drop for DrainedGuard<'_> {
    fn drop(&mut self) {
        if let Some(drained) = self.drained.take() {
            self.service.retain_panicked_kernel(
                self.token,
                Kept {
                    ready: self.ready.take(),
                    stage: self.stage,
                    detail: commit_detail(self.commit, "teardown panicked".into()),
                    observer: self.observer.take(),
                    evidence: Evidence::Other(drained),
                    forced: self.forced.cloned(),
                },
            );
        }
    }
}

impl Service {
    /// The session is serviced normally throughout the probe. Only a known
    /// detach is terminal; after it every stop keeps the exact owner.
    pub(super) fn unmount_kernel(
        &self,
        token: WorkspaceToken,
        workspace: Arc<BoundWorkspace>,
        mut session_guard: SessionGuard<'_>,
        prior: Activity,
        commit: CommitKnowledge,
    ) -> Result<Success, Failure> {
        session_guard.mark_detach_attempted();
        let detached = session_guard.attached_mut().session.detach();
        let attached = session_guard.disarm();
        let Attached { session, ready } = *attached;
        let mount = session.mount();
        let observer = session.observer();
        match detached {
            Ok(Detach::Detached) => {}
            Ok(Detach::Busy) => {
                // Reversible: the same connection returns to the registry with
                // the activity it had, so a discard the kernel refuses keeps
                // a published Commit's custody.
                self.settle(
                    token,
                    Kernel::Ready(Box::new(Attached { session, ready })),
                    prior,
                );
                return Err(Failure::kernel(
                    ControlCode::Busy,
                    "unmount:kernel",
                    "kernel reported the mount busy; no terminal effect",
                ));
            }
            Err(errno) => {
                return Err(self.retain(
                    token,
                    TeardownStage::Detach,
                    format!("plain detach: {errno}"),
                    Some(observer),
                    Box::new(session),
                    None,
                ))
            }
        }
        self.leaving(token, MountPhase::Draining);
        let drained = match session.drain() {
            Ok(drained) => drained,
            // Detached yet unjoined: the connection outlived its mount because
            // another mount namespace holds a copy of it (an engine or VM agent
            // outside the Sandbox). Make the same one abort write a forced
            // unmount makes, then drain again; a connection whose control is
            // unusable, or one that still stops, keeps its custody (#426, #460).
            Err(undrained) => match undrained.end_stalled() {
                Ok(drained) => drained,
                Err(undrained) => {
                    let facts = detached_abort_facts(undrained.forced, &commit);
                    let (stopped, detail) = match undrained.forced.map(|forced| forced.abort) {
                        Some(AbortWrite::Failed(errno)) => (
                            TeardownStage::Abort,
                            format!("abort write: {errno}; nothing further attempted"),
                        ),
                        Some(AbortWrite::Short(count)) => (
                            TeardownStage::Abort,
                            format!("abort write returned {count} of 1 byte; nothing further attempted"),
                        ),
                        abort => (
                            stage(undrained.stage),
                            format!(
                                "connection drain stopped at {:?}: abort {abort:?}, abort_bound {}, loops {:?}, work {:?}",
                                undrained.stage, observer.facts().abort_bound,
                                undrained.loops, undrained.work
                            ),
                        ),
                    };
                    let evidence = match undrained.stage {
                        DrainStage::Join => Evidence::Stalled(undrained),
                        _ => Evidence::Other(undrained),
                    };
                    return Err(self.keep(token, stopped, detail, Some(observer), evidence, facts));
                }
            },
        };
        let facts = detached_abort_facts(drained.forced, &commit);
        let mut drained_guard = DrainedGuard::new(
            self,
            token,
            TeardownStage::Revoke,
            drained,
            facts.as_ref(),
            &commit,
        )
        .with_context(Some(ready), observer.clone());
        // Drain barrier holds: one fixed logical mark, then indexed retirement.
        let revoked = self.revoke_kernel(&workspace, mount);
        let drained = drained_guard.disarm();
        drop(drained_guard);
        match revoked {
            Ok(()) => {}
            Err(failure) => {
                return Err(self.retain(
                    token,
                    TeardownStage::Revoke,
                    commit_detail(&commit, failure.wire().detail),
                    Some(observer),
                    Box::new((failure, drained)),
                    facts,
                ));
            }
        };
        self.close(token, &workspace, Some(drained), facts, true, commit)
    }
    /// Describes the exact retained kernel owner for an operator. Observation
    /// only: nothing is transferred, released, retried or settled.
    pub fn retained_kernel(&self, token: WorkspaceToken) -> Result<Option<String>, Failure> {
        let mut entries = self.entries.lock().map_err(|_| Failure::Poisoned)?;
        Ok(match &bound_mut(&mut entries, token)?.kernel {
            Kernel::Retained(kept) => Some(format!("{kept:?}")),
            _ => None,
        })
    }
    pub(super) fn leaving(&self, token: WorkspaceToken, phase: MountPhase) {
        if let Ok(mut entries) = self.entries.lock() {
            if let Ok(binding) = bound_mut(&mut entries, token) {
                if let Kernel::Leaving(leaving) = &mut binding.kernel {
                    leaving.phase = phase;
                }
            }
        }
    }
    /// Stops a terminal operation after effects, keeping its owner in the entry.
    /// A forced teardown's facts are stored with it, as they stood at the stop.
    pub(super) fn retain(
        &self,
        token: WorkspaceToken,
        stage: TeardownStage,
        detail: String,
        observer: Option<SessionObserver>,
        evidence: Box<dyn fmt::Debug + Send>,
        forced: Option<ForcedFacts>,
    ) -> Failure {
        let evidence = Evidence::Other(evidence);
        self.keep(token, stage, detail, observer, evidence, forced)
    }
    /// The same, with the owner already sorted into its kind.
    pub(super) fn keep(
        &self,
        token: WorkspaceToken,
        stage: TeardownStage,
        detail: String,
        observer: Option<SessionObserver>,
        evidence: Evidence,
        forced: Option<ForcedFacts>,
    ) -> Failure {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        let mut kept = Kept {
            ready: None,
            stage,
            detail,
            observer,
            evidence,
            forced,
        };
        let mut binding = bound_mut(&mut entries, token).ok();
        if let Some(Kernel::Leaving(leaving)) = binding.as_ref().map(|binding| &binding.kernel) {
            kept.ready = Some(leaving.ready.clone());
            // A stop after the session was consumed still reports its
            // connection's own detach and loop facts.
            if kept.observer.is_none() {
                kept.observer = Some(leaving.observer.clone());
            }
        }
        let custody = kept.custody(token);
        if let Some(binding) = binding.as_mut() {
            binding.kernel = Kernel::Retained(Box::new(kept));
            binding.epoch = binding.epoch.saturating_add(1);
        }
        Failure::Retained(Box::new(custody))
    }
}

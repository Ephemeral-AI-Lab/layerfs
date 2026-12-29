//! FUSE custody during abort, drain, revocation and Close.
use super::super::{
    fuse::dispatcher::{Attached, Evidence, Kept, Leaving},
    kernel::Kernel,
    registry::bound_mut,
    Failure, Service,
};
use layerfs_fuse::session::{Drained, SessionObserver};
use layerfs_protocol::daemon::{
    CommitKnowledge, ControlCode, ForcedFacts, MountPhase, ReadyMount, TeardownStage,
    WorkspaceToken,
};
use std::fmt;

pub(super) enum Drain {
    Initial(Box<Attached>),
    Retry(Box<layerfs_fuse::session::Undrained>, ForcedFacts),
}

/// Keep the same ready record and observer on either path. A refusal
/// restores the exact owner before leaving the registry.
pub(super) fn take(kernel: &mut Kernel) -> Result<Drain, Failure> {
    let (ready, observer, drain) = match std::mem::replace(kernel, Kernel::Attaching) {
        Kernel::Ready(attached) => (
            attached.ready.clone(),
            attached.session.observer(),
            Drain::Initial(attached),
        ),
        Kernel::Retained(kept) if kept.retryable() => {
            let Kept {
                ready: Some(ready),
                observer: Some(observer),
                evidence: Evidence::Forced(undrained),
                forced: Some(facts),
                ..
            } = *kept
            else {
                unreachable!("checked retryable custody")
            };
            (ready, observer, Drain::Retry(undrained, facts))
        }
        other => {
            *kernel = other;
            return Err(Failure::kernel(
                ControlCode::Busy,
                "unmount:admission",
                "terminal unmount already admitted",
            ));
        }
    };
    *kernel = Kernel::Leaving(Box::new(Leaving {
        ready,
        observer,
        phase: MountPhase::Stopping,
    }));
    Ok(drain)
}
/// Retains a live `Attached` kernel session in `Kernel::Retained` if teardown
/// unwinds before `session.abort()` finishes disposing it.
pub(super) struct SessionGuard<'a> {
    service: &'a Service,
    token: WorkspaceToken,
    attached: Option<Box<Attached>>,
    forced: Option<ForcedFacts>,
}

impl<'a> SessionGuard<'a> {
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
            forced: Some(forced),
        }
    }

    pub(super) fn attached_mut(&mut self) -> &mut Attached {
        self.attached.as_mut().expect("session still guarded")
    }

    pub(super) fn disarm(&mut self) -> Box<Attached> {
        self.attached.take().expect("session already disarmed")
    }
}

impl Drop for SessionGuard<'_> {
    fn drop(&mut self) {
        if let Some(attached) = self.attached.take() {
            let observer = attached.session.observer();
            let evidence = Evidence::Other(Box::new(attached.session));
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

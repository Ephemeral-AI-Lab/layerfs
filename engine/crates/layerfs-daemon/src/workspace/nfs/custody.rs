//! The NFS route's kernel-half custody: a serving export, one a terminal
//! operation is tearing down, and one kept exactly as a terminal or attach
//! step left it.
//!
//! [`export`](super::export) owns the mount entry and the `Service` steps; the
//! types here are what an entry holds while an export lives, so status,
//! teardown and Force name one ownership model instead of two.
use super::super::{
    kernel::{bounded, Kernel},
    registry::bound_mut,
    Failure, Service,
};
use layerfs_nfs::{Released, Server};
use layerfs_overlay::KernelMount;
use layerfs_protocol::daemon::{
    AbortDisposition, Activity, DetachDisposition, ForcedFacts, MountPhase, MountWork, ReadyMount,
    TeardownCustody, TeardownStage, WorkspaceToken,
};
use std::{fmt, sync::Arc};

/// Serving kernel backend owned by an [`Exported`] entry.
pub(crate) enum ExportBackend {
    Nfs(Arc<Server>),
    #[cfg(target_os = "macos")]
    Apfs(Arc<super::super::apfs::ApfsExport>),
}

/// A serving export and the mount the host client holds of it.
pub(crate) struct Exported {
    pub backend: ExportBackend,
    pub mount: KernelMount,
    pub ready: ReadyMount,
    pub tracked: bool,
    /// The mount point was adopted (an explicit target): never removed.
    pub adopted: bool,
}
/// A terminal operation owns the export; status still observes it.
pub(crate) struct ExportLeaving {
    pub ready: ReadyMount,
    pub phase: MountPhase,
    pub work: MountWork,
}
/// Export custody a terminal or attach step could not finish disposing:
/// kept exactly, never retried or settled by a later observation.
pub(crate) struct ExportKept {
    pub ready: Option<ReadyMount>,
    pub stage: TeardownStage,
    pub detail: String,
    pub work: Option<MountWork>,
    pub exported: Option<Box<Exported>>,
    pub evidence: Box<dyn fmt::Debug + Send>,
    pub forced: Option<ForcedFacts>,
    /// Whether the client unmount this custody stopped at answered with its
    /// own exit status (busy or failed), so asking for it again cannot
    /// overlap it (#1230). A helper killed at its deadline never counts, even
    /// once reaped: on Linux `umount` leaves its `umount.nfs` child running.
    pub helper_ended: bool,
}
impl ExportKept {
    /// Whether one forced client unmount may still finish this custody: the
    /// export and its receipt are held, the first boundary not established is
    /// `Detach`, and nothing was forced yet.
    ///
    /// Custody a failed Attach left (`ready: None`, its inner export
    /// `tracked: false`, because the mount helper was interrupted) is never
    /// forceable: no receipt was published, so there is no mount to force off
    /// by name, and a failed force would leave the same custody. It stays
    /// retained until the daemon exits; the next start's `reclaim` forces the
    /// leftover host mount off. This predates #644.
    pub(crate) fn forceable(&self) -> bool {
        self.exported.is_some()
            && self.stage == TeardownStage::Detach
            && self.forced.is_none()
            && self.ready.is_some()
    }
    /// Whether one more forced attempt may finish this custody: a forced
    /// attempt stopped at its one client unmount, which did not prove the
    /// mount gone, and that helper answered with its own exit status
    /// (`helper_ended`). The export and its receipt are
    /// held and the abort is written; only that detach is asked again. A
    /// `Busy` answer qualifies (#538), and so does a failed one (#1230):
    /// whatever stopped `umount -f` (a mount point it could not reach, a
    /// refused unmount) can pass, and nothing else ends this custody before
    /// the daemon exits. A helper killed at its deadline does not qualify,
    /// reaped or not: it, or a child it started, may still be inside the
    /// kernel's unmount.
    pub(crate) fn restartable(&self) -> bool {
        self.exported.is_some()
            && self.ready.is_some()
            && self.stage == TeardownStage::Detach
            && self.helper_ended
            && self.forced.as_ref().is_some_and(|facts| {
                facts.abort == AbortDisposition::Written
                    && matches!(
                        facts.detach,
                        DetachDisposition::Busy | DetachDisposition::Failed
                    )
            })
    }
    pub(crate) fn custody(&self, token: WorkspaceToken) -> TeardownCustody {
        TeardownCustody {
            token,
            stage: self.stage,
            detached: matches!(self.stage, TeardownStage::Revoke | TeardownStage::Close),
            work: self.work,
            detail: bounded(&self.detail),
            forced: self.forced.clone(),
        }
    }
}
impl fmt::Debug for ExportKept {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let evidence: &dyn fmt::Debug = self
            .exported
            .as_ref()
            .map_or(&*self.evidence as &dyn fmt::Debug, |e| e);
        f.debug_struct("ExportKept")
            .field("ready", &self.ready)
            .field("stage", &self.stage)
            .field("detail", &self.detail)
            .field("work", &self.work)
            .field("evidence", &evidence)
            .field("forced", &self.forced)
            .field("helper_ended", &self.helper_ended)
            .finish()
    }
}
impl fmt::Debug for Exported {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut s = f.debug_struct("Exported");
        match &self.backend {
            ExportBackend::Nfs(server) => {
                s.field("address", &server.local_addr())
                    .field("mount", &self.mount)
                    .field("held", &server.held());
            }
            #[cfg(target_os = "macos")]
            ExportBackend::Apfs(apfs) => {
                s.field("apfs", apfs).field("mount", &self.mount);
            }
        }
        s.finish()
    }
}

impl Service {
    /// What the last stopped export of `token` gave back (diagnostics).
    pub fn export_released(&self, token: WorkspaceToken) -> Option<Released> {
        let last = self.released.lock().ok()?;
        last.filter(|(seen, _)| *seen == token)
            .map(|(_, released)| released)
    }
    /// The current holdings of a serving export (diagnostics).
    pub fn export_held(&self, token: WorkspaceToken) -> Option<Released> {
        let entries = self.entries.lock().ok()?;
        match &super::super::registry::bound(&entries, token).ok()?.kernel {
            Kernel::Exported(exported) => match &exported.backend {
                ExportBackend::Nfs(server) => Some(server.held()),
                #[cfg(target_os = "macos")]
                ExportBackend::Apfs(_) => None,
            },
            _ => None,
        }
    }
    pub(crate) fn retain_panicked_export(
        &self,
        token: WorkspaceToken,
        exported: Exported,
        forced: Option<ForcedFacts>,
    ) {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        let Ok(binding) = bound_mut(&mut entries, token) else {
            return;
        };
        let work = super::export::backend_work(&exported.backend);
        let ready = exported.ready.clone();
        binding.kernel = Kernel::ExportKept(Box::new(ExportKept {
            ready: Some(ready),
            stage: TeardownStage::Detach,
            detail: "export teardown panicked".into(),
            work: Some(work),
            exported: Some(Box::new(exported)),
            evidence: Box::new(()),
            forced,
            helper_ended: false,
        }));
        let activity = if binding.published.is_some() {
            Activity::LocalFailure
        } else {
            Activity::Uncertain
        };
        binding.enter(activity);
        binding.epoch = binding.epoch.saturating_add(1);
    }
    pub(in crate::workspace) fn settle_kept(
        &self,
        token: WorkspaceToken,
        kept: ExportKept,
    ) -> Failure {
        let custody = kept.custody(token);
        self.settle(
            token,
            Kernel::ExportKept(Box::new(kept)),
            Activity::Uncertain,
        );
        Failure::Retained(Box::new(custody))
    }
    pub(in crate::workspace) fn keep_export(
        &self,
        token: WorkspaceToken,
        stage: TeardownStage,
        detail: String,
        exported: Exported,
        forced: Option<ForcedFacts>,
        helper_ended: bool,
    ) -> Failure {
        self.settle_kept(
            token,
            ExportKept {
                ready: Some(exported.ready.clone()),
                stage,
                detail,
                work: Some(super::export::backend_work(&exported.backend)),
                exported: Some(Box::new(exported)),
                evidence: Box::new(()),
                forced,
                helper_ended,
            },
        )
    }
}

/// Retains a serving export inside `Kernel::ExportKept` at `Detach` if an
/// unmount or force-unmount unwinds before the client mount is detached.
pub(crate) struct ExportGuard<'a> {
    service: &'a Service,
    token: WorkspaceToken,
    exported: Option<Exported>,
    forced: Option<ForcedFacts>,
}

impl<'a> ExportGuard<'a> {
    pub(crate) fn new(
        service: &'a Service,
        token: WorkspaceToken,
        exported: Exported,
        forced: Option<ForcedFacts>,
    ) -> Self {
        Self {
            service,
            token,
            exported: Some(exported),
            forced,
        }
    }

    pub(crate) fn exported(&self) -> &Exported {
        self.exported.as_ref().expect("export still guarded")
    }

    pub(crate) fn disarm(&mut self) -> Exported {
        self.exported.take().expect("export already disarmed")
    }
}

impl Drop for ExportGuard<'_> {
    fn drop(&mut self) {
        if let Some(exported) = self.exported.take() {
            self.service
                .retain_panicked_export(self.token, exported, self.forced.take());
        }
    }
}

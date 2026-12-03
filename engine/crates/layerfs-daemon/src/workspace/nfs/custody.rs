//! The NFS route's kernel-half custody: a serving export, one a terminal
//! operation is tearing down, and one kept exactly as a terminal or attach
//! step left it.
//!
//! [`export`](super::export) owns the mount entry and the `Service` steps; the
//! types here are what an entry holds while an export lives, so status,
//! teardown and Force name one ownership model instead of two.
use super::super::{
    kernel::{bounded, Kernel},
    Service,
};
use layerfs_nfs::{Released, Server};
use layerfs_overlay::KernelMount;
use layerfs_protocol::daemon::{
    AbortDisposition, DetachDisposition, ForcedFacts, MountPhase, MountWork, ReadyMount,
    TeardownCustody, TeardownStage, WorkspaceToken,
};
use std::{fmt, sync::Arc};

/// A serving export and the mount the host client holds of it.
pub(crate) struct Exported {
    pub server: Arc<Server>,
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
    /// attempt stopped at its one client unmount, which the helper reported
    /// `Busy` while the host still listed the mount. The export and its
    /// receipt are held and the abort is written; only that detach is asked
    /// again (#538). Only `Busy` qualifies: a failed or interrupted helper
    /// proved nothing about the mount.
    pub(crate) fn restartable(&self) -> bool {
        self.exported.is_some()
            && self.ready.is_some()
            && self.stage == TeardownStage::Detach
            && self.forced.as_ref().is_some_and(|facts| {
                facts.abort == AbortDisposition::Written && facts.detach == DetachDisposition::Busy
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
            .finish()
    }
}
impl fmt::Debug for Exported {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Exported")
            .field("address", &self.server.local_addr())
            .field("mount", &self.mount)
            .field("held", &self.server.held())
            .finish()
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
            Kernel::Exported(exported) => Some(exported.server.held()),
            _ => None,
        }
    }
}

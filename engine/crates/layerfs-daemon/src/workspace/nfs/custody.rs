//! The NFS route's kernel half: one serving export, the only export state an
//! entry holds.
//!
//! [`export`](super::export) owns the mount entry and the `Service` steps. The
//! entry keeps its [`Exported`] from Attach until the export is stopped and
//! its engine mount revoked; a terminal step works on a clone, so an unmount
//! that is refused, unknown or unwinds leaves the entry's export exactly where
//! it was, as the FUSE route keeps its session.
use super::super::{kernel::Kernel, Service};
use layerfs_nfs::{Released, Server};
use layerfs_overlay::KernelMount;
use layerfs_protocol::daemon::{ReadyMount, WorkspaceToken};
use std::{fmt, sync::Arc};

/// A serving export and the mount the host client holds of it.
#[derive(Clone)]
pub(crate) struct Exported {
    pub server: Arc<Server>,
    pub mount: KernelMount,
    pub ready: ReadyMount,
    pub tracked: bool,
    /// The mount point was adopted (an explicit target): never removed.
    pub adopted: bool,
    /// The mount helper reported the mount and Ready was answered. False when
    /// that helper was killed at its deadline: it may have reached the
    /// kernel, so the export keeps serving and no unmount helper runs
    /// against it.
    pub settled: bool,
}
impl fmt::Debug for Exported {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Exported")
            .field("address", &self.server.local_addr())
            .field("mount", &self.mount)
            .field("held", &self.server.held())
            .field("fenced", &self.server.fenced())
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

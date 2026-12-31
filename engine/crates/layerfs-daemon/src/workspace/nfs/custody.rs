//! The NFS route's kernel half: one serving export, the only export state an
//! entry holds.
//!
//! [`export`](super::export) owns the mount entry and the `Service` steps. The
//! entry keeps its [`Exported`] from Attach until the export is stopped and
//! its engine mount revoked; a terminal step works on a clone, so an unmount
//! that is refused, unknown or unwinds leaves the entry's export exactly where
//! it was, as the FUSE route keeps its session.
use super::super::{kernel::Kernel, registry::bound, registry::Work, Failure, Service};
use layerfs_nfs::{Released, Server};
use layerfs_overlay::KernelMount;
use layerfs_protocol::daemon::{ReadyMount, WorkspaceToken};
use std::sync::Arc;

/// A serving export and the mount the host client holds of it.
pub(crate) struct Exported {
    pub(super) serving: Arc<super::export::ExportServing>,
    pub server: Server,
    pub mount: KernelMount,
    pub ready: ReadyMount,
    /// Whether Attach saw the mount in the host table. None means the
    /// helper timed out. Keep serving without claiming Ready or detaching.
    pub tracked: Option<bool>,
    /// An adopted mount point must never be removed.
    pub adopted: bool,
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
        Some(self.export_for(token, false).ok()??.server.held())
    }
    /// RPC calls and accept loop completion for in-process diagnostics.
    pub fn export_activity(&self, token: WorkspaceToken) -> Option<(u64, bool, bool)> {
        let export = self.export_for(token, false).ok()??;
        let server = &export.server;
        let calls = server.counters().iter().map(|count| count.calls).sum();
        Some((calls, server.exited(), server.joined()))
    }
    /// Observe the export under the registry lock. Flush, diagnostics and
    /// invalidation use this same generation outside that lock.
    pub(super) fn export_for(
        &self,
        token: WorkspaceToken,
        idle_only: bool,
    ) -> Result<Option<Arc<Exported>>, Failure> {
        let entries = self.entries.lock().map_err(|_| Failure::Poisoned)?;
        let value = bound(&entries, token)?;
        Ok(match &value.kernel {
            Kernel::Exported(exported) if !idle_only || value.work == Work::Idle => {
                Some(exported.clone())
            }
            _ => None,
        })
    }
}

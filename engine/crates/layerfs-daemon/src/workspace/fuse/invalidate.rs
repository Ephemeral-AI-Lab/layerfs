//! Kernel cache invalidation after a Commit installed a root other than the
//! Workspace's own (a clean merge, or a merge with markers). The FUSE contract
//! skips invalidation only for an install that changes nothing the kernel
//! showed; this one sends it before the caller's answer.
use super::super::{Failure, Service};
use crate::store::BoundWorkspace;
use crate::store::{Stale, StaleError};
use layerfs_content::ObjectId;
use layerfs_overlay::{Rebound, CHANGED_ROWS};
use layerfs_protocol::daemon::{ControlCode, WorkspaceToken};

impl Service {
    /// Visits what an install made stale, and moves the names this Workspace
    /// keeps of its files and folders along, a window of them in one job: a
    /// status lists its changes by them, and none until all were moved.
    pub(crate) fn follow_install(
        &self,
        workspace: &BoundWorkspace,
        shown: ObjectId,
        installed: ObjectId,
        mut visit: impl FnMut(&Stale<'_>) -> std::io::Result<()>,
    ) -> Result<(), Failure> {
        let mut window = Vec::new();
        let follow = |window: &mut Vec<Rebound>, last| {
            let window = std::mem::take(window);
            self.job(workspace.route(), |client, route| {
                client.rebind_places(route, window, last)
            })
        };
        let walked = workspace.stale_after_install(shown, installed, |stale| {
            visit(&stale)?;
            if let Stale::Entry {
                parent,
                name,
                before,
                after,
            } = stale
            {
                let name = name.as_bytes().to_vec();
                window.push(Rebound {
                    parent,
                    name,
                    before,
                    after,
                });
            }
            if window.len() < CHANGED_ROWS {
                return Ok(());
            }
            follow(&mut window, false)
                .map_err(|failure| std::io::Error::other(format!("{failure:?}")))
        });
        walked.map_err(|_: StaleError| {
            Failure::Rejected(
                ControlCode::Unknown,
                "kernel cache invalidation after a merged install failed",
            )
        })?;
        follow(&mut window, true)
    }

    /// One notification per changed inode and per rebound name the Workspace
    /// showed. A Workspace with no kernel connection has nothing cached.
    pub(crate) fn invalidate(
        &self,
        token: WorkspaceToken,
        workspace: &BoundWorkspace,
        shown: ObjectId,
        installed: ObjectId,
    ) -> Result<(), Failure> {
        // An NFS client holds no invalidation channel: the export closes its
        // descriptors of the replaced tree and refreshes the stale inodes the
        // client may cache through the mount point.
        if self.installed_export(token, workspace, shown, installed)? {
            return Ok(());
        }
        #[cfg(target_os = "linux")]
        {
            use super::super::registry::bound;
            let invalidator = {
                let entries = self.entries.lock().map_err(|_| Failure::Poisoned)?;
                bound(&entries, token)?
                    .kernel
                    .session()
                    .and_then(|session| session.invalidator())
            };
            let Some(invalidator) = invalidator else {
                return Ok(());
            };
            let visit = |stale: &Stale<'_>| match stale {
                Stale::Inode(serial) => invalidator.inode(*serial),
                Stale::Entry { parent, name, .. } => invalidator.entry(*parent, name),
            };
            self.follow_install(workspace, shown, installed, visit)
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (token, workspace, shown, installed);
            Ok(())
        }
    }
}

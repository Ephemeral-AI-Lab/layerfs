//! Kernel cache invalidation around a Commit that installs a root other than
//! the Workspace's own (a clean merge, or a merge with markers). The FUSE
//! contract skips invalidation only for an install that changes nothing the
//! kernel showed; this one sends it before the caller's answer. What the
//! Commit tells the kernel before the install is its own (`Notices`).
use super::super::{Failure, Service};
use crate::store::{Announced, BoundWorkspace, KernelNotices};
use layerfs_content::ObjectId;
use layerfs_protocol::daemon::WorkspaceToken;
use std::sync::Arc;
#[cfg(target_os = "linux")]
use {layerfs_fuse::session::Invalidator, std::collections::BTreeSet, std::io};

/// Changed inodes one owner job looks up in the kernel's references.
#[cfg(target_os = "linux")]
const LOOKUP_WINDOW: usize = 512;

/// The notifications a Commit sends before its install (store-service
/// `commit/live.rs`).
#[cfg(target_os = "linux")]
struct Notices(Invalidator);
#[cfg(target_os = "linux")]
impl KernelNotices for Notices {
    fn entry(&self, parent: u64, name: &[u8]) -> io::Result<()> {
        self.0.entry_bytes(parent, name)
    }
    fn expire(&self, parent: u64, name: &[u8]) -> io::Result<()> {
        self.0.expire(parent, name)
    }
    fn answered(&self, folder: u64) -> io::Result<()> {
        self.0.answered(folder)
    }
    fn attributes(&self, serial: u64) -> io::Result<()> {
        self.0.attributes(serial)
    }
}

/// The inode notifications of one install, in windows.
#[cfg(target_os = "linux")]
struct Changed<'a> {
    workspace: &'a BoundWorkspace,
    invalidator: &'a Invalidator,
    window: Vec<u64>,
    /// As `window`, of inodes the install removed.
    removed: Vec<u64>,
    /// The folders whose answers from before the install are all taken in.
    answered: BTreeSet<u64>,
}
#[cfg(target_os = "linux")]
impl Changed<'_> {
    fn inode(&mut self, serial: u64) -> io::Result<()> {
        self.window.push(serial);
        if self.window.len() == LOOKUP_WINDOW {
            self.send()?;
        }
        Ok(())
    }
    /// An inode the install removed: only its pages are left to drop, and no
    /// answer on its way can bring one.
    fn removed(&mut self, serial: u64) -> io::Result<()> {
        self.removed.push(serial);
        if self.removed.len() == LOOKUP_WINDOW {
            self.send_removed()?;
        }
        Ok(())
    }
    fn send_removed(&mut self) -> io::Result<()> {
        let window = std::mem::take(&mut self.removed);
        let known = (self.workspace.kernel_lookups(window)).map_err(io::Error::other)?;
        for serial in known.serials {
            self.invalidator.inode(serial)?;
        }
        Ok(())
    }
    /// One notification per inode of the window the kernel references,
    /// after the answers that may still bring one of them with its old
    /// attributes. An inode nothing references is in no kernel cache, and a
    /// LOOKUP decided from now on answers from the installed root.
    fn send(&mut self) -> io::Result<()> {
        let window = std::mem::take(&mut self.window);
        let known = (self.workspace.kernel_lookups(window)).map_err(io::Error::other)?;
        for folder in known.folders {
            if self.answered.insert(folder) {
                self.invalidator.answered(folder)?;
            }
        }
        for serial in known.serials {
            self.invalidator.inode(serial)?;
        }
        Ok(())
    }
}

impl Service {
    /// What a Commit of this Workspace can tell the kernel before its
    /// install; `None` without a serving kernel connection.
    pub(crate) fn kernel_notices(&self, token: WorkspaceToken) -> Option<Arc<dyn KernelNotices>> {
        #[cfg(target_os = "linux")]
        {
            let entries = self.entries.lock().ok()?;
            let binding = super::super::registry::bound(&entries, token).ok()?;
            let invalidator = binding.kernel.session()?.invalidator()?;
            Some(Arc::new(Notices(invalidator)))
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = token;
            None
        }
    }
    /// One notification per changed inode the kernel references and per
    /// rebound name the Workspace showed ([`Changed::send`]). A Workspace
    /// with no kernel connection has nothing cached. `announced` is what the
    /// Commit read of the two roots before the install; without it they are
    /// compared here.
    pub(crate) fn invalidate(
        &self,
        token: WorkspaceToken,
        workspace: &BoundWorkspace,
        (shown, installed): (ObjectId, ObjectId),
        announced: Option<&Announced>,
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
            use crate::store::Stale;
            use layerfs_protocol::daemon::ControlCode;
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
            let mut changed = Changed {
                workspace,
                invalidator: &invalidator,
                window: Vec::new(),
                removed: Vec::new(),
                answered: BTreeSet::new(),
            };
            let tell = |stale: Stale<'_>| match stale {
                Stale::Inode(serial) => changed.inode(serial),
                Stale::Removed(serial) => changed.removed(serial),
                Stale::Entry { parent, name } => invalidator.entry(parent, name),
            };
            let told = match announced {
                Some(announced) => announced.stale(tell).is_ok(),
                None => (workspace.stale_after_install(shown, installed, tell)).is_ok(),
            };
            if !told || changed.send().is_err() || changed.send_removed().is_err() {
                return Err(Failure::Rejected(
                    ControlCode::Unknown,
                    "kernel cache invalidation after a merged install failed",
                ));
            }
            Ok(())
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (token, workspace, shown, installed, announced);
            Ok(())
        }
    }
}

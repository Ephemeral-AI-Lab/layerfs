//! Kernel cache invalidation around a Commit that installs a root other than
//! the Workspace's own (a clean merge, or a merge with markers). The FUSE
//! contract skips invalidation only for an install that changes nothing the
//! kernel showed; this one sends it before the caller's answer. What the
//! Commit tells the kernel before the install is its own (`Notices`).
use super::super::{Failure, Service};
use crate::store::{Announced, BoundWorkspace, KernelNotices, Stale, StaleError};
use layerfs_content::ObjectId;
use layerfs_overlay::{Rebound, CHANGED_ROWS};
use layerfs_protocol::daemon::{ControlCode, WorkspaceToken};
use std::sync::Arc;
#[cfg(target_os = "linux")]
use {layerfs_fuse::session::Invalidator, std::collections::BTreeSet, std::io};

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

#[cfg(target_os = "linux")]
const LOOKUP_WINDOW: usize = 512;

#[cfg(target_os = "linux")]
struct Changed<'a> {
    service: &'a Service,
    workspace: &'a BoundWorkspace,
    invalidator: &'a Invalidator,
    inodes: Vec<u64>,
    removed: Vec<u64>,
    /// Folders already synchronized by an `entry` invalidation during this
    /// install (in Linux VFS `inval_entry` holds the parent's `inode_lock`).
    entries_sent: BTreeSet<u64>,
    last_entry_parent: Option<u64>,
    answered: BTreeSet<u64>,
}
#[cfg(target_os = "linux")]
impl Changed<'_> {
    fn flush_inodes(&mut self) -> io::Result<()> {
        let mut rest = std::mem::take(&mut self.inodes);
        while !rest.is_empty() {
            let chunk = if rest.len() <= LOOKUP_WINDOW {
                std::mem::take(&mut rest)
            } else {
                rest.drain(..LOOKUP_WINDOW).collect()
            };
            let known = (self.workspace.kernel_lookups(chunk)).map_err(io::Error::other)?;
            for folder in known.folders {
                if !self.entries_sent.contains(&folder) && self.answered.insert(folder) {
                    self.invalidator.answered(folder)?;
                }
            }
            for serial in known.serials {
                self.invalidator.inode(serial)?;
            }
        }
        Ok(())
    }
    fn flush_removed(&mut self) -> io::Result<()> {
        let mut rest = std::mem::take(&mut self.removed);
        while !rest.is_empty() {
            let chunk = if rest.len() <= LOOKUP_WINDOW {
                std::mem::take(&mut rest)
            } else {
                rest.drain(..LOOKUP_WINDOW).collect()
            };
            let known = self
                .service
                .job(self.workspace.route(), |client, route| {
                    client.kernel_lookup_serials(route, chunk)
                })
                .map_err(|failure| io::Error::other(format!("{failure:?}")))?;
            for serial in known {
                self.invalidator.inode(serial)?;
            }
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

    fn follow_announced(
        &self,
        workspace: &BoundWorkspace,
        announced: &Announced,
        mut visit: impl FnMut(&Stale<'_>) -> std::io::Result<()>,
    ) -> Result<(), Failure> {
        let mut window = Vec::new();
        let follow = |window: &mut Vec<Rebound>, last| {
            let window = std::mem::take(window);
            self.job(workspace.route(), |client, route| {
                client.rebind_places(route, window, last)
            })
        };
        let walked = announced.stale(|stale| {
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
        walked.map_err(|_| {
            Failure::Rejected(
                ControlCode::Unknown,
                "kernel cache invalidation after a merged install failed",
            )
        })?;
        follow(&mut window, true)
    }

    /// One notification per changed child entry BEFORE every changed inode the
    /// kernel references, keeping `#1961`'s `rebind_places` in sync.
    pub(crate) fn invalidate(
        &self,
        token: WorkspaceToken,
        workspace: &BoundWorkspace,
        (shown, installed): (ObjectId, ObjectId),
        announced: Option<&Announced>,
    ) -> Result<(), Failure> {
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
            let mut changed = Changed {
                service: self,
                workspace,
                invalidator: &invalidator,
                inodes: Vec::new(),
                removed: Vec::new(),
                entries_sent: BTreeSet::new(),
                last_entry_parent: None,
                answered: BTreeSet::new(),
            };
            let visit = |stale: &Stale<'_>| match stale {
                Stale::Inode(serial) => {
                    changed.inodes.push(*serial);
                    Ok(())
                }
                Stale::Removed(serial) => {
                    changed.removed.push(*serial);
                    Ok(())
                }
                Stale::Entry { parent, name, .. } => {
                    if changed.last_entry_parent != Some(*parent) {
                        changed.last_entry_parent = Some(*parent);
                        changed.entries_sent.insert(*parent);
                    }
                    invalidator.entry(*parent, name)
                }
            };
            match announced {
                Some(announced) => self.follow_announced(workspace, announced, visit)?,
                None => self.follow_install(workspace, shown, installed, visit)?,
            }
            if changed.flush_inodes().is_err() || changed.flush_removed().is_err() {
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

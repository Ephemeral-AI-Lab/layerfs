//! Lock-free-of-SQLite concurrent read-side kernel visits over untouched files.
//!
//! Callers hold the Workspace outer `RwLock` in read mode, so no mutation,
//! install, revoke, capture, or close can run concurrently. Every precondition
//! failure returns `None` without mutating any state, letting the caller fall
//! back to the exclusive owner path for exact error or overlay-row handling.
use crate::{
    custody::file::mint_owner_global, db::integer, inode, namespace::touched::Touched,
    open::sharded::ShardedCustody, BaseSource, InodeKind, KernelDecision, KernelMount,
    KernelObservation, LocalRead, Overlay, OverlayResult, SourceRows, WorkspaceState,
};
use std::sync::{Arc, RwLock};

/// Read-only snapshot of Workspace state plus shared sharded custody,
/// refreshed under the Workspace outer write lock after exclusive jobs.
#[derive(Clone)]
pub struct ConcurrentView {
    identity: u64,
    workspace: Option<WorkspaceState>,
    mount: Option<(KernelMount, bool)>,
    naming: bool,
    orphan_seen: bool,
    digest_active: bool,
    clean: bool,
    custody: Arc<ShardedCustody>,
    touched: Arc<RwLock<Touched>>,
}

impl Overlay {
    /// Refreshes the concurrent read view from this exclusive owner state.
    /// A quarantined engine has no concurrent view.
    pub fn concurrent_view(&self) -> Option<ConcurrentView> {
        if self.quarantined() {
            return None;
        }
        let open = self.open.borrow();
        let naming = !open.naming.rows.is_empty();
        let digest_active = !open.digests.rows.is_empty();
        let mount = open.mount;
        let custody = open.shared.clone();
        drop(open);
        let clean = self.touched.read().is_ok_and(|t| t.none());
        Some(ConcurrentView {
            identity: self.identity,
            workspace: self.workspace.get(),
            mount,
            naming,
            orphan_seen: self.orphan_seen.get(),
            digest_active,
            clean,
            custody,
            touched: self.touched.clone(),
        })
    }
}

impl ConcurrentView {
    #[inline]
    fn live_mount(&self, mount: KernelMount) -> Option<WorkspaceState> {
        let state = self.workspace?;
        if state.closed {
            return None;
        }
        let (held, revoked) = self.mount?;
        (!revoked && held == mount).then_some(state)
    }

    #[inline]
    fn attached_mount(&self, mount: KernelMount) -> Option<WorkspaceState> {
        let state = self.workspace?;
        let (held, revoked) = self.mount?;
        (!revoked && held == mount).then_some(state)
    }

    /// Whether this inode may have local rows and therefore needs the
    /// exclusive SQLite path. `Touched` has no false negatives; a poisoned
    /// snapshot is conservatively treated as touched.
    #[inline]
    pub fn inode_is_touched(&self, serial: u64) -> bool {
        integer(serial)
            .ok()
            .is_none_or(|key| !self.inode_untouched(key))
    }

    #[inline]
    fn inode_untouched(&self, serial_key: i64) -> bool {
        if self.clean {
            return true;
        }
        self.touched
            .read()
            .is_ok_and(|touched| !touched.inode(serial_key))
    }

    #[inline]
    fn lookup_untouched(&self, parent_key: i64, name: &[u8]) -> bool {
        if self.clean {
            return true;
        }
        self.touched
            .read()
            .is_ok_and(|touched| !touched.inode(parent_key) && !touched.name(parent_key, name))
    }

    #[inline]
    fn visit_source(&self, state: WorkspaceState) -> Option<BaseSource> {
        Some(BaseSource {
            engine: self.identity,
            owner: mint_owner_global().ok()?,
            class: 3,
            root: state.base_root,
            installed: state.installed,
        })
    }

    /// Concurrent LOOKUP or GETATTR on untouched base inodes.
    pub fn try_observe_kernel_visit<T>(
        &self,
        mount: KernelMount,
        serial: u64,
        handle: Option<u64>,
        lookup: Option<&[u8]>,
        decide: impl FnOnce(SourceRows<'_>, BaseSource) -> OverlayResult<KernelDecision<T>>,
    ) -> Option<KernelObservation<T>> {
        let state = self.live_mount(mount)?;
        if lookup.is_some() && self.naming {
            return None;
        }
        let serial_key = integer(serial).ok()?;
        match lookup {
            Some(name) => {
                if !self.lookup_untouched(serial_key, name) {
                    return None;
                }
            }
            None => {
                if !self.inode_untouched(serial_key) {
                    return None;
                }
            }
        }
        match handle {
            Some(h) => {
                if !self.custody.has_file(mount.owner, serial, h) {
                    return None;
                }
            }
            None => {
                if !self.custody.has_kernel(serial) {
                    return None;
                }
            }
        }
        let source = self.visit_source(state)?;
        let rows = SourceRows::empty(source, state);
        let (decision, inode) = match decide(rows, source).ok()? {
            KernelDecision::Needs(value) => {
                return Some(KernelObservation {
                    decision: Some(value),
                    result: Ok(None),
                    open_candidate: None,
                    directory_candidate: None,
                });
            }
            KernelDecision::Finished { inode, value } => (value, inode),
        };
        let Some(inode) = inode else {
            return Some(KernelObservation {
                decision: Some(decision),
                result: Ok(None),
                open_candidate: None,
                directory_candidate: None,
            });
        };
        inode::check(&inode).ok()?;
        if let Some(name) = lookup {
            if inode.nlink == 0 && inode.serial != mount.root {
                return None;
            }
            let child_key = integer(inode.serial).ok()?;
            if !self.inode_untouched(child_key) {
                return None;
            }
            self.custody
                .concurrent_add_lookup(inode.serial, mint_owner_global)
                .ok()?;
            if inode.kind == InodeKind::Directory {
                self.custody
                    .concurrent_set_parent(mount.owner, inode.serial, serial, name);
            }
        } else if inode.serial != serial {
            return None;
        }
        Some(KernelObservation {
            decision: Some(decision),
            result: Ok(None),
            open_candidate: None,
            directory_candidate: None,
        })
    }

    /// Concurrent OPEN of an untouched regular file on a non-writeback mount.
    pub fn try_open_kernel_visit<T>(
        &self,
        mount: KernelMount,
        request: u64,
        serial: u64,
        writable: bool,
        decide: impl FnOnce(SourceRows<'_>, BaseSource) -> OverlayResult<KernelDecision<T>>,
    ) -> Option<KernelObservation<T>> {
        let state = self.live_mount(mount)?;
        if self.naming || self.orphan_seen {
            return None;
        }
        let serial_key = integer(serial).ok()?;
        if !self.inode_untouched(serial_key) || !self.custody.has_kernel(serial) {
            return None;
        }
        let source = self.visit_source(state)?;
        let rows = SourceRows::empty(source, state);
        let (decision, inode) = match decide(rows, source).ok()? {
            KernelDecision::Needs(value) => {
                return Some(KernelObservation {
                    decision: Some(value),
                    result: Ok(None),
                    open_candidate: None,
                    directory_candidate: None,
                });
            }
            KernelDecision::Finished { inode, value } => (value, inode),
        };
        let Some(inode) = inode else {
            return Some(KernelObservation {
                decision: Some(decision),
                result: Ok(None),
                open_candidate: None,
                directory_candidate: None,
            });
        };
        inode::check(&inode).ok()?;
        if inode.serial != serial || inode.kind != InodeKind::File {
            return None;
        }
        let owner = mint_owner_global().ok()?;
        let key = super::file::kernel_request(request);
        let file = self
            .custody
            .concurrent_retain_file(self.identity, mount.owner, key, serial, writable, owner)
            .ok()?;
        Some(KernelObservation {
            decision: Some(decision),
            result: Ok(None),
            open_candidate: Some(file),
            directory_candidate: None,
        })
    }

    /// Concurrent READ / READLINK visit on an untouched, orphan-free inode.
    pub fn try_read_kernel_visit(
        &self,
        mount: KernelMount,
        serial: u64,
        handle: Option<u64>,
    ) -> Option<OverlayResult<([u8; 32], Option<LocalRead>)>> {
        let state = self.live_mount(mount)?;
        if self.orphan_seen {
            return None;
        }
        let serial_key = integer(serial).ok()?;
        if !self.inode_untouched(serial_key) {
            return None;
        }
        match handle {
            Some(h) => {
                if !self.custody.has_file(mount.owner, serial, h) {
                    return None;
                }
            }
            None => {
                if !self.custody.has_kernel(serial) {
                    return None;
                }
            }
        }
        Some(Ok((state.base_root, None)))
    }

    /// Concurrent RELEASE of a file handle on an untouched, non-writeback,
    /// orphan-free Workspace. Any active digest keeps RELEASE on the exclusive
    /// path, whose final close finishes or discards that digest.
    pub fn try_close_kernel_file(
        &self,
        mount: KernelMount,
        serial: u64,
        handle: u64,
    ) -> Option<OverlayResult<()>> {
        let _state = self.attached_mount(mount)?;
        if self.digest_active || self.naming || self.orphan_seen {
            return None;
        }
        let serial_key = integer(serial).ok()?;
        if !self.inode_untouched(serial_key) {
            return None;
        }
        self.custody
            .concurrent_close_kernel_file(mount.owner, serial, handle)
            .ok()
            .map(Ok)
    }

    /// Concurrent FORGET of an untouched, non-writeback, orphan-free inode.
    pub fn try_forget_kernel_owner(
        &self,
        mount: KernelMount,
        serial: u64,
        count: u64,
        expected_owner: Option<u64>,
    ) -> Option<OverlayResult<()>> {
        if count == 0 {
            return None;
        }
        let _state = self.attached_mount(mount)?;
        if self.naming || self.orphan_seen {
            return None;
        }
        let serial_key = integer(serial).ok()?;
        if !self.inode_untouched(serial_key) {
            return None;
        }
        self.custody
            .concurrent_forget_owner(mount, serial, count, expected_owner)
            .ok()
            .map(Ok)
    }
}

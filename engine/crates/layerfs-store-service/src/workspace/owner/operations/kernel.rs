//! Direct kernel visits and ownership changes on the Workspace connection.
use super::super::{jobs::Context, state::RetainedKernelRequest};
use crate::{OwnerClient, OwnerError, ServiceClass};
use layerfs_overlay::{
    KernelCookieOffer, KernelDirectoryAttribute, KernelDirectoryAttributeCandidate,
    KernelDirectoryAttributeScope, KernelMount,
};
use layerfs_vfs::Route;
use layerfs_vfs::{KernelDataVisit, KernelDirectoryVisit, KernelMutationVisit, KernelReadVisit};
use std::sync::Arc;
impl OwnerClient {
    pub fn kernel_mount(
        &self,
        route: Route,
        root: u64,
    ) -> Result<layerfs_overlay::KernelMount, OwnerError> {
        self.kernel_mount_named(route, root, false)
    }
    /// A kernel mount that, with `names` (a writeback mount), records the
    /// kernel's names of the regular files it references
    /// (`Overlay::create_kernel_mount_named`).
    pub fn kernel_mount_named(
        &self,
        route: Route,
        root: u64,
        names: bool,
    ) -> Result<layerfs_overlay::KernelMount, OwnerError> {
        self.call(route, ServiceClass::General, None, move |db| {
            db.create_kernel_mount_named(root, names)
        })
    }
    pub fn kernel_close_file(
        &self,
        route: Route,
        mount: KernelMount,
        serial: u64,
        handle: u64,
    ) -> Result<(), OwnerError> {
        self.call(route, ServiceClass::General, None, move |db| {
            db.kernel_close_file(mount, serial, handle)
        })
    }
    pub fn kernel_observe_visit(
        &self,
        route: Route,
        job: Box<KernelReadVisit>,
    ) -> Result<std::sync::Arc<layerfs_vfs::KernelReadOutcome>, OwnerError> {
        self.call(route, ServiceClass::General, None, move |db| {
            Ok(Arc::new(job.perform(db)))
        })
    }
    pub fn kernel_read_visit(
        &self,
        route: Route,
        job: Box<KernelDataVisit>,
    ) -> Result<std::sync::Arc<layerfs_vfs::KernelWindow>, OwnerError> {
        self.call(route, ServiceClass::General, None, move |db| {
            job.perform(db).map(Arc::new)
        })
    }
    pub fn kernel_mutate_visit(
        &self,
        route: Route,
        job: Box<KernelMutationVisit>,
    ) -> Result<std::sync::Arc<layerfs_vfs::KernelMutationOutcome>, OwnerError> {
        self.call(route, ServiceClass::Mutation, None, move |db| {
            Ok(Arc::new(job.perform(db)))
        })
    }
    pub fn kernel_forget(
        &self,
        route: Route,
        mount: KernelMount,
        serial: u64,
        count: u64,
    ) -> Result<(), OwnerError> {
        self.kernel_forget_owner(route, mount, serial, count, None)
    }
    pub fn kernel_forget_owner(
        &self,
        route: Route,
        mount: KernelMount,
        serial: u64,
        count: u64,
        lookup_owner: Option<u64>,
    ) -> Result<(), OwnerError> {
        self.call(route, ServiceClass::General, None, move |db| {
            db.kernel_forget_owner(mount, serial, count, lookup_owner)
        })
    }
    pub fn kernel_retained_mount(
        &self,
        route: Route,
    ) -> Result<Option<layerfs_overlay::KernelMount>, OwnerError> {
        self.call(route, ServiceClass::General, None, move |db| {
            db.retained_kernel_mount()
        })
    }
    pub fn kernel_state(
        &self,
        route: Route,
        mount: KernelMount,
    ) -> Result<layerfs_overlay::KernelMountState, OwnerError> {
        self.call(route, ServiceClass::General, None, move |db| {
            db.kernel_mount_state(mount)
        })
    }
    pub fn kernel_revoke(&self, route: Route, mount: KernelMount) -> Result<(), OwnerError> {
        let shared = match &self.context {
            Context::Roster(pool) => {
                return pool.client(route.namespace())?.kernel_revoke(route, mount)
            }
            Context::Workspace(shared) => shared,
        };
        self.call(route, ServiceClass::General, None, move |db| {
            db.revoke_kernel_mount(mount)
        })?;
        // A mount revoked with no pending reply ticket cannot hold a Capture.
        // When a ticket is still pending, keep the refusal only until none is:
        // an orphaned ticket stays refused, while an unrelated local ticket
        // clears the mark as soon as its reply attempt is recorded.
        if shared.route.get() == Some(&route) {
            let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
            let pending = state
                .db
                .as_deref()
                .is_some_and(|db| db.reply_tickets_pending());
            match (state.kernel_request_retained, pending) {
                (RetainedKernelRequest::None, _) => {}
                (_, false) => {
                    state.kernel_request_retained = RetainedKernelRequest::None;
                    drop(state);
                    shared.changed.notify_all();
                }
                (RetainedKernelRequest::Live, true) => {
                    state.kernel_request_retained = RetainedKernelRequest::RevokedPending;
                }
                (RetainedKernelRequest::RevokedPending, true) => {}
            }
        }
        Ok(())
    }
    /// Records that a kernel request was retained or panicked: a Capture
    /// waiting for the reply attempt it owes is refused at its next check.
    /// Not a job: nothing ran, and no outcome is answered.
    pub fn kernel_request_retained(&self, route: Route) {
        let shared = match &self.context {
            Context::Roster(pool) => {
                if let Ok(client) = pool.client(route.namespace()) {
                    client.kernel_request_retained(route);
                }
                return;
            }
            Context::Workspace(shared) => shared,
        };
        if shared.route.get() != Some(&route) {
            return;
        }
        let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
        state.kernel_request_retained = RetainedKernelRequest::Live;
        drop(state);
        shared.changed.notify_all();
    }
    pub fn kernel_directory_visit(
        &self,
        route: Route,
        visit: KernelDirectoryVisit,
    ) -> Result<std::sync::Arc<layerfs_vfs::KernelDirectoryWindow>, OwnerError> {
        self.call(route, ServiceClass::General, None, move |db| {
            visit.perform(db).map(Arc::new)
        })
    }
    pub fn kernel_directory_attributes(
        &self,
        route: Route,
        scope: KernelDirectoryAttributeScope,
        candidates: Vec<KernelDirectoryAttributeCandidate>,
    ) -> Result<Vec<KernelDirectoryAttribute>, OwnerError> {
        self.call(route, ServiceClass::General, None, move |db| {
            db.read_kernel_directory_attributes(scope, &candidates)
        })
    }
    pub fn kernel_directory_publish(
        &self,
        route: Route,
        offer: KernelCookieOffer,
        names: Vec<Vec<u8>>,
    ) -> Result<(), OwnerError> {
        self.call(route, ServiceClass::General, None, move |db| {
            db.publish_kernel_cookies(&offer, &names)
        })
    }
    pub fn kernel_directory_close(
        &self,
        route: Route,
        mount: KernelMount,
        serial: u64,
        handle: u64,
    ) -> Result<(), OwnerError> {
        self.call(route, ServiceClass::General, None, move |db| {
            db.close_kernel_directory(mount, serial, handle)
        })
    }
    /// The files the attached mount holds open for writing
    /// (`Overlay::writable_kernel_files`), each with the names the kernel
    /// gave it (`Overlay::kernel_names`), in one job: a writeback mount's
    /// dirty pages belong to these files only. A file with no name has an
    /// empty list. A Commit's listing (`commit`) first starts the watch its
    /// capture checks (`Overlay::watch_renames`).
    pub fn writable_kernel_names(
        &self,
        route: Route,
        commit: bool,
    ) -> Result<Vec<layerfs_overlay::KernelNames>, OwnerError> {
        self.call(route, ServiceClass::General, None, move |db| {
            if commit {
                db.watch_renames()?;
            }
            let open = db.writable_kernel_files()?;
            let mut named = db.kernel_names(&open)?.into_iter().peekable();
            Ok(open
                .into_iter()
                .map(
                    |serial| match named.next_if(|names| names.serial == serial) {
                        Some(names) => names,
                        None => layerfs_overlay::KernelNames {
                            serial,
                            paths: Vec::new(),
                        },
                    },
                )
                .collect())
        })
    }
    /// Every serial the attached mount holds a writable kernel handle of
    /// (`Overlay::kernel_write_handles`).
    pub fn kernel_write_handles(&self, route: Route) -> Result<Vec<u64>, OwnerError> {
        self.call(route, ServiceClass::General, None, move |db| {
            db.kernel_write_handles()
        })
    }
    /// Each serial's link count as the live view's local rows hold it, in
    /// order; `None` for one with no local row.
    pub fn link_counts(
        &self,
        route: Route,
        serials: Vec<u64>,
    ) -> Result<Vec<Option<u64>>, OwnerError> {
        self.call(route, ServiceClass::General, None, move |db| {
            serials
                .iter()
                .map(|&serial| Ok(db.inode(serial)?.map(|inode| inode.nlink)))
                .collect()
        })
    }
    /// The entries to invalidate so the kernel can release `serials`
    /// (`Overlay::kernel_release_entries`).
    pub fn kernel_release_entries(
        &self,
        route: Route,
        serials: Vec<u64>,
    ) -> Result<Option<layerfs_overlay::KernelEntries>, OwnerError> {
        self.call(route, ServiceClass::General, None, move |db| {
            db.kernel_release_entries(&serials)
        })
    }
    /// The names the kernel gave each of `serials` that has one
    /// (`Overlay::kernel_names`).
    pub fn kernel_names(
        &self,
        route: Route,
        serials: Vec<u64>,
    ) -> Result<Vec<layerfs_overlay::KernelNames>, OwnerError> {
        self.call(route, ServiceClass::General, None, move |db| {
            db.kernel_names(&serials)
        })
    }
    /// The serials of one window of `serials` the attached mount references
    /// (`Overlay::kernel_referenced`).
    pub fn kernel_referenced(
        &self,
        route: Route,
        serials: Vec<u64>,
    ) -> Result<Vec<u64>, OwnerError> {
        self.call(route, ServiceClass::General, None, move |db| {
            db.kernel_referenced(&serials)
        })
    }
}

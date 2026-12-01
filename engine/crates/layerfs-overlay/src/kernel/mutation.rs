//! One kernel mutation transaction: its publication together with the kernel
//! lookup and open custody that the mutation's own reply hands to the kernel.
use crate::{
    db::integer, Changes, KernelApplied, KernelEffect, KernelLink, KernelMount, Overlay,
    OverlayError, OverlayResult,
};

/// Longest parent chain one cycle check reads: the canonical component limit
/// plus the root. A window of one job, not a namespace depth limit.
const ANCESTRY_STEPS: usize = 257;

impl Overlay {
    /// The kernel custody an applied reply hands over, inside the publishing
    /// transaction: the entry's lookup reference and a created file's
    /// descriptor, keyed by the request that receives them.
    pub(crate) fn kernel_effect(
        &self,
        mount: KernelMount,
        request: [u8; 8],
        changes: &Changes,
        effect: KernelEffect,
        publication: crate::Publication,
    ) -> OverlayResult<KernelApplied> {
        let (serial, parent, directory, open) = match effect {
            KernelEffect::None => {
                return Ok(KernelApplied {
                    publication,
                    file: None,
                })
            }
            KernelEffect::Entry {
                serial,
                parent,
                directory,
            } => (serial, parent, directory, None),
            KernelEffect::Open {
                serial,
                parent,
                writable,
            } => (serial, parent, false, Some(writable)),
        };
        if !changes.inodes.iter().any(|inode| {
            inode.serial == serial
                && inode.nlink != 0
                && (inode.kind == crate::InodeKind::Directory) == directory
        }) {
            return Err(OverlayError::Invalid("kernel entry final"));
        }
        // An inode this job created has no kernel reference yet: its row is
        // inserted without a read, and a duplicate is a definite failure.
        let created = changes.created == Some(serial);
        // A descriptor's row names the mount and the kernel request that
        // receives it.
        let (kernel, key) = (Some(mount.owner), i64::from_be_bytes(request));
        let file = match (created, open) {
            (true, Some(writable)) => {
                if let Some(file) = self.open.borrow().files.retained((mount.owner, key)) {
                    Some(file)
                } else {
                    // One custody row write covers the lookup and the descriptor.
                    self.insert_kernel_lookup_row(mount, serial, false, 1)?;
                    let file = self.retain_file_row(kernel, key, serial, writable)?;
                    self.file_ref(integer(serial)?, crate::ReferenceKind::Lookup, true)?;
                    self.file_ref(integer(serial)?, crate::ReferenceKind::File, true)?;
                    Some(file)
                }
            }
            (true, None) => {
                self.insert_kernel_lookup(mount, serial, false, 1)?;
                None
            }
            (false, open) => {
                self.add_kernel_lookup(mount, serial)?;
                open.map(|writable| self.retain_file(kernel, key, serial, writable))
                    .transpose()?
            }
        };
        // The one binding this job published for the entry.
        let name = changes.directory_entries.iter().find(|entry| {
            entry.parent == parent
                && matches!(entry.binding, crate::Binding::Bound { serial: bound, .. } if bound == serial)
        });
        if directory {
            let name = name
                .map(|entry| entry.name.as_slice())
                .ok_or(OverlayError::Invalid("kernel entry binding"))?;
            self.set_kernel_parent(mount, serial, parent, name)?;
        } else if let Some(entry) = name.filter(|_| {
            changes
                .inodes
                .iter()
                .any(|inode| inode.serial == serial && inode.kind == crate::InodeKind::File)
        }) {
            self.note_kernel_name(mount, serial, parent, &entry.name)?;
        }
        Ok(KernelApplied { publication, file })
    }
    /// Prepares kernel custody before `apply_checked` runs in the same
    /// transaction: retires synthetic kernel references on a detached
    /// (`nlink == 0`) inode ahead of `detach_orphan`, and opens a created
    /// regular file's descriptor ahead of `follow_digests`.
    pub fn prepare_kernel_mutation(
        &self,
        mount: KernelMount,
        request: [u8; 8],
        changes: &Changes,
        effect: KernelEffect,
        retire_unlinked: bool,
        unlinked_handle: Option<u64>,
    ) -> OverlayResult<()> {
        if retire_unlinked {
            if let Some(serial) = changes.detached {
                let key = integer(serial)?;
                self.open.borrow_mut().digests.remove(key);
                if let Some(handle) = unlinked_handle {
                    if let Ok(file) = self.kernel_file_row(mount, serial, handle) {
                        self.close_held_file(file)?;
                    } else {
                        let directory = self
                            .open
                            .borrow()
                            .directories
                            .get(handle)
                            .map(|(held, _)| held.directory)
                            .filter(|dir| dir.mount == mount && dir.serial == serial);
                        if let Some(directory) = directory {
                            self.close_kernel_directory_inner(directory)?;
                        }
                    }
                }
                self.open.borrow_mut().parents.remove(serial);
                if let Some((owner, _, false)) = self.kernel_lookup_row(mount, serial)? {
                    self.drop_kernel_lookup(mount, serial, owner)?;
                }
            }
        }
        if let KernelEffect::Open {
            serial, writable, ..
        } = effect
        {
            if changes.created == Some(serial) {
                if !changes.inodes.iter().any(|inode| {
                    inode.serial == serial
                        && inode.nlink != 0
                        && inode.kind == crate::InodeKind::File
                }) {
                    return Err(OverlayError::Invalid("kernel entry final"));
                }
                let key = i64::from_be_bytes(request);
                self.insert_kernel_lookup_row(mount, serial, false, 1)?;
                self.retain_file_row(Some(mount.owner), key, serial, writable)?;
                self.file_ref(integer(serial)?, crate::ReferenceKind::Lookup, true)?;
                self.file_ref(integer(serial)?, crate::ReferenceKind::File, true)?;
            }
        }
        Ok(())
    }
    /// The retained parent chain of one kernel-known directory, from itself up
    /// to the root: one link per directory below the root, each with the name
    /// it was recorded under. Every step is an indexed point read of a row
    /// this connection recorded at LOOKUP, MKDIR, a READDIRPLUS handle or a
    /// move; a missing step is Stale, never an assumed root. No reverse index
    /// or subtree is read. An install does not rewrite these rows, so a
    /// caller that relies on the chain checks each link against its view.
    pub fn kernel_ancestors(
        &self,
        mount: KernelMount,
        serial: u64,
    ) -> OverlayResult<Vec<KernelLink>> {
        self.check_kernel_attached(mount)?;
        let mut chain = Vec::new();
        let mut current = serial;
        while current != mount.root {
            if chain.len() + 1 == ANCESTRY_STEPS {
                return Err(OverlayError::Invalid("kernel ancestry depth"));
            }
            let link = self.kernel_link(mount, current)?;
            current = link.parent;
            chain.push(link);
        }
        Ok(chain)
    }
}

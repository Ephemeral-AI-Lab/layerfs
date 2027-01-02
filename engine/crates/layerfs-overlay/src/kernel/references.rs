//! Indexed kernel connection and kernel lookup ownership.
use crate::{
    db::integer,
    open::{KernelReference, ANY_FOLDER, ARRIVED},
    KernelLookups, KernelMount, KernelMountState, Overlay, OverlayError, OverlayResult,
    WorkspaceState,
};
use std::{collections::BTreeSet, sync::Arc};

impl Overlay {
    /// The caller supplies the authenticated bound root serial. Its implicit
    /// connection reference is separate from explicit kernel lookup counts.
    /// With `names` (a writeback mount) the mount also records the kernel's
    /// names of the regular files it references (`names.rs`).
    pub fn create_kernel_mount_named(&self, root: u64, names: bool) -> OverlayResult<KernelMount> {
        self.create_mount(root, names, false)
    }
    /// An ordinary Linux FUSE mount can replay a directory listing on
    /// another descriptor. Keep its positions until the last FORGET.
    pub fn create_cached_kernel_mount(&self, root: u64) -> OverlayResult<KernelMount> {
        self.create_mount(root, false, true)
    }
    fn create_mount(
        &self,
        root: u64,
        names: bool,
        cache_directories: bool,
    ) -> OverlayResult<KernelMount> {
        if root == 0 {
            return Err(OverlayError::Invalid("zero kernel root"));
        }
        integer(root)?;
        if self.unfollowed.get() {
            self.forget_places()?;
        }
        self.atomic(|| {
            self.live()?;
            let held = self.open.borrow().mount;
            match held {
                Some((_, false)) => return Err(OverlayError::Invalid("duplicate kernel mount")),
                Some((revoked, true)) => self.retire_revoked_mount(revoked)?,
                None => {}
            }
            let owner = self.mint_owner()?;
            let mount = KernelMount {
                engine: self.identity,
                owner,
                root,
                cache_directories,
            };
            self.open.borrow_mut().mount = Some((mount, false));
            if names {
                self.open.borrow_mut().naming.put((), owner);
            }
            self.insert_kernel_lookup(mount, root, 0, ARRIVED)?;
            self.set_kernel_parent(mount, root, (root, true), &[])?;
            Ok(mount)
        })
    }
    /// A revoked mount is drained and can receive nothing: its remaining
    /// kernel references and parents leave with it when the Workspace is
    /// attached again.
    fn retire_revoked_mount(&self, revoked: KernelMount) -> OverlayResult<()> {
        let (references, parents) = {
            let state = self.open.borrow();
            let references = state.kernel.rows.keys().copied().collect::<Vec<_>>();
            let parents = state
                .parents
                .rows
                .iter()
                .filter(|(_, row)| row.owner == revoked.owner)
                .map(|(key, _)| *key)
                .collect::<Vec<_>>();
            (references, parents)
        };
        for serial in references {
            self.remove_kernel_lookup(serial)?;
        }
        if self.open.borrow().naming.rows.get(&()) == Some(&revoked.owner) {
            let mut state = self.open.borrow_mut();
            let writers: Vec<_> = state
                .kernel_writers
                .rows
                .range((revoked.owner, 0)..=(revoked.owner, u64::MAX))
                .map(|(&key, _)| key)
                .collect();
            for key in writers {
                state.kernel_writers.remove(key);
            }
            state.naming.remove(());
        }
        for key in parents {
            self.open.borrow_mut().parents.remove(key);
        }
        Ok(())
    }
    /// Observes the original connection, without adopting or replaying attach.
    pub fn retained_kernel_mount(&self) -> OverlayResult<Option<KernelMount>> {
        self.state()?;
        Ok(self.open.borrow().mount.map(|(mount, _)| mount))
    }
    pub fn kernel_mount_state(&self, mount: KernelMount) -> OverlayResult<KernelMountState> {
        self.available()?;
        if mount.engine != self.identity {
            return Err(OverlayError::Stale);
        }
        match self.open.borrow().mount.as_ref() {
            None => Ok(KernelMountState::Gone),
            Some((held, revoked)) if *held == mount => Ok(if *revoked {
                KernelMountState::Revoked
            } else {
                KernelMountState::Live
            }),
            Some(_) => Err(OverlayError::Stale),
        }
    }
    /// This mount attached to its Workspace, closed or not, and the
    /// Workspace row read for it.
    pub(crate) fn check_kernel_attached(
        &self,
        mount: KernelMount,
    ) -> OverlayResult<WorkspaceState> {
        let state = self.state()?;
        self.require_kernel_live(mount)?;
        Ok(state)
    }
    fn require_kernel_live(&self, mount: KernelMount) -> OverlayResult<()> {
        if self.kernel_mount_state(mount)? != KernelMountState::Live {
            return Err(OverlayError::Stale);
        }
        Ok(())
    }
    /// The kernel's reference on a file: the lookup row is its whole
    /// custody, and no other row stands for it. A row that already exists is
    /// a failure. The root's row is the connection's implicit reference and
    /// the only one that may count nothing. `folder` is the one the kernel
    /// receives the file in.
    pub(crate) fn insert_kernel_lookup(
        &self,
        mount: KernelMount,
        serial: u64,
        count: u64,
        folder: u64,
    ) -> OverlayResult<()> {
        integer(serial)?;
        integer(count)?;
        if count == 0 && serial != mount.root {
            return Err(OverlayError::Invalid("empty kernel reference"));
        }
        let owner = self.mint_owner()?;
        let row = KernelReference {
            owner,
            count,
            folder,
        };
        let mut state = self.open.borrow_mut();
        state.kernel.change(serial, |held| match held {
            Some(_) => Err(OverlayError::Invalid("duplicate kernel reference")),
            None => Ok((Some(row), ())),
        })
    }
    /// One more lookup of the file by the attached mount, in `folder`; the
    /// owner of its row.
    pub(crate) fn add_kernel_lookup(
        &self,
        mount: KernelMount,
        serial: u64,
        folder: u64,
    ) -> OverlayResult<u64> {
        integer(serial)?;
        let mut state = self.open.borrow_mut();
        state.held_mount(mount.owner).ok_or(OverlayError::Stale)?;
        state.kernel.change(serial, |held| {
            let (owner, held, folder) = match held {
                Some(held) if [folder, ARRIVED].contains(&held.folder) => {
                    (held.owner, held.count, folder)
                }
                Some(held) => (held.owner, held.count, ANY_FOLDER),
                None => (self.mint_owner()?, 0, folder),
            };
            let count = held
                .checked_add(1)
                .filter(|count| *count <= i64::MAX as u64)
                .ok_or(OverlayError::Invalid("kernel lookup overflow"))?;
            let row = KernelReference {
                owner,
                count,
                folder,
            };
            Ok((Some(row), owner))
        })
    }
    /// Only lookup rows, in input order. In particular a publication-lane
    /// probe must not enumerate open files or possible parents of aliases.
    pub fn kernel_lookup_serials(&self, mut serials: Vec<u64>) -> OverlayResult<Vec<u64>> {
        self.available()?;
        let Some(mount) = self.live_kernel_mount() else {
            return Ok(Vec::new());
        };
        let open = self.open.borrow();
        serials.retain(|&serial| open.kernel_reference(mount.owner, serial).is_some());
        Ok(serials)
    }

    /// Resume by key so a FORGET between jobs cannot shift the next page.
    /// An old LOOKUP still in flight pins its parent. Newly acquired
    /// parents have no old answers to wait for.
    pub fn kernel_parent_page(&self, after: u64, through: u64) -> OverlayResult<Vec<u64>> {
        self.available()?;
        if after >= through || self.live_kernel_mount().is_none() {
            return Ok(Vec::new());
        }
        let open = self.open.borrow();
        Ok(open
            .parents
            .rows
            .range(after + 1..=through)
            .take(crate::contract::kernel::PARENT_WINDOW)
            .map(|(&serial, _)| serial)
            .collect())
    }

    /// Which of `serials` the attached mount references, and the folders
    /// whose LOOKUPs gave them to the kernel: every folder the kernel knows
    /// when one of them came through several, and none for a file whose
    /// answer has arrived. Empty without a live mount. A
    /// LOOKUP counts its reference in the job that decides its answer, so
    /// after an install this names every file whose answer from before it
    /// may still be on its way. An open file has a lookup row as well: the
    /// kernel forgets no inode in use. So the descriptors are not asked, of
    /// which busy programs leave any number behind until the kernel gets to
    /// their RELEASE.
    pub fn kernel_lookups(&self, serials: &[u64]) -> OverlayResult<KernelLookups> {
        self.available()?;
        let Some(mount) = self.live_kernel_mount() else {
            return Ok(KernelLookups::default());
        };
        let open = self.open.borrow();
        let (mut known, mut folders) = (Vec::new(), BTreeSet::new());
        for &serial in serials {
            let Some(row) = open.kernel_reference(mount.owner, serial) else {
                continue;
            };
            known.push(serial);
            if row.folder != ARRIVED {
                folders.insert(row.folder);
            }
        }
        let mut result = KernelLookups {
            serials: known,
            ..KernelLookups::default()
        };
        if folders.contains(&ANY_FOLDER) {
            result.all_through = open.parents.rows.keys().next_back().copied();
        } else {
            result.folders = folders.into_iter().collect();
        }
        Ok(result)
    }
    /// Announces the files and folders that the next install removes, sorted,
    /// in place of those announced before: until an install, no LOOKUP
    /// answer lets the kernel keep the name of such a file, and no answer the
    /// attributes of such a folder ([`Self::outgoing`]). A Commit that fails
    /// leaves them announced.
    pub fn set_outgoing(&self, serials: Arc<[u64]>) {
        *self.outgoing.borrow_mut() = serials;
    }
    /// Whether the next install removes the file or folder.
    pub fn outgoing(&self, serial: u64) -> bool {
        self.outgoing.borrow().binary_search(&serial).is_ok()
    }
    /// Ends the mount's reference on a file, whatever it counts. The root
    /// keeps its own.
    pub(crate) fn drop_kernel_lookup(&self, mount: KernelMount, serial: u64) -> OverlayResult<()> {
        let held = self.open.borrow().held_mount(mount.owner).is_some();
        if held && serial != mount.root {
            self.remove_kernel_lookup(serial)?;
        }
        Ok(())
    }
    fn remove_kernel_lookup(&self, serial: u64) -> OverlayResult<()> {
        let mut state = self.open.borrow_mut();
        let held = state
            .kernel
            .change(serial, |held| Ok((None, held.map(|row| row.owner))))?;
        drop(state);
        if let Some(owner) = held {
            self.kernel_lookup_ended(serial, owner)?;
        }
        Ok(())
    }
    /// The file's lookup row is gone: what it held goes, and the rest of the
    /// file too unless something else references it.
    fn kernel_lookup_ended(&self, serial: u64, owner: u64) -> OverlayResult<()> {
        // A cached directory's cookie store is keyed by its lookup owner.
        // The same undo and deferred disposal apply as on RELEASEDIR.
        {
            let mut open = self.open.borrow_mut();
            if open.cookies.contains_key(&owner) {
                open.close_cookies(owner)?;
            }
        }
        self.forget_kernel_names(serial);
        let serial = integer(serial)?;
        if self.open.borrow().custody.rows.contains_key(&serial) {
            return Ok(());
        }
        self.unreferenced(serial, true)
    }
    /// Exact no-reply kernel decrement. Failure retains the original caller's
    /// record; it never compensates an unavailable send/delivery outcome.
    /// An abandoned recovered reference (`lookup_owner`) may release only the
    /// lookup owner that supplied it. A last unlink can already have retired
    /// that owner.
    pub fn kernel_forget_owner(
        &self,
        mount: KernelMount,
        serial: u64,
        count: u64,
        expected_owner: Option<u64>,
    ) -> OverlayResult<()> {
        if count == 0 {
            return Err(OverlayError::Invalid("zero kernel forget"));
        }
        self.atomic_cleanup(|| {
            // FORGET's fence: this mount attached to its Workspace, closed or
            // not, and the lookup row the request names. Anything else is
            // Stale.
            self.check_kernel_attached(mount)?;
            integer(serial)?;
            let mut state = self.open.borrow_mut();
            let ended = state.kernel.change(serial, |held| {
                let KernelReference {
                    owner,
                    count: held,
                    folder,
                } = *held.ok_or(OverlayError::Stale)?;
                if expected_owner.is_some_and(|expected| expected != owner) {
                    return Err(OverlayError::Stale);
                }
                let count = held
                    .checked_sub(count)
                    .ok_or(OverlayError::Invalid("kernel lookup underflow"))?;
                let ended = count == 0 && serial != mount.root;
                let row = KernelReference {
                    owner,
                    count,
                    folder,
                };
                Ok(((!ended).then_some(row), ended.then_some(owner)))
            })?;
            drop(state);
            // The release changes no lifecycle, capture or base reader.
            if let Some(owner) = ended {
                self.kernel_lookup_ended(serial, owner)?;
            }
            Ok(())
        })
    }
    /// Call only after detach and complete kernel/service consumer drain. A
    /// request records nothing here, so the fixed logical mark waits for no
    /// row. An open file or directory handle whose kernel RELEASE can no longer arrive
    /// stops representing a consumer here; its allocation goes with file close.
    pub fn revoke_kernel_mount(&self, mount: KernelMount) -> OverlayResult<()> {
        self.atomic_cleanup(|| {
            self.check_kernel_attached(mount)?;
            self.open.borrow_mut().mount = Some((mount, true));
            Ok(())
        })
    }
}

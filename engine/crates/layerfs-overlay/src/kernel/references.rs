//! Indexed kernel connection and kernel lookup ownership.
use crate::{
    db::integer,
    open::{KernelReference, SpillFolders, ANY_FOLDER, ARRIVED, INLINE_FOLDERS, SPILL_FOLDERS},
    KernelLookups, KernelMount, KernelMountState, Overlay, OverlayError, OverlayResult,
    WorkspaceState,
};
use std::sync::Arc;

impl Overlay {
    /// The caller supplies the authenticated bound root serial. Its implicit
    /// connection reference is separate from explicit kernel lookup counts.
    /// With `names` (a writeback mount) the mount also records the kernel's
    /// names of the regular files it references (`names.rs`).
    pub fn create_kernel_mount_named(&self, root: u64, names: bool) -> OverlayResult<KernelMount> {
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
        if folder == SPILL_FOLDERS {
            return Err(OverlayError::Invalid("reserved lookup folder"));
        }
        let owner = std::num::NonZeroU64::new(self.mint_owner()?)
            .ok_or(OverlayError::Invalid("zero lookup owner"))?;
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
        let mut state = self.open.borrow_mut();
        state.held_mount(mount.owner).ok_or(OverlayError::Stale)?;
        Self::add_kernel_lookup_held(&mut state, || self.mint_owner(), serial, folder)
    }
    pub(crate) fn add_kernel_lookup_held(
        state: &mut crate::open::OpenState,
        mint: impl FnOnce() -> OverlayResult<u64>,
        serial: u64,
        folder: u64,
    ) -> OverlayResult<u64> {
        enum SpillAction {
            None,
            Put(SpillFolders),
            Remove,
        }
        integer(serial)?;
        if folder == SPILL_FOLDERS {
            return Err(OverlayError::Invalid("reserved lookup folder"));
        }
        let held = state.kernel.rows.get(&serial).copied();
        let (owner, count, next_folder, spill_action) = match held {
            None => (
                std::num::NonZeroU64::new(mint()?)
                    .ok_or(OverlayError::Invalid("zero lookup owner"))?,
                1,
                folder,
                SpillAction::None,
            ),
            Some(held) => {
                let count = held
                    .count
                    .checked_add(1)
                    .filter(|count| *count <= i64::MAX as u64)
                    .ok_or(OverlayError::Invalid("kernel lookup overflow"))?;
                let (next_folder, spill_action) = if folder == ARRIVED {
                    (held.folder, SpillAction::None)
                } else if folder == ANY_FOLDER {
                    let action = if held.folder == SPILL_FOLDERS {
                        SpillAction::Remove
                    } else {
                        SpillAction::None
                    };
                    (ANY_FOLDER, action)
                } else if held.folder == ARRIVED {
                    (folder, SpillAction::None)
                } else if held.folder == ANY_FOLDER || held.folder == folder {
                    (held.folder, SpillAction::None)
                } else if held.folder != SPILL_FOLDERS {
                    (
                        SPILL_FOLDERS,
                        SpillAction::Put(SpillFolders {
                            ids: [held.folder, folder, 0, 0],
                            len: 2,
                        }),
                    )
                } else {
                    match state.lookup_spill.rows.get(&serial).copied() {
                        Some(mut spill) => {
                            let used = spill.len as usize;
                            if spill.ids[..used].contains(&folder) {
                                (SPILL_FOLDERS, SpillAction::None)
                            } else if used < INLINE_FOLDERS {
                                spill.ids[used] = folder;
                                spill.len += 1;
                                (SPILL_FOLDERS, SpillAction::Put(spill))
                            } else {
                                (ANY_FOLDER, SpillAction::Remove)
                            }
                        }
                        None => {
                            debug_assert!(false, "missing lookup_spill row for SPILL_FOLDERS");
                            (ANY_FOLDER, SpillAction::None)
                        }
                    }
                };
                (held.owner, count, next_folder, spill_action)
            }
        };
        state.kernel.put(
            serial,
            KernelReference {
                owner,
                count,
                folder: next_folder,
            },
        );
        match spill_action {
            SpillAction::None => {}
            SpillAction::Put(spill) => state.lookup_spill.put(serial, spill),
            SpillAction::Remove => state.lookup_spill.remove(serial),
        }
        Ok(owner.get())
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
        let open = self.open.borrow();
        let Some((_, false)) = open.mount else {
            return Ok(KernelLookups::default());
        };
        let (mut known, mut folders, mut any) = (Vec::new(), Vec::new(), false);
        for &serial in serials {
            let Some(row) = open.kernel.rows.get(&serial) else {
                continue;
            };
            known.push(serial);
            if any {
                continue;
            }
            match row.folder {
                ARRIVED => {}
                ANY_FOLDER => any = true,
                SPILL_FOLDERS => match open.lookup_spill.rows.get(&serial) {
                    Some(spill) => {
                        folders.extend_from_slice(&spill.ids[..spill.len as usize]);
                    }
                    None => {
                        debug_assert!(false, "missing lookup_spill row for SPILL_FOLDERS");
                        any = true;
                    }
                },
                id => folders.push(id),
            }
        }
        let folders = if any {
            open.parents.rows.keys().copied().collect()
        } else {
            folders.sort_unstable();
            folders.dedup();
            folders
        };
        Ok(KernelLookups {
            serials: known,
            folders,
        })
    }
    /// Which of `serials` the attached mount references, without collecting
    /// folders or scanning `open.parents`. Empty without a live mount.
    pub fn kernel_lookup_serials(&self, serials: &[u64]) -> OverlayResult<Vec<u64>> {
        self.available()?;
        let open = self.open.borrow();
        let Some((_, false)) = open.mount else {
            return Ok(Vec::new());
        };
        let mut known = Vec::new();
        for &serial in serials {
            if open.kernel.rows.contains_key(&serial) {
                known.push(serial);
            }
        }
        Ok(known)
    }
    /// Announces the files and folders that the next install removes, sorted,
    /// in place of those announced before: until an install, no LOOKUP
    /// answer lets the kernel keep the name of such a file, and no answer the
    /// attributes of such a folder ([`Self::outgoing`]). A Commit that fails
    /// leaves them announced.
    pub fn set_outgoing(&self, serials: Arc<[u64]>) {
        if serials.is_empty() && self.outgoing.borrow().is_empty() {
            return;
        }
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
        let before = state
            .kernel
            .change(serial, |held| Ok((None, held.copied())))?;
        if let Some(row) = before {
            if row.folder == SPILL_FOLDERS {
                state.lookup_spill.remove(serial);
            }
            drop(state);
            self.kernel_lookup_ended(serial)?;
        }
        Ok(())
    }
    /// The file's lookup row is gone: what it held goes, and the rest of the
    /// file too unless something else references it.
    fn kernel_lookup_ended(&self, serial: u64) -> OverlayResult<()> {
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
            let (ended, spilled) = state.kernel.change(serial, |held| {
                let KernelReference {
                    owner,
                    count: held,
                    folder,
                } = *held.ok_or(OverlayError::Stale)?;
                if expected_owner.is_some_and(|expected| expected != owner.get()) {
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
                Ok((
                    (!ended).then_some(row),
                    (ended, ended && folder == SPILL_FOLDERS),
                ))
            })?;
            if spilled {
                state.lookup_spill.remove(serial);
            }
            drop(state);
            // The release changes no lifecycle, capture or base reader.
            if ended {
                self.kernel_lookup_ended(serial)?;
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

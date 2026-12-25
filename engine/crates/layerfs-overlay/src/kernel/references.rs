//! Indexed kernel connection and kernel lookup ownership.
use crate::{
    db::integer, open::KernelReference, KernelMount, KernelMountState, Overlay, OverlayError,
    OverlayResult, ReferenceKind, WorkspaceState,
};

impl Overlay {
    /// The caller supplies the authenticated bound root serial. Its implicit
    /// connection reference is separate from explicit kernel lookup counts.
    pub fn create_kernel_mount(&self, root: u64) -> OverlayResult<KernelMount> {
        self.create_kernel_mount_named(root, false)
    }
    /// [`Self::create_kernel_mount`]; with `names` (a writeback mount) the
    /// mount also records the kernel's names of the regular files it
    /// references (`names.rs`).
    pub fn create_kernel_mount_named(&self, root: u64, names: bool) -> OverlayResult<KernelMount> {
        if root == 0 {
            return Err(OverlayError::Invalid("zero kernel root"));
        }
        integer(root)?;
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
            self.insert_kernel_lookup(mount, root, 0)?;
            self.set_kernel_parent(mount, root, root, &[])?;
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
    /// the only one that may count nothing.
    pub(crate) fn insert_kernel_lookup(
        &self,
        mount: KernelMount,
        serial: u64,
        count: u64,
    ) -> OverlayResult<()> {
        integer(serial)?;
        integer(count)?;
        if count == 0 && serial != mount.root {
            return Err(OverlayError::Invalid("empty kernel reference"));
        }
        let owner = self.mint_owner()?;
        let mut state = self.open.borrow_mut();
        state.kernel.change(serial, |held| match held {
            Some(_) => Err(OverlayError::Invalid("duplicate kernel reference")),
            None => Ok((Some(KernelReference { owner, count }), ())),
        })
    }
    /// One more lookup of the file by the attached mount; the owner of its
    /// row.
    pub(crate) fn add_kernel_lookup(&self, mount: KernelMount, serial: u64) -> OverlayResult<u64> {
        integer(serial)?;
        let mut state = self.open.borrow_mut();
        state.held_mount(mount.owner).ok_or(OverlayError::Stale)?;
        state.kernel.change(serial, |held| {
            let (owner, held) = match held {
                Some(held) => (held.owner, held.count),
                None => (self.mint_owner()?, 0),
            };
            let count = held
                .checked_add(1)
                .filter(|count| *count <= i64::MAX as u64)
                .ok_or(OverlayError::Invalid("kernel lookup overflow"))?;
            Ok((Some(KernelReference { owner, count }), owner))
        })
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
            .change(serial, |held| Ok((None, held.is_some())))?;
        drop(state);
        if held {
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
        self.unreferenced(serial, ReferenceKind::Lookup)
    }
    /// Decrements or drops one lookup row inside a checked mount fence.
    fn forget_one(
        &self,
        mount: KernelMount,
        serial: u64,
        count: u64,
        expected_owner: Option<u64>,
    ) -> OverlayResult<()> {
        integer(serial)?;
        let mut state = self.open.borrow_mut();
        let ended = state.kernel.change(serial, |held| {
            let KernelReference { owner, count: held } = *held.ok_or(OverlayError::Stale)?;
            if expected_owner.is_some_and(|expected| expected != owner) {
                return Err(OverlayError::Stale);
            }
            let count = held
                .checked_sub(count)
                .ok_or(OverlayError::Invalid("kernel lookup underflow"))?;
            let ended = count == 0 && serial != mount.root;
            Ok(((!ended).then_some(KernelReference { owner, count }), ended))
        })?;
        drop(state);
        // The release changes no lifecycle, capture or base reader.
        if ended {
            self.kernel_lookup_ended(serial)?;
        }
        Ok(())
    }
    /// Exact no-reply kernel decrement. Failure retains the original caller's
    /// record; it never compensates an unavailable send/delivery outcome.
    pub fn kernel_forget(&self, mount: KernelMount, serial: u64, count: u64) -> OverlayResult<()> {
        self.kernel_forget_owner(mount, serial, count, None)
    }
    /// An abandoned recovered reference may release only the lookup owner
    /// that supplied it. A last unlink can already have retired that owner.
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
            self.forget_one(mount, serial, count, expected_owner)
        })
    }
    /// Batch no-reply kernel lookup decrements under one mount fence and one
    /// cleanup transaction.
    pub fn kernel_forget_batch(
        &self,
        mount: KernelMount,
        forgets: &[(u64, u64)],
    ) -> OverlayResult<()> {
        if forgets.iter().any(|&(_, count)| count == 0) {
            return Err(OverlayError::Invalid("zero kernel forget"));
        }
        self.atomic_cleanup(|| {
            self.check_kernel_attached(mount)?;
            for &(serial, count) in forgets {
                self.forget_one(mount, serial, count, None)?;
            }
            Ok(())
        })
    }
    /// Releases one mount's open descriptors and lookup references together
    /// under one mount fence and cleanup transaction before revoke.
    pub fn release_kernel_mount(
        &self,
        mount: KernelMount,
        files: &[(u64, u64)],
        directories: &[(u64, u64)],
        lookups: &[(u64, u64)],
    ) -> OverlayResult<()> {
        if lookups.iter().any(|&(_, count)| count == 0) {
            return Err(OverlayError::Invalid("zero kernel forget"));
        }
        self.atomic_cleanup(|| {
            self.check_kernel_attached(mount)?;
            for &(serial, handle) in files {
                let file = self.kernel_file_row(mount, serial, handle)?;
                self.close_held_file(file)?;
            }
            for &(serial, handle) in directories {
                self.close_kernel_directory_inner(crate::KernelDirectory {
                    mount,
                    owner: handle,
                    serial,
                })?;
            }
            for &(serial, count) in lookups {
                self.forget_one(mount, serial, count, None)?;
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

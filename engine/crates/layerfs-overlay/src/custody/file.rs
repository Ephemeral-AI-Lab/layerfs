//! Exact open-file owners; no descriptor pins a generation chain.
use crate::{
    db::integer, reclaim::PAGE, OpenFile, Overlay, OverlayError, OverlayResult, ReferenceKind,
    WorkspaceState,
};

// Kernel cookies are opaque u64 values on the wire. Process-wide allocation
// prevents one Workspace's valid offset from aliasing another's valid offset.
// This is an identity cursor, not a shared overlay cache or memory allowance.
static NEXT_OWNER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
impl Overlay {
    /// One ordinary runtime identity; failed jobs never reuse their identities.
    pub(crate) fn mint_owner(&self) -> OverlayResult<u64> {
        self.mint_owners(1)
    }
    /// Consecutive identities, without a stored row. The signed-integer
    /// format ceiling is unchanged; no file/edit/population cap is imposed.
    pub(crate) fn mint_owners(&self, count: u64) -> OverlayResult<u64> {
        use std::sync::atomic::Ordering;
        NEXT_OWNER
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |next| {
                next.checked_add(count)
                    .filter(|after| *after <= i64::MAX as u64)
            })
            .map_err(|_| OverlayError::Invalid("owner identity exhausted"))
    }
    /// Takes or ends one reference that is no lookup row of the mount.
    pub(crate) fn file_ref(
        &self,
        serial: i64,
        kind: ReferenceKind,
        add: bool,
    ) -> OverlayResult<()> {
        let refs = {
            let mut open = self.open.borrow_mut();
            let mut refs = open.custody.rows.get(&serial).copied().unwrap_or_default();
            refs.change(kind, add)?;
            if refs.total() == 0 {
                open.custody.remove(serial);
            } else {
                open.custody.put(serial, refs);
            }
            refs
        };
        if !add && matches!(kind, ReferenceKind::File) && refs.opens == 0 {
            self.digest_closed(serial)?;
        }
        if add {
            if !matches!(kind, ReferenceKind::Lookup) && self.orphan(serial)?.is_some() {
                self.materialize_orphan(serial)?;
                self.enqueue(crate::reclaim::ORPHAN, serial, -1)?;
            }
            return Ok(());
        }
        self.reference_ended(serial, kind)
    }
    /// A reference on the file ended: the last one releases what is left of
    /// it.
    fn reference_ended(&self, serial: i64, kind: ReferenceKind) -> OverlayResult<()> {
        if self.open.borrow().references(serial).total() != 0 {
            return Ok(());
        }
        self.unreferenced(serial, kind)
    }
    /// Nothing references the file any more; `kind` is what ended last.
    pub(crate) fn unreferenced(&self, serial: i64, kind: ReferenceKind) -> OverlayResult<()> {
        match self.orphan(serial)? {
            None => self.open.borrow_mut().parents.remove(serial as u64),
            Some(orphan) if self.release_step.replace(false) => {
                let forgotten = matches!(kind, ReferenceKind::Lookup);
                if !(forgotten && self.collect_release(serial)?) {
                    let mut page = PAGE;
                    self.finish_release(serial, orphan, &mut page)?
                }
            }
            Some(_) => {
                self.mark_orphan_queued(serial);
                self.enqueue(crate::reclaim::ORPHAN, serial, -1)?;
                self.wake_orphan(serial)?;
            }
        }
        Ok(())
    }
    pub(crate) fn file_refs(&self, serial: i64) -> OverlayResult<u64> {
        self.available()?;
        Ok(self.open.borrow().references(serial).total())
    }
    /// The enclosing owner transaction has already validated current metadata.
    /// `mount` is the kernel connection whose kernel request `request`
    /// receives the descriptor; without one, `request` is the caller's own.
    pub(crate) fn retain_file(
        &self,
        mount: Option<u64>,
        request: i64,
        serial: u64,
        writable: bool,
    ) -> OverlayResult<OpenFile> {
        let owner = self.mint_owner()?;
        let key = integer(serial)?;
        let mount = mount.unwrap_or(0);
        integer(mount)?;
        let file = OpenFile {
            engine: self.identity,
            owner,
            serial,
            writable,
        };
        {
            let mut open = self.open.borrow_mut();
            open.files
                .insert(owner, (mount, request), file, "duplicate open request")?;
            open.kernel_file(mount, file, true)?;
            open.kernel_writer(mount, file, true)?;
        }
        self.file_ref(key, ReferenceKind::File, true)?;
        Ok(file)
    }

    /// Validates actual descriptor custody; read-only descriptors cannot write.
    pub fn check_file(&self, file: OpenFile, write: bool) -> OverlayResult<()> {
        self.checked_file(file, write).map(|_| ())
    }
    /// The same check, returning the Workspace row it read.
    fn checked_file(&self, file: OpenFile, write: bool) -> OverlayResult<WorkspaceState> {
        let state = self.state()?;
        {
            let open = self.open.borrow();
            let (held, (mount, _)) = open.files.get(file.owner).ok_or(OverlayError::Stale)?;
            if held != file {
                return Err(OverlayError::Stale);
            }
            if mount != 0
                && !open
                    .mount
                    .is_some_and(|(held, revoked)| held.owner == mount && !revoked)
            {
                return Err(OverlayError::Stale);
            }
        }
        if write && !file.writable {
            return Err(OverlayError::Invalid("read-only descriptor"));
        }
        Ok(state)
    }
    /// Closes a descriptor whose row and Workspace row this job has read.
    pub(crate) fn close_held_file(&self, file: OpenFile) -> OverlayResult<()> {
        {
            let mut open = self.open.borrow_mut();
            let (mount, _) = open.files.remove(file.owner, |held| *held == file)?;
            open.kernel_file(mount, file, false)?;
            open.kernel_writer(mount, file, false)?;
        }
        self.file_ref(integer(file.serial)?, ReferenceKind::File, false)?;
        Ok(())
    }
}

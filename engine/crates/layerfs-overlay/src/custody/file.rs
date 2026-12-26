//! Exact open and read-processing owners; no descriptor pins a generation chain.
use crate::{
    db::integer, inode, reclaim::PAGE, BaseSource, FileRead, Inode, InodeKind, OpenFile, Overlay,
    OverlayError, OverlayResult, ReferenceKind, WorkspaceState,
};

// Kernel cookies are opaque u64 values on the wire. Process-wide allocation
// prevents one Workspace's valid offset from aliasing another's valid offset.
// This is an identity cursor, not a shared overlay cache or memory allowance.
static NEXT_OWNER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
pub(crate) fn mint_owner_global() -> OverlayResult<u64> {
    use std::sync::atomic::Ordering;
    NEXT_OWNER
        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |next| {
            next.checked_add(1)
                .filter(|after| *after <= i64::MAX as u64)
        })
        .map_err(|_| OverlayError::Invalid("owner identity exhausted"))
}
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
            let open = &mut *open;
            let mut refs = open.shared.custody_get(serial).unwrap_or_default();
            refs.change(kind, add)?;
            if refs.total() == 0 {
                open.shared.custody_remove(&mut open.shared_undo, serial);
            } else {
                open.shared.custody_put(&mut open.shared_undo, serial, refs);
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
            None => {
                let mut open = self.open.borrow_mut();
                let open = &mut *open;
                open.shared
                    .parent_remove(&mut open.shared_undo, serial as u64);
            }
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
    /// Opens a current regular inode. `base` is an authenticated immutable fact
    /// supplied outside SQL under the still-owned source; local rows decide.
    /// Request IDs permit observation after lost replies, never automatic replay.
    pub fn open_file(
        &self,
        source: BaseSource,
        request: u64,
        base: &Inode,
        writable: bool,
    ) -> OverlayResult<OpenFile> {
        inode::check(base)?;
        let request = integer(request)?;
        if request == 0 {
            return Err(OverlayError::Invalid("zero open request"));
        }
        self.atomic(|| {
            let state = self.source_state(source)?;
            if state.closed {
                return Err(OverlayError::Closed);
            }
            let current = self
                .inode_at(base.serial, state.active, state.installed)?
                .unwrap_or_else(|| base.clone());
            if current.kind != InodeKind::File || current.nlink == 0 {
                return Err(OverlayError::Missing);
            }
            self.retain_file(None, request, current.serial, writable)
        })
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
            let open = &mut *open;
            open.shared.file_insert(
                &mut open.shared_undo,
                owner,
                (mount, request),
                file,
                "duplicate open request",
            )?;
            open.kernel_writer(mount, file, true)?;
        }
        self.file_ref(key, ReferenceKind::File, true)?;
        Ok(file)
    }

    /// Original open custody, queried by its caller-known request identity.
    pub fn retained_file(&self, request: u64) -> OverlayResult<Option<OpenFile>> {
        self.state()?;
        let request = integer(request)?;
        Ok(self.open.borrow().shared.file_retained((0, request)))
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
            let (held, (mount, _)) = open
                .shared
                .file_get(file.owner)
                .ok_or(OverlayError::Stale)?;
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
    /// Exact close after this descriptor's kernel/request continuations finish.
    /// Read-processing windows keep their own independent references.
    pub fn close_file(&self, file: OpenFile) -> OverlayResult<()> {
        self.atomic_cleanup(|| self.close_file_inner(file))
    }
    pub(crate) fn close_file_inner(&self, file: OpenFile) -> OverlayResult<()> {
        self.checked_file(file, false)?;
        self.close_held_file(file)
    }
    /// Closes a descriptor whose row and Workspace row this job has read.
    pub(crate) fn close_held_file(&self, file: OpenFile) -> OverlayResult<()> {
        {
            let mut open = self.open.borrow_mut();
            let open = &mut *open;
            let (mount, _) =
                open.shared
                    .file_remove(&mut open.shared_undo, file.owner, |held| *held == file)?;
            open.kernel_writer(mount, file, false)?;
        }
        self.file_ref(integer(file.serial)?, ReferenceKind::File, false)?;
        Ok(())
    }

    /// Acquires an independently owned read window under a current source.
    /// Its engine-owned source domain cannot collide with caller source IDs.
    pub fn acquire_file_read(
        &self,
        source: BaseSource,
        file: OpenFile,
        request: u64,
    ) -> OverlayResult<FileRead> {
        let request = integer(request)?;
        if request == 0 {
            return Err(OverlayError::Invalid("zero read request"));
        }
        self.atomic(|| {
            let state = self.source_state(source)?;
            if state.closed {
                return Err(OverlayError::Closed);
            }
            if file.engine != source.engine {
                return Err(OverlayError::Stale);
            }
            self.check_file(file, false)?;
            self.retain_serial_read(source, file.serial, request)
        })
    }
    pub(crate) fn retain_serial_read(
        &self,
        source: BaseSource,
        serial: u64,
        request: i64,
    ) -> OverlayResult<FileRead> {
        let owner = self.mint_owner()?;
        let serial = integer(serial)?;
        let read = FileRead {
            source: BaseSource {
                owner,
                class: 1,
                ..source
            },
            serial: serial as u64,
        };
        self.open
            .borrow_mut()
            .reads
            .insert(owner, request, read, "duplicate read request")?;
        self.insert_source(read.source)?;
        self.source_count(true)?;
        self.file_ref(serial, ReferenceKind::Reader, true)?;
        Ok(read)
    }
    pub fn retained_file_read(&self, request: u64) -> OverlayResult<Option<FileRead>> {
        self.state()?;
        let request = integer(request)?;
        Ok(self.open.borrow().reads.retained(request))
    }
    pub(crate) fn check_file_read(&self, read: FileRead) -> OverlayResult<()> {
        self.source_state(read.source)?;
        if self
            .open
            .borrow()
            .reads
            .get(read.source.owner)
            .map(|(held, _)| held)
            != Some(read)
        {
            return Err(OverlayError::Stale);
        }
        Ok(())
    }
    /// Releases only this read window after the last consumer/base demand is fenced.
    pub fn release_file_read(&self, read: FileRead) -> OverlayResult<()> {
        self.atomic_cleanup(|| {
            self.check_file_read(read)?;
            let serial = integer(read.serial)?;
            self.open
                .borrow_mut()
                .reads
                .remove(read.source.owner, |held| *held == read)?;
            self.file_ref(serial, ReferenceKind::Reader, false)?;
            self.release_source_inner(read.source)
        })
    }
}

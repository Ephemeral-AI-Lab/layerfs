//! One atomic bounded namespace job: several inode/name finals, one ticket.
use crate::custody::orphan::Left;
use crate::payload::stream::Meets;
use crate::{
    db::integer,
    inode::{check, check_name},
    types::{COMPOUND_DIRECTORY_ENTRIES, COMPOUND_INODES},
    BaseSource, Binding, Changes, DirectoryEntryChange, Generation, Inode, NameLayers, Overlay,
    OverlayError, OverlayResult, Publication, StatementKind, WorkspaceState,
};

/// Consistent local rows for one owner job over an exact owned base source.
/// The single owner runs a job to completion, so these point reads and the
/// job's one `apply` observe the same state without holding a transaction
/// across caller logic. It must not outlive its job.
#[derive(Clone, Copy)]
pub struct SourceRows<'a> {
    db: &'a Overlay,
    source: BaseSource,
    state: WorkspaceState,
}
/// Validated name keys of one compound job, computed before its transaction.
pub(crate) struct CheckedChanges {
    keys: Vec<(i64, Option<i64>)>,
    moved_directory: Option<(i64, i64, Vec<u8>)>,
}
/// The inode that the base binds to a name the job changes, when it binds it: a
/// rename takes the name from the inode it moves, and any other job lists the
/// inode that loses the name beside the folders it changes. A job that lists
/// none gets the folder itself, which no name in it can bind.
fn displaced(changes: &Changes, change: &DirectoryEntryChange) -> u64 {
    let bound = |entry: &DirectoryEntryChange| match entry.binding {
        Binding::Bound { serial, .. } => Some(serial),
        Binding::Removed { .. } => None,
    };
    let entries = &changes.directory_entries;
    if let (None, Some(moved)) = (bound(change), entries.iter().find_map(bound)) {
        return moved;
    }
    let other =
        changes.inodes.iter().map(|inode| inode.serial).find(|at| {
            !(entries.iter()).any(|entry| entry.parent == *at || bound(entry) == Some(*at))
        });
    other.unwrap_or(change.parent)
}
impl Overlay {
    /// Checks source custody once for the bounded point reads of one job.
    pub fn source_rows(&self, source: BaseSource) -> OverlayResult<SourceRows<'_>> {
        let state = self.source_state(source)?;
        Ok(self.source_rows_at(source, state))
    }
    /// Rows of a source whose custody this transaction has already checked
    /// against `state`.
    pub(crate) fn source_rows_at(
        &self,
        source: BaseSource,
        state: WorkspaceState,
    ) -> SourceRows<'_> {
        SourceRows {
            db: self,
            source,
            state,
        }
    }
    /// Publishes every final value of one namespace operation or none of them.
    /// Values are semantically checked by Workspace against rows read in this
    /// same owner job. A closed Workspace refuses; a failed job changes nothing
    /// and leaves no ticket. Exactly one reply-attempt ticket covers the job.
    pub fn apply(&self, source: BaseSource, changes: &Changes) -> OverlayResult<Publication> {
        let checked = self.check_changes(changes)?;
        self.atomic(|| {
            let state = self.source_state(source)?;
            self.apply_checked(source, state, None, changes, &checked)
        })
    }
    /// Window and grammar checks of one compound job, before any transaction.
    pub(crate) fn check_changes(&self, changes: &Changes) -> OverlayResult<CheckedChanges> {
        if changes.inodes.len() > COMPOUND_INODES
            || changes.directory_entries.len() > COMPOUND_DIRECTORY_ENTRIES
            || (changes.inodes.is_empty() && changes.directory_entries.is_empty())
        {
            return Err(OverlayError::Invalid("compound window"));
        }
        if changes.detached.is_some_and(|serial| {
            !changes
                .inodes
                .iter()
                .any(|i| i.serial == serial && i.nlink == 0)
        }) {
            return Err(OverlayError::Invalid("removed inode final"));
        }
        if changes.created.is_some_and(|serial| {
            !changes
                .inodes
                .iter()
                .any(|i| i.serial == serial && i.nlink != 0)
        }) {
            return Err(OverlayError::Invalid("created inode final"));
        }
        let moved_directory = changes.moved_directory.map(|(serial, parent)| {
            let binding = changes.directory_entries.iter().find(|entry| {
                entry.parent == parent && matches!(entry.binding, crate::Binding::Bound { serial: target, .. } if target == serial)
            });
            let Some(binding) = binding.filter(|_| serial != parent) else {
                return Err(OverlayError::Invalid("moved directory final binding"));
            };
            Ok((integer(serial)?, integer(parent)?, binding.name.clone()))
        }).transpose()?;
        for (index, inode) in changes.inodes.iter().enumerate() {
            check(inode)?;
            if changes.inodes[..index]
                .iter()
                .any(|other| other.serial == inode.serial)
            {
                return Err(OverlayError::Invalid("duplicate compound inode"));
            }
        }
        let mut keys = Vec::with_capacity(changes.directory_entries.len());
        for (index, change) in changes.directory_entries.iter().enumerate() {
            let parent = check_name(change.parent, &change.name)?;
            let target = match change.binding {
                Binding::Bound { serial: 0, .. } => {
                    return Err(OverlayError::Invalid("zero inode serial"))
                }
                Binding::Bound { serial, .. } => Some(integer(serial)?),
                Binding::Removed { .. } => None,
            };
            if changes.directory_entries[..index]
                .iter()
                .any(|other| other.parent == change.parent && other.name == change.name)
            {
                return Err(OverlayError::Invalid("duplicate compound name"));
            }
            keys.push((parent, target));
        }
        if let Some((serial, cell)) = &changes.cell {
            crate::payload::check(cell)?;
            if !changes.inodes.iter().any(|inode| inode.serial == *serial) {
                return Err(OverlayError::Invalid("compound cell owner"));
            }
        }
        if let Some(write) = &changes.write {
            // The owner's final value must already cover the written window.
            let end = write.offset.checked_add(write.data.len() as u64);
            let owner = changes
                .inodes
                .iter()
                .find(|inode| inode.serial == write.serial && inode.kind == crate::InodeKind::File);
            if write.data.is_empty()
                || write.data.len() > crate::WRITE_WINDOW
                || owner.is_none_or(|inode| end.is_none_or(|end| end > inode.size))
            {
                return Err(OverlayError::Invalid("compound write window"));
            }
        }
        if changes.predecessor.is_some_and(|(moved, replaced)| {
            moved == replaced
                || !changes.directory_entries.iter().any(|entry| {
                    matches!(entry.binding, Binding::Bound { serial, .. } if serial == moved)
                })
                || !changes
                    .inodes
                    .iter()
                    .any(|inode| inode.serial == replaced && inode.kind == crate::InodeKind::File)
        }) {
            return Err(OverlayError::Invalid("rename predecessor"));
        }
        crate::payload::pieces::check_claims(changes)?;
        Ok(CheckedChanges {
            keys,
            moved_directory,
        })
    }
    /// The transaction body of one checked compound job. The caller owns the
    /// transaction, so kernel kernel custody can commit with the publication.
    /// `state` is the Workspace row this job read when it checked the
    /// source's custody and `held` the descriptor its fence read: neither is
    /// read again here.
    pub(crate) fn apply_checked(
        &self,
        source: BaseSource,
        state: WorkspaceState,
        held: Option<crate::OpenFile>,
        changes: &Changes,
        checked: &CheckedChanges,
    ) -> OverlayResult<Publication> {
        let CheckedChanges {
            keys,
            moved_directory,
        } = checked;
        if state.closed {
            return Err(OverlayError::Closed);
        }
        if let Some(file) = changes.open {
            if file.engine() != source.engine
                || changes.inodes.len() != 1
                || changes.inodes[0].serial != file.serial()
                || !changes.directory_entries.is_empty()
            {
                return Err(OverlayError::Invalid("descriptor mutation domain"));
            }
            if held != Some(file) {
                self.check_file(file, true)?;
            } else if !file.writable {
                return Err(OverlayError::Invalid("read-only descriptor"));
            }
        }
        let begins = self.begins_digest(&state, changes)?;
        let carried = self.carried_digests(&state, changes)?;
        let appended = self.appends(&state, changes)?;
        let mut inodes = 0_i64;
        let mut layers = Vec::with_capacity(changes.inodes.len());
        for inode in &changes.inodes {
            // A removed file or folder that something still holds is read from
            // its orphan's row, so a change of it is written there, named by
            // a descriptor or not.
            let (added, layer) = self.put_inode_domain(
                &state,
                inode,
                true,
                changes.created == Some(inode.serial),
                changes.mode_before,
            )?;
            inodes += i64::from(added);
            layers.push((inode.serial, layer));
        }
        let layer = |serial: u64| {
            layers
                .iter()
                .find(|(owner, _)| *owner == serial)
                .map(|(_, layer)| layer)
                .ok_or(OverlayError::Invalid("compound payload owner"))
        };
        // The files whose recorded names a binding change may move: those
        // this job changed (an unlink or a rename over one changes its link
        // count) or binds. None without a mount.
        let holders: Vec<u64> =
            if self.open.borrow().mount.is_none() {
                Vec::new()
            } else {
                changes
                    .inodes
                    .iter()
                    .map(|inode| inode.serial)
                    .chain(changes.directory_entries.iter().filter_map(
                        |change| match change.binding {
                            Binding::Bound { serial, .. } => Some(serial),
                            Binding::Removed { .. } => None,
                        },
                    ))
                    .collect()
            };
        self.note_renamed_writable(changes.directory_entries.iter().filter_map(|change| {
            match change.binding {
                Binding::Bound { serial, .. } if changes.created != Some(serial) => Some(serial),
                _ => None,
            }
        }));
        let mut directory_entries = 0_i64;
        for (change, (parent, target)) in changes.directory_entries.iter().zip(keys) {
            let (bound, inherited) = match change.binding {
                Binding::Bound { serial, inherited } => (Some(serial), inherited),
                Binding::Removed { inherited } => (None, inherited),
            };
            let base = if inherited {
                integer(displaced(changes, change))?
            } else {
                0
            };
            // Computed once: it decides the row and is the value the row records.
            let (added, lower) = self.name_inheritance(&state, *parent, &change.name, base)?;
            // The recorded names follow the binding.
            self.rebind_kernel_name(change.parent, &change.name, bound, &holders);
            let folder = moved_directory.as_ref().map(|(serial, ..)| *serial as u64) == bound
                || changes.inodes.iter().any(|inode| {
                    Some(inode.serial) == bound && inode.kind == crate::InodeKind::Directory
                });
            let name = (change.parent, change.name.as_slice());
            let made = bound.is_some() && changes.created == bound;
            self.follow_binding(&state, name, (bound, folder, made), &holders)?;
            if target.is_some() || lower != 0 {
                self.bind_name(&state, *parent, &change.name, *target, lower)?;
                directory_entries += i64::from(added);
            } else {
                // Nothing below binds this name: no row is the final state.
                directory_entries -= self.unbind_name(
                    StatementKind::DirectoryEntry,
                    *parent,
                    &change.name,
                    state.active.0,
                )? as i64;
            }
        }
        if let Some((serial, parent, name)) = moved_directory {
            let key = *serial as u64;
            let held = self
                .open
                .borrow()
                .parents
                .rows
                .get(&key)
                .map(|row| (row.owner, row.parent));
            if let Some((owner, old)) = held {
                if old != *serial as u64 {
                    self.open.borrow_mut().parents.put(
                        key,
                        crate::open::KernelParent {
                            known: true,
                            owner,
                            parent: *parent as u64,
                            name: name.as_slice().into(),
                        },
                    );
                }
            }
        }
        if let Some((moved, replaced)) = changes.predecessor {
            let fresh = changes
                .inodes
                .iter()
                .any(|inode| inode.serial == replaced && source.created_above(inode.born));
            self.record_predecessor(moved, replaced, fresh)?;
        }
        if let Some((serial, cell)) = &changes.cell {
            self.put_cell(integer(*serial)?, layer(*serial)?, cell)?;
        }
        if let Some(write) = &changes.write {
            let (serial, layer) = (integer(write.serial)?, layer(write.serial)?);
            let meets = match appended {
                // `cell` above may have put a row anywhere.
                _ if changes.cell.is_some() => Meets::Any,
                _ if layer.sequence < 0 => Meets::Nothing,
                true => Meets::End,
                false => Meets::Any,
            };
            match &changes.claims {
                None => self.write_cells(serial, layer, write.offset, &write.data, meets)?,
                Some(claims) => self.write_claimed(serial, layer, write, claims, meets)?,
            }
        }
        for inode in &changes.inodes {
            if inode.kind == crate::InodeKind::File || changes.detached == Some(inode.serial) {
                let cell = changes.cell.as_ref().map(|(serial, _)| *serial);
                let write = changes.write.as_ref().map(|write| write.serial);
                let written = [cell, write].contains(&Some(inode.serial));
                let left = Left::of(layer(inode.serial)?, &state, written);
                self.detach_orphan(&state, inode, left)?;
            }
        }
        self.follow_digests(&state, changes, begins, &carried)?;
        self.settle(&state, inodes, directory_entries)
    }
    /// Whether the job's write starts at or after the length its file had
    /// before the job: such a window meets few rows (`write_cells`). The bytes
    /// of an orphan are not those of the view: nothing is said of them.
    fn appends(&self, state: &WorkspaceState, changes: &Changes) -> OverlayResult<bool> {
        let (target, offset) = match &changes.write {
            Some(write) => (write.serial, write.offset),
            None => return Ok(false),
        };
        let serial = integer(target)?;
        if self.orphan(serial)?.is_some() {
            return Ok(false);
        }
        let length = match self.local_row(serial, state.active, state.installed)? {
            Some(row) => row.inode.size,
            // The first local row of a file starts from its inherited length.
            None => changes
                .inodes
                .iter()
                .find(|inode| inode.serial == target)
                .map_or(0, |inode| inode.inherited_cutoff),
        };
        Ok(offset >= length)
    }
}
impl SourceRows<'_> {
    pub const fn source(&self) -> BaseSource {
        self.source
    }
    /// Whether the next install removes the file (`Overlay::outgoing`).
    pub fn outgoing(&self, serial: u64) -> bool {
        self.db.outgoing(serial)
    }
    /// Active generation for values this job will publish.
    pub const fn active(&self) -> Generation {
        self.state.active
    }
    /// Latest local inode row of the current view; None delegates to the base.
    pub fn inode(&self, serial: u64) -> OverlayResult<Option<Inode>> {
        let state = &self.state;
        self.db.inode_at(serial, state.active, state.installed)
    }
    /// The active row and the latest lower row of one name, in one seek.
    pub fn name(&self, parent: u64, name: &[u8]) -> OverlayResult<NameLayers> {
        let key = check_name(parent, name)?;
        self.db.name_layers(&self.state, key, name)
    }
}

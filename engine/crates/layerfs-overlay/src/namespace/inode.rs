//! Bounded metadata/payload publication, with one transaction per attempted job.
use crate::custody::orphan::{Left, DOMAIN};
use crate::layers::Layer;
use crate::namespace::recent::{LocalName, LocalRow};
use crate::{
    db::{integer, unsigned, InodeRow},
    sql, Cell, DirectoryEntry, Generation, Inode, InodeKind, NameLayers, Overlay, OverlayError,
    OverlayResult, Publication, StatementKind, WorkspaceState,
};

/// Encode the serials of one bounded page for SQLite's json_each.
pub(crate) fn serials_json(serials: &[u64]) -> OverlayResult<String> {
    let mut out = String::from("[");
    for (index, &serial) in serials.iter().enumerate() {
        if index != 0 {
            out.push(',');
        }
        out.push_str(&integer(serial)?.to_string());
    }
    out.push(']');
    Ok(out)
}

pub(crate) fn kind(row: &rusqlite::Row<'_>, column: usize) -> rusqlite::Result<InodeKind> {
    match row.get::<_, i64>(column)? {
        1 => Ok(InodeKind::File),
        2 => Ok(InodeKind::Directory),
        3 => Ok(InodeKind::Symlink),
        _ => Err(rusqlite::Error::InvalidQuery),
    }
}
/// The first ten columns of a row in the column order of `INODE_LOOKUP`.
pub(crate) fn decode(row: &rusqlite::Row<'_>) -> rusqlite::Result<Inode> {
    Ok(Inode {
        serial: unsigned(row, 0)?,
        kind: kind(row, 1)?,
        mode: row.get(2)?,
        mtime_seconds: row.get(3)?,
        mtime_nanoseconds: row.get(4)?,
        nlink: unsigned(row, 5)?,
        size: unsigned(row, 6)?,
        inherited_cutoff: unsigned(row, 7)?,
        born: unsigned(row, 8)?,
        entries: unsigned(row, 9)?,
    })
}
/// The row of one known key in the column order of `INODE_ROW`, starting at
/// column `at`. Only a directory has entries: those of any other row are zero
/// and not read.
fn row_at(row: &rusqlite::Row<'_>, at: usize, key: (i64, i64)) -> rusqlite::Result<LocalRow> {
    let kind = kind(row, at)?;
    let entries = match kind {
        InodeKind::Directory => unsigned(row, at + 12)?,
        _ => 0,
    };
    Ok(LocalRow {
        inode: Inode {
            serial: key.0 as u64,
            kind,
            mode: row.get(at + 1)?,
            mtime_seconds: row.get(at + 2)?,
            mtime_nanoseconds: row.get(at + 3)?,
            nlink: unsigned(row, at + 4)?,
            size: unsigned(row, at + 5)?,
            inherited_cutoff: unsigned(row, at + 6)?,
            born: unsigned(row, at + 7)?,
            entries,
        },
        gen: key.1,
        epoch: row.get(at + 8)?,
        height: row.get(at + 9)?,
        referenced: row.get(at + 10)?,
        sequence: row.get(at + 11)?,
    })
}
pub(crate) fn optional_serial(value: Option<i64>, column: usize) -> rusqlite::Result<Option<u64>> {
    value
        .map(|v| u64::try_from(v).map_err(|_| rusqlite::Error::IntegralValueOutOfRange(column, v)))
        .transpose()
}
/// Representable-value grammar only; filesystem semantics belong to Workspace.
pub(crate) fn check(inode: &Inode) -> OverlayResult<()> {
    let allowed = match inode.kind {
        InodeKind::Directory => 0o1777,
        _ => 0o777,
    };
    if inode.serial == 0
        || inode.mode & !allowed != 0
        || (inode.kind == InodeKind::Symlink && inode.mode != 0o777)
        || inode.mtime_nanoseconds >= 1_000_000_000
        || (inode.kind != InodeKind::Directory && inode.entries != 0)
    {
        return Err(OverlayError::Invalid("inode metadata"));
    }
    for value in [
        inode.serial,
        inode.size,
        inode.nlink,
        inode.inherited_cutoff,
        inode.born,
        inode.entries,
    ] {
        integer(value)?;
    }
    Ok(())
}
pub(crate) fn check_name(parent: u64, name: &[u8]) -> OverlayResult<i64> {
    if name.is_empty() || name.len() > 255 || parent == 0 {
        return Err(OverlayError::Invalid("directory_entry window"));
    }
    integer(parent)
}
/// The narrowest update that turns the row of `held` into that of `inode`
/// when the job leaves the row's payload layer as it is.
fn row_update(held: &Inode, inode: &Inode) -> (&'static str, &'static [usize]) {
    if held.kind != inode.kind || held.born != inode.born {
        InodeRow::UPDATE
    } else if held.entries == inode.entries {
        InodeRow::FILE
    } else if (held.mode, held.nlink, held.size) == (inode.mode, inode.nlink, inode.size) {
        InodeRow::DIRECTORY
    } else {
        InodeRow::UPDATE
    }
}
impl Overlay {
    /// Latest local inode at the current view; None delegates to immutable base.
    pub fn inode(&self, serial: u64) -> OverlayResult<Option<Inode>> {
        let state = self.live()?;
        self.inode_at(serial, state.active, state.installed)
    }
    pub(crate) fn inode_at(
        &self,
        serial: u64,
        gen: Generation,
        installed: i64,
    ) -> OverlayResult<Option<Inode>> {
        let serial = integer(serial)?;
        if let Some(orphan) = self.orphan_inode(serial)? {
            return Ok(Some(orphan));
        }
        Ok(self.local_row(serial, gen, installed)?.map(|row| row.inode))
    }
    /// The latest local row of one serial at the current view, within
    /// `(installed, gen]`, with the generation that holds it and its
    /// payload-layer columns.
    pub(crate) fn local_row(
        &self,
        serial: i64,
        gen: Generation,
        installed: i64,
    ) -> OverlayResult<Option<LocalRow>> {
        self.available()?;
        if !self.touched.borrow().inode(serial) {
            return Ok(None);
        }
        let view = (gen.0, installed);
        if let Some(row) = self.recent_row(serial, view) {
            return Ok(row);
        }
        let row = self.read_row(serial, view)?;
        self.keep_row(serial, view, row.clone());
        Ok(row)
    }
    /// The statement for the latest row of one serial at most at the first
    /// generation of `view` and above the second.
    fn read_row(&self, serial: i64, view: (i64, i64)) -> OverlayResult<Option<LocalRow>> {
        let kind = StatementKind::Inode;
        let rows = if view.0 == view.1 + 1 {
            let key = (serial, view.0);
            self.query(kind, sql::INODE_ROW, &[&key.0, &key.1], 24, |row| {
                row_at(row, 0, key)
            })
        } else {
            let range: [&dyn rusqlite::ToSql; 3] = [&serial, &view.0, &view.1];
            self.query(kind, sql::INODE_LOOKUP, &range, 32, |row| {
                Ok(LocalRow {
                    inode: decode(row)?,
                    gen: row.get(10)?,
                    epoch: row.get(11)?,
                    height: row.get(12)?,
                    referenced: row.get(13)?,
                    sequence: row.get(14)?,
                })
            })
        };
        Ok(rows?.pop())
    }
    /// Records in a layer's row that the layer holds a reference piece.
    pub(crate) fn reference_layer(&self, serial: i64, gen: i64) -> OverlayResult<()> {
        self.execute(
            StatementKind::Inode,
            sql::LAYER_REFERENCED,
            &[&serial, &gen],
            24,
        )?;
        self.renew_referenced(serial, gen);
        Ok(())
    }
    /// Deletes one inode row inside the caller's transaction, with the
    /// digest and the predecessor that nothing can read once it is gone.
    pub(crate) fn drop_inode(
        &self,
        kind: StatementKind,
        serial: i64,
        gen: i64,
    ) -> OverlayResult<()> {
        self.execute(kind, sql::INODE_DROP, &[&serial, &gen], 24)?;
        self.execute(kind, sql::DIGEST_DROP_UNPINNED, &[&serial], 16)?;
        self.execute(kind, sql::PREDECESSOR_DROP_ROWLESS, &[&serial], 16)?;
        self.forget_row(serial);
        Ok(())
    }
    /// Writes one checked inode at the active generation inside the caller's
    /// transaction and returns its payload layer. The first row of a serial in
    /// a generation starts a fresh layer whose cutoff is the lower view's
    /// length; a smaller size on a regular file is a shrink of that layer.
    pub(crate) fn put_inode(
        &self,
        state: &WorkspaceState,
        inode: &Inode,
    ) -> OverlayResult<(bool, Layer)> {
        self.put_inode_domain(state, inode, false, false, None)
    }
    /// The same write for one inode of a compound job. `created` is a serial
    /// reserved for this job: no row of it exists, so none is read and its
    /// row is inserted. Any other serial is written over its latest row,
    /// which the job has mostly read before: as an insert when the active
    /// generation has no row of it and as an update when it has. Every write
    /// is a plain insert or update: a row that exists is never inserted over
    /// and a row that is gone is never created by an update.
    pub(crate) fn put_inode_domain(
        &self,
        state: &WorkspaceState,
        inode: &Inode,
        owned: bool,
        created: bool,
        mode_before: Option<u16>,
    ) -> OverlayResult<(bool, Layer)> {
        let serial = integer(inode.serial)?;
        let has_orphan = self.orphan(serial)?.is_some();
        if has_orphan {
            self.materialize_orphan(serial)?;
        }
        let orphan = owned && inode.nlink == 0 && has_orphan;
        let gen = if orphan { DOMAIN } else { state.active.0 };
        if inode.born > state.active.0 as u64 {
            return Err(OverlayError::Invalid("inode creation generation"));
        }
        let held = if created {
            None
        } else if orphan {
            self.read_row(serial, (DOMAIN, DOMAIN - 1))?
        } else {
            self.local_row(serial, state.active, state.installed)?
        };
        let active = held.as_ref().is_some_and(|row| row.gen == gen);
        let lower_mode = (held.as_ref().map(|row| row.inode.mode))
            .or(mode_before)
            .unwrap_or(inode.mode);
        let mut write = InodeRow::INSERT;
        // A row this job inserts starts a layer over the length below it. It
        // holds no piece and has no earlier sequence.
        let below = held
            .as_ref()
            .map_or(inode.inherited_cutoff, |row| row.inode.size);
        let mut layer = Layer {
            gen,
            kind: inode.kind,
            nlink: inode.nlink,
            size: below,
            cutoff: below,
            epoch: 0,
            height: 0,
            referenced: false,
            sequence: -1,
        };
        if let Some(row) = held.filter(|_| active) {
            layer.cutoff = row.inode.inherited_cutoff;
            layer.epoch = row.epoch;
            layer.height = row.height;
            layer.referenced = row.referenced;
            layer.sequence = row.sequence;
            write = row_update(&row.inode, inode);
        }
        if inode.kind == InodeKind::File && inode.size < layer.size {
            self.shrink(serial, &mut layer, inode.size)?;
            if active {
                write = InodeRow::UPDATE;
            }
        }
        layer.size = inode.size;
        if !active {
            self.touched.borrow_mut().mark_inode(serial);
            if !created && !orphan {
                self.keep_places(inode.serial)?;
            }
        }
        self.put_inode_row(InodeRow {
            write,
            values: [
                serial,
                gen,
                inode.kind as i64,
                i64::from(inode.mode),
                inode.mtime_seconds,
                i64::from(inode.mtime_nanoseconds),
                integer(inode.nlink)?,
                integer(inode.size)?,
                integer(layer.cutoff)?,
                integer(inode.born)?,
                integer(inode.entries)?,
                layer.epoch,
                layer.height,
                // The revision this job publishes: no later row write of
                // this serial can carry the same value. The fold of a failed
                // capture publishes none, so the next change carries its
                // value again and nothing is pinned to its rows
                // (`finish_oldest_digest`).
                state.revision + 1,
                i64::from(lower_mode),
            ],
        })?;
        if !orphan {
            let row = LocalRow {
                inode: Inode {
                    inherited_cutoff: layer.cutoff,
                    ..inode.clone()
                },
                gen,
                epoch: layer.epoch,
                height: layer.height,
                referenced: layer.referenced,
                sequence: state.revision + 1,
            };
            self.keep_row(serial, (gen, state.installed), Some(row));
        }
        Ok((!active && !orphan, layer))
    }
    /// The active row and the latest lower row of one name at the current
    /// view, in one seek of the name's rows.
    pub(crate) fn name_layers(
        &self,
        state: &WorkspaceState,
        parent: i64,
        name: &[u8],
    ) -> OverlayResult<NameLayers> {
        let rows = self.local_name(state, parent, name, true)?;
        Ok(NameLayers {
            active: rows.active.map(|row| row.0),
            active_inherited: rows.active.map(|row| row.1),
            lower: rows.lower.map(|row| row.0),
        })
    }

    fn local_name(
        &self,
        state: &WorkspaceState,
        parent: i64,
        name: &[u8],
        with_inode: bool,
    ) -> OverlayResult<LocalName> {
        self.available()?;
        if !self.touched.borrow().name(parent, name) {
            return Ok(LocalName::default());
        }
        let (top, floor) = (state.active.0, state.installed);
        if let Some(layers) = self.recent_name(parent, name, (top, floor)) {
            return Ok(layers);
        }
        if with_inode && top == floor + 1 {
            return self.name_and_inode(parent, name, (top, floor));
        }
        let mut rows = self
            .query(
                StatementKind::DirectoryEntry,
                sql::NAME_LAYERS,
                &[&parent, &name, &top, &floor],
                32 + name.len() as u64,
                |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        optional_serial(row.get(1)?, 1)?,
                        row.get::<_, bool>(2)?,
                    ))
                },
            )?
            .into_iter();
        let (active, lower) = match rows.next() {
            Some(row) if row.0 == top => (Some(row), rows.next()),
            row => (None, row),
        };
        let layers = LocalName {
            active: active.map(|row| (row.1, row.2)),
            lower: lower.map(|row| (row.1, row.2)),
        };
        self.keep_name(parent, name, (top, floor), layers);
        Ok(layers)
    }
    /// The rows of one name in a view of one generation, which is every view
    /// but that of an open or failed capture. Who asks for a name asks for the
    /// inode it binds next: the same statement reads its row for that question.
    fn name_and_inode(
        &self,
        parent: i64,
        name: &[u8],
        view: (i64, i64),
    ) -> OverlayResult<LocalName> {
        let row = self
            .query(
                StatementKind::DirectoryEntry,
                sql::NAME_AND_INODE,
                &[&parent, &name, &view.0],
                24 + name.len() as u64,
                |row| {
                    let target = row.get::<_, Option<i64>>(1)?;
                    let inode = match (target, row.get_ref(2)?) {
                        (None, _) | (_, rusqlite::types::ValueRef::Null) => None,
                        (Some(serial), _) => Some(row_at(row, 2, (serial, view.0))?),
                    };
                    Ok((row.get(0)?, target, inode))
                },
            )?
            .pop();
        let mut layers = LocalName::default();
        if let Some((inherited, target, inode)) = row {
            layers.active = Some((target.map(|serial| serial as u64), inherited));
            if let Some(serial) = target {
                self.keep_row(serial, view, inode);
            }
        }
        self.keep_name(parent, name, view, layers);
        Ok(layers)
    }
    /// Whether binding one name adds a row to the active generation, and the
    /// inode that the view below that generation binds to the name, or 0: a
    /// lower local row decides it, and otherwise the caller's base fact does.
    /// An active row has recorded it already and keeps it.
    pub(crate) fn name_inheritance(
        &self,
        state: &WorkspaceState,
        parent: i64,
        name: &[u8],
        base: i64,
    ) -> OverlayResult<(bool, i64)> {
        let layers = self.local_name(state, parent, name, true)?;
        // The write that follows renews this entry, also of a new name.
        self.keep_name(parent, name, (state.active.0, state.installed), layers);
        Ok(match layers.active {
            Some((_, inherited)) => (false, i64::from(inherited)),
            None => match layers.lower {
                Some((serial, _)) => (true, serial.map_or(Ok(0), integer)?),
                None => (true, base),
            },
        })
    }
    /// Writes one name row at the active generation: a binding or a whiteout,
    /// with what the view below the generation binds to the name, or 0.
    /// Nothing else inserts one.
    pub(crate) fn bind_name(
        &self,
        state: &WorkspaceState,
        parent: i64,
        name: &[u8],
        target: Option<i64>,
        inherited: i64,
    ) -> OverlayResult<()> {
        self.touched.borrow_mut().mark_name(parent, name);
        self.execute(
            StatementKind::DirectoryEntry,
            sql::DIRECTORY_ENTRY_PUT,
            &[&parent, &name, &state.active.0, &target, &inherited],
            33 + name.len() as u64,
        )?;
        self.renew_name(parent, name, state.active.0, Some((target, inherited != 0)));
        Ok(())
    }
    /// Deletes the row of one name in one generation; returns the rows deleted.
    pub(crate) fn unbind_name(
        &self,
        kind: StatementKind,
        parent: i64,
        name: &[u8],
        gen: i64,
    ) -> OverlayResult<u64> {
        let dropped = self.execute(
            kind,
            sql::DIRECTORY_ENTRY_DROP,
            &[&parent, &name, &gen],
            24 + name.len() as u64,
        )?;
        self.renew_name(parent, name, gen, None);
        Ok(dropped)
    }
    /// Binds or whiteouts one name at the active generation inside the caller's
    /// transaction; true when the active generation gained a row.
    pub(crate) fn put_directory_entry(
        &self,
        state: &WorkspaceState,
        parent: i64,
        name: &[u8],
        target: Option<i64>,
        base: i64,
    ) -> OverlayResult<bool> {
        let (added, inherited) = self.name_inheritance(state, parent, name, base)?;
        self.bind_name(state, parent, name, target, inherited)?;
        Ok(added)
    }
    /// One reply-attempt ticket and revision for a whole atomic job.
    pub(crate) fn settle(
        &self,
        state: &WorkspaceState,
        inodes: i64,
        directory_entries: i64,
    ) -> OverlayResult<Publication> {
        let revision = state
            .revision
            .checked_add(1)
            .ok_or(OverlayError::Invalid("revision exhausted"))?;
        self.dirty_counts(inodes, directory_entries)?;
        self.change_state(|state| {
            state.revision = revision;
            Ok(())
        })?;
        let publication = Publication {
            engine: self.identity,
            revision,
            generation: state.active,
        };
        self.issue(publication);
        Ok(publication)
    }
    /// Publishes a bounded first-path job and returns retained reply-attempt custody.
    /// The caller supplies semantically checked final values. Atomic namespace
    /// operations with several affected inodes use the compound job instead.
    pub fn publish(
        &self,
        inode: &Inode,
        name: Option<&DirectoryEntry>,
        cell: Option<&Cell>,
    ) -> OverlayResult<Publication> {
        check(inode)?;
        let key = name
            .map(|name| {
                let parent = check_name(name.parent, &name.name)?;
                let target = match name.serial {
                    Some(0) => return Err(OverlayError::Invalid("zero inode serial")),
                    Some(serial) => Some(integer(serial)?),
                    None => None,
                };
                Ok((parent, target))
            })
            .transpose()?;
        if let Some(cell) = cell {
            crate::payload::check(cell)?;
        }
        self.atomic(|| {
            let state = self.live()?;
            let (added, layer) = self.put_inode(&state, inode)?;
            let mut directory_entries = 0;
            if let (Some(name), Some((parent, target))) = (name, key) {
                directory_entries = i64::from(self.put_directory_entry(
                    &state,
                    parent,
                    &name.name,
                    target,
                    i64::from(name.inherited) * integer(inode.serial)?,
                )?);
            }
            if let Some(cell) = cell {
                self.put_cell(integer(inode.serial)?, &layer, cell)?;
            }
            if inode.kind == InodeKind::File {
                let left = Left::of(&layer, &state, cell.is_some());
                self.detach_orphan(&state, inode, left)?;
            }
            self.settle(&state, i64::from(added), directory_entries)
        })
    }
    /// Final local name row, with a whiteout distinguishable from no overlay row.
    pub fn directory_entry(
        &self,
        parent: u64,
        name: &[u8],
    ) -> OverlayResult<Option<DirectoryEntry>> {
        let state = self.live()?;
        self.latest_name(&state, parent, name)
    }
    pub(super) fn latest_name(
        &self,
        state: &WorkspaceState,
        parent: u64,
        name: &[u8],
    ) -> OverlayResult<Option<DirectoryEntry>> {
        let rows = self.local_name(state, integer(parent)?, name, false)?;
        Ok(rows
            .active
            .or(rows.lower)
            .map(|(serial, inherited)| DirectoryEntry {
                parent,
                name: name.to_vec(),
                serial,
                inherited,
            }))
    }
}

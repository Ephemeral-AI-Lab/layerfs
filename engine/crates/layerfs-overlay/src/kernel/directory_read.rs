//! READDIR's reading visit: one read-only owner job that records nothing.
use crate::{
    db::{integer, unsigned},
    inode::optional_serial,
    sql, DirectoryEntry, DirectoryEntryWindow, Generation, Inode, InodeKind, KernelDirectory,
    KernelDirectoryAttributeScope, KernelDirectoryCursor, KernelDirectoryPage, KernelDirectoryRead,
    KernelMount, Overlay, OverlayError, OverlayResult, StatementKind, WorkspaceState, PAGE_ROWS,
};
/// The names of one published reply: one length byte and the bytes of each.
struct Names<'b>(&'b [u8]);
impl<'b> Iterator for Names<'b> {
    /// None for what is no name; nothing follows it.
    type Item = Option<&'b [u8]>;
    fn next(&mut self) -> Option<Self::Item> {
        let (length, tail) = self.0.split_first()?;
        let length = usize::from(*length);
        if length == 0 || tail.len() < length {
            self.0 = &[];
            return Some(None);
        }
        let (name, rest) = tail.split_at(length);
        self.0 = rest;
        Some(Some(name))
    }
}
pub(crate) fn decode_names(blob: &[u8]) -> Option<Vec<Vec<u8>>> {
    Names(blob).map(|name| name.map(<[u8]>::to_vec)).collect()
}
impl Overlay {
    /// The reply that holds `cookie`, and the cookie's name in it. A number
    /// below the handle's floor is no offset since the handle's last rewind.
    pub(crate) fn kernel_directory_cursor(
        &self,
        directory: KernelDirectory,
        offset: u64,
        floor: u64,
    ) -> OverlayResult<KernelDirectoryCursor> {
        match offset {
            0 => return Ok(KernelDirectoryCursor::Start),
            1 => return Ok(KernelDirectoryCursor::AfterDot),
            2 => return Ok(KernelDirectoryCursor::Names(None)),
            _ if offset < floor => return Ok(KernelDirectoryCursor::Rewound),
            _ => {}
        }
        let state = self.open.borrow();
        let store = state
            .cookies
            .get(&directory.cookies)
            .ok_or(OverlayError::Stale)?;
        let (first, page) = store
            .offsets
            .range(floor..=offset)
            .next_back()
            .ok_or(OverlayError::Stale)?;
        // Only an accepted entry's number is an offset: one past the reply's
        // last name was never handed out.
        let index = usize::try_from(offset - first).map_err(|_| OverlayError::Stale)?;
        let name = Names(&page.names).nth(index).ok_or(OverlayError::Stale)?;
        let name = name.ok_or(OverlayError::Invalid("cookie names"))?;
        Ok(KernelDirectoryCursor::Names(Some(name.to_vec())))
    }
    /// READDIR's reading visit. The fence on the open directory descriptor
    /// (the Workspace row, the mount, the handle), the position the kernel
    /// offset denotes, the parent for a reply that starts before `..`, the
    /// directory's local row, and one window of current local names with
    /// the kinds of their local inodes, and for a reply that shows facts with
    /// the whole rows. `after` continues an earlier window
    /// of the same request and is never before the offset's own name.
    ///
    /// Nothing is written and nothing is recorded: the page's source is the
    /// current base, named for the request to read inherited names from.
    pub fn read_kernel_directory_visit(
        &self,
        mount: KernelMount,
        serial: u64,
        handle: u64,
        read: &KernelDirectoryRead,
    ) -> OverlayResult<KernelDirectoryPage> {
        let (offset, after, rows) = (read.offset, read.after.as_deref(), read.names);
        if after.is_some_and(|name| name.is_empty() || name.len() > 255) {
            return Err(OverlayError::Invalid("kernel directory continuation"));
        }
        if rows == 0 || rows > PAGE_ROWS {
            return Err(OverlayError::Invalid("kernel directory window"));
        }
        let (state, floor) = self.directory_fence(mount, serial, handle, true)?;
        let held = self.held_directory(handle)?;
        let directory = held.directory;
        // A final getdents still passes the normal live mount and handle
        // fence. Only an exact match can skip decoding and merging names.
        let cursor = if after.is_none()
            && offset >= floor
            && held.end == Some((offset, state.revision, state.installed, state.base_root))
        {
            KernelDirectoryCursor::End
        } else {
            self.kernel_directory_cursor(directory, offset, floor)?
        };
        let source = self.visit_source(state)?;
        if matches!(
            cursor,
            KernelDirectoryCursor::Rewound | KernelDirectoryCursor::End
        ) {
            return Ok(KernelDirectoryPage {
                directory,
                cursor,
                revision: state.revision,
                floor,
                parent: None,
                after: None,
                local: DirectoryEntryWindow {
                    source,
                    parent: serial,
                    parent_inode: None,
                    rows,
                    active: Vec::new(),
                    captured: Vec::new(),
                },
                local_inodes: Vec::new(),
                local_kinds: Vec::new(),
                attributes: None,
                inline_directories: false,
            });
        }
        if let (Some(after), Some(minimum)) = (after, cursor.after_name()) {
            if after < minimum {
                return Err(OverlayError::Invalid("kernel directory continuation"));
            }
        }
        let parent = match offset {
            0 | 1 => Some(self.kernel_parent(mount, serial)?),
            _ => None,
        };
        let parent_inode = self.inode_at(serial, state.active, state.installed)?;
        let after = after.or(cursor.after_name()).map(<[u8]>::to_vec);
        let start = after.as_deref().unwrap_or(&[]);
        let mut local_inodes = Vec::new();
        let mut local_kinds = Vec::new();
        let (active, captured) = if !self.touched.borrow().parent(integer(serial)?) {
            (Vec::new(), Vec::new())
        } else if read.attributes {
            let facts = sql::LISTED_FACTS;
            self.listed_names(&state, (serial, start, rows), facts, |row, serial, kind| {
                local_inodes.push((serial, listed_inode(row, serial, kind)?));
                Ok(())
            })?
        } else {
            let kinds = sql::LISTED_KINDS;
            self.listed_names(&state, (serial, start, rows), kinds, |_, serial, kind| {
                local_kinds.push((serial, kind));
                Ok(())
            })?
        };
        // One row per serial, ascending by serial: a captured window reads the
        // same latest row of a serial as the active one.
        local_inodes.sort_unstable_by_key(|row| row.0);
        local_inodes.dedup_by_key(|row| row.0);
        local_kinds.sort_unstable_by_key(|row| row.0);
        local_kinds.dedup_by_key(|row| row.0);
        Ok(KernelDirectoryPage {
            directory,
            cursor,
            revision: state.revision,
            floor,
            parent,
            after,
            local: DirectoryEntryWindow {
                source,
                parent: serial,
                parent_inode,
                rows,
                active,
                captured,
            },
            local_inodes,
            local_kinds,
            inline_directories: !read.attributes
                && offset == 0
                && directory.caches_listing()
                && state.uncommitted() == (0, 0)
                && state.captured.is_none()
                && state.consolidating.is_none(),
            // A capture resets dirty_inodes while its lower rows remain
            // visible.
            attributes: (read.attributes
                && (state.dirty_inodes != 0
                    || state.captured.is_some()
                    || state.consolidating.is_some()))
            .then_some(KernelDirectoryAttributeScope {
                directory,
                floor,
                root: state.base_root,
                installed: state.installed,
                revision: state.revision,
            }),
        })
    }
    /// One window of the names each visible generation binds under a
    /// directory: the active one's and a captured one's. `listed` is given
    /// each bound serial that has a local row, with that row's kind.
    fn listed_names(
        &self,
        state: &WorkspaceState,
        (parent, after, rows): (u64, &[u8], usize),
        [own, latest]: [&'static str; 2],
        mut listed: impl FnMut(&rusqlite::Row<'_>, u64, InodeKind) -> rusqlite::Result<()>,
    ) -> OverlayResult<(Vec<DirectoryEntry>, Vec<DirectoryEntry>)> {
        let key = integer(parent)?;
        // While no capture is open every visible row is of one generation, and
        // no other is left once maintenance has retired those a Commit saved.
        let alone = state.active.0 == state.installed + 1
            && !self.maintenance_ready.get()
            && self.open.borrow().captured.len() == 0;
        let mut window = |generation: Generation| {
            let bound: [&dyn rusqlite::ToSql; 5] = [
                &generation.0,
                &key,
                &after,
                &state.active.0,
                &state.installed,
            ];
            let (sql, bound) = if alone {
                (own, &bound[..3])
            } else {
                (latest, &bound[..])
            };
            self.query_rows(
                (StatementKind::DirectoryEntry, sql),
                bound,
                8 * bound.len() as u64 + after.len() as u64,
                rows,
                |row| {
                    let serial = optional_serial(row.get(1)?, 1)?;
                    if let Some((serial, kind)) = serial.zip(listed_kind(row)?) {
                        listed(row, serial, kind)?;
                    }
                    Ok(DirectoryEntry {
                        inherited: row.get(2)?,
                        parent,
                        name: row.get(0)?,
                        serial,
                    })
                },
            )
        };
        let active = window(state.active)?;
        let captured = match state.captured.or(state.consolidating) {
            Some(generation) => window(generation)?,
            None => Vec::new(),
        };
        Ok((active, captured))
    }
}
/// The kind of the local row of a listed name's inode; None when the name
/// binds none or its inode is inherited from the base alone.
fn listed_kind(row: &rusqlite::Row<'_>) -> rusqlite::Result<Option<InodeKind>> {
    Ok(match row.get::<_, Option<i64>>(3)? {
        None => None,
        Some(1) => Some(InodeKind::File),
        Some(2) => Some(InodeKind::Directory),
        Some(3) => Some(InodeKind::Symlink),
        Some(_) => return Err(rusqlite::Error::InvalidQuery),
    })
}
/// The rest of that row, which [`crate::sql::LISTED_FACTS`] reads after its kind.
fn listed_inode(row: &rusqlite::Row<'_>, serial: u64, kind: InodeKind) -> rusqlite::Result<Inode> {
    Ok(Inode {
        serial,
        kind,
        mode: row.get(4)?,
        mtime_seconds: row.get(5)?,
        mtime_nanoseconds: row.get(6)?,
        nlink: unsigned(row, 7)?,
        size: unsigned(row, 8)?,
        inherited_cutoff: unsigned(row, 9)?,
        born: unsigned(row, 10)?,
        entries: unsigned(row, 11)?,
    })
}

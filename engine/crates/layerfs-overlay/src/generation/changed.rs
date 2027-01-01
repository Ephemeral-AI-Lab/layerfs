//! The changes the installed base does not hold yet, for an observation.
//!
//! One generation holds them. While a Commit runs, and until the rows of one
//! that failed are folded back, there are two: the sealed generation, and
//! above it the one that takes the changes made since. Of a name or an inode
//! with a row in both, the upper row is the one the Workspace shows. A window
//! reads both and answers that row, once.
use super::capture::entry;
use crate::{
    db::integer, inode, sql, DirectoryEntry, Generation, Inode, InodeKind, KernelLink, Overlay,
    OverlayError, OverlayResult, StatementKind, WorkspaceState,
};
use std::cmp::Ordering;
use std::collections::BTreeSet;

/// Rows one window reads, of both generations together. A name's row brings
/// one more, that of the inode it binds, so this is half a page.
pub const CHANGED_ROWS: usize = crate::PAGE_ROWS / 2;

/// One changed name, and the kind of the inode it binds as that inode's
/// changed row has it: one the base holds and nothing changed has none.
pub type ChangedName = (DirectoryEntry, Option<InodeKind>);

/// Rows one window of [`Overlay::changed_folders`] reads. Most are neither
/// joined nor copied, so it is a short job: a pass takes many of them, and
/// whoever changes the Workspace meanwhile waits for one at a time.
pub const FOLDER_ROWS: usize = crate::PAGE_ROWS / 2;

/// A row of a changed name, where a window of [`Overlay::changed_folders`]
/// ended.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct NameRow {
    parent: i64,
    name: Vec<u8>,
    generation: i64,
}

impl NameRow {
    /// The directory that holds the name.
    pub fn parent(&self) -> u64 {
        self.parent as u64
    }
}

/// One window of [`Overlay::changed_folders`].
#[derive(Clone, Debug, Default)]
pub struct ChangedFolders {
    /// The names it keeps, each with the inode it binds.
    pub names: Vec<KernelLink>,
    /// The row that the next window goes on from; none when it was the last.
    pub next: Option<NameRow>,
}

/// The generation below the active one that the installed base lacks.
fn sealed(state: &WorkspaceState) -> Option<Generation> {
    state.captured.or(state.consolidating)
}

impl Overlay {
    /// The first changed names after `(parent, name)`, in that order, at most
    /// `rows` and at most what [`CHANGED_ROWS`] allows. After an empty window
    /// there are no more. `inherited` says whether the installed base binds
    /// the name.
    pub fn changed_names(
        &self,
        after: Option<(u64, &[u8])>,
        rows: usize,
    ) -> OverlayResult<Vec<ChangedName>> {
        let (parent, name) = after.unwrap_or((0, &[]));
        if name.len() > 255 {
            return Err(OverlayError::Invalid("changed name cursor"));
        }
        let parent = integer(parent)?;
        let state = self.live()?;
        let names = self.changed(
            &state,
            rows,
            |generation, rows| {
                let other = if generation == state.active {
                    sealed(&state).unwrap_or(state.active)
                } else {
                    state.active
                };
                let all_params: [&dyn rusqlite::ToSql; 4] =
                    [&generation.0, &parent, &name, &other.0];
                let (statement, parameters): (&str, &[&dyn rusqlite::ToSql]) =
                    if other == generation {
                        (sql::CHANGED_NAMES, &all_params[..3])
                    } else {
                        (sql::CHANGED_NAMES_OTHER, &all_params[..])
                    };
                self.query_rows(
                    (StatementKind::Capture, statement),
                    parameters,
                    24 + name.len() as u64,
                    rows,
                    |row| {
                        let bound = row.get::<_, Option<i64>>(4)?;
                        let kind = bound.map(|_| inode::kind(row, 4)).transpose()?;
                        Ok((entry(row)?, kind))
                    },
                )
            },
            |(upper, _), (lower, _)| (upper.parent, &upper.name).cmp(&(lower.parent, &lower.name)),
            |(upper, kind), (lower, _)| {
                let inherited = lower.inherited;
                (DirectoryEntry { inherited, ..upper }, kind)
            },
        )?;
        Ok(names)
    }
    /// The changed names that bind a directory with a change below it, and
    /// those that bind an inode of `wanted`, among the [`FOLDER_ROWS`] rows
    /// that follow `from` in the order of the table, or, `down`, that go before
    /// it. Without `from` they are the first, or the last, there are.
    ///
    /// A name is kept by its directory and nothing tells where an inode is
    /// bound, so a caller that misses the place of a directory goes through the
    /// changed names, once, and keeps those of directories. The marks say which
    /// they are ([`Touched`](crate::namespace::touched::Touched)): such a
    /// directory was made since the base, and then has changed names below it,
    /// or it was moved.
    pub fn changed_folders(
        &self,
        from: Option<&NameRow>,
        down: bool,
        wanted: &BTreeSet<u64>,
    ) -> OverlayResult<ChangedFolders> {
        let state = self.live()?;
        let (statement, end) = if down {
            (sql::NAMES_DOWN, i64::MAX)
        } else {
            (sql::NAMES_UP, 0)
        };
        let (parent, name, generation) = from.map_or((end, &[][..], 0), |row| {
            (row.parent, row.name.as_slice(), row.generation)
        });
        let touched = self.touched.borrow();
        let kept = |serial: &u64| wanted.contains(serial) || touched.parent(*serial as i64);
        let (mut rows, mut next) = (0, None);
        let mut names = Vec::new();
        self.query_rows(
            (StatementKind::Capture, statement),
            &[&parent, &name, &generation],
            16 + name.len() as u64,
            FOLDER_ROWS,
            |row| {
                rows += 1;
                let serial = row.get::<_, Option<i64>>(3)?.map(|serial| serial as u64);
                let serial = serial.filter(kept);
                if serial.is_none() && rows < FOLDER_ROWS {
                    return Ok(());
                }
                let row = NameRow {
                    parent: row.get(0)?,
                    name: row.get(1)?,
                    generation: row.get(2)?,
                };
                if let Some(serial) = serial.filter(|_| row.generation > state.installed) {
                    let link = KernelLink {
                        serial,
                        parent: row.parent(),
                        name: row.name.clone(),
                    };
                    names.push((link, row.generation));
                }
                if rows == FOLDER_ROWS {
                    next = Some(row);
                }
                Ok(())
            },
        )?;
        let mut found = ChangedFolders {
            names: Vec::with_capacity(names.len()),
            next,
        };
        for (link, generation) in names {
            // The Workspace shows the upper row of a name with two.
            if generation != state.active.0 {
                let shown = self.directory_entry(link.parent, &link.name)?;
                if shown.and_then(|row| row.serial) != Some(link.serial) {
                    continue;
                }
            }
            // Marks that are used up tell nothing: then the inode's own row
            // says what it is, and one without a row may be a directory that
            // was moved.
            if !touched.exact() && !wanted.contains(&link.serial) {
                let serial = integer(link.serial)?;
                let rows = self.layers(serial, state.active.0, state.installed)?;
                if (rows.first()).is_some_and(|row| row.kind != InodeKind::Directory) {
                    continue;
                }
            }
            found.names.push(link);
        }
        Ok(found)
    }
    /// The first changed inodes after `after`, in the windows of
    /// [`Self::changed_names`].
    pub fn changed_inodes(&self, after: u64, rows: usize) -> OverlayResult<Vec<Inode>> {
        let after = integer(after)?;
        self.changed(
            &self.live()?,
            rows,
            |generation, rows| {
                self.query_rows(
                    (StatementKind::Capture, sql::INODE_CAPTURE),
                    &[&generation.0, &after],
                    24,
                    rows,
                    inode::decode,
                )
            },
            |upper, lower| upper.serial.cmp(&lower.serial),
            |upper, _| upper,
        )
    }
    /// The first rows of both generations in `order`, where `one` makes one
    /// row of two that `order` finds equal.
    fn changed<T>(
        &self,
        state: &WorkspaceState,
        rows: usize,
        read: impl Fn(Generation, usize) -> OverlayResult<Vec<T>>,
        order: impl Fn(&T, &T) -> Ordering,
        one: impl Fn(T, T) -> T,
    ) -> OverlayResult<Vec<T>> {
        let Some(sealed) = sealed(state) else {
            return read(state.active, rows.min(CHANGED_ROWS));
        };
        // Each list ends its domain or holds `rows` rows, so the first `rows`
        // of the two together are the first there are.
        let rows = rows.min(CHANGED_ROWS / 2);
        let mut upper = read(state.active, rows)?.into_iter().peekable();
        let mut lower = read(sealed, rows)?.into_iter().peekable();
        let mut merged = Vec::new();
        while merged.len() < rows {
            let next = match (upper.peek(), lower.peek()) {
                (Some(above), Some(below)) => order(above, below),
                (Some(_), None) => Ordering::Less,
                (None, Some(_)) => Ordering::Greater,
                (None, None) => break,
            };
            let above = next.is_le().then(|| upper.next()).flatten();
            let below = next.is_ge().then(|| lower.next()).flatten();
            merged.extend(match (above, below) {
                (Some(above), Some(below)) => Some(one(above, below)),
                (above, below) => above.or(below),
            });
        }
        Ok(merged)
    }
}

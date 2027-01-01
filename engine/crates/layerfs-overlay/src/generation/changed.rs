//! The changes the installed base does not hold yet, for an observation.
//!
//! One generation holds them. While a Commit runs, and until the rows of one
//! that failed are folded back, there are two: the sealed generation, and
//! above it the one that takes the changes made since. Of a name or an inode
//! with a row in both, the upper row is the one the Workspace shows. A window
//! reads both and answers that row, once.
use super::capture::entry;
use crate::{
    db::integer, inode, sql, DirectoryEntry, Generation, Inode, InodeKind, Overlay, OverlayError,
    OverlayResult, StatementKind, WorkspaceState,
};
use std::cmp::Ordering;

/// Rows one window reads, of both generations together. A name's row brings
/// one more, that of the inode it binds, so this is half a page.
pub const CHANGED_ROWS: usize = crate::PAGE_ROWS / 2;

/// One changed name, the kind of the inode it binds as that inode's changed
/// row has it (one the base holds and nothing changed has none), and the inode
/// that the installed base binds to the name.
pub type ChangedName = (DirectoryEntry, Option<InodeKind>, Option<u64>);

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
        let mut names = self.changed(
            &state,
            rows,
            |generation, rows| {
                self.query_rows(
                    (StatementKind::Capture, sql::CHANGED_NAMES),
                    &[&generation.0, &parent, &name],
                    24 + name.len() as u64,
                    rows,
                    |row| {
                        let bound = row.get::<_, Option<i64>>(4)?;
                        let kind = bound.map(|_| inode::kind(row, 4)).transpose()?;
                        let had = inode::optional_serial(row.get(3)?, 3)?;
                        Ok((entry(row)?, kind, had.filter(|serial| *serial != 0)))
                    },
                )
            },
            |(upper, ..), (lower, ..)| {
                (upper.parent, &upper.name).cmp(&(lower.parent, &lower.name))
            },
            |(upper, kind, _), (lower, _, had)| {
                let inherited = lower.inherited;
                (DirectoryEntry { inherited, ..upper }, kind, had)
            },
        )?;
        if sealed(&state).is_some() {
            self.missing_kinds(&state, &mut names)?;
        }
        Ok(names)
    }

    /// Only the returned bindings need a fallback. A missing same-generation
    /// row leaves at most one live inode row, in the other generation.
    fn missing_kinds(
        &self,
        state: &WorkspaceState,
        names: &mut [ChangedName],
    ) -> OverlayResult<()> {
        let mut serials = Vec::new();
        let mut slots = Vec::new();
        for (entry, kind, _) in names {
            if let (Some(serial), None) = (entry.serial, &kind) {
                if self.touched.borrow().inode(integer(serial)?) {
                    serials.push(serial);
                    slots.push(kind);
                }
            }
        }
        if serials.is_empty() {
            return Ok(());
        }
        let requested = inode::serials_json(&serials)?;
        let kinds = self.query(
            StatementKind::Inode,
            sql::CHANGED_KINDS,
            &[&requested, &state.installed, &state.active.0],
            requested.len() as u64 + 16,
            |row| Ok((row.get::<_, u16>(0)?, inode::kind(row, 1)?)),
        )?;
        for (index, kind) in kinds {
            *slots[usize::from(index)] = Some(kind);
        }
        Ok(())
    }

    /// The first changed inodes after `after`, in the windows of
    /// [`Self::changed_names`], each with the mode it has in the installed base.
    pub fn changed_inodes(&self, after: u64, rows: usize) -> OverlayResult<Vec<(Inode, u16)>> {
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
                    |row| Ok((inode::decode(row)?, row.get(10)?)),
                )
            },
            |(upper, _), (lower, _)| upper.serial.cmp(&lower.serial),
            |(upper, _), (_, mode)| (upper, mode),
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

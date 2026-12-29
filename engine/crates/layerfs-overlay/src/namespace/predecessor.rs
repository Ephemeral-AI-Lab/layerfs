//! The file a rename put another in place of (#352 F-063).
//!
//! git, editors and package managers replace a file by writing a new one and
//! renaming it over the old: the result is a new inode, so Commit finds no
//! base file of its own to offer its chunks as delta bases. The rename records
//! the replaced serial here instead, for that construction. It is advisory: it
//! offers a delta base, says nothing about bytes, and a predecessor that is
//! gone by Commit offers nothing. A file of any size asks for it (#88). A
//! file replaced without a rename (`rm f` then writing `f`) records nothing
//! here: Commit offers it the file the base holds at its path instead.
//!
//! When the replaced file is itself fresh (created since the installed base)
//! and a rename put it in place, its own predecessor is inherited, so a chain
//! of replacements between Commits ends at the file the base holds. A
//! replaced file the base holds is the predecessor itself, whatever row it
//! kept from before the install. The replaced file's row is removed either
//! way: one row per file a rename put in place.
//!
//! Commit asks only for a file created since the installed base, and such a
//! file has an inode row. So a moved file with no row records nothing, and
//! `Overlay::drop_inode` removes the record with the file's last row.
use crate::{
    db::{integer, unsigned},
    CapturedReader, Overlay, OverlayResult, StatementKind,
};
use rusqlite::ToSql;

const RECORD: &str = "INSERT OR REPLACE INTO fs_predecessor VALUES(?1,?2)";
/// The record of the replaced file becomes the one of the moved file.
const MOVE: &str = "UPDATE OR REPLACE fs_predecessor SET inode=?1
    WHERE inode=?2 AND predecessor<>?1";
/// A file never stands as its own predecessor: a hard-linked file renamed
/// back over the one that replaced it records nothing.
const INHERIT: &str = "INSERT OR REPLACE INTO fs_predecessor(inode,predecessor)
    SELECT ?1,p FROM (SELECT coalesce((SELECT predecessor FROM fs_predecessor
    WHERE inode=?2),?2) AS p) WHERE p<>?1";
const RELEASE: &str = "DELETE FROM fs_predecessor WHERE inode=?1";
/// The records from ?1 to ?2, at most `PAGE_ROWS` of them.
const READ: &str = "SELECT inode,predecessor FROM fs_predecessor
    WHERE inode>=?1 AND inode<=?2 ORDER BY inode LIMIT 1024";

impl Overlay {
    /// Inside a rename's job: `moved` now stands where `replaced` stood;
    /// `fresh` says the replaced file was created since the installed base.
    pub(crate) fn record_predecessor(
        &self,
        moved: u64,
        replaced: u64,
        fresh: bool,
    ) -> OverlayResult<()> {
        let (moved, replaced) = (integer(moved)?, integer(replaced)?);
        let state = self.state()?;
        let local = self
            .local_row(moved, state.active, state.installed)?
            .is_some();
        let run =
            |sql, serials: &[&dyn ToSql]| self.execute(StatementKind::Inode, sql, serials, 16);
        if local {
            self.touched.borrow_mut().mark_predecessor(moved);
        }
        // Most replaced files have no record: nothing is read or removed then.
        let recorded = self.touched.borrow().predecessor(replaced);
        if local && fresh && recorded {
            if run(MOVE, &[&moved, &replaced])? == 1 {
                return Ok(());
            }
            run(INHERIT, &[&moved, &replaced])?;
        } else if local {
            run(RECORD, &[&moved, &replaced])?;
        }
        if recorded {
            run(RELEASE, &[&replaced])?;
        }
        Ok(())
    }

    /// The recorded predecessor of each serial, at most one captured page of
    /// them per call, in ascending order. A serial no rename put in place has
    /// none. The rows from the first to the last serial are read a page at a
    /// time, and there are few: one for each file a rename put in place.
    pub fn captured_predecessors(
        &self,
        reader: CapturedReader,
        serials: &[u64],
    ) -> OverlayResult<Vec<Option<u64>>> {
        self.check_captured_reader(reader)?;
        if serials.len() > crate::PAGE_ROWS || !serials.windows(2).all(|two| two[0] < two[1]) {
            return Err(crate::OverlayError::Invalid("captured predecessor window"));
        }
        let mut found = vec![None; serials.len()];
        let mut next = 0;
        while let (Some(first), Some(last)) = (serials.get(next), serials.last()) {
            let (first, last) = (integer(*first)?, integer(*last)?);
            let rows = self.query(StatementKind::Capture, READ, &[&first, &last], 16, |row| {
                Ok((unsigned(row, 0)?, unsigned(row, 1)?))
            })?;
            for (serial, predecessor) in &rows {
                if let Ok(at) = serials.binary_search(serial) {
                    found[at] = Some(*predecessor);
                }
            }
            match rows.last() {
                Some((reached, _)) if rows.len() == crate::PAGE_ROWS => {
                    next = serials.partition_point(|serial| serial <= reached);
                }
                _ => break,
            }
        }
        Ok(found)
    }
}

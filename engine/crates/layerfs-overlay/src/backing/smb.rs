//! Two independent, generation-scoped Samba attributes on the inode.
//! The Linux xattr size limit applies to each value, never to the tree.
use super::connection::integer;
use crate::{CapturedReader, Generation, Overlay, OverlayResult as Result, StatementKind};
use rusqlite::OptionalExtension;

pub(super) const SCHEMA: &str = "CREATE TABLE smb_metadata (
 inode INTEGER NOT NULL CHECK(inode>0), generation INTEGER NOT NULL CHECK(generation>0),
 dos INTEGER NOT NULL CHECK(dos IN (0,1)),
 value BLOB NOT NULL CHECK(length(value) BETWEEN 1 AND 65536),
 PRIMARY KEY(inode,dos,generation),
 FOREIGN KEY(inode,generation) REFERENCES fs_inode(inode,generation) ON DELETE CASCADE) STRICT, WITHOUT ROWID;";

impl Overlay {
    pub(crate) fn put_smb(
        &self,
        serial: u64,
        generation: Generation,
        dos: bool,
        value: &[u8],
    ) -> Result<()> {
        self.execute(
            StatementKind::Inode,
            "INSERT INTO smb_metadata VALUES (?1,?2,?3,?4)
       ON CONFLICT(inode,dos,generation) DO UPDATE SET value=excluded.value",
            &[&integer(serial)?, &generation.number(), &dos, &value],
            value.len() as u64,
        )?;
        Ok(())
    }
    pub(crate) fn fold_smb(&self, serial: i64, lower: i64, active: i64) -> Result<()> {
        self.execute(
            StatementKind::Inode,
            "INSERT INTO smb_metadata SELECT inode,?3,dos,value FROM smb_metadata
       WHERE inode=?1 AND generation=?2 ON CONFLICT(inode,dos,generation) DO NOTHING",
            &[&serial, &lower, &active],
            24,
        )?;
        Ok(())
    }
    pub fn smb_value(
        &self,
        serial: u64,
        dos: bool,
        reader: Option<CapturedReader>,
    ) -> Result<Option<Vec<u8>>> {
        self.available()?;
        let (floor, top) = if let Some(reader) = reader {
            self.check_captured_reader(reader)?;
            (reader.installed, reader.capture.generation.number())
        } else {
            let state = self.live()?;
            (state.installed, state.active.number())
        };
        Ok(self.connection.prepare_cached(
      "SELECT value FROM smb_metadata WHERE inode=?1 AND dos=?2 AND generation>?3 AND generation<=?4
       ORDER BY generation DESC LIMIT 1")?.query_row((integer(serial)?,dos,floor,top),|r|r.get(0)).optional()?)
    }
}

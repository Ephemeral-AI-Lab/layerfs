//! Windows-only private metadata and explicit process-crash salvage.
//! No Store I/O, SQL replay or power-loss contract. SQLite MEMORY journaling
//! writes database pages on transaction completion. An empty lease file means
//! a writer might have died while changing those pages.
pub(crate) mod checkpoint;
use crate::{
    CapturedReader, Generation, Overlay, OverlayError as Error, OverlayResult as Result,
    StatementKind, WorkspaceState,
};
use layerfs_win32::ntfs;
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use std::{fs::File, os::windows::fs::FileExt, path::Path};

pub(super) const WINDOWS_SCHEMA: &str = "CREATE TABLE win_acl (
 inode INTEGER NOT NULL CHECK(inode>0), generation INTEGER NOT NULL CHECK(generation>0),
 descriptor BLOB NOT NULL CHECK(length(descriptor) BETWEEN 20 AND 65536),
 PRIMARY KEY(inode,generation),
 FOREIGN KEY(inode,generation) REFERENCES fs_inode(inode,generation) ON DELETE CASCADE) STRICT, WITHOUT ROWID;
CREATE TABLE win_flags (
 inode INTEGER NOT NULL CHECK(inode>0), generation INTEGER NOT NULL CHECK(generation>0),
 flags INTEGER NOT NULL CHECK((flags & ~0x2026)=0),
 PRIMARY KEY(inode,generation),
 FOREIGN KEY(inode,generation) REFERENCES fs_inode(inode,generation) ON DELETE CASCADE) STRICT, WITHOUT ROWID;
CREATE TABLE win_revision (
 singleton INTEGER PRIMARY KEY CHECK(singleton=1),
 revision INTEGER NOT NULL CHECK(revision>=0)
) STRICT;
INSERT INTO win_revision VALUES(1,0);";

const REVISION_WRITE: &str =
    "UPDATE win_revision SET revision=?1 WHERE singleton=1 AND revision=?2";

pub(super) struct Recovery {
    lease: File,
    identity: (u64, u64),
    invalid: bool,
    preserve_on_close: bool,
}

fn identity(path: &Path) -> Result<(u64, u64)> {
    Ok(ntfs::checked_file(&File::open(path)?, path)?.identity)
}

impl Overlay {
    pub(crate) fn put_acl(&self, serial: u64, generation: Generation, sd: &[u8]) -> Result<()> {
        self.execute(StatementKind::Inode,
          "INSERT INTO win_acl VALUES (?1,?2,?3) ON CONFLICT(inode,generation) DO UPDATE SET descriptor=excluded.descriptor",
          &[&super::connection::integer(serial)?,&generation.number(),&sd],sd.len() as u64)?;
        Ok(())
    }

    pub(crate) fn put_flags(&self, serial: u64, generation: Generation, flags: u32) -> Result<()> {
        self.execute(StatementKind::Inode,
            "INSERT INTO win_flags VALUES (?1,?2,?3) ON CONFLICT(inode,generation) DO UPDATE SET flags=excluded.flags",
            &[&super::connection::integer(serial)?,&generation.number(),&flags],4)?;
        Ok(())
    }

    pub(crate) fn fold_windows_metadata(&self, serial: i64, lower: i64, active: i64) -> Result<()> {
        for sql in [
            "INSERT INTO win_acl SELECT inode,?3,descriptor FROM win_acl WHERE inode=?1 AND generation=?2
             ON CONFLICT(inode,generation) DO NOTHING",
            "INSERT INTO win_flags SELECT inode,?3,flags FROM win_flags WHERE inode=?1 AND generation=?2
             ON CONFLICT(inode,generation) DO NOTHING",
        ] {
            self.execute(StatementKind::Inode, sql, &[&serial,&lower,&active],24)?;
        }
        Ok(())
    }

    pub fn windows_flags(
        &self,
        serial: u64,
        reader: Option<CapturedReader>,
    ) -> Result<Option<u32>> {
        let (floor, top) = self.windows_range(reader)?;
        Ok(self.connection.prepare_cached(
            "SELECT flags FROM win_flags WHERE inode=?1 AND generation>?2 AND generation<=?3 ORDER BY generation DESC LIMIT 1")?
            .query_row((super::connection::integer(serial)?,floor,top),|r|r.get(0)).optional()?)
    }

    /// Captured readers never see a later change, even on the same inode.
    fn windows_range(&self, reader: Option<CapturedReader>) -> Result<(i64, i64)> {
        self.available()?;
        let (floor, top) = if let Some(reader) = reader {
            self.check_captured_reader(reader)?;
            (reader.installed, reader.capture.generation.number())
        } else {
            let state = self.live()?;
            (state.installed, state.active.number())
        };
        Ok((floor, top))
    }

    pub fn windows_acl(
        &self,
        serial: u64,
        reader: Option<CapturedReader>,
    ) -> Result<Option<Vec<u8>>> {
        let (floor, top) = self.windows_range(reader)?;
        Ok(self.connection.prepare_cached(
        "SELECT descriptor FROM win_acl WHERE inode=?1 AND generation>?2 AND generation<=?3 ORDER BY generation DESC LIMIT 1")?
        .query_row((super::connection::integer(serial)?,floor,top),|r|r.get(0)).optional()?)
    }

    /// Called once, after bind and before exposing any kernel mount.
    pub fn windows_start(&self, lease: File, previous: Option<&Path>) -> Result<()> {
        let current = self.live()?;
        if current.revision != 0 || self.recovery.borrow().is_some() {
            return Err(Error::Stale);
        }
        if let Some(dir) = previous {
            self.salvage(dir, current)?;
        }
        self.windows_attach(lease)
    }

    fn windows_attach(&self, lease: File) -> Result<()> {
        let file = self
            .connection
            .path()
            .ok_or(Error::Invalid("overlay path"))?;
        self.recovery.replace(Some(Recovery {
            lease,
            identity: identity(Path::new(file))?,
            invalid: true,
            preserve_on_close: false,
        }));
        self.finish_record(None)
    }

    /// Preserve an existing boundary across logical close after the failed
    /// host has detached. SQL writes still invalidate the record as usual.
    pub fn windows_preserve_on_close(&self, mount: crate::KernelMount) -> Result<()> {
        self.live()?;
        if self.open.borrow().mount != Some((mount, true)) {
            return Err(Error::Stale);
        }
        self.recovery
            .borrow_mut()
            .as_mut()
            .ok_or(Error::Stale)?
            .preserve_on_close = true;
        Ok(())
    }

    /// Bind the side record to the SQL publication, including overwrites
    /// that change neither dirty count. This runs before the job commits.
    pub(super) fn save_revision(&self, before: Option<WorkspaceState>) -> Result<()> {
        let (Some(old), Some(new)) = (before, self.workspace.get()) else {
            return Ok(());
        };
        if old.revision != new.revision && self.recovery.borrow().is_some() {
            // execute settles a deferred inode row inside the same transaction.
            if self.execute(
                StatementKind::Inode,
                REVISION_WRITE,
                &[&new.revision, &old.revision],
                16,
            )? != 1
            {
                return Err(Error::Invalid("Windows overlay revision changed"));
            }
        }
        Ok(())
    }

    pub(super) fn invalidate_record(&self) -> Result<()> {
        if let Some(record) = self.recovery.borrow_mut().as_mut() {
            if !record.invalid {
                record.lease.set_len(0)?;
                record.invalid = true;
            }
        }
        Ok(())
    }

    pub(super) fn finish_record(&self, before: Option<WorkspaceState>) -> Result<()> {
        let Some(after) = self.workspace.get() else {
            return Ok(());
        };
        let Some((invalid, preserve)) = self
            .recovery
            .borrow()
            .as_ref()
            .map(|r| (r.invalid, r.preserve_on_close))
        else {
            return Ok(());
        };
        if !invalid
            && !self.quarantined.get()
            && before.is_some_and(|mut b| {
                // Closing admission alone changes no recoverable data. Never
                // manufacture a boundary for a torn or quarantined overlay.
                if preserve {
                    b.closed = after.closed;
                }
                b.base_readers = after.base_readers;
                b == after
            })
        {
            return Ok(());
        }
        self.invalidate_record()?;
        if self.quarantined.get()
            || after.captured.is_some()
            || after.consolidating.is_some()
            || after.closed
        {
            return Ok(());
        }
        let mut guard = self.recovery.borrow_mut();
        let record = guard.as_mut().unwrap();
        let mut bytes = b"LFSWIN03".to_vec();
        bytes.extend(after.base_root);
        for v in [
            record.identity.0,
            record.identity.1,
            after.active.number() as u64,
            after.installed as u64,
            after.revision as u64,
            after.dirty_inodes,
            after.dirty_directory_entries,
        ] {
            bytes.extend(v.to_le_bytes());
        }
        bytes.extend(*blake3::hash(&bytes).as_bytes());
        if record.lease.seek_write(&bytes, 0)? != bytes.len() {
            return Err(Error::Invalid("short Windows recovery record"));
        }
        record.invalid = false;
        Ok(())
    }

    /// Only import the active generation. Orphans, handles, lookup counts,
    /// digest hints, maintenance and abandoned operation records stay behind.
    fn salvage(&self, dir: &Path, mut state: WorkspaceState) -> Result<()> {
        let lease = File::open(dir.join("owner.lock"))?;
        let mut bytes = [0u8; 128];
        if lease.metadata()?.len() != 128
            || lease.seek_read(&mut bytes, 0)? != 128
            || (&bytes[..8] != b"LFSWIN03"
                && &bytes[..8] != b"LFSWIN02"
                && &bytes[..8] != b"LFSWIN01")
            || blake3::hash(&bytes[..96]).as_bytes() != &bytes[96..]
        {
            return Err(Error::Invalid("missing or interrupted recovery boundary"));
        }
        if bytes[8..40] != state.base_root {
            return Err(Error::Invalid("Branch base changed since crash"));
        }
        let number = |n: usize| u64::from_le_bytes(bytes[n..n + 8].try_into().unwrap());
        let path = dir.join("1.sqlite");
        if identity(&path)? != (number(40), number(48)) {
            return Err(Error::Invalid("overlay identity changed"));
        }
        state.active = Generation(super::connection::integer(number(56))?);
        state.installed = super::connection::integer(number(64))?;
        state.revision = super::connection::integer(number(72))?;
        state.dirty_inodes = number(80);
        state.dirty_directory_entries = number(88);
        if state.active.number() <= state.installed {
            return Err(Error::Invalid("invalid generation"));
        }
        let old = Connection::open_with_flags(
            &path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        old.busy_timeout(std::time::Duration::ZERO)?;
        old.execute_batch("PRAGMA trusted_schema=OFF; PRAGMA query_only=ON;")?;
        if old.query_row("PRAGMA application_id", [], |r| r.get::<_, i64>(0))? != 1279676210
            || old.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))? != 39
            || old.query_row("PRAGMA integrity_check(1)", [], |r| r.get::<_, String>(0))? != "ok"
        {
            return Err(Error::Invalid("abandoned overlay integrity"));
        }
        // Only legacy 01 overlays lack the SQL publication revision.
        if &bytes[..8] != b"LFSWIN01" {
            let revision: i64 = old.query_row(
                "SELECT revision FROM win_revision WHERE singleton=1",
                [],
                |row| row.get(0),
            )?;
            if revision != state.revision {
                return Err(Error::Invalid("abandoned overlay revision mismatch"));
            }
        }
        let tx = self.connection.unchecked_transaction()?;
        for table in [
            "fs_inode",
            "fs_entry",
            "fs_data",
            "fs_truncate",
            "fs_data_ref",
            "win_acl",
            "win_flags",
        ] {
            if table == "win_flags" && &bytes[..8] != b"LFSWIN03" {
                continue;
            }
            let select = if matches!(table, "win_acl" | "win_flags") {
                format!("SELECT * FROM {table} a WHERE generation=? AND EXISTS(SELECT 1 FROM fs_inode f WHERE f.generation=a.generation AND f.inode=a.inode)")
            } else {
                format!("SELECT * FROM {table} WHERE generation=?")
            };
            let mut read = old.prepare(&select)?;
            let width = read.column_count();
            let places = vec!["?"; width].join(",");
            let mut insert = tx.prepare(&format!("INSERT INTO {table} VALUES({places})"))?;
            let mut rows = read.query([state.active.number()])?;
            let mut count = 0u64;
            while let Some(row) = rows.next()? {
                let values = (0..width)
                    .map(|i| row.get::<_, rusqlite::types::Value>(i))
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                insert.execute(rusqlite::params_from_iter(values))?;
                count += 1;
            }
            if (table == "fs_inode" && count != state.dirty_inodes)
                || (table == "fs_entry" && count != state.dirty_directory_entries)
            {
                return Err(Error::Invalid("abandoned overlay row count"));
            }
        }
        if tx.execute(REVISION_WRITE, [state.revision, 0])? != 1 {
            return Err(Error::Invalid("fresh Windows overlay revision"));
        }
        tx.commit()?;
        self.workspace.set(Some(state));
        self.touched.borrow_mut().restored();
        self.pieces_seen.set(true);
        Ok(())
    }
}

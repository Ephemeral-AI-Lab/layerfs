//! Bounded construction of the ordered file. Small registries never open
//! SQLite. When either bound is crossed, a private temporary database sorts
//! an arbitrarily large inventory without retaining the full key collection.
use super::flat::Writer;
use rusqlite::{params, Connection};
use std::fs::File;
use std::io;
use std::time::Duration;

const MEMORY_KEYS: usize = 256;
const MEMORY_BYTES: usize = 32 * 1024;

pub(super) enum Sort {
    Memory {
        entries: Vec<(String, String)>,
        bytes: usize,
    },
    Temporary(Connection),
}

impl Sort {
    pub(super) fn new() -> Self {
        Self::Memory {
            entries: Vec::new(),
            bytes: 0,
        }
    }

    pub(super) fn insert(&mut self, name: &str, file: &str) -> rusqlite::Result<()> {
        if let Self::Memory { entries, bytes } = self {
            let size = name.len().saturating_add(file.len());
            if entries.len() < MEMORY_KEYS && size <= MEMORY_BYTES - *bytes {
                entries.push((name.to_owned(), file.to_owned()));
                *bytes += size;
                return Ok(());
            }
            // The empty filename opens sqlite3's private temporary database;
            // closing (including on error) discards it.
            let db = Connection::open("")?;
            db.busy_timeout(Duration::ZERO)?;
            db.execute_batch("PRAGMA cache_size=-256; BEGIN; CREATE TABLE mount(name TEXT NOT NULL,file TEXT NOT NULL, PRIMARY KEY(name,file)) WITHOUT ROWID;")?;
            {
                let mut insert = db.prepare_cached("INSERT INTO mount VALUES(?1,?2)")?;
                for (name, file) in entries.iter() {
                    insert.execute(params![name, file])?;
                }
            }
            *self = Self::Temporary(db);
        }
        if let Self::Temporary(db) = self {
            db.prepare_cached("INSERT INTO mount VALUES(?1,?2)")?
                .execute(params![name, file])?;
        }
        Ok(())
    }

    pub(super) fn write(self, file: &File, count: u64) -> io::Result<()> {
        let mut writer = Writer::new(file, count)?;
        match self {
            Self::Memory { mut entries, .. } => {
                entries.sort_unstable();
                for (name, file) in entries {
                    writer.push(&name, &file)?;
                }
            }
            Self::Temporary(db) => {
                let mut stmt = db
                    .prepare("SELECT name,file FROM mount ORDER BY name,file")
                    .map_err(io::Error::other)?;
                let mut rows = stmt.query([]).map_err(io::Error::other)?;
                while let Some(row) = rows.next().map_err(io::Error::other)? {
                    let name: String = row.get(0).map_err(io::Error::other)?;
                    let file: String = row.get(1).map_err(io::Error::other)?;
                    writer.push(&name, &file)?;
                }
            }
        }
        writer.finish()
    }
}

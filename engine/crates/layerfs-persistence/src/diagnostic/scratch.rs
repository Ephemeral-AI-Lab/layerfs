//! Private SQLite temporary backing, outside the diagnosed Store.
use layerfs_content::{
    ContentError, ContentResult, EditRecordApply as Apply, EditRecordChange as Change,
    EditRecordExpected as Expected, EditRecordKey as Key, IndexedEditBacking,
};
use rusqlite::{Connection, OptionalExtension};
use std::collections::BTreeMap;
use std::ops::Bound;

const MEM_RECORD_LIMIT: usize = 512 * 1024;
const MEM_ENTRY_OVERHEAD: usize = 64;

#[derive(Default)]
pub(crate) struct MemRecords {
    spilled: bool,
    bytes: usize,
    map: BTreeMap<(u32, [u8; 32]), Vec<u8>>,
}

pub(crate) struct Scratch(pub Connection, MemRecords);
fn error(_: rusqlite::Error) -> ContentError {
    ContentError::ProviderFailure {
        what: "diagnostic scratch",
    }
}
impl Scratch {
    pub fn new() -> ContentResult<Self> {
        // An empty SQLite filename creates an independently owned on-disk
        // temporary database, removed by SQLite when this connection closes.
        let connection = Connection::open("").map_err(error)?;
        connection.execute_batch("PRAGMA journal_mode=MEMORY; PRAGMA synchronous=OFF; PRAGMA cache_size=-2048; PRAGMA temp_store=FILE; CREATE TABLE records(kind INTEGER NOT NULL,k BLOB NOT NULL,v BLOB NOT NULL,PRIMARY KEY(kind,k)) WITHOUT ROWID;").map_err(error)?;
        Ok(Self(connection, MemRecords::default()))
    }
    fn spill_to_sql(&mut self) -> ContentResult<()> {
        if self.1.spilled {
            return Ok(());
        }
        let tx = self.0.transaction().map_err(error)?;
        {
            let mut insert = tx
                .prepare_cached("INSERT INTO records(kind,k,v) VALUES(?1,?2,?3)")
                .map_err(error)?;
            for ((kind, key), value) in &self.1.map {
                insert
                    .execute(rusqlite::params![kind, key.as_slice(), value])
                    .map_err(error)?;
            }
        }
        tx.commit().map_err(error)?;
        self.1.map.clear();
        self.1.bytes = 0;
        self.1.spilled = true;
        Ok(())
    }
    /// Keep scratch SQL cancellable, including statements which emit no rows.
    /// The scoped watcher owns only SQLite's interruption handle and is joined
    /// before this independently owned connection can be reused or closed.
    pub fn observe<T>(
        &mut self,
        options: super::Options<'_>,
        run: impl FnOnce(&mut Self) -> Result<T, crate::backend::error::BackendError>,
    ) -> Result<T, crate::backend::error::BackendError> {
        let result = options.watch_sqlite(
            "layerfs-scratch-watch",
            self.0.get_interrupt_handle(),
            crate::backend::error::BackendError::Cancelled,
            || run(self),
        )?;
        // SQLite interruption itself is never evidence of data corruption.
        options.check()?;
        result
    }
    pub fn interrupt_handle(&self) -> rusqlite::InterruptHandle {
        self.0.get_interrupt_handle()
    }
    pub fn clear(&mut self) -> ContentResult<()> {
        if self.1.spilled {
            let mut stmt = self
                .0
                .prepare_cached("DELETE FROM records")
                .map_err(error)?;
            stmt.execute([]).map_err(error)?;
        }
        self.1.spilled = false;
        self.1.bytes = 0;
        self.1.map.clear();
        Ok(())
    }
}
impl IndexedEditBacking for Scratch {
    fn get(&mut self, key: Key) -> ContentResult<Option<Vec<u8>>> {
        if !self.1.spilled {
            return Ok(self.1.map.get(&(key.kind, key.key)).cloned());
        }
        let mut stmt = self
            .0
            .prepare_cached("SELECT v FROM records WHERE kind=?1 AND k=?2")
            .map_err(error)?;
        stmt.query_row(rusqlite::params![key.kind, key.key.as_slice()], |r| {
            r.get(0)
        })
        .optional()
        .map_err(error)
    }
    fn apply(&mut self, changes: Vec<Change>) -> ContentResult<Apply> {
        if !self.1.spilled {
            for (index, change) in changes.iter().enumerate() {
                let actual = self.1.map.get(&(change.key.kind, change.key.key));
                let matches = match &change.expected {
                    Expected::Missing => actual.is_none(),
                    Expected::ExactBytes(bytes) => actual == Some(bytes),
                };
                if !matches {
                    return Ok(Apply::NotApplied {
                        index,
                        key: change.key,
                        actual: actual.cloned(),
                    });
                }
            }
            let added: usize = changes
                .iter()
                .filter_map(|change| {
                    change
                        .value
                        .as_ref()
                        .map(|value| MEM_ENTRY_OVERHEAD + value.len())
                })
                .sum();
            if self.1.bytes.saturating_add(added) > MEM_RECORD_LIMIT {
                self.spill_to_sql()?;
            } else {
                for change in changes {
                    let k = (change.key.kind, change.key.key);
                    if let Some(prev) = self.1.map.remove(&k) {
                        self.1.bytes = self.1.bytes.saturating_sub(MEM_ENTRY_OVERHEAD + prev.len());
                    }
                    if let Some(value) = change.value {
                        self.1.bytes = self
                            .1
                            .bytes
                            .saturating_add(MEM_ENTRY_OVERHEAD + value.len());
                        self.1.map.insert(k, value);
                    }
                }
                return Ok(Apply::Applied);
            }
        }
        let tx = self.0.transaction().map_err(error)?;
        {
            let mut select = tx
                .prepare_cached("SELECT v FROM records WHERE kind=?1 AND k=?2")
                .map_err(error)?;
            for (index, change) in changes.iter().enumerate() {
                let actual: Option<Vec<u8>> = select
                    .query_row(
                        rusqlite::params![change.key.kind, change.key.key.as_slice()],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(error)?;
                let matches = match &change.expected {
                    Expected::Missing => actual.is_none(),
                    Expected::ExactBytes(bytes) => actual.as_ref() == Some(bytes),
                };
                if !matches {
                    return Ok(Apply::NotApplied {
                        index,
                        key: change.key,
                        actual,
                    });
                }
            }
        }
        {
            let mut upsert = tx
                .prepare_cached("INSERT INTO records(kind,k,v) VALUES(?1,?2,?3) ON CONFLICT(kind,k) DO UPDATE SET v=excluded.v")
                .map_err(error)?;
            let mut delete = tx
                .prepare_cached("DELETE FROM records WHERE kind=?1 AND k=?2")
                .map_err(error)?;
            for change in changes {
                match change.value {
                    Some(value) => upsert.execute(rusqlite::params![
                        change.key.kind,
                        change.key.key.as_slice(),
                        value
                    ]),
                    None => delete.execute(rusqlite::params![
                        change.key.kind,
                        change.key.key.as_slice()
                    ]),
                }
                .map_err(error)?;
            }
        }
        tx.commit().map_err(error)?;
        Ok(Apply::Applied)
    }
    fn keys_after(&mut self, kind: u32, after: Option<[u8; 32]>) -> ContentResult<Vec<[u8; 32]>> {
        if !self.1.spilled {
            let start = match after {
                Some(a) => Bound::Excluded((kind, a)),
                None => Bound::Included((kind, [0u8; 32])),
            };
            return Ok(self
                .1
                .map
                .range((start, Bound::Unbounded))
                .take_while(|((k_kind, _), _)| *k_kind == kind)
                .take(64)
                .map(|((_, key), _)| *key)
                .collect());
        }
        let mut stmt = self
            .0
            .prepare_cached(
                "SELECT k FROM records WHERE kind=?1 AND (?2 IS NULL OR k>?2) ORDER BY k LIMIT 64",
            )
            .map_err(error)?;
        let rows = stmt
            .query_map(
                rusqlite::params![kind, after.as_ref().map(|v| v.as_slice())],
                |r| r.get::<_, Vec<u8>>(0),
            )
            .map_err(error)?;
        rows.map(|r| {
            r.map_err(error)?
                .try_into()
                .map_err(|_| ContentError::InvalidRecord("diagnostic scratch key"))
        })
        .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::Scratch;
    use crate::backend::error::BackendError;
    use crate::diagnostic::Options;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    #[test]
    fn cancellation_between_statements_interrupts_the_next_scan() {
        let mut scratch = Scratch::new().unwrap();
        let stop = AtomicBool::new(false);
        let options = Options {
            cancelled: Some(&stop),
            ..Options::default()
        };
        let result = scratch.observe(options, |scratch| {
            scratch.0.execute_batch("SELECT 1").unwrap();
            stop.store(true, Ordering::Relaxed);
            // Synchronize on the actual idle interrupt, not a guessed sleep.
            let end = Instant::now() + Duration::from_secs(5);
            while !scratch.0.is_interrupted() {
                assert!(Instant::now() < end, "watcher did not interrupt");
                std::thread::yield_now();
            }
            // Starting a statement clears an idle SQLite interrupt. Verify the
            // scan itself is cut, independently of observe's final flag check.
            let error = scratch
                .0
                .query_row(
                    "WITH RECURSIVE seq(i) AS (VALUES(1) UNION ALL
                     SELECT i+1 FROM seq WHERE i<1000000) SELECT sum(i) FROM seq",
                    [],
                    |row| row.get::<_, i64>(0),
                )
                .unwrap_err();
            assert_eq!(
                error.sqlite_error_code(),
                Some(rusqlite::ErrorCode::OperationInterrupted)
            );
            Ok(())
        });
        assert_eq!(result, Err(BackendError::Cancelled));
        scratch.0.execute_batch("SELECT 1").unwrap();
    }
}

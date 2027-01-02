//! Merge build records an older process left in a SQLite Store file's
//! `merge_*` tables, and the lease sweep a writable open runs to remove them.
//! No merge writes these tables any more: a merge's records stay in its
//! process in a paged index that grows on demand (`storage/spill/merge_records.rs`).
//! The tables, this sweep, the doctor's check and compaction's checks go
//! together with the next Store format step; until then the sweep keeps
//! rows a merge of an older process left from blocking compaction.
use crate::backend::{error::BackendError, Session, Transaction};
use crate::storage::spill::merge_records::MERGE_LEASE;

/// Records one removal job deletes.
const REMOVE_ROWS: i64 = 4096;
const REMOVE: &str = "DELETE FROM merge_record WHERE operation=?1 AND (kind,key) IN
    (SELECT kind,key FROM merge_record WHERE operation=?1 ORDER BY kind,key LIMIT ?2)";

use layerfs_os::clock::wrapping_ms as now_ms;

fn changes(tx: &Transaction<'_>) -> Result<i64, BackendError> {
    tx.mapped("SELECT changes()", &[], 0, 1, |row| {
        row.get::<_, i64>(0)
            .map_err(crate::backend::sqlite::session::rows::error)
    })?
    .into_iter()
    .next()
    .ok_or(BackendError::Integrity)
}

/// Removes the records of merges idle past [`MERGE_LEASE`], one window per
/// job. The owner's token is revoked first, so an older process's merge,
/// should it resume, fails `Missing` instead of reading records already
/// removed as absent.
pub(crate) fn sweep(session: &Session) -> Result<(), BackendError> {
    let expired = now_ms() - MERGE_LEASE.as_millis() as i64;
    loop {
        let removed = session.run(true, |tx| {
            let owners = tx.mapped(
                "SELECT operation,token=zeroblob(16) FROM merge_operation
                 WHERE touched<?1 OR token=zeroblob(16) LIMIT 1",
                &[&expired],
                16,
                1,
                |row| {
                    let error = crate::backend::sqlite::session::rows::error;
                    Ok((
                        row.get::<_, i64>(0).map_err(error)?,
                        row.get::<_, bool>(1).map_err(error)?,
                    ))
                },
            )?;
            let Some((operation, revoked)) = owners.into_iter().next() else {
                return Ok(false);
            };
            if !revoked {
                tx.borrowed(
                    "UPDATE merge_operation SET token=zeroblob(16) WHERE operation=?1",
                    &[&operation],
                    8,
                )?;
                return Ok(true);
            }
            tx.borrowed(REMOVE, &[&operation, &REMOVE_ROWS], 16)?;
            if changes(tx)? == 0 {
                tx.borrowed(
                    "DELETE FROM merge_operation WHERE operation=?1",
                    &[&operation],
                    8,
                )?;
            }
            Ok::<_, BackendError>(true)
        })?;
        if !removed {
            return Ok(());
        }
    }
}

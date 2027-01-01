//! Exact incremental BLOB I/O; C2 plans and authenticates selected acquisition.
use crate::backend::metadata_locations::typed_info;
use crate::backend::sqlite::session::rows;
use crate::backend::sqlite::session::transaction::Transaction;
use layerfs_storage::{
    location::PackInfo,
    port::{AcquiredPackRead, PackReadPlan, PersistedPackRead, PersistenceError, VisitPack},
};
use std::time::Instant;

pub(crate) fn read(
    tx: &Transaction<'_>,
    id: i64,
    plan: &mut dyn PackReadPlan,
) -> Result<PersistedPackRead, PersistenceError> {
    if tx.layout().uses_units() {
        return super::units::strict(tx, id, plan);
    }
    read_with(tx, id, |descriptor, read_at| {
        PersistedPackRead::acquire(descriptor, plan, read_at)
    })
}
pub(crate) fn read_scoped(
    tx: &Transaction<'_>,
    id: i64,
    plan: &mut dyn PackReadPlan,
) -> Result<AcquiredPackRead, PersistenceError> {
    if tx.layout().uses_units() {
        return super::units::scoped(tx, id, plan);
    }
    read_with(tx, id, |descriptor, read_at| {
        AcquiredPackRead::acquire(descriptor, plan, read_at)
    })
}
/// Offset reads of monolithic packs in one BLOB handle, moved from row to row.
/// A pack whose row is gone is `Missing`, and the packs after it are still read.
pub(crate) fn visit(
    tx: &Transaction<'_>,
    ids: &[i64],
    visit: &mut VisitPack<'_>,
) -> Result<(), PersistenceError> {
    if tx.layout().uses_units() {
        return Err(PersistenceError::BackendUnavailable);
    }
    let mut open: Option<rusqlite::blob::Blob<'_>> = None;
    for (n, id) in ids.iter().enumerate() {
        // A handle that failed once answers nothing more: the next pack gets
        // a new one.
        let moved = match open.take() {
            Some(mut blob) => blob.reopen(*id).map(|()| blob),
            None => {
                tx.work.borrow_mut().blob_open_calls += 1;
                (tx.connection).blob_open("main", "pack", "body", *id, true)
            }
        };
        let blob = match moved {
            Ok(blob) => blob,
            Err(error) => {
                let there = "SELECT 1 FROM pack WHERE pack_id=?1";
                let cause = match tx.mapped(there, &[id], 8, 1, |_| Ok(()))?.is_empty() {
                    true => PersistenceError::Missing,
                    false => rows::error(error).into(),
                };
                if !visit(n, Err(cause)) {
                    return Ok(());
                }
                continue;
            }
        };
        let mut sound = true;
        let length = blob.len();
        let go_on = visit(
            n,
            Ok((length, &mut |offset, bytes| {
                let read = blob.read_at_exact(bytes, offset);
                sound &= read.is_ok();
                read.map_err(rows::error).map_err(Into::into)
            })),
        );
        if !go_on {
            return Ok(());
        }
        if sound {
            open = Some(blob);
        }
    }
    match open {
        Some(blob) => blob.close().map_err(rows::error).map_err(Into::into),
        None => Ok(()),
    }
}
type OffsetRead<'a> = dyn FnMut(usize, &mut [u8]) -> Result<(), PersistenceError> + 'a;
fn read_with<T>(
    tx: &Transaction<'_>,
    id: i64,
    acquire: impl FnOnce(PackInfo, &mut OffsetRead<'_>) -> Result<T, PersistenceError>,
) -> Result<T, PersistenceError> {
    if id <= 0 {
        return Err(PersistenceError::Malformed);
    }
    let descriptors = tx.mapped(
        "SELECT pack_id,domain,digest,length FROM pack WHERE pack_id=?1",
        &[&id],
        8,
        1,
        |row| typed_info(row, 0),
    )?;
    let descriptor = *descriptors.first().ok_or(PersistenceError::Missing)?;
    if descriptors.len() != 1 || descriptor.pack_id != id {
        return Err(PersistenceError::Malformed);
    }
    tx.work.borrow_mut().blob_open_calls += 1;
    let blob = tx
        .connection
        .blob_open("main", "pack", "body", id, true)
        .map_err(rows::error)?;
    let result = if blob.len() != descriptor.length {
        Err(PersistenceError::Malformed)
    } else {
        acquire(descriptor, &mut |offset, bytes| {
            {
                let mut work = tx.work.borrow_mut();
                work.blob_read_calls += 1;
                work.blob_requested_bytes += bytes.len() as u64;
            }
            let start = Instant::now();
            let result = blob.read_at_exact(bytes, offset).map_err(rows::error);
            let mut work = tx.work.borrow_mut();
            work.blob_read_ns += start.elapsed().as_nanos() as u64;
            if result.is_ok() {
                work.blob_read_bytes += bytes.len() as u64;
            }
            result.map_err(Into::into)
        })
    };
    tx.work.borrow_mut().blob_close_calls += 1;
    let close: Result<(), PersistenceError> = blob.close().map_err(rows::error).map_err(Into::into);
    match (result, close) {
        (Err(PersistenceError::Uncertain), _) | (_, Err(PersistenceError::Uncertain)) => {
            Err(PersistenceError::Uncertain)
        }
        (Err(error), _) | (_, Err(error)) => Err(error),
        (Ok(value), Ok(())) => Ok(value),
    }
}

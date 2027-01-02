//! Exact incremental BLOB I/O; C2 plans and authenticates selected acquisition.
use crate::backend::metadata_locations::typed_info;
use crate::backend::sqlite::session::rows;
use crate::backend::sqlite::session::transaction::Transaction;
use layerfs_storage::{
    location::PackInfo,
    port::{AcquiredPackRead, PackReadPlan, PersistedPackRead, PersistenceError},
};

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
type OffsetRead<'a> = dyn FnMut(usize, &mut [u8]) -> Result<(), PersistenceError> + 'a;
fn read_with<T>(
    tx: &Transaction<'_>,
    id: i64,
    mut acquire: impl FnMut(PackInfo, &mut OffsetRead<'_>) -> Result<T, PersistenceError>,
) -> Result<T, PersistenceError> {
    if id <= 0 {
        return Err(PersistenceError::Malformed);
    }
    // Keep the descriptor cursor live through BLOB close so both use one snapshot.
    let mut result = None;
    let mut statement =
        tx.prepare("SELECT pack_id,domain,digest,length FROM pack WHERE pack_id=?1")?;
    statement.mapped_result::<(), PersistenceError>(&[&id], 8, 0, |row| {
        let descriptor = typed_info(row, 0)?;
        if result.is_some() || descriptor.pack_id != id {
            return Err(PersistenceError::Malformed);
        }
        tx.work.borrow_mut().blob_open_calls += 1;
        let blob = tx
            .connection
            .blob_open("main", "pack", "body", id, true)
            .map_err(rows::error)?;
        let read = if blob.len() != descriptor.length {
            Err(PersistenceError::Malformed)
        } else {
            acquire(descriptor, &mut |offset, bytes| {
                super::read::read_at(tx, &blob, offset, bytes)
            })
        };
        result = Some(super::read::closed(tx, blob, read)?);
        Ok(())
    })?;
    result.ok_or(PersistenceError::Missing)
}

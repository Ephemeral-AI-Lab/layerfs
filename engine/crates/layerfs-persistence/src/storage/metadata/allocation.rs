//! Shared acknowledged allocation range arithmetic; no id is inferred after failure.
use crate::backend::{error::BackendError, Mechanics};
use layerfs_storage::{policy, port::*};
pub(crate) fn reserve<T: Mechanics + ?Sized>(
    tx: &T,
    request: Reserve,
) -> Result<Reserved, PersistenceError> {
    reserve_by(request, |packs, ordinals| tx.allocate(packs, ordinals))
}

/// The blocks of `request`, both taken by one `allocate`.
pub(crate) fn reserve_by(
    request: Reserve,
    allocate: impl FnOnce(i64, i64) -> Result<(i64, i64), BackendError>,
) -> Result<Reserved, PersistenceError> {
    if request.packs > policy::TRANSACTION_ROW_LIMIT as usize
        || request.ordinals > policy::METADATA_INDEX_VALUES
    {
        return Err(PersistenceError::Malformed);
    }
    let (pack, ordinal) = allocate(request.packs as i64, request.ordinals as i64)?;
    Ok(Reserved {
        first_pack_id: if request.packs == 0 { 0 } else { pack },
        first_ordinal: if request.ordinals == 0 {
            0
        } else {
            u32::try_from(ordinal).map_err(|_| BackendError::Capacity)?
        },
    })
}

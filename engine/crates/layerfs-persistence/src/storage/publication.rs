//! Cross-Objects/Metadata bounds and atomic publication orchestration.
use crate::backend::{publish, Transaction};
use layerfs_storage::port::*;
pub(crate) fn publish(
    tx: &Transaction<'_>,
    batch: &Publication,
) -> Result<Published, PersistenceError> {
    publish::run(tx, batch).map_err(Into::into)
}
/// Checks one publication against its provider's `publication_bytes` and
/// the shared row bound, reusing core's shared validator.
pub(crate) fn validate(batch: &Publication, bytes: u64) -> Result<(), PersistenceError> {
    validate_publication(batch, bytes)
}

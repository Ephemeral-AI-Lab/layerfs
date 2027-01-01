//! Name bindings a new saved tree adds, recorded as path hints for readers.
use crate::{ProjectError, ProjectResult};
use layerfs_content::compare::new_bindings;
use layerfs_content::filesystem::tree::entries::TreeTable;
use layerfs_content::filesystem::FilesystemRootId;
use layerfs_content::AuthenticatedObjects;
use layerfs_history::{catalog::write_bindings, HistoryCatalog};
use layerfs_persistence::HINT_BATCH_ROWS;

/// Records every name binding `right` holds that `left` does not, in bounded
/// write transactions, and returns how many rows it recorded. `left` is a
/// saved tree whose bindings are already recorded; Init, which has none,
/// records every binding of its tree. Work follows the change between them.
pub(crate) fn record_new_bindings(
    reader: &dyn AuthenticatedObjects,
    catalog: &dyn HistoryCatalog,
    left: Option<FilesystemRootId>,
    right: FilesystemRootId,
) -> ProjectResult<u64> {
    let left = left
        .map(|root| TreeTable::open(reader, root))
        .transpose()
        .map_err(ProjectError::Content)?;
    let right = TreeTable::open(reader, right).map_err(ProjectError::Content)?;
    write_bindings(
        HINT_BATCH_ROWS,
        |rows| catalog.record_bindings(rows).map_err(ProjectError::History),
        |visit| new_bindings(reader, left.as_ref(), &right, visit).map_err(ProjectError::Content),
    )
}

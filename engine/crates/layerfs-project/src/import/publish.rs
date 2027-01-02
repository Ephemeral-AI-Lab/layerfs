//! The name bindings of a new tree, recorded as path hints for readers.
use super::rows::Rows;
use crate::{ProjectError, ProjectResult};
use layerfs_content::filesystem::PathName;
use layerfs_history::{catalog::write_bindings, HistoryCatalog};
use layerfs_persistence::HINT_BATCH_ROWS;

/// Records every name of the saved tree of `rows`, whose first serial is
/// `root_serial`, and returns how many. The names go out directory by
/// directory in serial order, as a reader of the tree would meet them, in
/// batches that are each acknowledged before the next.
pub(crate) fn record_bindings(
    catalog: &dyn HistoryCatalog,
    root_serial: u64,
    rows: &Rows,
) -> ProjectResult<u64> {
    let serial = |position: u32| root_serial + u64::from(position);
    write_bindings(
        HINT_BATCH_ROWS,
        |batch| {
            let recorded = catalog.record_overflow_bindings(batch);
            recorded.map_err(ProjectError::History)
        },
        |visit| {
            for folder in 0..rows.folders() {
                let parent = serial(rows.position(folder));
                for (name, position) in rows.bindings(folder) {
                    PathName::from_bytes(name)
                        .and_then(|name| visit(serial(position), parent, &name))
                        .map_err(ProjectError::Content)?;
                }
            }
            Ok(())
        },
    )
}

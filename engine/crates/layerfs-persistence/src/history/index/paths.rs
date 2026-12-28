//! The `project.hide_path` marker: one `path_removed` row per project and
//! path key, advanced in one write transaction with the project's epoch.

use super::super::params;
use super::super::statement::rows::{cell, many, unsigned};
use super::super::statement::transaction::Transaction;
use crate::backend::seam::{Record as Row, Value};
use layerfs_history::catalog::path::trace_key;
use layerfs_history::error::{HistoryError, HistoryResult};
use layerfs_history::identity::{LayerStackId, NodeId};
use layerfs_history::records::PathRemovalRecord;

const MARKERS: &str = "paths_markers";

const NODE_MARKERS: &str = "paths_node_markers";

const UPSERT: &str = "paths_upsert";

/// One marker row decoded from the Store.
fn marker(row: &Row) -> HistoryResult<PathRemovalRecord> {
    Ok(PathRemovalRecord {
        path: cell(row, 0)?,
        frontier_serial: unsigned(row, 1)?,
        removed_ms: cell::<i64>(row, 2)?,
    })
}

/// Inserts or advances one marker, without the UpToDate decision. The key is
/// the Store-salted trace hash of the stack and path (§4.3), never a
/// Store-independent hash of the path.
pub(crate) fn mark(
    tx: &Transaction<'_>,
    stack: LayerStackId,
    path: &[u8],
    trace_salt: &[u8; 32],
    frontier_serial: u64,
    removed_ms: i64,
) -> HistoryResult<()> {
    if path.is_empty() {
        return Err(HistoryError::InvalidInput("removed path"));
    }
    let key = trace_key(trace_salt, stack, path);
    let frontier =
        i64::try_from(frontier_serial).map_err(|_| HistoryError::Capacity("path frontier"))?;
    tx.execute(
        UPSERT,
        params![stack.as_slice(), key.as_slice(), path, frontier, removed_ms],
    )?;
    Ok(())
}

/// Every marker of one Stack.
pub(crate) fn markers(
    tx: &Transaction<'_>,
    stack: LayerStackId,
) -> HistoryResult<Vec<PathRemovalRecord>> {
    many(tx, MARKERS, [stack.as_slice()], marker)
}

/// The `history_serial` of `node` with every marker of `stack`, in one
/// statement: one row per marker, or one row without a marker, each
/// carrying the serial; no row when the node does not exist.
pub(crate) fn node_markers(
    tx: &Transaction<'_>,
    stack: LayerStackId,
    node: NodeId,
) -> HistoryResult<Option<(u64, Vec<PathRemovalRecord>)>> {
    node_markers_of(tx.query(NODE_MARKERS, [node.as_slice(), stack.as_slice()])?)
}

/// [`node_markers`] from the rows its statement returned.
pub(crate) fn node_markers_of(
    rows: Vec<crate::backend::seam::Record>,
) -> HistoryResult<Option<(u64, Vec<PathRemovalRecord>)>> {
    let Some(first) = rows.first() else {
        return Ok(None);
    };
    let serial = unsigned(first, 0)?;
    let mut markers = Vec::with_capacity(rows.len());
    for row in &rows {
        if unsigned(row, 0)? != serial {
            return Err(HistoryError::Integrity("node position"));
        }
        if matches!(row.cells.get(1), Some(Value::Null)) {
            if rows.len() != 1 {
                return Err(HistoryError::Integrity("path marker"));
            }
            continue;
        }
        markers.push(PathRemovalRecord {
            path: cell(row, 1)?,
            frontier_serial: unsigned(row, 2)?,
            removed_ms: cell::<i64>(row, 3)?,
        });
    }
    Ok(Some((serial, markers)))
}

//! `branch.remove`: the retirement marker of one Branch.
use super::super::params;
use super::super::statement::transaction::Transaction;
use layerfs_history::{BranchRecord, HistoryError, HistoryResult};

const RETIRE_INSERT: &str = "branch_retire_insert";

// Shared with project.delete: an upsert that only advances an existing row.
const EPOCH_BUMP: &str = "layerstack_bump_project_epoch";

/// Use the live Branch read under this transaction's writer lane.
/// A failed marker insert rolls back the epoch bump with it.
pub(crate) fn mark_branch_removed(
    tx: &Transaction<'_>,
    record: &BranchRecord,
    removed_ms: i64,
) -> HistoryResult<()> {
    // The marker transaction bumps the project epoch first; a missing epoch
    // row (a post-cleanup project) is `Conflict`, never a silent create.
    let bumped = tx.execute(EPOCH_BUMP, [record.stack.as_slice()])?;
    if bumped != 1 {
        return Err(HistoryError::Conflict("project epoch"));
    }
    let inserted = tx.execute(RETIRE_INSERT, params![record.id.as_slice(), removed_ms])?;
    if inserted == 0 {
        return Err(HistoryError::Busy);
    }
    Ok(())
}

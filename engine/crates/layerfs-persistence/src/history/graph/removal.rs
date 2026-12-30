//! `branch.remove`: the retirement marker of one Branch.
use super::super::params;
use super::super::statement::transaction::Transaction;
use layerfs_history::error::{HistoryError, HistoryResult, Missing};
use layerfs_history::identity::BranchId;

const RETIRE_INSERT: &str = "branch_retire_insert";

// Shared with project.delete: an upsert that only advances an existing row.
const EPOCH_BUMP: &str = "layerstack_bump_project_epoch";

/// The marker transaction of `branch.remove` (spec 4 / 4.4): one live
/// Branch, one `branch_retired` row inserted at most once, and the project
/// epoch bumped only by that insert. A repeat is `NoSuchBranch` because the
/// filtered lookup no longer sees the Branch; a concurrent remove that won
/// between that read and the insert makes the insert a no-op, which is `Busy`.
/// With `holder`, the removal's own label, the read of the Branch reads that
/// label too ([`super::branch::branch_at`]).
pub(crate) fn mark_branch_removed(
    tx: &Transaction<'_>,
    branch: BranchId,
    removed_ms: i64,
    holder: Option<[u8; 16]>,
) -> HistoryResult<()> {
    let record = super::branch::branch_at(tx, branch, holder)?
        .ok_or(HistoryError::Missing(Missing::Branch))?;
    // The marker transaction bumps the project epoch first; a missing epoch
    // row (a post-cleanup project) is `Conflict`, never a silent create.
    let bumped = tx.execute(EPOCH_BUMP, [record.stack.as_slice()])?;
    if bumped != 1 {
        return Err(HistoryError::Conflict("project epoch"));
    }
    let inserted = tx.execute(RETIRE_INSERT, params![branch.as_slice(), removed_ms])?;
    if inserted == 0 {
        return Err(HistoryError::Busy);
    }
    Ok(())
}

//! The `project_epoch` writer fence (spec §5).
//!
//! Every operation that creates a Commit or Layer reads the project's epoch at
//! the start of the write transaction that will insert it and re-checks that
//! same row before the transaction commits. Each removal marker bumps the epoch
//! in its own marker transaction (§4), so a value that changed between the two
//! reads means a removal raced this write: the writer refuses
//! `Conflict("project epoch")` and the whole write transaction rolls back, so
//! no Commit or Layer is left behind. A missing row (a project deleted and
//! compacted away, §4.1/§6) is the same `Conflict`, never "unchanged".
//!
//! The refusal code is `Conflict`: §10's table names it for the sealed tuple
//! and for a missing `project_epoch` row, and §12's marker-epoch case says a
//! one-shot write racing `branch.remove`/`project.delete` gets `Conflict` and
//! leaves no Commit. It carries no detail: every service `Conflict` uses the
//! empty detail `{}` (§10).
//!
//! On SQLite both reads run inside the one `BEGIN IMMEDIATE` transaction that
//! also writes the Commit/Layer, so a marker can never interleave between them
//! (its `BEGIN IMMEDIATE` is `Busy` until this writer finishes). PostgreSQL
//! makes the re-check the writer's last statement before `COMMIT` with
//! `SELECT ... FOR SHARE` (`gc_epoch_share`), which also blocks the marker's
//! `UPDATE project_epoch SET epoch = epoch + 1` until this transaction resolves:
//! a removal that committed first is seen as a changed value, and one still in
//! flight is serialized after this writer.
//!
//! A held read is one by a writer whose own label registered: a mount's
//! Commit, a merge, a publication, an Init, a removal's marker. The same
//! statement reads that label by its operation id, so it costs no round trip:
//! the row carries one more cell, `1` while the label is live and `0` once it
//! is not, and `0` is [`HOLDER_GONE`]. The epoch fences a removal, not a
//! label: this cell is what refuses a writer whose label is already gone.

use super::super::history::params;
use super::super::history::statement::rows::{cell, one};
use super::super::history::statement::transaction::{Asked, Transaction};
use crate::backend::seam::{Record, Value};
use layerfs_history::error::{HistoryError, HistoryResult};
use layerfs_history::identity::LayerStackId;

/// Unlocked read at the start of the write transaction.
const READ: &str = "gc_epoch_read";
/// [`READ`], reading the writer's project label too.
const READ_HELD: &str = "gc_epoch_read_held";
/// Re-read before `COMMIT`; `FOR SHARE` on PostgreSQL, a plain read on SQLite.
const SHARE: &str = "gc_epoch_share";

/// The refusal of a writer whose own label is no longer live.
pub(crate) const HOLDER_GONE: HistoryError = HistoryError::Conflict("holder label is gone");

/// The epoch one writer observed when its write transaction opened.
#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) struct Fence {
    stack: LayerStackId,
    epoch: i64,
}

/// Reads the project epoch at the start of the write transaction.
///
/// A missing row is `Conflict`: after `project.delete` and compaction there is
/// no fence left to honour, so the write is refused rather than treated as
/// unchanged. With `holder`, the label of that operation id is read in the
/// same statement, and one no longer live is [`HOLDER_GONE`]. With no epoch
/// row that statement answers no row at all, so `Conflict("project epoch")`
/// refuses before any label is read; nothing is written either way.
pub(crate) fn open(
    tx: &Transaction<'_>,
    stack: LayerStackId,
    holder: Option<[u8; 16]>,
) -> HistoryResult<Fence> {
    let epoch = match holder {
        None => read(tx, READ, stack)?,
        Some(holder) => read_held(tx, stack, holder)?,
    }
    .ok_or(HistoryError::Conflict("project epoch"))?;
    Ok(Fence { stack, epoch })
}

/// The fence of an epoch read by the statement that also read the rows the
/// write checks ([`super::branch::snapshot_rows_with_epoch`]); `None` (no
/// epoch row) is `Conflict`, as in [`open`].
pub(crate) fn observed(stack: LayerStackId, epoch: Option<i64>) -> HistoryResult<Fence> {
    let epoch = epoch.ok_or(HistoryError::Conflict("project epoch"))?;
    Ok(Fence { stack, epoch })
}

/// [`open`]'s read, for [`Transaction::ahead`].
pub(crate) fn ask_open(stack: LayerStackId, holder: Option<[u8; 16]>) -> Asked {
    match holder {
        None => (READ, params![stack.as_slice()]),
        Some(holder) => (READ_HELD, params![holder.to_vec(), stack.as_slice()]),
    }
}

/// Decodes the live cell of a held read: `1` is a label still live, `0` is
/// [`HOLDER_GONE`], and any other cell is `Integrity`.
pub(crate) fn held(cell: Option<Value>) -> HistoryResult<()> {
    match cell {
        Some(Value::Integer(1)) => Ok(()),
        Some(Value::Integer(0)) => Err(HOLDER_GONE),
        _ => Err(HistoryError::Integrity("holder label")),
    }
}

/// [`held`] of the first cell of `row`, removed: a held read puts the label
/// before what it reads.
pub(crate) fn held_first(row: &mut Record) -> HistoryResult<()> {
    if row.cells.is_empty() {
        return Err(HistoryError::Integrity("catalog row"));
    }
    held(Some(row.cells.remove(0)))
}

impl Fence {
    /// [`Self::confirm`]'s read, for [`Transaction::ahead`].
    pub(crate) fn ask_confirm(&self) -> Asked {
        (SHARE, params![self.stack.as_slice()])
    }
    /// Re-checks the epoch as the last statement before `COMMIT`; a changed or
    /// removed row is `Conflict` and the caller's transaction writes nothing.
    pub(crate) fn confirm(&self, tx: &Transaction<'_>) -> HistoryResult<()> {
        let current =
            read(tx, SHARE, self.stack)?.ok_or(HistoryError::Conflict("project epoch"))?;
        if current != self.epoch {
            return Err(HistoryError::Conflict("project epoch"));
        }
        Ok(())
    }
}

fn read(tx: &Transaction<'_>, statement: &str, stack: LayerStackId) -> HistoryResult<Option<i64>> {
    one(tx, statement, [stack.as_slice()], |row| cell::<i64>(row, 0))
}

/// [`read`] of [`READ_HELD`]: one row with its epoch and the live cell of
/// the label `holder`.
fn read_held(
    tx: &Transaction<'_>,
    stack: LayerStackId,
    holder: [u8; 16],
) -> HistoryResult<Option<i64>> {
    let mut rows = tx.query(READ_HELD, params![holder.to_vec(), stack.as_slice()])?;
    for row in &mut rows {
        held(row.cells.pop())?;
    }
    match rows.as_mut_slice() {
        [] => Ok(None),
        [row] => cell(row, 0).map(Some),
        _ => Err(HistoryError::Integrity("catalog row count")),
    }
}

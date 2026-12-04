//! Recorded name bindings of saved trees: hints for finding an inode's
//! paths, kept in append-only blocks by group of 64 serials (#91).
use super::super::params;
use super::super::statement::rows::{cell, many, sql};
use super::super::statement::transaction::Transaction;
use crate::backend::Column;
use crate::storage::blocks::hints::{decode, encode, group_of, Block};
use layerfs_history::error::{HistoryError, HistoryResult};
use layerfs_history::records::BindingHint;

const INSERT_BLOCK: &str = "hint_insert_block";
const INSERT_BLOCKS: &str = "hint_insert_blocks";
/// Rows bound in one array statement.
pub(crate) const ARRAY_ROWS: usize = 1024;

const BLOCKS_OF: &str = "hint_blocks_of";
const BLOCKS_OF_GROUPS: &str = "hint_blocks_of_groups";

/// Binding hint rows one write transaction carries: the batch callers
/// record at a time, and the most one overflow flight takes.
pub const HINT_BATCH_ROWS: usize = 4096;

/// Only one existing array statement fits the overflow flight. Invalid rows
/// follow the ordinary transaction so its fence and encoding error order hold.
pub(crate) fn overflow_blocks(rows: &[BindingHint]) -> Option<Vec<Block>> {
    if rows.is_empty() || rows.len() > HINT_BATCH_ROWS {
        return None;
    }
    encode(rows)
        .ok()
        .filter(|blocks| !blocks.is_empty() && blocks.len() <= ARRAY_ROWS)
}

/// Appends the bindings as new blocks, each the next of its group. A
/// binding recorded before may be recorded again: readers drop repeats.
/// The blocks are encoded before any statement; an engine with an array
/// form takes up to [`ARRAY_ROWS`] blocks per statement.
pub(crate) fn record(tx: &Transaction<'_>, rows: &[BindingHint]) -> HistoryResult<()> {
    let blocks =
        encode(rows).map_err(|_| HistoryError::Integrity("binding hint block encoding"))?;
    for part in blocks.chunks(ARRAY_ROWS) {
        let columns = vec![
            Column::I64(part.iter().map(|block| block.group).collect()),
            Column::Bytes(part.iter().map(|block| block.body.clone()).collect()),
        ];
        if let Some(done) = tx.arrays(INSERT_BLOCKS, columns) {
            done?;
            continue;
        }
        for block in part {
            tx.execute(INSERT_BLOCK, params![block.group, block.body.clone()])
                .map_err(sql)?;
        }
    }
    Ok(())
}

/// Every recorded binding of one inode serial, in `(parent, name)` order
/// and without repeats, from its group's blocks.
pub(crate) fn of(tx: &Transaction<'_>, child: u64) -> HistoryResult<Vec<BindingHint>> {
    let group = group_of(child);
    let bodies = many(tx, BLOCKS_OF, params![group], |row| cell::<Vec<u8>>(row, 0))?;
    let mut found = Vec::new();
    for body in bodies {
        let hints =
            decode(group, &body).map_err(|_| HistoryError::Integrity("binding hint block"))?;
        found.extend(hints.into_iter().filter(|hint| hint.child == child));
    }
    found.sort_unstable();
    found.dedup();
    Ok(found)
}

/// Every recorded binding of each inode serial in `children`, reading each
/// distinct 64-serial group once in a single array query when supported (#274 WS3C).
pub(crate) fn of_many(
    tx: &Transaction<'_>,
    children: &[u64],
) -> HistoryResult<std::collections::BTreeMap<u64, Vec<BindingHint>>> {
    let mut out: std::collections::BTreeMap<u64, Vec<BindingHint>> =
        children.iter().map(|&c| (c, Vec::new())).collect();
    if out.is_empty() {
        return Ok(out);
    }
    let mut groups: Vec<i64> = out.keys().map(|&c| group_of(c)).collect();
    groups.sort_unstable();
    groups.dedup();
    if let Some(result) = tx.arrays(BLOCKS_OF_GROUPS, vec![Column::I64(groups.clone())]) {
        let rows = result?;
        for row in rows {
            let group: i64 = cell(&row, 0)?;
            let body: Vec<u8> = cell(&row, 1)?;
            let decoded =
                decode(group, &body).map_err(|_| HistoryError::Integrity("binding hint block"))?;
            for hint in decoded {
                if let Some(slot) = out.get_mut(&hint.child) {
                    slot.push(hint);
                }
            }
        }
        for hints in out.values_mut() {
            hints.sort_unstable();
            hints.dedup();
        }
        return Ok(out);
    }
    for group in groups {
        let bodies = many(tx, BLOCKS_OF, params![group], |row| cell::<Vec<u8>>(row, 0))?;
        for body in bodies {
            let decoded =
                decode(group, &body).map_err(|_| HistoryError::Integrity("binding hint block"))?;
            for hint in decoded {
                if let Some(slot) = out.get_mut(&hint.child) {
                    slot.push(hint);
                }
            }
        }
    }
    for hints in out.values_mut() {
        hints.sort_unstable();
        hints.dedup();
    }
    Ok(out)
}

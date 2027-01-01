//! Recorded name bindings of saved trees: hints for finding an inode's
//! paths, kept in append-only blocks by group of 64 serials (#91).
use super::super::params;
use super::super::statement::rows::{cell, many, sql};
use super::super::statement::transaction::Transaction;
use crate::backend::Column;
use crate::storage::blocks::hints::{encode, group_of, visit, Block, GROUP_BITS};
use layerfs_history::error::{HistoryError, HistoryResult};
use layerfs_history::records::BindingHint;
use std::collections::BTreeMap;

const INSERT_BLOCK: &str = "hint_insert_block";
const INSERT_BLOCKS: &str = "hint_insert_blocks";
/// Rows bound in one array statement.
pub(crate) const ARRAY_ROWS: usize = 1024;
/// Blocks one statement reads at most. A group has one of every write that
/// named one of its serials, in any project of the Store.
const BLOCKS: usize = 8_192;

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

/// Adds the hints of one block whose inode serial is in `found`. What the
/// block holds after the last of these serials is not read.
fn pick(group: i64, body: &[u8], found: &mut BTreeMap<u64, Vec<BindingHint>>) -> HistoryResult<()> {
    let first = (group as u64) << GROUP_BITS;
    let last = first | ((1 << GROUP_BITS) - 1);
    let mut asked = found.range_mut(first..=last).peekable();
    visit(group, body, |child, parent, name| {
        while asked.next_if(|(serial, _)| **serial < child).is_some() {}
        let Some((serial, hints)) = asked.peek_mut() else {
            return false;
        };
        if **serial == child {
            let name = name.to_vec();
            hints.push(BindingHint {
                child,
                parent,
                name,
            });
        }
        true
    })
    .map_err(|_| HistoryError::Integrity("binding hint block"))
}

/// Every recorded binding of one inode serial, in `(parent, name)` order
/// and without repeats, from its group's blocks.
pub(crate) fn of(tx: &Transaction<'_>, child: u64) -> HistoryResult<Vec<BindingHint>> {
    let group = group_of(child);
    let bodies = many(tx, BLOCKS_OF, params![group], |row| cell::<Vec<u8>>(row, 0))?;
    let mut found = BTreeMap::from([(child, Vec::new())]);
    for body in bodies {
        pick(group, &body, &mut found)?;
    }
    let mut hints = found.remove(&child).unwrap_or_default();
    hints.sort_unstable();
    hints.dedup();
    Ok(hints)
}

/// A read of every recorded binding of many inode serials: each distinct
/// 64-serial group once (#274 WS3C), in parts of [`BLOCKS`] blocks.
pub(crate) struct Many {
    found: BTreeMap<u64, Vec<BindingHint>>,
    /// The groups with blocks left to read, ascending.
    groups: Vec<i64>,
    /// The last block read, as `(group, seq)`.
    after: (i64, i64),
}

impl Many {
    pub(crate) fn of(children: &[u64]) -> Self {
        let found: BTreeMap<_, _> = children.iter().map(|&c| (c, Vec::new())).collect();
        let mut groups: Vec<i64> = found.keys().map(|&child| group_of(child)).collect();
        groups.dedup();
        Self {
            found,
            groups,
            after: (0, 0),
        }
    }
    pub(crate) fn left(&self) -> bool {
        !self.groups.is_empty()
    }
    /// The bindings of each serial, in `(parent, name)` order and without
    /// repeats.
    pub(crate) fn found(mut self) -> BTreeMap<u64, Vec<BindingHint>> {
        for hints in self.found.values_mut() {
            hints.sort_unstable();
            hints.dedup();
        }
        self.found
    }
}

/// Reads the next part of `read`, in one statement.
pub(crate) fn of_many(tx: &Transaction<'_>, read: &mut Many) -> HistoryResult<()> {
    let columns = vec![
        Column::I64(read.groups.clone()),
        Column::I64(vec![read.after.0, read.after.1, BLOCKS as i64]),
    ];
    let rows = (tx.arrays(BLOCKS_OF_GROUPS, columns))
        .unwrap_or(Err(HistoryError::Unsupported("binding hint groups")))?;
    for row in &rows {
        pick(cell(row, 0)?, &cell::<Vec<u8>>(row, 2)?, &mut read.found)?;
    }
    match rows.last().filter(|_| rows.len() >= BLOCKS) {
        Some(last) => {
            read.after = (cell(last, 0)?, cell(last, 1)?);
            read.groups.retain(|group| *group >= read.after.0);
        }
        None => read.groups.clear(),
    }
    Ok(())
}

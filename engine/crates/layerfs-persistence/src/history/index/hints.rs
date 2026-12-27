//! Recorded name bindings of saved trees: hints for finding an inode's
//! paths, kept in append-only blocks by group of 64 serials (#91).
use super::super::params;
use super::super::statement::rows::{cell, many, sql};
use super::super::statement::transaction::Transaction;
use crate::backend::seam::Record;
use crate::backend::Column;
use crate::storage::blocks::hints::{encode, group_of, visit, Block, GROUP_BITS};
use layerfs_history::error::{HistoryError, HistoryResult};
use layerfs_history::records::BindingHint;
use layerfs_history::{RecentBindings, RecordedBindings};
use std::collections::BTreeMap;

const INSERT_BLOCK: &str = "hint_insert_block";
const INSERT_BLOCKS: &str = "hint_insert_blocks";
/// Rows bound in one array statement.
pub(crate) const ARRAY_ROWS: usize = 1024;
/// Blocks one statement reads at most. A group has one of every write that
/// named one of its serials, in any project of the Store.
const BLOCKS: usize = 8_192;

/// What the first part of a read of recent bindings takes of one group at
/// most: a few hundred names, in as many blocks as single files saved one by
/// one make of them. Each part after it may take eight times as much.
const RECENT_BYTES: i64 = 8 << 10;
const RECENT_BLOCKS: i64 = 64;
/// Bytes one such part takes of all groups together. They are shared out by
/// the inodes asked for, because a block holds a name of each: a few thousand
/// names are given at most, and few of them where many inodes are asked for.
const RECENT_PART: i64 = 2 << 20;

const BLOCKS_OF: &str = "hint_blocks_of";
const BLOCKS_OF_GROUPS: &str = "hint_blocks_of_groups";
const BLOCKS_RECENT: &str = "hint_blocks_recent";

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

/// The next part of a read of the bindings recorded for some inode serials
/// that takes the newest blocks first. A Store records the names of all its
/// projects by serial, and the serials of each project start at one, so a
/// group has blocks of every project; the one a caller asks about is mostly
/// one that was changed lately.
pub(crate) struct Recent {
    found: RecordedBindings,
    groups: Vec<i64>,
    /// The block of each group that this part starts below.
    below: Vec<i64>,
    /// The bytes and the blocks this part takes of one group.
    share: [i64; 2],
}

impl Recent {
    pub(crate) fn of(children: &[u64], read: &RecentBindings) -> Self {
        let found: RecordedBindings = children.iter().map(|&c| (c, Vec::new())).collect();
        let mut groups: Vec<i64> = found.keys().map(|&child| group_of(child)).collect();
        groups.dedup();
        if read.parts > 0 {
            groups.retain(|group| read.older.contains_key(group));
        }
        let below = |group| read.older.get(group).copied().unwrap_or(i64::MAX);
        let times = 3 * read.parts.min(4);
        let bytes = (RECENT_BYTES << times).min(RECENT_PART / found.len().max(1) as i64);
        Self {
            below: groups.iter().map(below).collect(),
            share: [bytes.max(1), RECENT_BLOCKS << times],
            found,
            groups,
        }
    }

    /// The bindings of each serial in `rows`, and where the next part starts.
    ///
    /// A block that cannot be decoded counts as one that is not on record: its
    /// names are missed as those a compaction dropped, and `store verify`
    /// tells of it.
    pub(crate) fn take(
        mut self,
        rows: &[Record],
        read: &mut RecentBindings,
    ) -> HistoryResult<RecordedBindings> {
        let mut taken: BTreeMap<i64, (i64, [i64; 2])> = BTreeMap::new();
        for row in rows {
            let (group, seq): (i64, i64) = (cell(row, 0)?, cell(row, 1)?);
            let body: Vec<u8> = cell(row, 2)?;
            let _ = pick(group, &body, &mut self.found);
            let (last, size) = taken.entry(group).or_insert((seq, [0; 2]));
            *last = seq.min(*last);
            *size = [size[0] + body.len() as i64, size[1] + 1];
        }
        read.parts += 1;
        read.older = (taken.into_iter())
            .filter(|(_, (_, size))| size[0] >= self.share[0] || size[1] >= self.share[1])
            .map(|(group, (last, _))| (group, last))
            .collect();
        for hints in self.found.values_mut() {
            hints.sort_unstable();
            hints.dedup();
        }
        Ok(self.found)
    }
}

/// The rows of `part`, as group, sequence and body, in one statement.
pub(crate) fn recent(tx: &Transaction<'_>, part: &Recent) -> HistoryResult<Vec<Record>> {
    if part.groups.is_empty() {
        return Ok(Vec::new());
    }
    let columns = vec![
        Column::I64(part.groups.clone()),
        Column::I64(part.below.clone()),
        Column::I64(part.share.to_vec()),
    ];
    (tx.arrays(BLOCKS_RECENT, columns))
        .unwrap_or(Err(HistoryError::Unsupported("recent binding hints")))
}

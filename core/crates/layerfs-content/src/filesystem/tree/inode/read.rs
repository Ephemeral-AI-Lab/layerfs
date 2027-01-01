//! Shared ancestor acquisition for ordered inode demands.
//!
//! A batch of demands descends the table once per level: requests that share a
//! child page share its single authenticated read, and one filesystem operation
//! reuses its checked root and scope instead of reloading them. Results keep
//! demand order, including duplicates, and an absent serial is reported as absent
//! rather than as a missing object.

use std::collections::BTreeMap;
use std::ops::Range;

use crate::error::{ContentError, ContentResult};
use crate::filesystem::tree::pages::decoded::{self, Role};
use crate::filesystem::tree::pages::format::{CompactInodes, Format, Wire, WireEntry};
use crate::object::inode_leaf::InodeValue;
use crate::object::{AuthenticatedObjects, ObjectId};

/// Work one inode read performed.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct InodeReadWork {
    /// Pages read.
    pub pages_read: u64,
    /// Canonical read waves issued.
    pub read_waves: u64,
    /// Serial demands answered.
    pub demands: u64,
}

/// A checked inode-table root bound to its scope and root serial.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct InodeTable {
    /// Root page identity.
    pub root: ObjectId,
    /// Root directory serial this table belongs to.
    pub root_serial: u64,
}

/// Reads one inode value by serial.
pub fn lookup(
    reader: &dyn AuthenticatedObjects,
    table: InodeTable,
    serial: u64,
    work: &mut InodeReadWork,
) -> ContentResult<Option<InodeValue>> {
    if serial == 0 {
        return Err(ContentError::InvalidRecord("inode serial"));
    }
    let mut id = table.root;
    let mut root_page = true;
    let mut expected: Option<(u8, u64)> = None;
    loop {
        let decoded = decoded::page(reader, id, Role::Inodes)?;
        work.pages_read = work.pages_read.saturating_add(1);
        work.read_waves = work.read_waves.saturating_add(1);
        match page(decoded.inode_wire()?, root_page, expected)? {
            Page::Leaf { rows } => {
                work.demands = work.demands.saturating_add(1);
                return rows.value(serial);
            }
            Page::Branch { level, children } => {
                let Some((maximum, child)) = children.child(children.before(serial))? else {
                    return Ok(None);
                };
                id = child;
                root_page = false;
                expected = Some((
                    level
                        .checked_sub(1)
                        .ok_or(ContentError::MappingDepthExceeded)?,
                    maximum,
                ));
            }
        }
    }
}

/// Reads many inode values, sharing every level's demand wave.
pub fn lookup_many(
    reader: &dyn AuthenticatedObjects,
    table: InodeTable,
    serials: &[u64],
    work: &mut InodeReadWork,
) -> ContentResult<Vec<Option<InodeValue>>> {
    let mut answers = vec![None; serials.len()];
    let limit = serials.len();
    visit_many(reader, table, serials, limit, work, |index, value| {
        answers[index] = Some(*value);
    })?;
    Ok(answers)
}

/// [`lookup_many`] that lends each value the table holds to `each`, with the
/// index of its demand, in serial order. In that order the demands one page
/// answers are one run, so a level holds a range for each page and no list of
/// its demands. A demand reads at most `pages_per_demand` pages (at least one)
/// and lets them go before the next, which bounds what a visit of many serials
/// holds.
pub fn visit_many(
    reader: &dyn AuthenticatedObjects,
    table: InodeTable,
    serials: &[u64],
    pages_per_demand: usize,
    work: &mut InodeReadWork,
    mut each: impl FnMut(usize, &InodeValue),
) -> ContentResult<()> {
    if serials.is_empty() {
        return Ok(());
    }
    for serial in serials {
        if *serial == 0 {
            return Err(ContentError::InvalidRecord("inode serial"));
        }
    }
    let order: Option<Vec<usize>> = if serials.is_sorted() {
        None
    } else {
        let mut order: Vec<usize> = (0..serials.len()).collect();
        order.sort_unstable_by_key(|index| serials[*index]);
        Some(order)
    };
    let index_at = |pos: usize| order.as_deref().map_or(pos, |order| order[pos]);
    type Demand = (ObjectId, bool, Option<(u8, u64)>, Range<usize>);
    let mut level: Vec<Demand> = vec![(table.root, true, None, 0..serials.len())];
    let mut depth = 0_u8;
    while !level.is_empty() {
        if depth > crate::filesystem::limits::MAXIMUM_TREE_LEVEL {
            return Err(ContentError::MappingDepthExceeded);
        }
        let mut next = Vec::new();
        for wave in level.chunks(pages_per_demand.max(1)) {
            let ids = wave.iter().map(|(id, ..)| *id).collect::<Vec<_>>();
            let pages = decoded::pages(reader, &ids, Role::Inodes)?;
            work.read_waves = work.read_waves.saturating_add(1);
            for ((_, root_page, expected, run), decoded) in wave.iter().zip(pages) {
                work.pages_read = work.pages_read.saturating_add(1);
                match page(decoded.inode_wire()?, *root_page, *expected)? {
                    Page::Leaf { rows } => {
                        let mut at = 0;
                        for pos in run.clone() {
                            let index = index_at(pos);
                            work.demands = work.demands.saturating_add(1);
                            at = rows.before_from(at, serials[index]);
                            if let Some(value) = rows.value_at(at, serials[index])? {
                                each(index, value);
                            }
                        }
                    }
                    Page::Branch { level, children } => {
                        let mut start = run.start;
                        while start < run.end {
                            let at = children.before(serials[index_at(start)]);
                            // Past the last child the table holds no serial.
                            let Some((maximum, child)) = children.child(at)? else {
                                break;
                            };
                            let end = match order.as_deref() {
                                Some(order) => {
                                    start
                                        + order[start..run.end]
                                            .partition_point(|index| serials[*index] <= maximum)
                                }
                                None => {
                                    start
                                        + serials[start..run.end]
                                            .partition_point(|serial| *serial <= maximum)
                                }
                            };
                            next.push((child, false, Some((level - 1, maximum)), start..end));
                            start = end;
                        }
                    }
                }
            }
        }
        level = next;
        depth = depth.saturating_add(1);
    }
    Ok(())
}

/// Reads inode values from several tables at once: answer `i` is
/// `demands[i].1` in table `demands[i].0`, in demand order, duplicates
/// included.
///
/// Every table descends together, one level per wave, so the waves number
/// the height of the tallest table, not the tables. A page that several
/// tables share is read once per wave and checked separately for each place
/// a table found it (root or not, the level and largest key its parent
/// recorded), with the same checks and answers as [`lookup_many`] on each
/// table alone. A wave reads at most `pages_per_demand` pages per demand
/// (at least one), so a wave whose distinct pages exceed it takes more than
/// one demand.
pub fn lookup_tables(
    reader: &dyn AuthenticatedObjects,
    demands: &[(InodeTable, u64)],
    pages_per_demand: usize,
    work: &mut InodeReadWork,
) -> ContentResult<Vec<Option<InodeValue>>> {
    let mut answers = vec![None; demands.len()];
    if demands.iter().any(|(_, serial)| *serial == 0) {
        return Err(ContentError::InvalidRecord("inode serial"));
    }
    type Place = (ObjectId, bool, Option<(u8, u64)>);
    let mut level: BTreeMap<Place, Vec<usize>> = BTreeMap::new();
    for (index, (table, _)) in demands.iter().enumerate() {
        level
            .entry((table.root, true, None))
            .or_default()
            .push(index);
    }
    let mut depth = 0_u8;
    while !level.is_empty() {
        if depth > crate::filesystem::limits::MAXIMUM_TREE_LEVEL {
            return Err(ContentError::MappingDepthExceeded);
        }
        let mut ids = level.keys().map(|(id, ..)| *id).collect::<Vec<_>>();
        ids.dedup();
        let mut places = level.into_iter().peekable();
        let mut next: BTreeMap<Place, Vec<usize>> = BTreeMap::new();
        let mut checked = Ok(());
        let mut progress = *work;
        for wave in ids.chunks(pages_per_demand.max(1)) {
            let read = decoded::pages(reader, wave, Role::Inodes)?;
            work.read_waves = work.read_waves.saturating_add(1);
            // Preserve the old priority of demand and decode failures over
            // edge checks, without retaining the decoded pages of each wave.
            checked = checked.and_then(|()| {
                for (id, decoded) in wave.iter().zip(read) {
                    while let Some(((_, root_page, expected), indices)) =
                        places.next_if(|((key, ..), _)| key == id)
                    {
                        progress.pages_read = progress.pages_read.saturating_add(1);
                        match page(decoded.inode_wire()?, root_page, expected)? {
                            Page::Leaf { rows } => {
                                for index in indices {
                                    progress.demands = progress.demands.saturating_add(1);
                                    answers[index] = rows.value(demands[index].1)?;
                                }
                            }
                            Page::Branch { level, children } => {
                                for index in indices {
                                    let at = children.before(demands[index].1);
                                    if let Some((maximum, child)) = children.child(at)? {
                                        next.entry((child, false, Some((level - 1, maximum))))
                                            .or_default()
                                            .push(index);
                                    }
                                }
                            }
                        }
                    }
                }
                Ok(())
            });
        }
        work.pages_read = progress.pages_read;
        work.demands = progress.demands;
        checked?;
        level = next;
        depth = depth.saturating_add(1);
    }
    Ok(answers)
}

/// Rows of the one leaf holding the first serial after `after`, in serial
/// order; `None` starts before every serial. Empty only at the end of the table.
///
/// A sequential pass pays one root-to-leaf descent per leaf window and keeps no
/// cursor. Unlike a point demand it also refuses a page whose first key does not
/// follow its left sibling's summary, so no row can hide behind an earlier one.
pub fn rows_after(
    reader: &dyn AuthenticatedObjects,
    table: InodeTable,
    after: Option<u64>,
    work: &mut InodeReadWork,
) -> ContentResult<Vec<(u64, InodeValue)>> {
    let mut id = table.root;
    let mut expected: Option<(u8, u64)> = None;
    let mut floor: Option<u64> = None;
    loop {
        let decoded = decoded::page(reader, id, Role::Inodes)?;
        work.pages_read = work.pages_read.saturating_add(1);
        work.read_waves = work.read_waves.saturating_add(1);
        let (first, next) = match page(decoded.inode_wire()?, expected.is_none(), expected)? {
            Page::Leaf { rows } => {
                let from = rows.through(after);
                let found = rows.0[from..]
                    .iter()
                    .map(|row| Ok((row.key, row.value.ok_or(NO_VALUE)?)))
                    .collect::<ContentResult<Vec<_>>>()?;
                (rows.first(), Err(found))
            }
            Page::Branch { level, children } => {
                let index = children.through(after);
                (children.first(), Ok((level, children, index)))
            }
        };
        if floor
            .zip(first)
            .is_some_and(|(floor, first)| first <= floor)
        {
            return Err(ContentError::NonCanonicalOrdering);
        }
        match next {
            Err(rows) => {
                work.demands = work.demands.saturating_add(1);
                return Ok(rows);
            }
            Ok((level, children, index)) => {
                let Some((maximum, child)) = children.child(index)? else {
                    return Ok(Vec::new());
                };
                if index > 0 {
                    floor = Some(children.0[index - 1].key);
                }
                id = child;
                expected = Some((
                    level
                        .checked_sub(1)
                        .ok_or(ContentError::MappingDepthExceeded)?,
                    maximum,
                ));
            }
        }
    }
}

/// One checked inode page, as a demand walk reads it: the decoded rows
/// themselves, searched where they are.
enum Page<'w> {
    Leaf { rows: Rows<'w> },
    Branch { level: u8, children: Rows<'w> },
}
/// A page's rows in serial order, which its decode checked. A leaf's row
/// carries a value; a branch's carries a child, whose largest serial is its key.
struct Rows<'w>(&'w [WireEntry<u64, InodeValue>]);
const NO_VALUE: ContentError = ContentError::InvalidRecord("inode leaf value");
const NO_CHILD: ContentError = ContentError::InvalidRecord("inode child");
impl Rows<'_> {
    fn first(&self) -> Option<u64> {
        self.0.first().map(|row| row.key)
    }
    /// The rows whose serial is below `serial`.
    fn before(&self, serial: u64) -> usize {
        self.0.partition_point(|row| row.key < serial)
    }
    /// [`Self::before`] when the first `at` rows are below `serial`. A
    /// directory's names are mostly bound to neighbouring serials, so the
    /// next two rows are looked at before the rest is searched.
    fn before_from(&self, at: usize, serial: u64) -> usize {
        let rest = self.0.get(at..).unwrap_or_default();
        let near = rest.iter().take(2);
        match near.take_while(|row| row.key < serial).count() {
            2 => at + 2 + rest[2..].partition_point(|row| row.key < serial),
            below => at + below,
        }
    }
    /// The rows up to and including `after`; none when a pass starts.
    fn through(&self, after: Option<u64>) -> usize {
        after.map_or(0, |after| self.0.partition_point(|row| row.key <= after))
    }
    /// The value a leaf holds for `serial`.
    fn value(&self, serial: u64) -> ContentResult<Option<InodeValue>> {
        Ok(self.value_at(self.before(serial), serial)?.copied())
    }
    /// That value, when `at` is the first row not below `serial`.
    fn value_at(&self, at: usize, serial: u64) -> ContentResult<Option<&InodeValue>> {
        match self.0.get(at) {
            Some(row) if row.key == serial => row.value.as_ref().map(Some).ok_or(NO_VALUE),
            _ => Ok(None),
        }
    }
    /// The largest serial and the page of a branch's child at `at`.
    fn child(&self, at: usize) -> ContentResult<Option<(u64, ObjectId)>> {
        match self.0.get(at) {
            Some(row) => Ok(Some((row.key, row.child.ok_or(NO_CHILD)?))),
            None => Ok(None),
        }
    }
}

/// The checks a read applies to one decoded page where it found it: the
/// fill rule off the root, and the level and largest key its parent
/// recorded. That a leaf row has a value and a branch row a child is checked
/// at the rows a walk uses.
fn page(
    wire: &Wire<u64, InodeValue>,
    root: bool,
    expected: Option<(u8, u64)>,
) -> ContentResult<Page<'_>> {
    if !root && !<CompactInodes as Format>::filled(wire.size, wire.entries.len(), wire.level) {
        return Err(ContentError::NonCanonicalPagePartition);
    }
    if let Some((level, maximum)) = expected {
        if wire.level != level || wire.entries.last().map(|entry| entry.key) != Some(maximum) {
            return Err(ContentError::InvalidRecord("inode child summary"));
        }
    }
    let rows = Rows(&wire.entries);
    Ok(match wire.level {
        0 => Page::Leaf { rows },
        level => Page::Branch {
            level,
            children: rows,
        },
    })
}

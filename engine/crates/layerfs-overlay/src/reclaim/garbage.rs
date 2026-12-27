//! Bounded live garbage and generation-selective retirement, metadata first.
use crate::{
    db::unsigned,
    layers::Layer,
    reclaim::{Item, Page, CELLS, OPERATION_RECORD, PAGE, STALE, STALE_PIECES, STEPS},
    Overlay, OverlayResult, StatementKind,
};

// The limits of the statements below that read one page of keys, and of
// `Page::asked`.
const _: () = assert!(CELLS == 14 && PAGE.bytes == 65_536 && PAGE.rows == 64);
/// The last name of a page of a generation's names: none when fewer are left.
const NAMES_END: &str = "SELECT parent,name FROM fs_entry INDEXED BY fs_entry_capture
    WHERE generation=?1 ORDER BY parent,name LIMIT 1 OFFSET ?2";
const NAMES_DROP: &str = "DELETE FROM fs_entry INDEXED BY fs_entry_capture
    WHERE generation=?1 AND (parent,name)<=(?2,?3)";
const NAMES_DROP_ALL: &str = "DELETE FROM fs_entry INDEXED BY fs_entry_capture WHERE generation=?1";
/// Whether any file from serial ?1 to ?2 has a digest or a predecessor row.
const FACTS: &str = "SELECT EXISTS(SELECT 1 FROM fs_digest WHERE inode>=?1 AND inode<=?2),
    EXISTS(SELECT 1 FROM fs_predecessor WHERE inode>=?1 AND inode<=?2)";
/// `sql::DIGEST_DROP_UNPINNED` for the inode rows of generation ?1 from ?2 to
/// ?3, before they go.
const DIGESTS_DROP: &str = "DELETE FROM fs_digest WHERE inode IN(SELECT inode FROM fs_inode
    INDEXED BY fs_inode_capture WHERE generation=?1 AND inode>=?2 AND inode<=?3)
    AND NOT EXISTS(SELECT 1 FROM fs_inode i WHERE i.inode=fs_digest.inode
    AND i.generation<>?1 AND i.sequence=fs_digest.sequence)";
/// `sql::PREDECESSOR_DROP_ROWLESS` for the same rows, before they go.
const PREDECESSORS_DROP: &str =
    "DELETE FROM fs_predecessor WHERE inode IN(SELECT inode FROM fs_inode
    INDEXED BY fs_inode_capture WHERE generation=?1 AND inode>=?2 AND inode<=?3)
    AND NOT EXISTS(SELECT 1 FROM fs_inode i WHERE i.inode=fs_predecessor.inode
    AND i.generation<>?1)";
const INODES_DROP: &str = "DELETE FROM fs_inode INDEXED BY fs_inode_capture
    WHERE generation=?1 AND inode>=?2 AND inode<=?3";

/// A layer's cells after ?3 and before ?5 with their stamps, the last first:
/// one page if that has an older stamp than ?4, the layer's own, and else as
/// many rows as a step may look at.
const STALE_PAGE: &str = "SELECT cell_offset,epoch,length(data)+ifnull(length(validity),0)
    FROM fs_data WHERE inode=?1 AND generation=?2 AND cell_offset>?3 AND cell_offset<?5
    ORDER BY cell_offset DESC
    LIMIT ifnull((SELECT CASE WHEN epoch<?4 THEN min(14,65536/length(data)+1) ELSE 64 END
    FROM fs_data WHERE inode=?1 AND generation=?2 AND cell_offset>?3 AND cell_offset<?5
    ORDER BY cell_offset DESC LIMIT 1),0)";
const STALE_DROP: &str = "DELETE FROM fs_data
    WHERE inode=?1 AND generation=?2 AND cell_offset>=?3 AND cell_offset<=?4";

/// A row of a retired generation: its serial, then its offset or depth.
type Key = (i64, i64);
/// What a step took from one table.
#[derive(Default)]
struct Taken {
    rows: usize,
    /// What its rows take of the page's bytes.
    held: usize,
    bytes: u64,
    next: Then,
}
/// Where the step goes after what it took from a table.
#[derive(Default, PartialEq, Eq)]
enum Then {
    /// The page is spent.
    #[default]
    Stop,
    /// The table gave all it was asked for, and may have more.
    Again,
    /// The generation has no row left in the table behind the cursor.
    Next,
}

impl Overlay {
    /// One step of retiring an installed generation. Its tables are emptied
    /// one after the other in key order, and one page bounds what the step
    /// takes from all of them: a small generation goes in one step. A table
    /// tells the keys of its page, and one statement deletes from the first
    /// to the last of them. What is deleted needs no cursor; the item's moves
    /// only past rows an orphan still reads, which its own release retires.
    ///
    /// When a table has more than the page takes, the next step looks whether
    /// the rest of it goes whole (`Self::retire_table`).
    pub(crate) fn retire_generation(&self, item: &Item) -> OverlayResult<(u64, u64, bool)> {
        let from = (item.phase, (item.cursor, item.aux));
        let (mut phase, mut cursor) = from;
        let mut page = PAGE;
        let (mut rows, mut bytes) = (0, 0);
        // An engine that never wrote a piece has none to retire.
        let tables = if self.pieces_seen.get() { 5 } else { 4 };
        if cursor == (0, at::LOOK) {
            if let Some(rows) = self.retire_table(phase, item.target)? {
                let done = phase + 1 == tables;
                match done {
                    true => self.finish_item(item)?,
                    false => self.advance_item(item, phase + 1, 0, at::START, &[])?,
                }
                return Ok((rows, 0, done));
            }
            cursor = (0, at::PAGES);
        }
        while phase < tables && page.rows != 0 {
            let taken = match phase {
                2 => self.retire_names(item.target, page)?,
                _ => self.retire_rows(phase, item.target, &mut cursor, page)?,
            };
            page.rows -= taken.rows;
            page.bytes -= taken.held;
            rows += taken.rows as u64;
            bytes += taken.bytes;
            match taken.next {
                Then::Stop => break,
                Then::Again if phase == 0 && page.spent() => break,
                Then::Again => {}
                Then::Next => (phase, cursor) = (phase + 1, (0, at::START)),
            }
        }
        let done = phase >= tables;
        if cursor == (0, at::START) {
            cursor = (0, at::LOOK);
        }
        if done {
            self.finish_item(item)?;
        } else if (phase, cursor) != from {
            self.advance_item(item, phase, cursor.0, cursor.1, &[])?;
        }
        Ok((rows, bytes, done))
    }
    /// One table's part of a step: cells, shrink rows, inode rows or pieces.
    fn retire_rows(
        &self,
        phase: i64,
        gen: i64,
        cursor: &mut Key,
        page: Page,
    ) -> OverlayResult<Taken> {
        let (select, most) = match phase {
            0 => (
                "SELECT inode,cell_offset,length(data)+ifnull(length(validity),0)
                FROM fs_data INDEXED BY fs_data_generation
                WHERE generation=?1 AND (inode,cell_offset)>(?2,?3)
                ORDER BY inode,cell_offset
                LIMIT ifnull((SELECT min(14,65536/length(data)+1)
                FROM fs_data INDEXED BY fs_data_generation
                WHERE generation=?1 AND (inode,cell_offset)>(?2,?3)
                ORDER BY inode,cell_offset LIMIT 1),0)",
                CELLS,
            ),
            1 => (
                "SELECT inode,depth,0 FROM fs_truncate INDEXED BY fs_truncate_generation
                WHERE generation=?1 AND (inode,depth)>(?2,?3) ORDER BY inode,depth LIMIT 64",
                PAGE.rows,
            ),
            // An inode row has no second key: the cursor's stands for it.
            3 => (
                "SELECT inode,?3,0 FROM fs_inode INDEXED BY fs_inode_capture
                WHERE generation=?1 AND inode>?2 ORDER BY inode LIMIT 64",
                PAGE.rows,
            ),
            _ => (
                "SELECT inode,file_offset,0 FROM fs_data_ref
                WHERE generation=?1 AND (inode,file_offset)>(?2,?3)
                ORDER BY inode,file_offset LIMIT 64",
                PAGE.rows,
            ),
        };
        let most = most.min(page.rows);
        let found = self.query_rows(
            (StatementKind::Reclaim, select),
            &[&gen, &cursor.0, &cursor.1],
            24,
            most,
            |r| Ok(((r.get(0)?, r.get(1)?), unsigned(r, 2)?)),
        )?;
        let first = found.first().map_or(0, |row: &(Key, u64)| row.1);
        let (rows, held, most) = match phase {
            // One page of payload, however wide its rows are.
            0 => {
                let (rows, held) = page.fit(found.iter().map(|row| row.1));
                (rows, held, most.min(Page::asked(first)))
            }
            _ => (found.len(), 0, most),
        };
        let mut taken = Taken {
            rows,
            held,
            bytes: 0,
            next: match rows {
                _ if rows < found.len() => Then::Stop,
                _ if rows < most => Then::Next,
                _ => Then::Again,
            },
        };
        // Rows an orphan reads stay, and part the page's range.
        let mut run: Option<(Key, Key)> = None;
        for (key, size) in &found[..rows] {
            if self.orphan_holds(key.0, gen)? {
                if let Some(run) = run.take() {
                    self.retire_run(phase, gen, run)?;
                }
                *cursor = *key;
            } else {
                run = Some((run.map_or(*key, |run| run.0), *key));
                taken.bytes += size;
            }
        }
        if let Some(run) = run {
            self.retire_run(phase, gen, run)?;
        }
        Ok(taken)
    }
    /// Deletes the rows from one key of a page to another.
    fn retire_run(&self, phase: i64, gen: i64, (from, to): (Key, Key)) -> OverlayResult<()> {
        let delete = match phase {
            0 => {
                "DELETE FROM fs_data INDEXED BY fs_data_generation WHERE generation=?1
                AND (inode,cell_offset)>=(?2,?3) AND (inode,cell_offset)<=(?4,?5)"
            }
            1 => {
                "DELETE FROM fs_truncate INDEXED BY fs_truncate_generation WHERE generation=?1
                AND (inode,depth)>=(?2,?3) AND (inode,depth)<=(?4,?5)"
            }
            3 => return self.retire_inodes(gen, from.0, to.0),
            _ => {
                "DELETE FROM fs_data_ref WHERE generation=?1
                AND (inode,file_offset)>=(?2,?3) AND (inode,file_offset)<=(?4,?5)"
            }
        };
        let kind = StatementKind::Reclaim;
        self.execute(kind, delete, &[&gen, &from.0, &from.1, &to.0, &to.1], 40)?;
        Ok(())
    }
    /// `drop_inode` for the inode rows of one page, from serial `from` to
    /// `to`. Other generations may hold any number of files between them, so
    /// the digests and predecessors that go are named by the page's rows.
    fn retire_inodes(&self, gen: i64, from: i64, to: i64) -> OverlayResult<()> {
        let kind = StatementKind::Reclaim;
        let (digests, predecessors) = self
            .query(kind, FACTS, &[&from, &to], 16, |r| {
                Ok((r.get(0)?, r.get(1)?))
            })?
            .pop()
            .unwrap_or((false, false));
        if digests {
            self.execute(kind, DIGESTS_DROP, &[&gen, &from, &to], 24)?;
        }
        if predecessors {
            self.execute(kind, PREDECESSORS_DROP, &[&gen, &from, &to], 24)?;
        }
        self.execute(kind, INODES_DROP, &[&gen, &from, &to], 24)?;
        Ok(())
    }
    /// The names' part of a step. No orphan reads one, so only the last of
    /// the page is read.
    fn retire_names(&self, gen: i64, page: Page) -> OverlayResult<Taken> {
        let kind = StatementKind::Reclaim;
        let end = self.query(kind, NAMES_END, &[&gen, &(page.rows as i64 - 1)], 16, |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, Vec<u8>>(1)?))
        })?;
        let rows = match end.first() {
            Some((parent, name)) => {
                let bound = 16 + name.len() as u64;
                self.execute(kind, NAMES_DROP, &[&gen, parent, name], bound)?
            }
            None => self.execute(kind, NAMES_DROP_ALL, &[&gen], 8)?,
        };
        Ok(Taken {
            rows: rows as usize,
            next: match end.is_empty() {
                true => Then::Next,
                false => Then::Stop,
            },
            ..Taken::default()
        })
    }
    pub(crate) fn clean_live_item(&self, item: &Item) -> OverlayResult<(u64, u64, bool)> {
        if item.kind == OPERATION_RECORD {
            return self.clean_operation_record(item);
        }
        let layer = self
            .layers(item.resource, item.target, item.target - 1)?
            .pop();
        if item.kind == STALE {
            return self.clean_stale(item, layer);
        }
        debug_assert_eq!(item.kind, STEPS);
        let floor = layer.map_or(0, |layer| layer.height).max(item.cursor);
        let count = self.drop_layer_steps((item.resource, item.target), floor, PAGE.rows)?;
        let done = count < PAGE.rows as u64;
        if done {
            self.finish_item(item)?
        }
        Ok((count, 0, done))
    }
    /// One page of the cells beyond a shrink.
    fn clean_stale(&self, item: &Item, layer: Option<Layer>) -> OverlayResult<(u64, u64, bool)> {
        // No row of a layer that is gone lives.
        let now = layer.map_or(i64::MAX, |layer| layer.epoch);
        let (serial, gen, below) = (item.resource, item.target, item.below());
        let within: [&dyn rusqlite::ToSql; 5] = [&serial, &gen, &item.cursor, &now, &below];
        let rows = self.query(StatementKind::Reclaim, STALE_PAGE, &within, 40, |r| {
            Ok((r.get(0)?, r.get(1)?, unsigned(r, 2)?))
        })?;
        let asked = match rows.first() {
            Some((_, stamp, size)) if *stamp < now => Page::asked(*size),
            _ => PAGE.rows,
        };
        self.drop_hidden(item, layer, (&rows, asked), STALE_DROP)
    }
    /// Goes through rows of a layer beyond a shrink, from the last one down:
    /// `(offset, stamp, stored bytes)`, as many as were `asked` for or all
    /// there are. Those it hid are deleted, neighbours with one run of `drop`,
    /// and take the page's bytes. The others were written since: they are only
    /// looked at, and the next step goes on below them (`Item::below`). A file
    /// written again from its start takes over the rows it lost; so it meets
    /// the cleanup once instead of running beside it.
    pub(crate) fn drop_hidden(
        &self,
        item: &Item,
        layer: Option<Layer>,
        (rows, asked): (&[(i64, i64, u64)], usize),
        drop: &str,
    ) -> OverlayResult<(u64, u64, bool)> {
        let (serial, gen) = (item.resource, item.target);
        let drop_run = |run: Option<(i64, i64)>| match run {
            Some((from, to)) => {
                let kind = StatementKind::Reclaim;
                self.execute(kind, drop, &[&serial, &gen, &from, &to], 32)
            }
            None => Ok(0),
        };
        let (mut page, mut below, mut bytes, mut run) = (PAGE, item.below(), 0, None);
        let (mut seen, mut newest) = (0, None);
        for (offset, stamp, size) in rows {
            let hidden = match layer {
                None => true,
                Some(ref layer) if *stamp == layer.epoch || layer.height == 0 => false,
                Some(ref layer) => {
                    // The newest live step decides every row beyond its
                    // boundary: it is read once.
                    let (boundary, epoch) = match newest {
                        Some(step) => step,
                        None => *newest.insert(self.step(serial, gen, layer.height)?),
                    };
                    match *offset >= boundary {
                        true => *stamp < epoch,
                        false => self.stale(serial, layer, *offset, *stamp)?,
                    }
                }
            };
            if hidden {
                if *size != 0 {
                    let (fit, held) = page.fit([*size].into_iter());
                    if fit == 0 {
                        break;
                    }
                    page.bytes -= held;
                }
                run = Some((*offset, run.map_or(*offset, |(_, to)| to)));
                bytes += size;
            } else {
                drop_run(run.take())?;
                below = *offset;
            }
            seen += 1;
        }
        drop_run(run)?;
        let done = seen == rows.len() && seen < asked;
        if done {
            self.finish_item(item)?;
        } else if below != item.below() {
            self.advance_item(item, item.phase, item.cursor, below, &[])?;
        }
        Ok((seen as u64, bytes, done))
    }
    /// Queues the cleanup of what one shrink hid: cells, for a layer that
    /// holds pieces its pieces beyond the boundary, and the steps above depth
    /// `steps` if the shrink superseded more than the one it replaced.
    pub(crate) fn schedule_shrink(
        &self,
        serial: i64,
        (gen, referenced): (i64, bool),
        boundary: i64,
        steps: Option<i64>,
    ) -> OverlayResult<()> {
        let pieces = referenced.then_some((STALE_PIECES, boundary - 1));
        let steps = steps.map(|depth| (STEPS, depth));
        for (kind, cursor) in [(STALE, boundary - 1)]
            .into_iter()
            .chain(steps)
            .chain(pieces)
        {
            self.execute(StatementKind::Reclaim,"INSERT INTO cleanup_task(kind,resource,target,cursor) VALUES(?1,?2,?3,?4)
                ON CONFLICT(kind,resource,target) DO UPDATE SET cursor=min(cursor,excluded.cursor),aux=-1,ready=1",
                &[&kind,&serial,&gen,&cursor],40)?;
        }
        self.maintenance_ready.set(true);
        Ok(())
    }
}

// Cleanup of a whole table, once nothing is left in it but what has ended.
//
// A Workspace that is not written to after its Commit holds the rows of the
// installed generation, the records of that Commit and nothing else. A page
// of them is taken out of its table and of each index row by row. A DELETE
// without a condition gives the pages of the table back instead and looks at
// each of them once.
//
// It is one statement, so it cannot end at a page and go on in the next step.
// What bounds it is known before it runs: the pages the file has in use.

/// The pages in use up to which a table goes whole. Such a step takes the time
/// of its rows more than that of its pages, and short names with their index
/// fill a page with up to 300. With this limit no step holds the Workspace
/// longer than the longest of those that take a page row by row.
const PAGES: u64 = 192;
/// The limit of cells, of which a page has few. One can be a single byte long,
/// so their number is asked for as well.
const CELL_PAGES: u64 = 512;

/// A table as the cleanup of one owner sees it.
struct Table {
    /// Its limit: `PAGES` or `CELL_PAGES`.
    pages: u64,
    /// Whether another owner than ?1 has a row in it, by one seek to either
    /// side; for cells also whether there may be more than 4,096.
    others: &'static str,
    /// Empties it.
    delete: &'static str,
}
/// The tables of a retired generation, by the phase that empties each. The
/// rows of deleted files belong to a generation of their own.
const GENERATION: [Table; 5] = [
    Table {
        pages: CELL_PAGES,
        others: "SELECT EXISTS(SELECT 1 FROM fs_data INDEXED BY fs_data_generation
            WHERE generation>?1) OR EXISTS(SELECT 1 FROM fs_data
            INDEXED BY fs_data_generation WHERE generation<?1)
            OR EXISTS(SELECT 1 FROM fs_data WHERE rowid>4096)",
        delete: "DELETE FROM fs_data",
    },
    Table {
        pages: PAGES,
        others: "SELECT EXISTS(SELECT 1 FROM fs_truncate INDEXED BY fs_truncate_generation
            WHERE generation>?1) OR EXISTS(SELECT 1 FROM fs_truncate
            INDEXED BY fs_truncate_generation WHERE generation<?1)",
        delete: "DELETE FROM fs_truncate",
    },
    Table {
        pages: PAGES,
        others: "SELECT EXISTS(SELECT 1 FROM fs_entry INDEXED BY fs_entry_capture
            WHERE generation>?1) OR EXISTS(SELECT 1 FROM fs_entry
            INDEXED BY fs_entry_capture WHERE generation<?1)",
        delete: "DELETE FROM fs_entry",
    },
    Table {
        pages: PAGES,
        others: "SELECT EXISTS(SELECT 1 FROM fs_inode INDEXED BY fs_inode_capture
            WHERE generation>?1) OR EXISTS(SELECT 1 FROM fs_inode
            INDEXED BY fs_inode_capture WHERE generation<?1)",
        delete: "DELETE FROM fs_inode",
    },
    Table {
        pages: PAGES,
        others: "SELECT EXISTS(SELECT 1 FROM fs_data_ref WHERE generation>?1)
            OR EXISTS(SELECT 1 FROM fs_data_ref WHERE generation<?1)",
        delete: "DELETE FROM fs_data_ref",
    },
];
/// The phase of [`GENERATION`] that ends the inode rows.
const INODES: i64 = 3;
/// The records of the operations of Commits and other calls.
const RECORDS: Table = Table {
    pages: PAGES,
    others: "SELECT EXISTS(SELECT 1 FROM commit_record WHERE operation>?1)
        OR EXISTS(SELECT 1 FROM commit_record WHERE operation<?1)",
    delete: "DELETE FROM commit_record",
};

/// Where the cleanup of one table stands before its first row. An item keeps
/// it as the cursor of the next step; every row lies behind all three.
pub(crate) mod at {
    /// Nothing is known: the next step takes a page.
    pub const START: i64 = -1;
    /// More than a page was there: the next step looks whether it goes whole.
    pub const LOOK: i64 = 0;
    /// It does not: every step takes a page.
    pub const PAGES: i64 = 1;
}

impl Overlay {
    /// Empties the table of `phase` if only the retired generation `gen` has
    /// rows in it, no deleted file may read them and the file is small.
    /// Returns how many rows went.
    ///
    /// A digest describes an inode row and a predecessor belongs to a file
    /// with one, so both tables end with the inode rows.
    pub(crate) fn retire_table(&self, phase: i64, gen: i64) -> OverlayResult<Option<u64>> {
        if !self.open.borrow().orphans.owners.rows.is_empty() {
            return Ok(None);
        }
        let rows = self.empty_table(&GENERATION[phase as usize], gen)?;
        if rows.is_some() && phase == INODES {
            for delete in ["DELETE FROM fs_digest", "DELETE FROM fs_predecessor"] {
                self.execute(StatementKind::Reclaim, delete, &[], 0)?;
            }
        }
        Ok(rows)
    }
    /// Deletes all records if only the ended `operation` has any and the file
    /// is small. Returns how many went.
    pub(crate) fn drop_records(&self, operation: i64) -> OverlayResult<Option<u64>> {
        self.empty_table(&RECORDS, operation)
    }
    fn empty_table(&self, table: &Table, owner: i64) -> OverlayResult<Option<u64>> {
        let kind = StatementKind::Reclaim;
        let (pages, free) = self.pages()?;
        if pages.saturating_sub(free) > table.pages {
            return Ok(None);
        }
        let others = self.query(kind, table.others, &[&owner], 8, |r| r.get::<_, bool>(0))?;
        if others != [false] {
            return Ok(None);
        }
        self.execute(kind, table.delete, &[], 0).map(Some)
    }
}

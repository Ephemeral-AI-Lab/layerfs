//! Non-destructive sealed row passes; final rows restart after release.
use super::{
    super::reference_count::{meaning, record::Row},
    reduce::{IndexedReducer, PASS_ROWS},
    wire::{self, Tally},
};
use crate::filesystem::construction::{
    input::view::OperationInput,
    reference_count::reduce::{FinalChange, ReferenceWork},
    serial_state::{RebuiltRoots, RecordPass},
};
use crate::filesystem::tree::inode::read::{lookup_many, InodeReadWork, InodeTable};
use crate::object::inode_leaf::InodeValue;
use crate::{AuthenticatedObjects, ContentError, ContentResult, ObjectId};
use std::{collections::VecDeque, iter::Peekable};

/// Most final rows held before the first of them is emitted. Each level of
/// their base lookup reads at most 256 canonical pages in one demand, as the
/// seed of a release does.
const FINAL_READ_ROWS: usize = 256;

/// One pass over every stored row in serial order. The rows are sealed for
/// the pass: the seed writes only work items and nodes, and the final pass
/// writes nothing.
pub(super) struct RowCursor(RecordPass);
impl RowCursor {
    pub fn new(reducer: &IndexedReducer<'_, '_>) -> Self {
        Self(RecordPass::new(
            wire::ROW,
            reducer.touched,
            "filesystem touched membership",
        ))
    }
    /// The next `limit` rows, fewer once the pass ends and none after that.
    pub fn window(
        &mut self,
        reducer: &IndexedReducer<'_, '_>,
        limit: usize,
    ) -> ContentResult<Vec<(u64, Tally)>> {
        reducer.settled()?;
        let mut rows = Vec::with_capacity(limit);
        while rows.len() < limit {
            let raw = self.0.next(reducer.state, limit - rows.len())?;
            if raw.is_empty() {
                break;
            }
            for (serial, tally) in raw {
                rows.push((serial, Tally::decode(&tally)?));
            }
        }
        Ok(rows)
    }
}

/// One source of the final rows, in serial order.
type Source<'s, T> = Peekable<Box<dyn Iterator<Item = ContentResult<(u64, T)>> + 's>>;

/// What the operation knows of one touched inode: the effects on its
/// bindings, the value the input supplies and the directory root this
/// operation rebuilt for it.
struct Touched {
    serial: u64,
    tally: Tally,
    value: Option<InodeValue>,
    root: Option<ObjectId>,
}

/// Every final row in serial order: one for each inode whose bindings changed,
/// whose value the input supplies or whose directory was rebuilt. The three
/// sources are sorted by serial and joined here, so a value is read once,
/// where its inode is written.
pub(crate) struct IndexedRows<'s, 'b, 'r> {
    reducer: &'s IndexedReducer<'s, 'b>,
    effects: Source<'s, Tally>,
    values: Source<'s, InodeValue>,
    roots: Source<'s, ObjectId>,
    reader: &'r dyn AuthenticatedObjects,
    table: InodeTable,
    root: u64,
    rows: VecDeque<Row>,
    /// New inodes met so far, never more than the input declares.
    fresh: u64,
    work: ReferenceWork,
    terminal: bool,
}
impl<'s, 'b, 'r> IndexedRows<'s, 'b, 'r> {
    pub fn new(
        reducer: &'s IndexedReducer<'s, 'b>,
        reader: &'r dyn AuthenticatedObjects,
        table: InodeTable,
        root: u64,
        roots: &'s RebuiltRoots<'_, '_>,
    ) -> ContentResult<Self> {
        Ok(Self {
            reducer,
            effects: effects(reducer),
            values: values(reducer)?,
            roots: roots.pass().peekable(),
            reader,
            table,
            root,
            rows: VecDeque::new(),
            fresh: 0,
            work: reducer.work,
            terminal: false,
        })
    }
    pub fn work(&self) -> ReferenceWork {
        self.work
    }
    pub fn next_change(&mut self) -> ContentResult<Option<FinalChange>> {
        if self.terminal {
            return Ok(None);
        }
        let result = self.next_inner();
        if result.as_ref().map_or(true, |row| row.is_none()) {
            self.terminal = true;
        }
        result
    }
    fn next_inner(&mut self) -> ContentResult<Option<FinalChange>> {
        if self.rows.is_empty() {
            self.fill()?;
        }
        let Some(row) = self.rows.pop_front() else {
            return Ok(None);
        };
        Ok(Some(meaning::finish(row, self.root, &mut self.work)?))
    }
    /// The next touched inodes, at most [`FINAL_READ_ROWS`], none once every
    /// source has ended.
    fn window(&mut self) -> ContentResult<Vec<Touched>> {
        let mut window = Vec::with_capacity(FINAL_READ_ROWS);
        while window.len() < FINAL_READ_ROWS {
            let heads = [
                head(&mut self.effects)?,
                head(&mut self.values)?,
                head(&mut self.roots)?,
            ];
            let Some(serial) = heads.into_iter().flatten().min() else {
                break;
            };
            window.push(Touched {
                serial,
                tally: take(&mut self.effects, serial).unwrap_or_default(),
                value: take(&mut self.values, serial),
                root: take(&mut self.roots, serial),
            });
        }
        Ok(window)
    }
    /// Asks which inodes of one window are new, reads the base records of the
    /// others together and completes the rows with them. The window is in
    /// serial order, whatever the order of the names was.
    fn fill(&mut self) -> ContentResult<()> {
        let window = self.window()?;
        let serials = window
            .iter()
            .map(|touched| touched.serial)
            .collect::<Vec<_>>();
        let mut fresh = Vec::with_capacity(serials.len());
        for serials in serials.chunks(PASS_ROWS) {
            fresh.extend(self.reducer.fresh(serials)?);
        }
        let existing = serials
            .iter()
            .zip(&fresh)
            .filter_map(|(serial, fresh)| (!fresh).then_some(*serial))
            .collect::<Vec<_>>();
        // Every declared serial was checked absent from the base, so no more
        // rows than those may stand for a new inode.
        self.fresh += (serials.len() - existing.len()) as u64;
        if self.fresh > self.reducer.declared()? {
            return Err(ContentError::InvalidRecord("filesystem fresh membership"));
        }
        let bases = lookup_many(
            self.reader,
            self.table,
            &existing,
            &mut InodeReadWork::default(),
        )?;
        if !existing.is_empty() {
            self.work.base_records_read = self
                .work
                .base_records_read
                .saturating_add(existing.len() as u64);
            self.work.base_waves = self.work.base_waves.saturating_add(1);
        }
        let mut bases = bases.into_iter();
        for (touched, fresh) in window.into_iter().zip(fresh) {
            let row = match fresh {
                true => new_row(touched)?,
                false => existing_row(touched, bases.next().flatten())?,
            };
            self.rows.push_back(row);
        }
        // Only the joined serials are final. The values iterator may have
        // peeked ahead, and fresh membership used those same sealed rows.
        if let (OperationInput::Streamed(input), Some(&last)) = (self.reducer.input, serials.last())
        {
            input.retire_inodes_through(last)?;
        }
        Ok(())
    }
}
/// A new inode's row: the bindings it gained and the value it was supplied.
fn new_row(touched: Touched) -> ContentResult<Row> {
    if touched.tally.lost != 0 {
        return Err(ContentError::InvalidRecord("new inode loses a binding"));
    }
    Ok(Row::Count {
        serial: touched.serial,
        value: touched.value.map(|value| InodeValue {
            content_root: touched.root.unwrap_or(value.content_root),
            ..value
        }),
        count: touched.tally.gained,
    })
}
/// An existing inode's row: its supplied value, else its base's, with the root
/// its directory was rebuilt to and the count its base gives.
fn existing_row(touched: Touched, base: Option<InodeValue>) -> ContentResult<Row> {
    let base = base.ok_or(ContentError::InvalidRecord("effect inode record"))?;
    let value = touched.value.unwrap_or(base);
    Ok(Row::Effect {
        serial: touched.serial,
        value: Some(InodeValue {
            namespace_ref_count: base.namespace_ref_count,
            content_root: touched.root.unwrap_or(value.content_root),
            ..value
        }),
        delta: touched.tally.delta()?,
    })
}
/// The serial a source holds next, or the refusal it met.
fn head<T>(source: &mut Source<'_, T>) -> ContentResult<Option<u64>> {
    if let Some(Err(refusal)) = source.next_if(|row| row.is_err()) {
        return Err(refusal);
    }
    Ok(source
        .peek()
        .and_then(|row| row.as_ref().ok())
        .map(|(serial, _)| *serial))
}
/// What a source holds for exactly this serial.
fn take<T>(source: &mut Source<'_, T>, serial: u64) -> Option<T> {
    source
        .next_if(|row| matches!(row, Ok((next, _)) if *next == serial))
        .and_then(|row| row.ok())
        .map(|(_, held)| held)
}
/// The written rows, one page decoded at a time.
fn effects<'s>(reducer: &'s IndexedReducer<'s, '_>) -> Source<'s, Tally> {
    let mut cursor = RowCursor::new(reducer);
    let mut page = Vec::new().into_iter();
    let rows = std::iter::from_fn(move || {
        if page.len() == 0 {
            match cursor.window(reducer, PASS_ROWS) {
                Ok(rows) => page = rows.into_iter(),
                Err(refusal) => return Some(Err(refusal)),
            }
        }
        page.next().map(Ok)
    });
    (Box::new(rows) as Box<dyn Iterator<Item = _>>).peekable()
}
/// The supplied values, all of them and in order, without those of a directory
/// this operation drops: such a directory is not part of the result.
fn values<'s>(reducer: &'s IndexedReducer<'s, '_>) -> ContentResult<Source<'s, InodeValue>> {
    let mut rows = reducer.input.inodes()?;
    let (mut seen, mut previous) = (0_usize, 0_u64);
    let mut next = move || -> ContentResult<Option<(u64, InodeValue)>> {
        while let Some(update) = rows.next_row()? {
            if previous >= update.serial {
                return Err(ContentError::NonCanonicalOrdering);
            }
            previous = update.serial;
            seen += 1;
            if !reducer.dropped.contains(update.serial)? {
                return Ok(Some((update.serial, update.value)));
            }
        }
        match seen == reducer.input.inode_rows() {
            true => Ok(None),
            false => Err(ContentError::InvalidRecord("inode row count")),
        }
    };
    let rows = std::iter::from_fn(move || next().transpose());
    Ok((Box::new(rows) as Box<dyn Iterator<Item = _>>).peekable())
}

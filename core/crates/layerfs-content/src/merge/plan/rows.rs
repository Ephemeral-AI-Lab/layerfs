//! The merge plan's rows as the streamed source of the backed update route.
//!
//! The rows are the decided changes, kept in the merge's records (#355):
//! each changed directory's names in chunks of at most [`CHUNK_BYTES`] under
//! its serial, a header with their count, and values and fresh markers under
//! their serials, which order the records as the update reads them. A pass
//! holds one key/value page or one encoded chunk. Point lookups keep one header, one
//! chunk and one window of fresh serials, which also answers which serials
//! between them are not fresh; the update asks in near serial and name
//! order, so most answers need no read.

use std::cell::RefCell;

use super::codec::Cursor;
use super::spill::{pair, Spill, CHANGES, CHUNK_BYTES, FIRST, FRESH, HEADER, VALUE};
use crate::error::{ContentError, ContentResult};
use crate::filesystem::construction::input::{
    DirectoryChangeLookup, DirectoryChangeSource, DirectoryHeader, DirectoryHeaderSource,
    InodeRowSource, PreparedDirectoryStreams, SerialRowSource, StreamedRowSource,
};
use crate::filesystem::construction::serial_state;
use crate::filesystem::{FilesystemResources, FilesystemRootId, InodeScope, InodeUpdate, PathName};
use crate::object::inode_leaf::{decode_inode_value, InodeValue};

// Keep scalar plan keys in the same compact serial layout as construction.
// Chunk pairs and names retain their composite ordering.
pub(super) fn point(serial: u64) -> [u8; 32] {
    serial_state::key(0, serial).key
}

fn malformed() -> ContentError {
    ContentError::InvalidRecord("merge plan record")
}

/// Rows the plan declares.
#[derive(Clone, Copy, Default)]
pub(crate) struct PlanCounts {
    pub(super) headers: usize,
    pub(super) values: usize,
    pub(super) fresh: usize,
}

/// Writes one directory's changed names, in name order, as chunks.
pub(crate) struct ChangeWriter {
    parent: u64,
    count: u64,
    chunks: u64,
    chunk: Vec<u8>,
}

impl ChangeWriter {
    pub(crate) fn new(parent: u64) -> Self {
        Self {
            parent,
            count: 0,
            chunks: 0,
            chunk: Vec::new(),
        }
    }

    pub(crate) fn push(
        &mut self,
        spill: &Spill<'_>,
        name: &PathName,
        binding: Option<u64>,
    ) -> ContentResult<()> {
        let name = name.as_bytes();
        if self.chunk.len() + name.len() + 11 > CHUNK_BYTES {
            self.flush(spill)?;
        }
        let length = u16::try_from(name.len()).map_err(|_| malformed())?;
        self.chunk.extend_from_slice(&length.to_be_bytes());
        self.chunk.extend_from_slice(name);
        match binding {
            None => self.chunk.push(0),
            Some(serial) => {
                self.chunk.push(1);
                self.chunk.extend_from_slice(&serial.to_be_bytes());
            }
        }
        self.count += 1;
        Ok(())
    }

    /// True when no name was pushed.
    pub(crate) fn is_empty(&self) -> bool {
        self.count == 0
    }

    fn flush(&mut self, spill: &Spill<'_>) -> ContentResult<()> {
        if self.chunk.is_empty() {
            return Ok(());
        }
        let key = pair(self.parent, self.chunks);
        let first = change_name(&mut Cursor(&self.chunk))?;
        spill.insert(FIRST, key, first.to_vec())?;
        spill.insert(CHANGES, key, std::mem::take(&mut self.chunk))?;
        self.chunks += 1;
        Ok(())
    }

    /// Writes the last chunk and the header; a parent written twice is refused.
    pub(crate) fn finish(
        mut self,
        spill: &Spill<'_>,
        counts: &mut PlanCounts,
    ) -> ContentResult<()> {
        self.flush(spill)?;
        let header = [self.count.to_be_bytes(), self.chunks.to_be_bytes()].concat();
        if spill.get(HEADER, point(self.parent))?.is_some() {
            return Err(ContentError::InvalidRecord("merge directory written twice"));
        }
        spill.insert(HEADER, point(self.parent), header)?;
        counts.headers += 1;
        Ok(())
    }
}

type Change = (PathName, Option<u64>);
/// A parent's change count and chunk count.
type Header = (u64, u64);

fn change_name<'a>(cursor: &mut Cursor<'a>) -> ContentResult<&'a [u8]> {
    let length = u16::from_be_bytes(cursor.take(2)?.try_into().map_err(|_| malformed())?);
    cursor.take(length as usize)
}

fn change(cursor: &mut Cursor<'_>) -> ContentResult<Change> {
    let name = std::str::from_utf8(change_name(cursor)?).map_err(|_| malformed())?;
    let binding = match cursor.byte()? {
        0 => None,
        1 => Some(cursor.number()?),
        _ => return Err(malformed()),
    };
    Ok((PathName::new(name)?, binding))
}

fn decode_header(bytes: &[u8]) -> ContentResult<Header> {
    let mut cursor = Cursor(bytes);
    let header = (cursor.number()?, cursor.number()?);
    cursor.end()?;
    Ok(header)
}

/// The plan rows of one merge, read from its records.
pub(super) struct PlanRows<'s, 'r> {
    spill: &'s Spill<'r>,
    base: FilesystemRootId,
    scope: InodeScope,
    root_serial: u64,
    counts: PlanCounts,
    /// The chunk last read by a point lookup: parent, chunk and its names.
    memo: RefCell<Option<(u64, u64, Vec<Change>)>>,
    /// The last header asked for, absence included.
    header: RefCell<Option<(u64, Option<Header>)>>,
    /// Fresh serials from `start` up to the last held; all of them when the
    /// window reached the end.
    fresh: RefCell<FreshWindow>,
}

/// A window of consecutive fresh serials.
#[derive(Default)]
struct FreshWindow {
    start: u64,
    serials: Vec<u64>,
    complete: bool,
}

impl FreshWindow {
    /// Whether the window decides `serial`.
    fn covers(&self, serial: u64) -> bool {
        serial >= self.start
            && (self.complete || self.serials.last().is_some_and(|last| serial <= *last))
    }
}

impl<'s, 'r> PlanRows<'s, 'r> {
    pub(super) fn new(
        spill: &'s Spill<'r>,
        base: FilesystemRootId,
        scope: InodeScope,
        root_serial: u64,
        counts: PlanCounts,
    ) -> Self {
        Self {
            spill,
            base,
            scope,
            root_serial,
            counts,
            memo: RefCell::new(None),
            header: RefCell::new(None),
            fresh: RefCell::new(FreshWindow::default()),
        }
    }

    /// Change count and chunk count of a parent with a header.
    fn header(&self, parent: u64) -> ContentResult<Option<Header>> {
        if let Some((held, header)) = *self.header.borrow() {
            if held == parent {
                return Ok(header);
            }
        }
        let header = self
            .spill
            .get(HEADER, point(parent))?
            .as_deref()
            .map(decode_header)
            .transpose()?;
        *self.header.borrow_mut() = Some((parent, header));
        Ok(header)
    }

    /// The chunk of `parent`'s names that would hold `name`.
    fn chunk_for(&self, parent: u64, chunks: u64, name: &PathName) -> ContentResult<u64> {
        // The held chunk, or the one after it, when the name falls there:
        // names asked in order step through the chunks one read each.
        if let Some((held, chunk, changes)) = &*self.memo.borrow() {
            if *held == parent && changes.first().is_some_and(|(low, _)| low <= name) {
                if changes.last().is_some_and(|(high, _)| name <= high) || chunk + 1 == chunks {
                    return Ok(*chunk);
                }
                if !self.starts_at_or_before(parent, chunk + 1, name)? {
                    return Ok(*chunk);
                }
            }
        }
        // The last chunk whose first name is not after `name`.
        let (mut low, mut high) = (0u64, chunks);
        while high - low > 1 {
            let middle = low + (high - low) / 2;
            if self.starts_at_or_before(parent, middle, name)? {
                low = middle;
            } else {
                high = middle;
            }
        }
        Ok(low)
    }

    fn chunk(&self, parent: u64, chunk: u64) -> ContentResult<Vec<u8>> {
        self.spill
            .get(CHANGES, pair(parent, chunk))?
            .ok_or_else(malformed)
    }

    fn starts_at_or_before(&self, parent: u64, chunk: u64, name: &PathName) -> ContentResult<bool> {
        let first = self
            .spill
            .get(FIRST, pair(parent, chunk))?
            .ok_or_else(malformed)?;
        Ok(first.as_slice() <= name.as_bytes())
    }
}

/// One sealed pass. A short page is final only when the provider says so.
struct Page<'p, 's, 'r> {
    rows: &'p PlanRows<'s, 'r>,
    window: std::vec::IntoIter<([u8; 32], Vec<u8>)>,
    after: Option<[u8; 32]>,
    ended: bool,
}

impl<'p, 's, 'r> Page<'p, 's, 'r> {
    fn new(rows: &'p PlanRows<'s, 'r>) -> Self {
        Self {
            rows,
            window: Vec::new().into_iter(),
            after: None,
            ended: false,
        }
    }

    fn next_record(&mut self, kind: u32) -> ContentResult<Option<(u64, Vec<u8>)>> {
        if self.window.len() == 0 && !self.ended {
            let (page, last) = self.rows.spill.page(kind, self.after)?;
            if page.len() > 64 || (page.is_empty() && !last) {
                return Err(malformed());
            }
            self.ended = last;
            self.window = page.into_iter();
        }
        let Some((key, value)) = self.window.next() else {
            return Ok(None);
        };
        let serial = serial_state::serial(key)?;
        if self.after.is_some_and(|old| old >= key) {
            return Err(malformed());
        }
        self.after = Some(key);
        Ok(Some((serial, value)))
    }
}

impl DirectoryHeaderSource for Page<'_, '_, '_> {
    fn next_row(&mut self) -> ContentResult<Option<DirectoryHeader>> {
        let Some((parent, bytes)) = self.next_record(HEADER)? else {
            return Ok(None);
        };
        let header = decode_header(&bytes)?;
        *self.rows.header.borrow_mut() = Some((parent, Some(header)));
        Ok(Some(DirectoryHeader {
            parent,
            change_rows: header.0,
        }))
    }
}

struct Changes<'p, 's, 'r> {
    rows: &'p PlanRows<'s, 'r>,
    parent: u64,
    chunks: u64,
    read: u64,
    chunk: Vec<u8>,
    at: usize,
}

impl DirectoryChangeSource for Changes<'_, '_, '_> {
    fn next_row(&mut self) -> ContentResult<Option<Change>> {
        if self.at == self.chunk.len() {
            if self.read == self.chunks {
                return Ok(None);
            }
            self.chunk = self.rows.chunk(self.parent, self.read)?;
            self.read += 1;
            self.at = 0;
        }
        let mut cursor = Cursor(&self.chunk[self.at..]);
        let row = change(&mut cursor)?;
        self.at = self.chunk.len() - cursor.0.len();
        Ok(Some(row))
    }
}

impl InodeRowSource for Page<'_, '_, '_> {
    fn next_row(&mut self) -> ContentResult<Option<InodeUpdate>> {
        let Some((serial, bytes)) = self.next_record(VALUE)? else {
            return Ok(None);
        };
        let value = decode_inode_value(&bytes)?;
        Ok(Some(InodeUpdate { serial, value }))
    }
}

impl SerialRowSource for Page<'_, '_, '_> {
    fn next_row(&mut self) -> ContentResult<Option<u64>> {
        match self.next_record(FRESH)? {
            Some((serial, value)) if value.is_empty() => Ok(Some(serial)),
            Some(_) => Err(malformed()),
            None => Ok(None),
        }
    }
}

impl StreamedRowSource for PlanRows<'_, '_> {
    fn directory_rows(&self) -> usize {
        self.counts.headers
    }
    fn inode_rows(&self) -> usize {
        self.counts.values
    }
    fn new_rows(&self) -> usize {
        self.counts.fresh
    }
    fn directory_headers(&self) -> ContentResult<Box<dyn DirectoryHeaderSource + '_>> {
        Ok(Box::new(Page::new(self)))
    }
    fn directory_header(&self, parent: u64) -> ContentResult<Option<DirectoryHeader>> {
        Ok(self.header(parent)?.map(|(count, _)| DirectoryHeader {
            parent,
            change_rows: count,
        }))
    }
    fn directory_changes(&self, parent: u64) -> ContentResult<Box<dyn DirectoryChangeSource + '_>> {
        let chunks = self.header(parent)?.map_or(0, |(_, chunks)| chunks);
        Ok(Box::new(Changes {
            rows: self,
            parent,
            chunks,
            read: 0,
            chunk: Vec::new(),
            at: 0,
        }))
    }
    fn directory_change(
        &self,
        parent: u64,
        name: &PathName,
    ) -> ContentResult<DirectoryChangeLookup> {
        let Some((_, chunks)) = self.header(parent)? else {
            return Ok(DirectoryChangeLookup::Unchanged);
        };
        if chunks == 0 {
            return Ok(DirectoryChangeLookup::Unchanged);
        }
        let low = self.chunk_for(parent, chunks, name)?;
        let mut memo = self.memo.borrow_mut();
        if !matches!(&*memo, Some((p, c, _)) if *p == parent && *c == low) {
            let bytes = self.chunk(parent, low)?;
            let mut cursor = Cursor(&bytes);
            let mut changes = Vec::new();
            while !cursor.0.is_empty() {
                changes.push(change(&mut cursor)?);
            }
            *memo = Some((parent, low, changes));
        }
        let changes = &memo.as_ref().expect("memo").2;
        Ok(match changes.binary_search_by(|(key, _)| key.cmp(name)) {
            Err(_) => DirectoryChangeLookup::Unchanged,
            Ok(index) => changes[index]
                .1
                .map_or(DirectoryChangeLookup::Removed, DirectoryChangeLookup::Bound),
        })
    }
    fn inodes(&self) -> ContentResult<Box<dyn InodeRowSource + '_>> {
        Ok(Box::new(Page::new(self)))
    }
    fn new_inodes(&self) -> ContentResult<Box<dyn SerialRowSource + '_>> {
        Ok(Box::new(Page::new(self)))
    }
    fn value_for(&self, serial: u64) -> ContentResult<Option<InodeValue>> {
        self.spill
            .get(VALUE, point(serial))?
            .as_deref()
            .map(decode_inode_value)
            .transpose()
    }
    // Merge always updates a base, so construction asks only for membership.
    // Preserve the exact position contract without storing ranks for every key.
    fn new_position(&self, serial: u64) -> ContentResult<Option<usize>> {
        let mut keys = Page::new(self);
        let mut position = 0;
        while let Some(key) = SerialRowSource::next_row(&mut keys)? {
            if key >= serial {
                return Ok((key == serial).then_some(position));
            }
            position += 1;
        }
        Ok(None)
    }

    fn is_new(&self, serial: u64) -> ContentResult<bool> {
        let mut window = self.fresh.borrow_mut();
        if !window.covers(serial) {
            let keys = self
                .spill
                .keys_after(FRESH, serial.checked_sub(1).map(point))?;
            *window = FreshWindow {
                start: serial,
                complete: keys.is_empty(),
                serials: keys
                    .into_iter()
                    .map(serial_state::serial)
                    .collect::<ContentResult<_>>()?,
            };
        }
        Ok(window.serials.binary_search(&serial).is_ok())
    }
}

impl PreparedDirectoryStreams for PlanRows<'_, '_> {
    fn base(&self) -> Option<FilesystemRootId> {
        Some(self.base)
    }
    fn scope(&self) -> InodeScope {
        self.scope
    }
    fn root_serial(&self) -> u64 {
        self.root_serial
    }
    fn resources(&self) -> FilesystemResources {
        FilesystemResources::default()
    }
}

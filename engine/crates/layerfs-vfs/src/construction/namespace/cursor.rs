//! The sealed streamed row source: record windows, captured names and points.
use super::records::{
    add, decode_value, key, read_number, serial, verify, Sealed, Shared, Totals, HEADER, VALUE,
};
use crate::construction::outcome::{nanos, CapturedNamespaceWork};
use crate::{OverlayCapturedNamespace, OverlayOperationRecords};
use layerfs_content::{
    filesystem::{
        DirectoryChangeLookup, DirectoryChangeSource, DirectoryHeader, DirectoryHeaderSource,
        InodeRowSource, InodeUpdate, PathName, SerialRowSource, StreamedRowSource,
    },
    object::inode_leaf::InodeValue,
    ContentError, ContentResult,
};
use layerfs_overlay::{CapturedReader, DirectoryEntry, PAGE_ROWS, RECORD_ROWS};
use std::{
    cell::{Cell, RefCell},
    collections::VecDeque,
    rc::Rc,
    time::Instant,
};

/// Windows of sealed answers each Cursor holds per record kind. A window is
/// at most RECORD_ROWS rows of one key-ordered range and answers every serial
/// in that range, absence included, so a sweep in serial order reads each
/// sealed record once and a point near a recent one reads nothing. Held only
/// by this Cursor, whatever the size of the change.
const WINDOWS: usize = 16;
/// Names one job reads when it goes on over several directories: about as
/// many as one directory has. The job holds the Workspace's lock, and the
/// calls of the programs in it wait meanwhile.
const NAMES_ACROSS: usize = 128;
/// One key-ordered range of sealed answers: every serial in `from..=to`
/// that has a record is in `rows`; any other serial in the range has none.
#[derive(Clone)]
pub(super) struct Window<T> {
    from: u64,
    to: u64,
    rows: Vec<(u64, T)>,
}
impl<T: Copy> Window<T> {
    /// The window of `kind` after `after` (None: from the first serial), as
    /// one job: the rows must be ordered past `after` and decodable, and a
    /// window that does not end the kind must hold a row.
    pub(super) fn load<
        P: OverlayOperationRecords + ?Sized,
        B: layerfs_content::IndexedEditBacking + ?Sized,
    >(
        shared: &Shared<'_, P, B>,
        kind: u32,
        after: Option<u64>,
        decode: fn(&[u8]) -> ContentResult<T>,
    ) -> ContentResult<Self> {
        let fail = |original| shared.borrow_mut().content(original);
        let (entries, ended) = shared
            .borrow_mut()
            .entries_after(kind, after.map(|serial| key(kind, serial).key))?;
        if entries.len() > RECORD_ROWS || (entries.is_empty() && !ended) {
            return Err(fail(ContentError::InvalidRecord(
                "captured namespace record window",
            )));
        }
        let from = match after {
            Some(after) => after.checked_add(1).ok_or(ContentError::LengthOverflow)?,
            None => 0,
        };
        let mut rows = Vec::with_capacity(entries.len());
        let mut previous = after;
        for (raw, value) in entries {
            let serial = serial(&raw).map_err(fail)?;
            if previous.is_some_and(|previous| previous >= serial) {
                return Err(fail(ContentError::InvalidRecord(
                    "captured namespace window order",
                )));
            }
            rows.push((serial, decode(&value).map_err(fail)?));
            previous = Some(serial);
        }
        let to = match (ended, previous) {
            (true, _) | (false, None) => u64::MAX,
            (false, Some(last)) => last,
        };
        Ok(Window { from, to, rows })
    }
    pub(super) fn answer(&self, serial: u64) -> Option<Option<T>> {
        (self.from..=self.to).contains(&serial).then(|| {
            self.rows
                .binary_search_by_key(&serial, |(known, _)| *known)
                .ok()
                .map(|index| self.rows[index].1)
        })
    }
}
/// A fixed ring of windows. A sealed record never changes, so a retained
/// answer cannot go stale; a refused or undecodable window is never retained.
struct Windows<T>(RefCell<(Vec<Window<T>>, usize)>);
impl<T: Copy> Windows<T> {
    fn new() -> Self {
        Self(RefCell::new((Vec::with_capacity(WINDOWS), 0)))
    }
    fn answer(&self, serial: u64) -> Option<Option<T>> {
        self.0
            .borrow()
            .0
            .iter()
            .find_map(|window| window.answer(serial))
    }
    /// What a held window has from `from` on, for a pass that got there.
    fn starting(&self, from: u64) -> Option<Window<T>> {
        let windows = &self.0.borrow().0;
        let held = windows
            .iter()
            .find(|window| (window.from..=window.to).contains(&from))?;
        let before = held.rows.partition_point(|(serial, _)| *serial < from);
        Some(Window {
            from,
            to: held.to,
            rows: held.rows[before..].to_vec(),
        })
    }
    fn keep(&self, window: Window<T>) {
        let (windows, next) = &mut *self.0.borrow_mut();
        if windows.len() < WINDOWS {
            windows.push(window);
        } else {
            windows[*next] = window;
            *next = (*next + 1) % WINDOWS;
        }
    }
}
/// A place in the sealed names: a directory and a name in it, or "" before
/// its first one.
type Place = (u64, Vec<u8>);
fn place(row: &DirectoryEntry) -> (u64, &[u8]) {
    (row.parent, &row.name)
}
/// One page of the captured names, by directory and name: every one after
/// `after` up to the last row, or to the end of the directory `ended`.
struct Names {
    after: Place,
    rows: Vec<DirectoryEntry>,
    ended: Option<u64>,
}
impl Names {
    /// Whether the rows are what an answer needs: in order after `after`, and
    /// in no directory past `last`.
    fn ordered(&self, last: u64) -> bool {
        let first = (self.after.0, self.after.1.as_slice());
        self.rows.first().is_none_or(|row| first < place(row))
            && (self.rows.windows(2)).all(|two| place(&two[0]) < place(&two[1]))
            && self.rows.last().is_none_or(|row| row.parent <= last)
    }
    /// Whether the page holds every name between `after` and `at`, `at` too.
    fn covers(&self, at: (u64, &[u8])) -> bool {
        (self.after.0, self.after.1.as_slice()) < at
            && match (self.ended, self.rows.last()) {
                (Some(end), _) => at.0 <= end,
                (None, last) => last.is_some_and(|last| at <= place(last)),
            }
    }
    /// The first row after `at`, if the page has it or shows that the
    /// directory of `at` has no more.
    fn after(&self, at: (u64, &[u8])) -> Option<usize> {
        let held = at == (self.after.0, self.after.1.as_slice()) || self.covers(at);
        let next = self.rows.partition_point(|row| place(row) <= at);
        (held && (next < self.rows.len() || self.ended.is_some())).then_some(next)
    }
    /// What the page says of a name, absence included.
    fn answer(&self, parent: u64, name: &[u8]) -> Option<DirectoryChangeLookup> {
        self.covers((parent, name)).then(|| {
            let found = self
                .rows
                .binary_search_by(|row| place(row).cmp(&(parent, name)));
            found.map_or(DirectoryChangeLookup::Unchanged, |at| {
                lookup(self.rows[at].serial)
            })
        })
    }
}
fn lookup(serial: Option<u64>) -> DirectoryChangeLookup {
    serial.map_or(DirectoryChangeLookup::Removed, DirectoryChangeLookup::Bound)
}
pub(super) fn header_rows(raw: &[u8]) -> ContentResult<u64> {
    read_number(raw, "captured namespace header")
}
/// Every pass and point answers the same sealed rows: headers and values with
/// their fresh ranks from this attempt's records, names from the retained reader.
/// One window of at most RECORD_ROWS rows is read per job, and at most WINDOWS
/// of them per kind are held, whatever the size of the change. Of the names
/// the last pages are held, PAGE_ROWS names in all: the page that a pass reads
/// answers the points of its rows, and every pass goes over the same parents in
/// the same order, so a change within that is read once. A pass that comes to
/// the next directory reads on over the ones after it, NAMES_ACROSS at a time.
pub(crate) struct Cursor<
    's,
    'a,
    P: OverlayCapturedNamespace + OverlayOperationRecords + ?Sized,
    B: layerfs_content::IndexedEditBacking + ?Sized = dyn layerfs_content::IndexedEditBacking,
> {
    provider: &'a P,
    shared: &'s Shared<'a, P, B>,
    reader: CapturedReader,
    context: &'s [u8],
    headers: usize,
    values: usize,
    fresh: usize,
    first_fresh: u64,
    /// Recent header and value ranges, absence included.
    header: Windows<u64>,
    value: Windows<Sealed>,
    names: RefCell<VecDeque<Rc<Names>>>,
    /// The directory whose names were asked for last.
    turn: Cell<Option<u64>>,
}
impl<
        's,
        'a,
        P: OverlayCapturedNamespace + OverlayOperationRecords + ?Sized,
        B: layerfs_content::IndexedEditBacking + ?Sized,
    > Cursor<'s, 'a, P, B>
{
    pub fn new(
        provider: &'a P,
        shared: &'s Shared<'a, P, B>,
        reader: CapturedReader,
        context: &'s [u8],
        totals: Totals,
    ) -> ContentResult<Self> {
        verify(shared, context)?;
        let rows = |total: u64| usize::try_from(total).map_err(|_| ContentError::LengthOverflow);
        Ok(Self {
            provider,
            shared,
            reader,
            context,
            headers: rows(totals.headers)?,
            values: rows(totals.values)?,
            fresh: rows(totals.fresh)?,
            first_fresh: totals.first_fresh,
            header: Windows::new(),
            value: Windows::new(),
            names: RefCell::default(),
            turn: Cell::new(None),
        })
    }
    fn count(&self, counter: impl FnOnce(&mut CapturedNamespaceWork) -> &mut u64) {
        add(counter(&mut self.shared.borrow_mut().work), 1);
    }
    /// Charges one captured name read's time to the update.
    fn charge(&self, started: Instant) {
        add(
            &mut self.shared.borrow_mut().work.update_capture_ns,
            nanos(started),
        );
    }
    fn fail(&self, original: ContentError) -> ContentError {
        self.shared.borrow_mut().content(original)
    }
    /// One sealed answer: from a held window, else from the window that
    /// starts at `serial`, which is then held.
    fn point<T: Copy>(
        &self,
        windows: &Windows<T>,
        kind: u32,
        serial: u64,
        decode: fn(&[u8]) -> ContentResult<T>,
    ) -> ContentResult<Option<T>> {
        if let Some(answer) = windows.answer(serial) {
            self.shared.borrow().ready()?;
            return Ok(answer);
        }
        let window = Window::load(self.shared, kind, serial.checked_sub(1), decode)?;
        let answer = window.answer(serial).ok_or(ContentError::InvalidRecord(
            "captured namespace window range",
        ))?;
        windows.keep(window);
        Ok(answer)
    }
    fn header(&self, parent: u64) -> ContentResult<Option<u64>> {
        self.point(&self.header, HEADER, parent, header_rows)
    }
    /// Whether `parent` is the next directory with changed names after the one
    /// that was asked for before it, or the first of all, by the held headers.
    fn in_turn(&self, parent: u64) -> bool {
        let before = self.turn.replace(Some(parent));
        let next = |mut from: u64| {
            while let Some(window) = self.header.starting(from) {
                if let Some((next, _)) = window.rows.iter().find(|(_, names)| *names != 0) {
                    return *next == parent;
                }
                match window.to.checked_add(1) {
                    Some(after) => from = after,
                    None => break,
                }
            }
            false
        };
        next(before.map_or(0, |before| before.saturating_add(1))) || next(0)
    }
    fn sealed(&self, serial: u64) -> ContentResult<Option<Sealed>> {
        self.point(&self.value, VALUE, serial, decode_value)
    }
    /// The rank of a fresh inode. Those below the first fresh one are not.
    fn rank(&self, serial: u64) -> ContentResult<Option<usize>> {
        if self.fresh == 0 || serial < self.first_fresh {
            self.shared.borrow().ready()?;
            return Ok(None);
        }
        let rank = self.sealed(serial)?.and_then(|(rank, _)| rank);
        rank.map(|rank| usize::try_from(rank).map_err(|_| ContentError::LengthOverflow))
            .transpose()
    }
    /// The names after `after`: a page that is held or one of the retained
    /// reader, of that directory alone or, `on`, of those after it too; and
    /// where they begin in it.
    fn names(&self, after: Place, on: bool) -> ContentResult<(Rc<Names>, usize)> {
        self.shared.borrow().ready()?;
        let at = (after.0, after.1.as_slice());
        let known = |page: &Rc<Names>| Some((page.clone(), page.after(at)?));
        if let Some(page) = self.names.borrow().iter().find_map(known) {
            return Ok(page);
        }
        self.count(|work| &mut work.change_pages);
        let limit = if on { NAMES_ACROSS } else { PAGE_ROWS };
        let started = Instant::now();
        let page = if on {
            self.provider
                .captured_directory_entry_page(self.reader, Some(after.clone()), limit)
        } else {
            let name = (!after.1.is_empty()).then(|| after.1.clone());
            self.provider
                .captured_directory_entries(self.reader, after.0, name)
        };
        self.charge(started);
        let rows = page.map_err(|original| self.shared.borrow_mut().original(original))?;
        if rows.len() > limit {
            return Err(self.fail(ContentError::InvalidRecord("captured namespace page shape")));
        }
        let mut owner = self.shared.borrow_mut();
        owner.work.largest_page = owner.work.largest_page.max(rows.len() as u64);
        // A short page ends a sealed sequence: no empty page job follows.
        let last = if on { u64::MAX } else { after.0 };
        let ended = (rows.len() < limit).then_some(last);
        let page = Rc::new(Names { after, rows, ended });
        if !page.ordered(last) {
            drop(owner);
            return Err(self.fail(ContentError::InvalidRecord("captured name cursor order")));
        }
        let mut held = self.names.borrow_mut();
        held.push_back(page.clone());
        let mut names: usize = held.iter().map(|page| page.rows.len().max(1)).sum();
        while names > PAGE_ROWS {
            names -= held
                .pop_front()
                .map_or(names, |page| page.rows.len().max(1));
        }
        Ok((page, 0))
    }
}
/// One ordered pass over one record kind, a window at a time. Each window
/// it reads is also held for the points that follow its rows, and for the
/// passes after it: a change within the held windows is read once.
struct Pass<T> {
    kind: u32,
    decode: fn(&[u8]) -> ContentResult<T>,
    rows: std::vec::IntoIter<(u64, T)>,
    after: Option<u64>,
    ended: bool,
}
impl<T: Copy> Pass<T> {
    fn new(kind: u32, decode: fn(&[u8]) -> ContentResult<T>) -> Self {
        Self {
            kind,
            decode,
            rows: Vec::new().into_iter(),
            after: None,
            ended: false,
        }
    }
    fn next<
        P: OverlayCapturedNamespace + OverlayOperationRecords + ?Sized,
        B: layerfs_content::IndexedEditBacking + ?Sized,
    >(
        &mut self,
        cursor: &Cursor<'_, '_, P, B>,
        windows: &Windows<T>,
    ) -> ContentResult<Option<(u64, T)>> {
        loop {
            if let Some(row) = self.rows.next() {
                return Ok(Some(row));
            }
            if self.ended {
                return Ok(None);
            }
            let from = self.after.map_or(0, |after| after.saturating_add(1));
            let window = if let Some(window) = windows.starting(from) {
                cursor.shared.borrow().ready()?;
                window
            } else {
                let window = Window::load(cursor.shared, self.kind, self.after, self.decode)?;
                windows.keep(window.clone());
                window
            };
            // A window that ends the kind is the last: no empty window job
            // follows it.
            self.ended = window.to == u64::MAX;
            self.after = window.rows.last().map(|(serial, _)| *serial).or(self.after);
            self.rows = window.rows.into_iter();
        }
    }
}
struct Headers<
    'c,
    's,
    'a,
    P: OverlayCapturedNamespace + OverlayOperationRecords + ?Sized,
    B: layerfs_content::IndexedEditBacking + ?Sized = dyn layerfs_content::IndexedEditBacking,
> {
    cursor: &'c Cursor<'s, 'a, P, B>,
    pass: Pass<u64>,
}
impl<
        P: OverlayCapturedNamespace + OverlayOperationRecords + ?Sized,
        B: layerfs_content::IndexedEditBacking + ?Sized,
    > DirectoryHeaderSource for Headers<'_, '_, '_, P, B>
{
    fn next_row(&mut self) -> ContentResult<Option<DirectoryHeader>> {
        // The pass's window is held, so the points that follow this row
        // answer from the same sealed rows.
        let Some((parent, change_rows)) = self.pass.next(self.cursor, &self.cursor.header)? else {
            return Ok(None);
        };
        self.cursor.count(|work| &mut work.header_rows);
        Ok(Some(DirectoryHeader {
            parent,
            change_rows,
        }))
    }
}
struct Changes<
    'c,
    's,
    'a,
    P: OverlayCapturedNamespace + OverlayOperationRecords + ?Sized,
    B: layerfs_content::IndexedEditBacking + ?Sized = dyn layerfs_content::IndexedEditBacking,
> {
    cursor: &'c Cursor<'s, 'a, P, B>,
    /// Where the page after this one begins: the last name of it, "" before
    /// the first one.
    after: Place,
    /// Whether the pages go on over the directories after this one.
    on: bool,
    page: Option<Rc<Names>>,
    next: usize,
}
impl<
        P: OverlayCapturedNamespace + OverlayOperationRecords + ?Sized,
        B: layerfs_content::IndexedEditBacking + ?Sized,
    > DirectoryChangeSource for Changes<'_, '_, '_, P, B>
{
    fn next_row(&mut self) -> ContentResult<Option<(PathName, Option<u64>)>> {
        let spent = |page: &Rc<Names>| self.next == page.rows.len() && page.ended.is_none();
        if self.page.as_ref().is_none_or(spent) {
            // The page that was read goes before the next one comes.
            if let Some(row) = self.page.take().and_then(|page| page.rows.last().cloned()) {
                self.after.1 = row.name;
            }
            let (page, next) = self.cursor.names(self.after.clone(), self.on)?;
            self.page = Some(page);
            self.next = next;
        }
        let row = self.page.as_ref().and_then(|page| page.rows.get(self.next));
        let Some(row) = row.filter(|row| row.parent == self.after.0) else {
            return Ok(None);
        };
        let name = PathName::from_bytes(&row.name).map_err(|error| self.cursor.fail(error))?;
        let serial = row.serial;
        self.next += 1;
        self.cursor.count(|work| &mut work.change_rows);
        Ok(Some((name, serial)))
    }
}
struct Values<
    'c,
    's,
    'a,
    P: OverlayCapturedNamespace + OverlayOperationRecords + ?Sized,
    B: layerfs_content::IndexedEditBacking + ?Sized = dyn layerfs_content::IndexedEditBacking,
> {
    cursor: &'c Cursor<'s, 'a, P, B>,
    pass: Pass<Sealed>,
}
impl<
        P: OverlayCapturedNamespace + OverlayOperationRecords + ?Sized,
        B: layerfs_content::IndexedEditBacking + ?Sized,
    > InodeRowSource for Values<'_, '_, '_, P, B>
{
    fn next_row(&mut self) -> ContentResult<Option<InodeUpdate>> {
        let Some((serial, (_, value))) = self.pass.next(self.cursor, &self.cursor.value)? else {
            return Ok(None);
        };
        self.cursor.count(|work| &mut work.value_rows);
        Ok(Some(InodeUpdate { serial, value }))
    }
}
/// The fresh rows among the values, from the first of them on.
struct Fresh<
    'c,
    's,
    'a,
    P: OverlayCapturedNamespace + OverlayOperationRecords + ?Sized,
    B: layerfs_content::IndexedEditBacking + ?Sized = dyn layerfs_content::IndexedEditBacking,
> {
    cursor: &'c Cursor<'s, 'a, P, B>,
    pass: Pass<Sealed>,
    /// The dense rank the next fresh serial must carry.
    next: u64,
}
impl<
        P: OverlayCapturedNamespace + OverlayOperationRecords + ?Sized,
        B: layerfs_content::IndexedEditBacking + ?Sized,
    > SerialRowSource for Fresh<'_, '_, '_, P, B>
{
    fn next_row(&mut self) -> ContentResult<Option<u64>> {
        let (serial, rank) = loop {
            match self.pass.next(self.cursor, &self.cursor.value)? {
                Some((serial, (Some(rank), _))) => break (serial, rank),
                Some(_) => {}
                None => return Ok(None),
            }
        };
        if rank != self.next {
            return Err(self
                .cursor
                .fail(ContentError::InvalidRecord("captured namespace fresh rank")));
        }
        self.next += 1;
        self.cursor.count(|work| &mut work.fresh_rows);
        Ok(Some(serial))
    }
}
impl<
        P: OverlayCapturedNamespace + OverlayOperationRecords + ?Sized,
        B: layerfs_content::IndexedEditBacking + ?Sized,
    > StreamedRowSource for Cursor<'_, '_, P, B>
{
    fn directory_rows(&self) -> usize {
        self.headers
    }
    fn inode_rows(&self) -> usize {
        self.values
    }
    fn new_rows(&self) -> usize {
        self.fresh
    }
    fn directory_headers(&self) -> ContentResult<Box<dyn DirectoryHeaderSource + '_>> {
        verify(self.shared, self.context)?;
        self.count(|work| &mut work.header_opens);
        Ok(Box::new(Headers {
            cursor: self,
            pass: Pass::new(HEADER, header_rows),
        }))
    }
    fn directory_header(&self, parent: u64) -> ContentResult<Option<DirectoryHeader>> {
        self.count(|work| &mut work.header_points);
        Ok(self.header(parent)?.map(|change_rows| DirectoryHeader {
            parent,
            change_rows,
        }))
    }
    fn directory_changes(&self, parent: u64) -> ContentResult<Box<dyn DirectoryChangeSource + '_>> {
        self.count(|work| &mut work.change_opens);
        // A parent without a sealed header has no declared sequence: names the
        // reader still holds under a dropped parent are never served.
        if self.header(parent)?.is_none() {
            return Err(self.fail(ContentError::InvalidRecord(
                "captured namespace changes without header",
            )));
        }
        Ok(Box::new(Changes {
            cursor: self,
            after: (parent, Vec::new()),
            on: self.in_turn(parent),
            page: None,
            next: 0,
        }))
    }
    fn directory_change(
        &self,
        parent: u64,
        name: &PathName,
    ) -> ContentResult<DirectoryChangeLookup> {
        self.count(|work| &mut work.change_points);
        if self.header(parent)?.is_none() {
            return Ok(DirectoryChangeLookup::Unchanged);
        }
        // The page of the running pass is the last one read, or one held before.
        let answer = |page: &Rc<Names>| page.answer(parent, name.as_bytes());
        if let Some(answer) = self.names.borrow().iter().rev().find_map(answer) {
            self.shared.borrow().ready()?;
            return Ok(answer);
        }
        let started = Instant::now();
        let row = self
            .provider
            .captured_directory_entry(self.reader, parent, name.as_bytes());
        self.charge(started);
        let row = row.map_err(|original| self.shared.borrow_mut().original(original))?;
        match row {
            None => Ok(DirectoryChangeLookup::Unchanged),
            Some(row) if row.parent != parent || row.name != name.as_bytes() => {
                Err(self.fail(ContentError::InvalidRecord("captured name point")))
            }
            Some(row) => Ok(lookup(row.serial)),
        }
    }
    fn inodes(&self) -> ContentResult<Box<dyn InodeRowSource + '_>> {
        verify(self.shared, self.context)?;
        self.count(|work| &mut work.value_opens);
        Ok(Box::new(Values {
            cursor: self,
            pass: Pass::new(VALUE, decode_value),
        }))
    }
    fn new_inodes(&self) -> ContentResult<Box<dyn SerialRowSource + '_>> {
        verify(self.shared, self.context)?;
        self.count(|work| &mut work.fresh_opens);
        let mut pass = Pass::new(VALUE, decode_value);
        // Fresh serials are the latest: the pass over them starts there.
        pass.after = self.first_fresh.checked_sub(1);
        pass.ended = self.fresh == 0;
        Ok(Box::new(Fresh {
            cursor: self,
            pass,
            next: 0,
        }))
    }
    fn value_for(&self, serial: u64) -> ContentResult<Option<InodeValue>> {
        self.count(|work| &mut work.value_points);
        Ok(self.sealed(serial)?.map(|(_, value)| value))
    }
    fn values_for(&self, serials: &[u64]) -> ContentResult<Vec<Option<InodeValue>>> {
        add(
            &mut self.shared.borrow_mut().work.value_points,
            serials.len() as u64,
        );
        if serials.len() > RECORD_ROWS {
            return Err(self.fail(ContentError::InvalidRecord(
                "captured namespace point window",
            )));
        }
        let mut answers = serials
            .iter()
            .map(|serial| self.value.answer(*serial))
            .collect::<Vec<_>>();
        let (at, keys): (Vec<_>, Vec<_>) = serials
            .iter()
            .enumerate()
            .filter(|(at, _)| answers[*at].is_none())
            .map(|(at, serial)| (at, key(VALUE, *serial)))
            .unzip();
        self.shared.borrow().ready()?;
        if !keys.is_empty() {
            let values = self.shared.borrow_mut().get_many(&keys)?;
            for (at, value) in at.into_iter().zip(values) {
                let value = value.as_deref().map(decode_value).transpose();
                answers[at] = Some(value.map_err(|error| self.fail(error))?);
            }
        }
        let value = |answer: Option<Option<Sealed>>| Some(answer??.1);
        Ok(answers.into_iter().map(value).collect())
    }
    fn new_position(&self, serial: u64) -> ContentResult<Option<usize>> {
        self.count(|work| &mut work.fresh_points);
        self.rank(serial)
    }
    fn are_new(&self, serials: &[u64]) -> ContentResult<Vec<bool>> {
        add(
            &mut self.shared.borrow_mut().work.fresh_points,
            serials.len() as u64,
        );
        if serials.len() > RECORD_ROWS {
            return Err(self.fail(ContentError::InvalidRecord(
                "captured namespace point window",
            )));
        }
        serials
            .iter()
            .map(|serial| Ok(self.rank(*serial)?.is_some()))
            .collect()
    }
}

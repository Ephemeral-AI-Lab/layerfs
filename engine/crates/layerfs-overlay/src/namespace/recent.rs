//! The inode rows and name rows this connection last read or wrote.
//!
//! Requests come in runs over the same few rows. The LOOKUP, CREATE, WRITE
//! and SETATTR of one new file are four jobs that each ask for its row, its
//! directory's row or its name's rows, and the row a job read or wrote is
//! still the row for the next one: this is the only connection, and it runs
//! one job at a time. Such a read is answered here without a statement.
//!
//! The file holds every row. These are copies of the last few, in places of
//! a fixed number and size, and losing one costs its statement again. An
//! entry is what that statement answers at the current view, the absence of a
//! row included. The writers of an active row
//! (`put_inode_domain`, `reference_layer`, `bind_name`, `unbind_name`) renew
//! its entry. A failed job, a view of other generations and every other write
//! of a row of the view drop what they may have changed.
use crate::{Inode, NameLayers, Overlay};

/// Places for inode rows and for names, about 26 KiB together, made for the
/// first entry of each. A client of the Workspace goes back to a few files,
/// their directory and two names; this is enough for eight clients that take
/// turns.
const INODES: usize = 128;
const NAMES: usize = 32;
/// An entry lies in one of the four places of its set, which its serial or
/// its name gives: a look-up compares four, however many places there are.
const WAYS: usize = 4;
/// The longest name an entry may have (`check_name`), so every one is kept:
/// a removal or a rename asks for its name twice.
const NAME_BYTES: usize = 255;

/// A local inode row: its value, the generation that holds it and its
/// payload-layer columns.
#[derive(Clone)]
pub(crate) struct LocalRow {
    pub inode: Inode,
    pub gen: i64,
    pub epoch: i64,
    pub height: i64,
    pub referenced: bool,
    pub sequence: i64,
}
/// The generations a row is looked for in: at most the first, above the
/// second.
type View = (i64, i64);

/// The rows of one name. A parent of zero marks a free place.
#[derive(Clone, Copy)]
struct Name {
    parent: i64,
    length: u8,
    bytes: [u8; NAME_BYTES],
    layers: NameLayers,
}
const NO_NAME: Name = Name {
    parent: 0,
    length: 0,
    bytes: [0; NAME_BYTES],
    layers: NameLayers {
        active_inherited: None,
        active: None,
        lower: None,
    },
};
/// The first place of the set of an inode row. New files take consecutive
/// serials: a run of them fills set after set.
fn inode_set(serial: i64) -> usize {
    serial as usize % (INODES / WAYS) * WAYS
}
/// The first place of the set of a name.
fn name_set(parent: i64, name: &[u8]) -> usize {
    let hash = name.iter().fold(parent as u64, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(0x9E37_79B9_7F4A_7C15)
    });
    (hash >> 32) as usize % (NAMES / WAYS) * WAYS
}
/// When each place was last asked for or filled; zero for a free one.
struct Uses<const PLACES: usize> {
    last: u64,
    of: [u64; PLACES],
}
impl<const PLACES: usize> Uses<PLACES> {
    const NONE: Self = Self {
        last: 0,
        of: [0; PLACES],
    };
    fn mark(&mut self, place: usize) {
        self.last += 1;
        self.of[place] = self.last;
    }
    /// The place of a set for its next entry: the one unused for longest.
    fn next(&self, set: usize) -> usize {
        let places = set..set + WAYS;
        places.min_by_key(|place| self.of[*place]).unwrap_or(set)
    }
}
/// Lazily boxed so clean overlays carry only an 8-byte `Option<Box<_>>`
/// inline instead of ~2.3 KiB of arrays.
#[derive(Default)]
pub(crate) struct RecentRows(Option<Box<RecentRowsInner>>);
struct RecentRowsInner {
    view: View,
    /// The serial of each place in `rows`; zero marks a free one.
    serials: [i64; INODES],
    rows: Vec<Option<LocalRow>>,
    row_uses: Uses<INODES>,
    names: Vec<Name>,
    name_uses: Uses<NAMES>,
}
impl Default for RecentRowsInner {
    fn default() -> Self {
        Self {
            view: (0, 0),
            serials: [0; INODES],
            rows: Vec::new(),
            row_uses: Uses::NONE,
            names: Vec::new(),
            name_uses: Uses::NONE,
        }
    }
}
impl RecentRowsInner {
    fn clear(&mut self) {
        self.serials = [0; INODES];
        for name in &mut self.names {
            name.parent = 0;
        }
    }
    /// Entries of another view say nothing about this one.
    fn enter(&mut self, view: View) {
        if self.view != view {
            self.view = view;
            self.clear();
        }
    }
    fn place(&self, serial: i64) -> Option<usize> {
        let set = inode_set(serial);
        let held = |held: &i64| *held == serial && serial != 0;
        Some(set + self.serials[set..set + WAYS].iter().position(held)?)
    }
    fn name_place(&self, parent: i64, name: &[u8]) -> Option<usize> {
        let set = name_set(parent, name);
        let held = |held: &Name| {
            held.parent == parent
                && parent != 0
                && usize::from(held.length) == name.len()
                && held.bytes[..name.len()] == *name
        };
        Some(set + self.names.get(set..set + WAYS)?.iter().position(held)?)
    }
}
impl Overlay {
    /// What the statement for the latest row of `serial` would answer:
    /// outer None is not known here, inner None is no row.
    pub(crate) fn recent_row(&self, serial: i64, view: View) -> Option<Option<LocalRow>> {
        self.with_recent_row(serial, view, |row| row.cloned())
    }
    /// Borrow-on-hit variant of `recent_row` for callers that need only a field.
    pub(crate) fn with_recent_row<R>(
        &self,
        serial: i64,
        view: View,
        f: impl FnOnce(Option<&LocalRow>) -> R,
    ) -> Option<R> {
        let mut recent = self.recent.borrow_mut();
        let recent = recent.0.as_deref_mut()?;
        recent.enter(view);
        let place = recent.place(serial)?;
        recent.row_uses.mark(place);
        Some(f(recent.rows[place].as_ref()))
    }
    /// The same for a reader of any view: one of other generations than the
    /// entries' own finds nothing here and drops nothing.
    pub(crate) fn held_row(&self, serial: i64, view: View) -> Option<Option<LocalRow>> {
        let current = self
            .recent
            .borrow()
            .0
            .as_ref()
            .is_some_and(|recent| recent.view == view);
        current.then(|| self.recent_row(serial, view)).flatten()
    }
    pub(crate) fn keep_row(&self, serial: i64, view: View, row: Option<LocalRow>) {
        let mut recent = self.recent.borrow_mut();
        let recent = recent.0.get_or_insert_with(Box::default);
        recent.enter(view);
        if recent.rows.is_empty() {
            recent.rows.resize(INODES, None);
        }
        let place = match recent.place(serial) {
            Some(place) => place,
            None => recent.row_uses.next(inode_set(serial)),
        };
        recent.row_uses.mark(place);
        recent.serials[place] = serial;
        recent.rows[place] = row;
    }
    /// What the statement for the rows of one name would answer, if known.
    pub(crate) fn recent_name(&self, parent: i64, name: &[u8], view: View) -> Option<NameLayers> {
        let mut recent = self.recent.borrow_mut();
        let recent = recent.0.as_deref_mut()?;
        recent.enter(view);
        let place = recent.name_place(parent, name)?;
        recent.name_uses.mark(place);
        Some(recent.names[place].layers)
    }
    pub(crate) fn keep_name(&self, parent: i64, name: &[u8], view: View, layers: NameLayers) {
        if name.len() > NAME_BYTES {
            return;
        }
        let mut recent = self.recent.borrow_mut();
        let recent = recent.0.get_or_insert_with(Box::default);
        recent.enter(view);
        if recent.names.is_empty() {
            recent.names.resize(NAMES, NO_NAME);
        }
        let place = match recent.name_place(parent, name) {
            Some(place) => place,
            None => recent.name_uses.next(name_set(parent, name)),
        };
        recent.name_uses.mark(place);
        let held = &mut recent.names[place];
        held.parent = parent;
        held.length = name.len() as u8;
        held.bytes[..name.len()].copy_from_slice(name);
        held.layers = layers;
    }
    /// The active row of a kept name was written: its target and inheritance,
    /// or None for a deleted one. The row below stays what it was. A row of
    /// another generation drops the entry.
    pub(crate) fn renew_name(
        &self,
        parent: i64,
        name: &[u8],
        gen: i64,
        active: Option<(Option<i64>, bool)>,
    ) {
        let mut recent = self.recent.borrow_mut();
        let Some(recent) = recent.0.as_deref_mut() else {
            return;
        };
        let Some(place) = recent.name_place(parent, name) else {
            return;
        };
        let current = recent.view.0 == gen;
        let held = &mut recent.names[place];
        if current {
            held.layers.active = active.map(|(target, _)| target.map(|serial| serial as u64));
            held.layers.active_inherited = active.map(|(_, inherited)| inherited);
        } else {
            held.parent = 0;
        }
    }
    /// The layer whose row this is holds a reference piece from now on.
    pub(crate) fn renew_referenced(&self, serial: i64, gen: i64) {
        let mut recent = self.recent.borrow_mut();
        let Some(recent) = recent.0.as_deref_mut() else {
            return;
        };
        let place = recent.place(serial);
        let row = place.and_then(|place| recent.rows[place].as_mut());
        if let Some(row) = row.filter(|row| row.gen == gen) {
            row.referenced = true;
        }
    }
    /// Drops the entry of one serial, whose row changes otherwise than by
    /// `put_inode_domain`.
    pub(crate) fn forget_row(&self, serial: i64) {
        let mut recent = self.recent.borrow_mut();
        let Some(recent) = recent.0.as_deref_mut() else {
            return;
        };
        if let Some(place) = recent.place(serial) {
            recent.serials[place] = 0;
            recent.row_uses.of[place] = 0;
        }
    }
    /// Drops every entry.
    pub(crate) fn forget_rows(&self) {
        if let Some(recent) = self.recent.borrow_mut().0.as_deref_mut() {
            recent.clear();
        }
    }
}

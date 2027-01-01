//! Short guarded point transitions; no scope acquisition, release or fallback.
use super::{codec, DroppedParents};
use crate::filesystem::construction::input::view::OperationInput;
use crate::{ContentError, ContentResult, ObjectId};
use crate::{EditRecordApply, EditRecordChange, IndexedEditBacking};
use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
};

type Backing<'a> = RefCell<&'a mut dyn IndexedEditBacking>;
pub(crate) struct SerialState<'a> {
    backing: Option<Backing<'a>>,
    parents: RefCell<BTreeMap<u64, bool>>,
    counts: RefCell<Option<Vec<u64>>>,
    dropped: Cell<usize>,
    /// New directories with a header, and those of them a name binds, as the
    /// validation of a backed operation met them.
    new_parents: Cell<(u64, u64)>,
}
impl<'a> SerialState<'a> {
    pub fn new(backing: Option<&'a mut dyn IndexedEditBacking>) -> Self {
        Self {
            backing: backing.map(RefCell::new),
            parents: RefCell::new(BTreeMap::new()),
            counts: RefCell::new(None),
            dropped: Cell::new(0),
            new_parents: Cell::new((0, 0)),
        }
    }
    /// Notes one new directory's header, or the name that binds it.
    pub fn note_new_parent(&self, bound: bool) {
        let (headers, names) = self.new_parents.get();
        self.new_parents
            .set((headers + u64::from(!bound), names + u64::from(bound)));
    }
    /// Whether some new directory with a header is bound by no name.
    pub fn parent_left_out(&self) -> bool {
        let (headers, names) = self.new_parents.get();
        names < headers
    }
    pub fn backed(&self) -> bool {
        self.backing.is_some()
    }
    fn retire(&self, first: u32, last: u32) -> ContentResult<()> {
        if let Some(backing) = &self.backing {
            backing.borrow_mut().release_kinds(first, last)?;
        }
        Ok(())
    }
    pub fn retire_topology(&self) -> ContentResult<()> {
        self.retire(codec::TOPOLOGY_PLACED, codec::TOPOLOGY_SCANNED)
    }
    pub fn retire_construction(&self) -> ContentResult<()> {
        // Keep the scope guard, logical lengths and binding evidence for the caller.
        self.retire(codec::PARENT, codec::CONTEXT + 9)
    }
    pub fn begin(&self, input: &OperationInput<'_>) -> ContentResult<()> {
        if self.backed() {
            self.apply(vec![codec::change(
                codec::CONTEXT,
                0,
                None,
                codec::context(input),
            )])?;
        }
        Ok(())
    }
    pub(crate) fn read(&self, kind: u32, serial: u64) -> ContentResult<Option<Vec<u8>>> {
        let value = self.raw_record(kind, serial)?;
        if value
            .as_ref()
            .is_some_and(|value| value.capacity() > codec::WINDOW)
        {
            return Err(ContentError::InvalidRecord(
                "filesystem backing value window",
            ));
        }
        Ok(value)
    }
    pub(crate) fn raw_record(&self, kind: u32, serial: u64) -> ContentResult<Option<Vec<u8>>> {
        let backing = self
            .backing
            .as_ref()
            .ok_or(ContentError::InvalidRecord("filesystem backing mode"))?;
        backing.borrow_mut().get(codec::key(kind, serial))
    }
    /// The raw values of at most 64 keys, in the order asked, as one backing
    /// job. Every key is answered and every value is inside the value window.
    pub(crate) fn read_keys(
        &self,
        keys: &[crate::EditRecordKey],
    ) -> ContentResult<Vec<Option<Vec<u8>>>> {
        let backing = self
            .backing
            .as_ref()
            .ok_or(ContentError::InvalidRecord("filesystem backing mode"))?;
        if keys.len() > 64 {
            return Err(ContentError::InvalidRecord("filesystem backing key window"));
        }
        let values = backing.borrow_mut().get_many(keys)?;
        if values.len() != keys.len()
            || values.capacity() > 64
            || values
                .iter()
                .flatten()
                .any(|value| value.capacity() > codec::WINDOW)
        {
            return Err(ContentError::InvalidRecord(
                "filesystem backing value window",
            ));
        }
        Ok(values)
    }
    pub(crate) fn entries_after(
        &self,
        kind: u32,
        after: Option<[u8; 32]>,
    ) -> ContentResult<Option<crate::IndexedRecordPage>> {
        let backing = self
            .backing
            .as_ref()
            .ok_or(ContentError::InvalidRecord("filesystem backing mode"))?;
        backing.borrow_mut().entries_after(kind, after)
    }
    pub(crate) fn apply(&self, changes: Vec<EditRecordChange>) -> ContentResult<()> {
        let mut bytes = changes
            .capacity()
            .checked_mul(std::mem::size_of::<EditRecordChange>())
            .ok_or(ContentError::LengthOverflow)?;
        let mut previous = None;
        for change in &changes {
            if previous.is_some_and(|key| key >= change.key) {
                return Err(ContentError::InvalidRecord(
                    "filesystem backing target order",
                ));
            }
            previous = Some(change.key);
            let expected = match &change.expected {
                crate::EditRecordExpected::Missing => 0,
                crate::EditRecordExpected::ExactBytes(value) => value.capacity(),
            };
            bytes = bytes
                .checked_add(expected)
                .and_then(|bytes| bytes.checked_add(change.value.as_ref().map_or(0, Vec::capacity)))
                .ok_or(ContentError::LengthOverflow)?;
        }
        if bytes > codec::WINDOW {
            return Err(ContentError::BoundedCapacityExceeded {
                what: "filesystem.backing_window",
                limit: codec::WINDOW as u64,
                actual: bytes as u64,
            });
        }
        let backing = self
            .backing
            .as_ref()
            .ok_or(ContentError::InvalidRecord("filesystem backing mode"))?;
        match backing.borrow_mut().apply(changes)? {
            EditRecordApply::Applied => Ok(()),
            EditRecordApply::NotApplied { .. } => Err(ContentError::ProviderFailure {
                what: "filesystem backing precondition",
            }),
        }
    }
    pub(crate) fn keys_after(
        &self,
        kind: u32,
        after: Option<[u8; 32]>,
    ) -> ContentResult<Vec<[u8; 32]>> {
        let backing = self
            .backing
            .as_ref()
            .ok_or(ContentError::InvalidRecord("filesystem backing mode"))?;
        let keys = backing.borrow_mut().keys_after(kind, after)?;
        Self::check_keys(&keys, keys.capacity(), after)?;
        Ok(keys)
    }
    fn check_keys(
        keys: &[[u8; 32]],
        capacity: usize,
        after: Option<[u8; 32]>,
    ) -> ContentResult<()> {
        if capacity > 64 || keys.len() > 64 {
            return Err(ContentError::InvalidRecord("filesystem backing key window"));
        }
        let mut previous = after;
        for key in keys {
            if previous.is_some_and(|previous| previous >= *key) {
                return Err(ContentError::NonCanonicalOrdering);
            }
            previous = Some(*key);
        }
        Ok(())
    }
    pub fn declare_parent(&self, serial: u64, limit: usize) -> ContentResult<()> {
        let next = self
            .dropped
            .get()
            .checked_add(1)
            .ok_or(ContentError::LengthOverflow)?;
        if self.backed() {
            self.apply(vec![codec::change(codec::PARENT, serial, None, vec![1, 0])])?;
        } else {
            let mut parents = self.parents.borrow_mut();
            parents.insert(serial, false);
            if parents.len() > limit {
                return Err(ContentError::ObjectLimitExceeded {
                    limit,
                    actual: parents.len(),
                });
            }
        }
        self.dropped.set(next);
        Ok(())
    }
    pub fn parent(&self, serial: u64) -> ContentResult<Option<bool>> {
        if self.backed() {
            self.read(codec::PARENT, serial)?
                .as_deref()
                .map(codec::parent)
                .transpose()
        } else {
            Ok(self.parents.borrow().get(&serial).copied())
        }
    }
    pub fn dropped_view<'s>(&'s self, input: &'s OperationInput<'s>) -> DroppedView<'s, 'a> {
        DroppedView { state: self, input }
    }
    pub fn dropped(&self, input: &OperationInput<'_>, serial: u64) -> ContentResult<bool> {
        if self.backed() {
            // While nothing is dropped the count answers for every serial.
            if self.dropped.get() == 0 || !tracked(input, serial)? {
                return Ok(false);
            }
            Ok(!self
                .parent(serial)?
                .ok_or(ContentError::InvalidRecord("filesystem parent missing"))?)
        } else {
            Ok(self.parent(serial)? == Some(false))
        }
    }
    pub fn hold_parent(&self, input: &OperationInput<'_>, serial: u64) -> ContentResult<()> {
        let next;
        if self.backed() {
            if !tracked(input, serial)? {
                return Ok(());
            }
            let old = self
                .read(codec::PARENT, serial)?
                .ok_or(ContentError::InvalidRecord("filesystem parent missing"))?;
            if codec::parent(&old)? {
                return Ok(());
            }
            next = self
                .dropped
                .get()
                .checked_sub(1)
                .ok_or(ContentError::InvalidRecord("filesystem dropped count"))?;
            self.apply(vec![codec::change(
                codec::PARENT,
                serial,
                Some(old),
                vec![1, 1],
            )])?;
        } else {
            let mut parents = self.parents.borrow_mut();
            let Some(held) = parents.get_mut(&serial) else {
                return Ok(());
            };
            if *held {
                return Ok(());
            }
            next = self
                .dropped
                .get()
                .checked_sub(1)
                .ok_or(ContentError::InvalidRecord("filesystem dropped count"))?;
            *held = true;
        }
        self.dropped.set(next);
        Ok(())
    }
    pub fn dropped_count(&self) -> usize {
        self.dropped.get()
    }
    pub fn finish_parents(&self) {
        if !self.backed() {
            self.parents.borrow_mut().retain(|_, held| !*held);
        }
    }
    pub fn initial_counts(&self, input: &OperationInput<'_>) -> ContentResult<()> {
        if self.backed() {
            let mut serials = input.new_inodes()?;
            let mut seen = 0usize;
            let mut previous = 0u64;
            while let Some(serial) = serials.next_row()? {
                if seen >= input.new_rows() {
                    return Err(ContentError::InvalidRecord("new inode row count"));
                }
                if serial <= previous {
                    return Err(ContentError::NonCanonicalOrdering);
                }
                previous = serial;
                seen += 1;
                self.apply(vec![codec::change(
                    codec::COUNT,
                    serial,
                    None,
                    codec::encode_count(0),
                )])?;
            }
            if seen != input.new_rows() {
                return Err(ContentError::InvalidRecord("new inode row count"));
            }
        } else {
            *self.counts.borrow_mut() = Some(vec![0; input.new_rows()]);
        }
        Ok(())
    }
    pub fn note_binding(&self, serial: u64, position: usize) -> ContentResult<()> {
        if self.backed() {
            let old = self.read(codec::COUNT, serial)?;
            let before = old
                .as_deref()
                .map(codec::count)
                .transpose()?
                .ok_or(ContentError::InvalidRecord("filesystem count missing"))?;
            let after = before.checked_add(1).ok_or(ContentError::LengthOverflow)?;
            self.apply(vec![codec::change(
                codec::COUNT,
                serial,
                old,
                codec::encode_count(after),
            )])
        } else {
            let mut counts = self.counts.borrow_mut();
            let count = counts
                .as_mut()
                .and_then(|counts| counts.get_mut(position))
                .ok_or(ContentError::InvalidRecord("new inode position"))?;
            *count = count.checked_add(1).ok_or(ContentError::LengthOverflow)?;
            Ok(())
        }
    }
    pub fn count(&self, serial: u64, position: usize) -> ContentResult<u64> {
        if self.backed() {
            Ok(self
                .read(codec::COUNT, serial)?
                .as_deref()
                .map(codec::count)
                .transpose()?
                .ok_or(ContentError::InvalidRecord("filesystem count missing"))?)
        } else {
            self.counts
                .borrow()
                .as_ref()
                .and_then(|counts| counts.get(position))
                .copied()
                .ok_or(ContentError::InvalidRecord("new inode position"))
        }
    }
    /// Writes one window of rebuilt roots, each guarded on its own absence.
    pub fn put_roots(&self, roots: BTreeMap<u64, ObjectId>) -> ContentResult<()> {
        let root =
            |(serial, root)| codec::change(codec::ROOT, serial, None, codec::encode_root(root));
        self.apply(roots.into_iter().map(root).collect())
    }
    pub fn root(&self, serial: u64) -> ContentResult<Option<ObjectId>> {
        self.read(codec::ROOT, serial)?
            .as_deref()
            .map(codec::root)
            .transpose()
    }
}
/// Whether a serial is a new directory with a header, which some name must bind.
fn tracked(input: &OperationInput<'_>, serial: u64) -> ContentResult<bool> {
    Ok(serial != input.root_serial()
        && input.is_new(serial)?
        && input.directory_for(serial)?.is_some())
}
pub(crate) struct DroppedView<'s, 'b> {
    state: &'s SerialState<'b>,
    input: &'s OperationInput<'s>,
}
impl DroppedParents for DroppedView<'_, '_> {
    fn contains(&self, serial: u64) -> ContentResult<bool> {
        self.state.dropped(self.input, serial)
    }
}

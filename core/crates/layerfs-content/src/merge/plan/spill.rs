//! Merge runs, stack chunks and points share one caller-owned record index.
//! An in-lane merge without a provider uses the same operations on [`Resident`].
//! Sealed runs are reread by the placement passes, then consumed by chunk.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;

use crate::error::{ContentError, ContentResult};
use crate::filesystem::name::path::PathName;
use crate::{
    EditRecordApply, EditRecordChange, EditRecordExpected, EditRecordKey, IndexedEditBacking,
};

// Merge kinds share the operation's records with Content's filesystem kinds
// (0x4653_xxxx); 0x4D47 is "MG".
/// (run, chunk) to one chunk of sorted entries.
pub(super) const RUN: u32 = 0x4D47_0001;
/// (stack, chunk) to one chunk of a spilled stack.
pub(super) const STACK: u32 = 0x4D47_0002;
/// Parent serial to its change count and chunk count.
pub(super) const HEADER: u32 = 0x4D47_0004;
/// (parent, chunk) to one chunk of the parent's changed names.
pub(super) const CHANGES: u32 = 0x4D47_0005;
/// (parent, chunk) to the first name of that chunk.
pub(super) const FIRST: u32 = 0x4D47_0006;
/// Serial to its final inode value.
pub(super) const VALUE: u32 = 0x4D47_0007;
/// Fresh serial membership.
pub(super) const FRESH: u32 = 0x4D47_0008;
/// Source serial to the values given to it and the serial each received.
pub(super) const ASSIGNED: u32 = 0x4D47_0009;
/// An entry the merge binds where one side holds it, against what the other
/// side did there: that side.
pub(crate) const HELD: u32 = 0x4D47_000B;
/// (directory, name) to settle with the folders: what it lost, and the name.
pub(crate) const SETTLE: u32 = 0x4D47_000C;
/// A directory `from` deleted that keeps some of its names.
pub(crate) const SURVIVE: u32 = 0x4D47_000D;
/// A serial `into` lacks, revived with only what it keeps.
pub(crate) const REVIVE: u32 = 0x4D47_000E;
/// A serial `into` deleted that `from` bound: resurrected as `from` holds it.
pub(crate) const REVIVE_ALL: u32 = 0x4D47_000F;
/// (directory, name) to a binding its name points do not give.
pub(crate) const EXTRA: u32 = 0x4D47_0010;
/// A directory `from` moved: its new parent and name.
pub(crate) const MOVED: u32 = 0x4D47_0011;
/// A directory merged into another at one name.
pub(crate) const ABSORB: u32 = 0x4D47_0012;
/// A directory that absorbed another: the absorbed one and the base's.
pub(crate) const TARGET: u32 = 0x4D47_0013;
/// (directory, name) to its decided binding.
pub(crate) const NAMED: u32 = 0x4D47_0014;
/// A directory whose header is written.
pub(crate) const DONE: u32 = 0x4D47_0015;
/// A serial one side alone holds that the merge leaves unbound.
pub(crate) const DROP: u32 = 0x4D47_0016;
/// A file new on `from` with several links: how many the merge lost.
pub(crate) const LOST: u32 = 0x4D47_0017;
/// A resurrected serial that a written directory binds.
pub(crate) const BOUND: u32 = 0x4D47_0018;
/// A directory one side deleted and the other changed: that side, and its
/// entries in the base and there.
pub(crate) const LEFT: u32 = 0x4D47_0019;
/// (side, serial) to a path named before.
pub(crate) const PATH: u32 = 0x4D47_001A;

/// Bytes of one chunk record.
pub(super) const CHUNK_BYTES: usize = 60 * 1024;
/// Two numbers as an order-preserving record key.
pub(crate) fn pair(a: u64, b: u64) -> [u8; 32] {
    let mut key = [0; 32];
    key[..8].copy_from_slice(&a.to_be_bytes());
    key[8..16].copy_from_slice(&b.to_be_bytes());
    key
}

/// One number as an order-preserving record key.
pub(crate) fn single(a: u64) -> [u8; 32] {
    pair(a, 0)
}

/// One name of a directory as a record key, in the order of directories.
pub(crate) fn placed(directory: u64, name: &PathName) -> [u8; 32] {
    keyed(directory, name.as_bytes())
}

/// A serial and a discriminator within it, for point lookups only.
pub(super) fn keyed(serial: u64, bytes: &[u8]) -> [u8; 32] {
    let mut key = single(serial);
    key[8..].copy_from_slice(&blake3::hash(bytes).as_bytes()[..24]);
    key
}

/// The first number of a key.
pub(crate) fn first(key: &[u8; 32]) -> u64 {
    u64::from_be_bytes(key[..8].try_into().expect("eight bytes"))
}

fn malformed() -> ContentError {
    ContentError::InvalidRecord("merge spill record")
}

/// The merge's records, shared by its passes and the update it feeds. Each
/// call borrows them for that call only.
pub(crate) struct Spill<'r> {
    records: RefCell<&'r mut dyn IndexedEditBacking>,
    /// Added to each kind: a merge walked again keeps its first walk's
    /// records apart from its own.
    offset: u32,
    next: Cell<u64>,
    /// A fresh walk owns these kinds. A set bit only permits a lookup.
    decisions: Cell<u8>,
}

impl<'r> Spill<'r> {
    pub(crate) fn new(records: &'r mut dyn IndexedEditBacking) -> Self {
        Self::attempt(records, 0)
    }

    /// The records of one walk of a merge, numbered from 0: each walk's
    /// kinds are its own (0x4D47_00xx, then 0x4D47_01xx).
    pub(crate) fn attempt(records: &'r mut dyn IndexedEditBacking, attempt: u32) -> Self {
        Self {
            records: RefCell::new(records),
            offset: attempt << 8,
            next: Cell::new(0),
            decisions: Cell::new(0),
        }
    }

    /// A number no other run or stack of this merge uses.
    pub(super) fn allocate(&self) -> u64 {
        let id = self.next.get();
        self.next.set(id + 1);
        id
    }

    pub(crate) fn get(&self, kind: u32, key: [u8; 32]) -> ContentResult<Option<Vec<u8>>> {
        if matches!(kind, ABSORB | DROP) && !self.written(kind) {
            return Ok(None);
        }
        self.records.borrow_mut().get(self.key(kind, key))
    }

    fn written(&self, kind: u32) -> bool {
        self.decisions.get() & (1 << (kind - ABSORB)) != 0
    }

    /// No name decision implies no need to hash this directory entry.
    pub(crate) fn named(&self, parent: u64, name: &PathName) -> ContentResult<Option<Vec<u8>>> {
        if !self.written(NAMED) {
            return Ok(None);
        }
        self.get(NAMED, placed(parent, name))
    }

    fn key(&self, kind: u32, key: [u8; 32]) -> EditRecordKey {
        EditRecordKey {
            kind: kind + self.offset,
            key,
        }
    }

    /// Read a sealed chunk for the last time and give its budget back.
    fn take(&self, kind: u32, key: [u8; 32]) -> ContentResult<Vec<u8>> {
        self.records
            .borrow_mut()
            .take(self.key(kind, key))?
            .ok_or_else(malformed)
    }

    pub(crate) fn insert(&self, kind: u32, key: [u8; 32], value: Vec<u8>) -> ContentResult<()> {
        self.change(self.key(kind, key), EditRecordExpected::Missing, value)?;
        if matches!(kind, ABSORB | DROP | NAMED) {
            self.decisions
                .set(self.decisions.get() | (1 << (kind - ABSORB)));
        }
        Ok(())
    }

    pub(crate) fn replace(
        &self,
        kind: u32,
        key: [u8; 32],
        old: Vec<u8>,
        value: Vec<u8>,
    ) -> ContentResult<()> {
        self.change(
            self.key(kind, key),
            EditRecordExpected::ExactBytes(old),
            value,
        )
    }

    fn change(
        &self,
        key: EditRecordKey,
        expected: EditRecordExpected,
        value: Vec<u8>,
    ) -> ContentResult<()> {
        let applied = self.records.borrow_mut().apply(vec![EditRecordChange {
            key,
            expected,
            value: Some(value),
        }])?;
        match applied {
            EditRecordApply::Applied => Ok(()),
            EditRecordApply::NotApplied { .. } => Err(malformed()),
        }
    }

    pub(crate) fn keys_after(
        &self,
        kind: u32,
        after: Option<[u8; 32]>,
    ) -> ContentResult<Vec<[u8; 32]>> {
        self.records
            .borrow_mut()
            .keys_after(kind + self.offset, after)
    }

    /// The plan's fixed-width values and markers fit 64 to a page. Older
    /// providers can supply the same sealed page with a keys and a values job.
    pub(super) fn page(
        &self,
        kind: u32,
        after: Option<[u8; 32]>,
    ) -> ContentResult<crate::IndexedRecordPage> {
        let kind = kind + self.offset;
        let mut records = self.records.borrow_mut();
        if let Some(page) = records.entries_after(kind, after)? {
            return Ok(page);
        }
        let keys = records.keys_after(kind, after)?;
        if keys.is_empty() {
            return Ok((Vec::new(), true));
        }
        let asked = keys
            .iter()
            .map(|&key| EditRecordKey { kind, key })
            .collect::<Vec<_>>();
        let values = records.get_many(&asked)?;
        if values.len() != keys.len() {
            return Err(malformed());
        }
        let page = keys
            .into_iter()
            .zip(values)
            .map(|(key, value)| Ok((key, value.ok_or_else(malformed)?)))
            .collect::<ContentResult<_>>()?;
        Ok((page, false))
    }

    /// No decision state can be read once construction starts. An abandoned
    /// walk also has no use for the five row kinds retained by construction.
    pub(crate) fn release_decisions(&self, abandoned: bool) -> ContentResult<()> {
        let mut records = self.records.borrow_mut();
        if abandoned {
            return records.release_kinds(RUN + self.offset, PATH + self.offset);
        }
        records.release_kinds(RUN + self.offset, STACK + self.offset)?;
        records.release_kinds(ASSIGNED + self.offset, PATH + self.offset)
    }

    /// The records as the update's backing, borrowed per call.
    pub(super) fn backing(&self) -> Shared<'_, 'r> {
        Shared(self)
    }
}

/// [`Spill`]'s records lent to the update for its own kinds.
pub(super) struct Shared<'s, 'r>(&'s Spill<'r>);

impl IndexedEditBacking for Shared<'_, '_> {
    fn release_kinds(&mut self, first: u32, last: u32) -> ContentResult<()> {
        self.0.records.borrow_mut().release_kinds(first, last)
    }
    fn entries_after(
        &mut self,
        kind: u32,
        after: Option<[u8; 32]>,
    ) -> ContentResult<Option<crate::IndexedRecordPage>> {
        self.0.records.borrow_mut().entries_after(kind, after)
    }
    fn get(&mut self, key: EditRecordKey) -> ContentResult<Option<Vec<u8>>> {
        self.0.records.borrow_mut().get(key)
    }
    fn get_many(&mut self, keys: &[EditRecordKey]) -> ContentResult<Vec<Option<Vec<u8>>>> {
        self.0.records.borrow_mut().get_many(keys)
    }
    fn apply(&mut self, changes: Vec<EditRecordChange>) -> ContentResult<EditRecordApply> {
        self.0.records.borrow_mut().apply(changes)
    }
    fn keys_after(&mut self, kind: u32, after: Option<[u8; 32]>) -> ContentResult<Vec<[u8; 32]>> {
        self.0.records.borrow_mut().keys_after(kind, after)
    }
}

/// Records kept in memory, for a merge its caller bounds.
#[derive(Default)]
pub(crate) struct Resident(BTreeMap<EditRecordKey, Vec<u8>>);

impl IndexedEditBacking for Resident {
    fn take(&mut self, key: EditRecordKey) -> ContentResult<Option<Vec<u8>>> {
        Ok(self.0.remove(&key))
    }
    fn get(&mut self, key: EditRecordKey) -> ContentResult<Option<Vec<u8>>> {
        Ok(self.0.get(&key).cloned())
    }
    fn apply(&mut self, changes: Vec<EditRecordChange>) -> ContentResult<EditRecordApply> {
        for (index, change) in changes.iter().enumerate() {
            let actual = self.0.get(&change.key);
            let matches = match &change.expected {
                EditRecordExpected::Missing => actual.is_none(),
                EditRecordExpected::ExactBytes(bytes) => actual == Some(bytes),
            };
            if !matches {
                return Ok(EditRecordApply::NotApplied {
                    index,
                    key: change.key,
                    actual: actual.cloned(),
                });
            }
        }
        for change in changes {
            match change.value {
                Some(value) => self.0.insert(change.key, value),
                None => self.0.remove(&change.key),
            };
        }
        Ok(EditRecordApply::Applied)
    }
    fn keys_after(&mut self, kind: u32, after: Option<[u8; 32]>) -> ContentResult<Vec<[u8; 32]>> {
        let rows = &self.0;
        let start = EditRecordKey {
            kind,
            key: after.unwrap_or([0; 32]),
        };
        Ok(rows
            .range(start..)
            .map(|(key, _)| key)
            .take_while(|key| key.kind == kind)
            .filter(|key| Some(key.key) != after)
            .take(64)
            .map(|key| key.key)
            .collect())
    }
    fn release_kinds(&mut self, first: u32, last: u32) -> ContentResult<()> {
        self.0.retain(|key, _| !(first..=last).contains(&key.kind));
        Ok(())
    }
}

/// Decode one entry, borrowing its payload from the current chunk.
fn next_entry<'a>(bytes: &'a [u8], at: &mut usize) -> ContentResult<&'a [u8]> {
    let length = bytes
        .get(*at..*at + 4)
        .ok_or_else(malformed)?
        .try_into()
        .map(u32::from_be_bytes)
        .map_err(|_| malformed())? as usize;
    let start = *at + 4;
    *at = start + length;
    bytes.get(start..*at).ok_or_else(malformed)
}

/// One written run: its number and chunk count.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Run {
    id: u64,
    chunks: u64,
}

/// Writes entries, in the caller's order, as one run.
pub(crate) struct RunWriter {
    id: u64,
    chunks: u64,
    chunk: Vec<u8>,
}

impl RunWriter {
    pub(crate) fn new(spill: &Spill<'_>) -> Self {
        Self {
            id: spill.allocate(),
            chunks: 0,
            chunk: Vec::new(),
        }
    }

    pub(crate) fn push(&mut self, spill: &Spill<'_>, entry: &[u8]) -> ContentResult<()> {
        if 4 + entry.len() > CHUNK_BYTES {
            return Err(malformed());
        }
        if self.chunk.len() + 4 + entry.len() > CHUNK_BYTES {
            self.flush(spill)?;
        }
        self.chunk
            .extend_from_slice(&(entry.len() as u32).to_be_bytes());
        self.chunk.extend_from_slice(entry);
        Ok(())
    }

    fn flush(&mut self, spill: &Spill<'_>) -> ContentResult<()> {
        if !self.chunk.is_empty() {
            spill.insert(
                RUN,
                pair(self.id, self.chunks),
                std::mem::take(&mut self.chunk),
            )?;
            self.chunks += 1;
        }
        Ok(())
    }

    pub(crate) fn finish(mut self, spill: &Spill<'_>) -> ContentResult<Run> {
        self.flush(spill)?;
        Ok(Run {
            id: self.id,
            chunks: self.chunks,
        })
    }
}

/// A pass borrows one encoded entry at a time from a single chunk.
/// Placement may need the run again. Only its consuming pass deletes chunks.
pub(crate) struct RunReader {
    run: Run,
    read: u64,
    consume: bool,
    chunk: Vec<u8>,
    at: usize,
}

impl RunReader {
    pub(crate) fn new(run: Run, consume: bool) -> Self {
        Self {
            run,
            read: 0,
            consume,
            chunk: Vec::new(),
            at: 0,
        }
    }

    pub(crate) fn next(&mut self, spill: &Spill<'_>) -> ContentResult<Option<&[u8]>> {
        if self.at == self.chunk.len() {
            if self.read == self.run.chunks {
                return Ok(None);
            }
            let key = pair(self.run.id, self.read);
            self.chunk = if self.consume {
                spill.take(RUN, key)?
            } else {
                spill.get(RUN, key)?.ok_or_else(malformed)?
            };
            self.read += 1;
            self.at = 0;
        }
        next_entry(&self.chunk, &mut self.at).map(Some)
    }
}

/// A last-in first-out stack whose older entries spill to chunks.
pub(crate) struct SpillStack {
    id: u64,
    top: Vec<Vec<u8>>,
    bytes: usize,
    /// Slots below `top`. Popping deletes the slot before it is reused.
    chunks: u64,
}

impl SpillStack {
    pub(crate) fn new(spill: &Spill<'_>) -> Self {
        Self {
            id: spill.allocate(),
            top: Vec::new(),
            bytes: 0,
            chunks: 0,
        }
    }

    pub(crate) fn push(&mut self, spill: &Spill<'_>, entry: Vec<u8>) -> ContentResult<()> {
        if 4 + entry.len() > CHUNK_BYTES {
            return Err(malformed());
        }
        if self.bytes + 4 + entry.len() > CHUNK_BYTES {
            let mut chunk = Vec::with_capacity(self.bytes);
            for entry in self.top.drain(..) {
                chunk.extend_from_slice(&(entry.len() as u32).to_be_bytes());
                chunk.extend_from_slice(&entry);
            }
            spill.insert(STACK, pair(self.id, self.chunks), chunk)?;
            self.chunks += 1;
            self.bytes = 0;
        }
        self.bytes += 4 + entry.len();
        self.top.push(entry);
        Ok(())
    }

    /// The entries on top that are in memory, the last one popped first.
    pub(crate) fn held(&self) -> &[Vec<u8>] {
        &self.top
    }

    pub(crate) fn pop(&mut self, spill: &Spill<'_>) -> ContentResult<Option<Vec<u8>>> {
        if self.top.is_empty() && self.chunks != 0 {
            self.chunks -= 1;
            let bytes = spill.take(STACK, pair(self.id, self.chunks))?;
            let mut at = 0;
            while at < bytes.len() {
                self.top.push(next_entry(&bytes, &mut at)?.to_vec());
            }
            self.bytes = bytes.len();
        }
        let entry = self.top.pop();
        if let Some(entry) = &entry {
            self.bytes -= 4 + entry.len();
        }
        Ok(entry)
    }
}

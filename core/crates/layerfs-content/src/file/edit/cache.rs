//! Bounded write-back cache over caller-owned indexed edit records.
//!
//! Backed editing rewrites the path to the root for every edit, and each
//! rebuilt branch checks the reference count, the detached marker and the
//! presence of every draft child. Asked of the provider one by one, those are
//! thousands of jobs per edit. This adapter keeps records in memory up to a
//! byte budget and writes only the overflow, so jobs follow the records that
//! do not fit instead of the work done on them.
//!
//! It answers as the provider would: the same values, guarded-batch outcomes
//! and key windows. The record scope must hold nothing in the editor's kinds
//! when the cache is made, and only this cache writes them while it lives: it
//! takes a key above the highest it has written of its kind for absent without
//! asking. Records of other kinds, such as a caller's edit plan, may share the
//! scope; the cache never asks for or writes them. The scope marker is written
//! straight through, so a scope another edit used is still refused. Records not
//! yet written are dropped with the cache: they are private construction state,
//! and the caller releases the scope either way.

use super::backing::{
    EditRecordApply, EditRecordChange, EditRecordExpected, EditRecordKey, IndexedEditBacking,
};
use crate::file::draft::engine::SCOPE_KIND;
use crate::{ContentError, ContentResult};
use std::collections::BTreeMap;
use std::mem::size_of;
use std::ops::Bound;

/// Default retained-record budget of one file edit.
pub const EDIT_RECORD_CACHE_BYTES: usize = 8 * 1024 * 1024;
/// Most changes and retained bytes of one provider batch.
const BATCH_CHANGES: usize = 64;
const BATCH_BYTES: usize = 65_536;
/// Most value bytes of a small record: counts, markers, witnesses and stubs.
const SMALL_BYTES: usize = 96;

/// What the provider would answer for one key now.
enum Held {
    Absent,
    /// The provider holds it; its value is not retained here.
    Present,
    Value(Vec<u8>),
}
struct Slot {
    held: Held,
    /// `Some` while `held` is not yet written: what the provider holds now.
    behind: Option<Option<Vec<u8>>>,
    /// Second-chance mark of the eviction sweep.
    used: bool,
}
/// Map key and slot, twice for ordered-map node slack.
const SLOT_BYTES: usize = 2 * (size_of::<EditRecordKey>() + size_of::<Slot>());
fn heap(value: &Vec<u8>) -> usize {
    match value.capacity() {
        0 => 0,
        capacity => capacity.saturating_add(16),
    }
}
impl Slot {
    fn charge(&self) -> usize {
        let held = match &self.held {
            Held::Value(value) => heap(value),
            Held::Absent | Held::Present => 0,
        };
        let behind = match &self.behind {
            Some(Some(value)) => heap(value),
            _ => 0,
        };
        SLOT_BYTES.saturating_add(held).saturating_add(behind)
    }
    fn large(&self) -> bool {
        self.charge() > SLOT_BYTES + SMALL_BYTES
    }
}
#[derive(Default)]
struct Class {
    slots: BTreeMap<EditRecordKey, Slot>,
    hand: Option<EditRecordKey>,
    bytes: usize,
}
impl Class {
    fn take(&mut self, key: EditRecordKey) -> Option<Slot> {
        let slot = self.slots.remove(&key)?;
        self.bytes = self.bytes.saturating_sub(slot.charge());
        Some(slot)
    }
    fn put(&mut self, key: EditRecordKey, slot: Slot) {
        self.take(key);
        self.bytes = self.bytes.saturating_add(slot.charge());
        self.slots.insert(key, slot);
    }
    /// The next key of the circular sweep.
    fn next(&mut self) -> Option<EditRecordKey> {
        let after = self.hand.and_then(|hand| {
            self.slots
                .range((Bound::Excluded(hand), Bound::Unbounded))
                .next()
        });
        let key = *after.or_else(|| self.slots.iter().next())?.0;
        self.hand = Some(key);
        Some(key)
    }
}

/// Observations of one cache; they never steer the construction.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct EditCacheWork {
    /// Largest retained charge: keys, map slack, slots and value capacities.
    pub peak_bytes: usize,
    /// Record changes written to the provider.
    pub written_changes: u64,
    /// Provider batches that carried those changes.
    pub written_batches: u64,
    /// Records asked of the provider again after they left the cache.
    pub loads: u64,
}

/// One edit's write-back cache over its provider. It holds at most `budget`
/// bytes of records between calls, plus the call's own records while it runs.
/// The first provider error or refused precondition ends its requests.
///
/// Key enumeration and record pages are not offered: known-file editing uses
/// neither, and the port's defaults refuse or decline them.
pub struct CachedEditBacking<'a> {
    inner: &'a mut dyn IndexedEditBacking,
    budget: usize,
    /// Slots holding a node or page value, apart from the many small records
    /// about them. A key is in at most one of the two.
    bodies: Class,
    records: Class,
    /// Each kind's highest key ever written. The provider holds no key above
    /// it, so draft numbers, which only grow, are known new without a job.
    written: BTreeMap<u32, [u8; 32]>,
    work: EditCacheWork,
    failed: bool,
}
impl<'a> CachedEditBacking<'a> {
    /// A cache over one record scope whose editor kinds are empty.
    pub fn new(inner: &'a mut dyn IndexedEditBacking, budget: usize) -> Self {
        Self {
            inner,
            budget,
            bodies: Class::default(),
            records: Class::default(),
            written: BTreeMap::new(),
            work: EditCacheWork::default(),
            failed: false,
        }
    }
    /// Work so far.
    pub const fn work(&self) -> EditCacheWork {
        self.work
    }
    fn take(&mut self, key: EditRecordKey) -> Option<Slot> {
        self.records.take(key).or_else(|| self.bodies.take(key))
    }
    fn put(&mut self, key: EditRecordKey, slot: Slot) {
        if slot.large() {
            self.records.take(key);
            self.bodies.put(key, slot);
        } else {
            self.bodies.take(key);
            self.records.put(key, slot);
        }
    }
    fn ready(&self) -> ContentResult<()> {
        if self.failed {
            return Err(ContentError::ProviderFailure {
                what: "edit record cache terminal",
            });
        }
        Ok(())
    }
    fn end<T>(&mut self, result: ContentResult<T>) -> ContentResult<T> {
        self.failed |= result.is_err();
        result
    }
    fn slot(&mut self, key: EditRecordKey) -> Option<&mut Slot> {
        let slot = match self.records.slots.get_mut(&key) {
            Some(slot) => slot,
            None => self.bodies.slots.get_mut(&key)?,
        };
        slot.used = true;
        Some(slot)
    }
    /// Whether the provider may hold a key this cache does not.
    fn may_hold(&self, key: EditRecordKey) -> bool {
        self.written
            .get(&key.kind)
            .is_some_and(|highest| key.key <= *highest)
    }
    fn keep(&mut self, key: EditRecordKey, held: Held, behind: Option<Option<Vec<u8>>>) {
        let slot = Slot {
            held,
            behind,
            used: true,
        };
        self.put(key, slot);
        let bytes = self.bodies.bytes.saturating_add(self.records.bytes);
        self.work.peak_bytes = self.work.peak_bytes.max(bytes);
    }
    /// Whether `key` exists, learning it from the provider only when this
    /// cache cannot know.
    fn present(&mut self, key: EditRecordKey) -> ContentResult<bool> {
        if let Some(slot) = self.slot(key) {
            return Ok(!matches!(slot.held, Held::Absent));
        }
        if !self.may_hold(key) {
            return Ok(false);
        }
        self.work.loads = self.work.loads.saturating_add(1);
        let present = self.inner.contains(key)?;
        let held = if present { Held::Present } else { Held::Absent };
        self.keep(key, held, None);
        Ok(present)
    }
    /// Leaves `key`'s slot holding its value, or known absent.
    fn fetch(&mut self, key: EditRecordKey) -> ContentResult<()> {
        let stub = match self
            .slot(key)
            .map(|slot| matches!(slot.held, Held::Present))
        {
            Some(false) => return Ok(()),
            stub => stub.is_some(),
        };
        if !stub && !self.may_hold(key) {
            return Ok(());
        }
        self.work.loads = self.work.loads.saturating_add(1);
        let held = match self.inner.get(key)? {
            Some(value) if value.capacity() <= BATCH_BYTES => Held::Value(value),
            Some(_) => return Err(ContentError::InvalidRecord("edit backing value window")),
            None if stub => return Err(ContentError::InvalidRecord("edit record cache lost")),
            None => Held::Absent,
        };
        self.keep(key, held, None);
        Ok(())
    }
    fn value(&mut self, key: EditRecordKey) -> Option<&Vec<u8>> {
        match &self.slot(key)?.held {
            Held::Value(value) => Some(value),
            Held::Absent | Held::Present => None,
        }
    }
    fn change(&mut self, changes: Vec<EditRecordChange>) -> ContentResult<EditRecordApply> {
        // Every precondition is checked before any change, as the port promises.
        for (index, change) in changes.iter().enumerate() {
            let key = change.key;
            let matches = match &change.expected {
                EditRecordExpected::Missing => !self.present(key)?,
                EditRecordExpected::ExactBytes(expected) => {
                    self.fetch(key)?;
                    self.value(key) == Some(expected)
                }
            };
            if !matches {
                self.fetch(key)?;
                let actual = self.value(key).cloned();
                self.failed = true;
                return Ok(EditRecordApply::NotApplied { index, key, actual });
            }
        }
        for EditRecordChange { key, value, .. } in changes {
            let provider = match self.take(key) {
                Some(Slot {
                    behind: Some(provider),
                    ..
                }) => provider,
                Some(Slot {
                    held: Held::Value(held),
                    ..
                }) => Some(held),
                Some(Slot {
                    held: Held::Absent, ..
                })
                | None => None,
                // Each compared value was fetched, so no stub is left.
                Some(Slot {
                    held: Held::Present,
                    ..
                }) => return Err(ContentError::InvalidRecord("edit record cache lost")),
            };
            let same = provider == value;
            // An absent key the provider cannot hold needs no slot.
            if same && value.is_none() && !self.may_hold(key) {
                continue;
            }
            let held = value.map_or(Held::Absent, Held::Value);
            self.keep(key, held, (!same).then_some(provider));
        }
        self.shrink()?;
        Ok(EditRecordApply::Applied)
    }
    /// Sweeps records out until an eighth of the budget is free, writing the
    /// ones the provider has not seen. Small records and bodies each keep up
    /// to half of the budget, so neither can push the other's working set out.
    fn shrink(&mut self) -> ContentResult<()> {
        if self.bodies.bytes.saturating_add(self.records.bytes) <= self.budget {
            return Ok(());
        }
        let target = self.budget - self.budget / 8;
        let mut out = Vec::new();
        while self.bodies.bytes.saturating_add(self.records.bytes) > target {
            let records = self.records.bytes > self.budget / 2 || self.bodies.slots.is_empty();
            if !self.sweep(records, &mut out) {
                break;
            }
        }
        self.write(out)
    }
    fn note(&mut self, key: EditRecordKey) {
        let highest = self.written.entry(key.kind).or_insert(key.key);
        *highest = key.key.max(*highest);
    }
    /// One step of a class's sweep; false only when the class is empty.
    fn sweep(&mut self, records: bool, out: &mut Vec<EditRecordChange>) -> bool {
        let class = if records {
            &mut self.records
        } else {
            &mut self.bodies
        };
        let Some(key) = class.next() else {
            return false;
        };
        let Some(mut slot) = class.take(key) else {
            return false;
        };
        if slot.used {
            slot.used = false;
            class.put(key, slot);
            return true;
        }
        // A large value leaves a small stub, so presence checks need no job.
        let stub = !records && matches!(slot.held, Held::Value(_));
        if let Some(provider) = slot.behind.take() {
            self.note(key);
            out.push(EditRecordChange {
                key,
                expected: provider
                    .map_or(EditRecordExpected::Missing, EditRecordExpected::ExactBytes),
                value: match slot.held {
                    Held::Value(value) => Some(value),
                    Held::Absent | Held::Present => None,
                },
            });
        }
        if stub {
            slot.held = Held::Present;
            self.records.put(key, slot);
        }
        true
    }
    /// Writes changes as sorted guarded batches inside the port's envelope.
    fn write(&mut self, mut out: Vec<EditRecordChange>) -> ContentResult<()> {
        out.sort_unstable_by_key(|change| change.key);
        let mut left = out.len();
        let mut out = out.into_iter().peekable();
        while left != 0 {
            let mut batch = Vec::with_capacity(left.min(BATCH_CHANGES));
            let mut bytes = batch.capacity() * size_of::<EditRecordChange>();
            while batch.len() < batch.capacity() {
                let Some(next) = out.peek() else { break };
                let size = match &next.expected {
                    EditRecordExpected::Missing => 0,
                    EditRecordExpected::ExactBytes(value) => value.capacity(),
                }
                .saturating_add(next.value.as_ref().map_or(0, Vec::capacity));
                if !batch.is_empty() && bytes.saturating_add(size) > BATCH_BYTES {
                    break;
                }
                bytes = bytes.saturating_add(size);
                batch.extend(out.next());
            }
            let changes = batch.len();
            left -= changes;
            match self.inner.apply(batch)? {
                EditRecordApply::Applied => {}
                EditRecordApply::NotApplied { .. } => {
                    return Err(ContentError::ProviderFailure {
                        what: "edit record cache precondition",
                    })
                }
            }
            self.work.written_changes = self.work.written_changes.saturating_add(changes as u64);
            self.work.written_batches = self.work.written_batches.saturating_add(1);
        }
        Ok(())
    }
    /// First keys of one kind over the cache and the provider together.
    fn first(&mut self, kind: u32, excluded: Option<[u8; 32]>) -> ContentResult<Vec<[u8; 32]>> {
        let range = EditRecordKey { kind, key: [0; 32] }..=EditRecordKey {
            kind,
            key: [255; 32],
        };
        if !self.written.contains_key(&kind) {
            // Each class's own first keys, merged: no key is in both.
            let mut keys = Vec::with_capacity(2 * BATCH_CHANGES);
            for class in [&self.records, &self.bodies] {
                keys.extend(
                    class
                        .slots
                        .range(range.clone())
                        .filter(|(key, slot)| {
                            !matches!(slot.held, Held::Absent) && Some(key.key) != excluded
                        })
                        .map(|(key, _)| key.key)
                        .take(BATCH_CHANGES),
                );
            }
            keys.sort_unstable();
            keys.truncate(BATCH_CHANGES);
            keys.shrink_to(BATCH_CHANGES);
            return Ok(keys);
        }
        // The provider holds part of the kind: give it the rest, then ask it.
        let mut out = Vec::new();
        for class in [&mut self.records, &mut self.bodies] {
            let mut freed = 0_usize;
            for (key, slot) in class.slots.range_mut(range.clone()) {
                let before = slot.charge();
                let Some(provider) = slot.behind.take() else {
                    continue;
                };
                freed = freed.saturating_add(before - slot.charge());
                out.push(EditRecordChange {
                    key: *key,
                    expected: provider
                        .map_or(EditRecordExpected::Missing, EditRecordExpected::ExactBytes),
                    value: match &slot.held {
                        Held::Value(value) => Some(value.clone()),
                        Held::Absent | Held::Present => None,
                    },
                });
            }
            class.bytes = class.bytes.saturating_sub(freed);
        }
        for change in &out {
            self.note(change.key);
        }
        self.write(out)?;
        self.inner.first_keys(kind, excluded)
    }
}
impl IndexedEditBacking for CachedEditBacking<'_> {
    fn contains(&mut self, key: EditRecordKey) -> ContentResult<bool> {
        self.ready()?;
        let result = if key.kind == SCOPE_KIND {
            self.inner.contains(key)
        } else {
            self.present(key)
                .and_then(|present| self.shrink().map(|()| present))
        };
        self.end(result)
    }
    fn get(&mut self, key: EditRecordKey) -> ContentResult<Option<Vec<u8>>> {
        self.ready()?;
        let result = if key.kind == SCOPE_KIND {
            self.inner.get(key)
        } else {
            self.fetch(key).and_then(|()| {
                let value = self.value(key).cloned();
                self.shrink().map(|()| value)
            })
        };
        self.end(result)
    }
    fn apply(&mut self, changes: Vec<EditRecordChange>) -> ContentResult<EditRecordApply> {
        self.ready()?;
        let scoped = changes
            .iter()
            .filter(|change| change.key.kind == SCOPE_KIND)
            .count();
        let result = if scoped == 0 {
            self.change(changes)
        } else if scoped == changes.len() {
            let outcome = self.inner.apply(changes);
            self.failed |= matches!(outcome, Ok(EditRecordApply::NotApplied { .. }));
            outcome
        } else {
            Err(ContentError::InvalidRecord("edit record cache scope batch"))
        };
        self.end(result)
    }
    fn first_keys(
        &mut self,
        kind: u32,
        excluded: Option<[u8; 32]>,
    ) -> ContentResult<Vec<[u8; 32]>> {
        self.ready()?;
        let result = if kind == SCOPE_KIND {
            self.inner.first_keys(kind, excluded)
        } else {
            self.first(kind, excluded)
        };
        self.end(result)
    }
}

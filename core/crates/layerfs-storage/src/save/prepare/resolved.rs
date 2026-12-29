//! Canonical bytes a Save already resolved, kept within a byte bound (#364).
//!
//! An object's identity is the hash of its canonical bytes, so a kept value is
//! exactly what resolving the same identity again would return: it was
//! authenticated when first resolved, or is an inode page this Save was given
//! to store. Keeping it skips that object's delta
//! chain, decompression and hash on every later read in the same Save, or in
//! the same Commit when it carries them (`Storage::carrying_pages`). A value
//! rebuilt from, or a page written as a delta on, something this Save has yet
//! to publish is not carried: that may lose to another writer's copy, so the
//! page is first read back as it was stored. The
//! least recently read values are released first; a released value is
//! resolved again when asked, so the bound costs work and never correctness.
//!
//! The same bounded store keeps the canonical bytes of the whole-file objects
//! a Save stored FULL, for a trial against one of them before it is published
//! (`save/select.rs`, #810); that copy has its own bound.
use crate::policy::SAVE_RESOLVED_CACHE_BYTES;
use layerfs_content::ObjectId;
use std::collections::{BTreeMap, HashMap};

/// What one kept value is charged besides its bytes.
const ENTRY_CHARGE: usize = 96;

/// One kept value.
struct Value {
    bytes: Vec<u8>,
    touched: u64,
    /// Rebuilt from, or written whole or as a delta on, the Store's own
    /// representations ([`Source::settled`]).
    ///
    /// [`Source::settled`]: crate::location::Source::settled
    settled: bool,
}

pub(crate) struct Resolved {
    values: HashMap<ObjectId, Value>,
    order: BTreeMap<u64, ObjectId>,
    clock: u64,
    charged: usize,
    bound: usize,
}

impl Resolved {
    /// Empty, keeping at most `bound` bytes and charges.
    pub(crate) fn new(bound: usize) -> Self {
        Self {
            values: HashMap::new(),
            order: BTreeMap::new(),
            clock: 0,
            charged: 0,
            bound,
        }
    }

    /// One Save's, empty.
    pub(crate) fn of_save() -> Self {
        Self::new(SAVE_RESOLVED_CACHE_BYTES)
    }

    /// Everything kept that is settled; what stays is empty.
    pub(crate) fn take_settled(&mut self) -> Self {
        let bound = self.bound;
        let mut kept = std::mem::replace(self, Self::new(bound));
        kept.values.retain(|_, value| value.settled);
        let Self { values, order, .. } = &mut kept;
        order.retain(|_, id| values.contains_key(id));
        let charge = |value: &Value| value.bytes.len() + ENTRY_CHARGE;
        kept.charged = kept.values.values().map(charge).sum();
        kept
    }

    /// A copy of the kept value of `id`, marked as the most recent.
    pub(crate) fn get(&mut self, id: ObjectId) -> Option<Vec<u8>> {
        let value = self.values.get_mut(&id)?;
        self.order.remove(&value.touched);
        self.clock += 1;
        value.touched = self.clock;
        self.order.insert(self.clock, id);
        Some(value.bytes.clone())
    }

    /// The kept page `id` is stored whole, or as a delta on a settled chain.
    pub(crate) fn settle(&mut self, id: ObjectId) {
        if let Some(value) = self.values.get_mut(&id) {
            value.settled = true;
        }
    }

    /// Whether `id`'s value is kept, without marking it read.
    pub(crate) fn holds(&self, id: ObjectId) -> bool {
        self.values.contains_key(&id)
    }

    /// Length of an authenticated value already kept by this Save.
    pub(crate) fn canonical_len(&self, id: ObjectId) -> Option<usize> {
        self.values.get(&id).map(|value| value.bytes.len())
    }

    /// Releases what passes the bound less the `lent` bytes another cache of
    /// the Save holds now.
    pub(crate) fn trim(&mut self, lent: usize) {
        self.release_to(self.bound.saturating_sub(lent));
    }

    /// Releases the least recently read values until `room` bytes hold the rest.
    fn release_to(&mut self, room: usize) {
        while self.charged > room {
            let Some((_, oldest)) = self.order.pop_first() else {
                break;
            };
            if let Some(released) = self.values.remove(&oldest) {
                self.charged -= released.bytes.len() + ENTRY_CHARGE;
            }
        }
    }

    /// Keeps `value` as `id`'s canonical bytes, within the bound less the
    /// `lent` bytes another cache of the Save holds; a value larger than
    /// that is not kept. `settled` says whether it was rebuilt from the Store's
    /// own representation.
    pub(crate) fn keep(&mut self, id: ObjectId, value: &[u8], lent: usize, settled: bool) {
        let bound = self.bound.saturating_sub(lent);
        let charge = value.len() + ENTRY_CHARGE;
        if charge > bound || self.values.contains_key(&id) {
            return;
        }
        self.release_to(bound - charge);
        self.clock += 1;
        self.order.insert(self.clock, id);
        let value = Value {
            bytes: value.to_vec(),
            touched: self.clock,
            settled,
        };
        self.values.insert(id, value);
        self.charged += charge;
    }
}

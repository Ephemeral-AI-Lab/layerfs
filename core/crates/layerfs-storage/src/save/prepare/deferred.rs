//! Whole-file objects whose delta base this Save has not published yet (#810).
//!
//! The similarity ring proposes, as the base of a whole-file object, the last
//! similar object this Save stored FULL; that one is often still pending. A
//! base is used only once a publication carries it, so the object used to
//! wait for a publication of its own: one per similar file. When a trial
//! against the base's kept bytes shows the PREFIX wins, the object is held here
//! instead, and selected after the wave's own publication carried every held
//! object's base. Its FULL record, made before the trial, waits with it, so it
//! is not made again (layerfs-project#544). Admission drains this cohort before
//! placing a dependent or using a held object as a declared predecessor.
//! Same-Save reads and exact reuse see held objects here.
use crate::encoding::EncodedRecord;
use layerfs_content::{FinalizedObject, ObjectId};
use std::collections::HashMap;

/// What one held object is charged besides its canonical bytes.
const ENTRY_CHARGE: usize = 96;

/// The base a held object waits for, and its own FULL record.
pub(crate) type Waiting = (ObjectId, EncodedRecord);

/// Held objects, each with the base it waits for, in arrival order, within a
/// bound of canonical bytes and charges. Their FULL records are not charged:
/// each is about as long as its canonical bytes at most.
pub(crate) struct Deferred {
    held: Vec<(FinalizedObject, Waiting)>,
    /// Where each held object is in `held`.
    places: HashMap<ObjectId, usize>,
    charged: usize,
    bound: usize,
}

impl Deferred {
    /// Empty, holding at most `bound` bytes and charges.
    pub(crate) fn new(bound: usize) -> Self {
        Self {
            held: Vec::new(),
            places: HashMap::new(),
            charged: 0,
            bound,
        }
    }

    /// Holds at most `bound` bytes and charges from now on; what is held stays.
    pub(crate) fn limit(&mut self, bound: usize) {
        self.bound = bound;
    }

    /// True when nothing is held.
    pub(crate) fn is_empty(&self) -> bool {
        self.held.is_empty()
    }

    /// False when the bound has no room for `object`, and the caller sends its
    /// base first.
    pub(crate) fn has_room(&self, object: &FinalizedObject) -> bool {
        self.charged + object.canonical_len() + ENTRY_CHARGE <= self.bound
    }

    /// Holds `object`, which has room, until a publication carried its base.
    pub(crate) fn hold(&mut self, object: &FinalizedObject, waiting: Waiting) {
        self.charged += object.canonical_len() + ENTRY_CHARGE;
        self.places.insert(object.id(), self.held.len());
        self.held.push((object.clone(), waiting));
    }

    /// The canonical bytes of held object `id`.
    pub(crate) fn canonical(&self, id: ObjectId) -> Option<&[u8]> {
        let place = *self.places.get(&id)?;
        Some(self.held[place].0.canonical())
    }

    /// True when `id` is held.
    pub(crate) fn holds(&self, id: ObjectId) -> bool {
        self.places.contains_key(&id)
    }

    /// Canonical bytes held.
    pub(crate) fn canonical_bytes(&self) -> u64 {
        self.held
            .iter()
            .map(|(object, _)| object.canonical_len() as u64)
            .sum()
    }

    /// The bases the held objects wait for, sorted and unique.
    pub(super) fn bases(&self) -> Vec<ObjectId> {
        let mut bases: Vec<ObjectId> = self.held.iter().map(|(_, (base, _))| *base).collect();
        bases.sort_unstable();
        bases.dedup();
        bases
    }

    /// Releases every held object, in arrival order.
    pub(super) fn take(&mut self) -> Vec<(FinalizedObject, Waiting)> {
        self.charged = 0;
        self.places.clear();
        std::mem::take(&mut self.held)
    }
}

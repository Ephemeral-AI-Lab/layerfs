//! Bounded accepted/pending ownership.
//!
//! A batch holds finalized canonical objects until a preparation wave can carry
//! them. Both the object count and the canonical byte total are bounded, so a
//! producer that outruns storage stops instead of growing the queue. A batch
//! slot releases only when its object is actually released.

use layerfs_content::{FinalizedObject, ObjectId};

use crate::error::{StorageError, StorageResult};
use crate::policy::StorageCapacities;

/// Bounded buffer of objects awaiting preparation.
#[derive(Debug)]
pub(crate) struct PendingBatch {
    objects: Vec<FinalizedObject>,
    canonical_bytes: u64,
    object_limit: usize,
    byte_limit: u64,
    /// The byte bound after a wave that shrank to half or less, and after any
    /// other ([`Self::follow`]).
    byte_limits: (u64, u64),
    /// The preparation waves the object bound ended (#346).
    pub(crate) object_bound_waves: u64,
    /// Those the byte bound ended.
    pub(crate) byte_bound_waves: u64,
    /// Those that were the batch the Save drained at its finish.
    pub(crate) finish_tail_waves: u64,
}

impl PendingBatch {
    /// Empty batch under the declared capacities.
    pub fn new(capacities: StorageCapacities) -> Self {
        Self {
            objects: Vec::new(),
            canonical_bytes: 0,
            object_limit: capacities.batch_objects,
            byte_limit: capacities.batch_bytes,
            byte_limits: (capacities.batch_bytes, capacities.batch_bytes),
            object_bound_waves: 0,
            byte_bound_waves: 0,
            finish_tail_waves: 0,
        }
    }

    /// Bounds later waves at `objects`, in place of the capacities' bound, and
    /// at `bytes` where that is less than theirs, as long as they shrink.
    pub fn limit(&mut self, objects: usize, bytes: u64) {
        self.object_limit = objects;
        self.byte_limit = self.byte_limit.min(bytes);
        self.byte_limits.0 = self.byte_limit;
    }

    /// Chooses the next wave's byte bound from what was just published:
    /// `canonical` bytes that take `stored`.
    pub fn follow(&mut self, canonical: u64, stored: u64) {
        if canonical > 0 {
            let (shrinking, other) = self.byte_limits;
            self.byte_limit = match stored <= canonical / 2 {
                true => shrinking,
                false => other,
            };
        }
    }

    /// True when no object is held.
    pub fn is_empty(&self) -> bool {
        self.objects.is_empty()
    }

    /// Canonical bytes currently held.
    pub fn canonical_bytes(&self) -> u64 {
        self.canonical_bytes
    }

    /// Accepts one object, returning the drained wave when a bound is reached.
    ///
    /// An object larger than the whole byte bound is still accepted into an empty
    /// batch: the declared singleton path must remain usable, and the producer
    /// pays for it because nothing else is held at that point.
    pub fn push(&mut self, object: FinalizedObject) -> StorageResult<Option<Vec<FinalizedObject>>> {
        let length = object.canonical_len() as u64;
        let object_bound = self.objects.len() >= self.object_limit;
        let byte_bound = self.canonical_bytes.saturating_add(length) > self.byte_limit;
        if !self.objects.is_empty() && (object_bound || byte_bound) {
            if object_bound {
                self.object_bound_waves += 1;
            } else {
                self.byte_bound_waves += 1;
            }
            let drained = std::mem::take(&mut self.objects);
            self.canonical_bytes = length;
            self.objects.push(object);
            return Ok(Some(drained));
        }
        self.canonical_bytes =
            self.canonical_bytes
                .checked_add(length)
                .ok_or(StorageError::CapacityExceeded {
                    what: "batch.canonical_bytes",
                    limit: self.byte_limit,
                    actual: u64::MAX,
                })?;
        self.objects.push(object);
        Ok(None)
    }

    /// Takes every held object at the Save's finish, releasing their
    /// allocations to the caller, and counts them as its tail wave when any
    /// is held. A bound's wave is taken by [`Self::push`] instead.
    pub fn drain_finish_tail(&mut self) -> Vec<FinalizedObject> {
        self.canonical_bytes = 0;
        if !self.objects.is_empty() {
            self.finish_tail_waves += 1;
        }
        std::mem::take(&mut self.objects)
    }

    /// Canonical bytes of the first held object with `id`, if it is still pending.
    ///
    /// A same-save read may resolve an identity that this operation has accepted
    /// but not yet prepared from this bounded state, without querying storage.
    pub fn pending_canonical(&self, id: ObjectId) -> Option<&[u8]> {
        self.objects
            .iter()
            .find(|object| object.id() == id)
            .map(FinalizedObject::canonical)
    }
}

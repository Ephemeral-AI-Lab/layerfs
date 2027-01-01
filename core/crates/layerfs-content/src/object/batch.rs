//! Ordered object demands grouped into bounded provider calls (#272).
//!
//! A reader pushes its demands in the order it consumes them; each names an
//! object and carries the caller's own data. The batcher holds a lookahead of
//! at most [`ReadBudget::ids`] distinct objects and [`ReadBudget::demands`]
//! demands, then serves it in calls:
//!
//! - when the lookahead names more than [`WAVE_OBJECTS`] objects it asks the
//!   provider for their canonical lengths once
//!   ([`AuthenticatedObjects::canonical_lengths`]) and cuts calls by exact
//!   bytes, at most [`ReadBudget::bytes`] each, which the provider checks
//!   before it fetches
//!   ([`AuthenticatedObjects::read_canonical_shared_batch_within`]);
//!   an object reported longer than that budget is refused before any call,
//!   and every returned object's length must equal the length reported;
//! - a provider that reports no lengths, and a lookahead of at most
//!   [`WAVE_OBJECTS`] objects, is served in waves of at most
//!   [`WAVE_OBJECTS`] objects and [`WAVE_DEMANDS`] demands, cut exactly where
//!   a wave read cuts them, so its calls are a wave read's calls, issued once
//!   per lookahead; once a provider reports none, the rest of the read
//!   streams in such waves.
//!
//! An object named again after its call is fetched again by a later call, as
//! a wave read does; within one call it is fetched once and every demand
//! borrows it. Demands carry their object's slot, so serving a call does no
//! search. The batcher knows nothing of what an object holds: decoding and
//! its checks are the consumer's ([`Served`]).

use std::collections::HashMap;
use std::sync::Arc;

use layerfs_telemetry::timer::{Active, TimingScope};

use crate::error::{ContentError, ContentResult};
use crate::object::{AuthenticatedObjects, ObjectId};

/// Distinct objects in one wave, when no lengths are known.
pub const WAVE_OBJECTS: usize = 32;
/// Demands one wave serves at most.
pub const WAVE_DEMANDS: usize = 4 * WAVE_OBJECTS;

/// Bounds of one read's lookahead and of each of its calls.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ReadBudget {
    /// Canonical bytes one call fetches at most.
    pub bytes: usize,
    /// Distinct objects one lookahead names, and one call fetches, at most.
    /// A lookahead names at least one more object than a wave, so a full
    /// one is always asked for lengths.
    pub ids: usize,
    /// Demands one lookahead holds at most; at least one wave's.
    pub demands: usize,
}

impl ReadBudget {
    /// A read that consumes everything it asks for: calls up to the byte
    /// ceiling of one wave of the largest chunks (32 x 32,789 B).
    pub const STREAM: Self = Self {
        bytes: WAVE_OBJECTS * 32_789,
        ids: 1_024,
        demands: 4_096,
    };
    /// A read that may stop early (the grep text window, its one user):
    /// with lengths and a lookahead of more than [`WAVE_OBJECTS`] objects it
    /// fetches at most 256 KiB past what it uses; otherwise it reads waves.
    pub const SMALL: Self = Self {
        bytes: 256 * 1024,
        ids: 256,
        demands: 1_024,
    };
}

/// Calls a read made through a batcher.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct BatchCounters {
    /// Length lookups asked, answered or not.
    pub lookups: u64,
    /// Objects those lookups named.
    pub looked_up: u64,
    /// Fetch calls issued.
    pub calls: u64,
    /// Objects those calls named.
    pub ids: u64,
    /// Most objects one call named.
    pub max_ids: u64,
    /// Most canonical bytes one call returned.
    pub max_bytes: u64,
}

/// The consumer of a batcher's calls.
pub trait Served<D> {
    /// Serves `demands` in order; each names its object's index in `objects`.
    fn serve(&mut self, objects: &[Arc<Vec<u8>>], demands: &[(usize, D)]) -> ContentResult<()>;
}

/// Ordered demands grouped into bounded calls; see the module documentation.
pub struct ObjectBatcher<'a, D> {
    reader: &'a dyn AuthenticatedObjects,
    budget: ReadBudget,
    /// `None` until a lookahead asked for lengths; `Some(false)` once the
    /// provider reported none, and the read streams in waves.
    sized: Option<bool>,
    ids: Vec<ObjectId>,
    /// Each held object's index, once more than one wave is held. Up to then
    /// `ids` is searched itself: comparing a wave's identities costs less than
    /// hashing one, and a read of one wave makes no map.
    slots: HashMap<ObjectId, usize>,
    demands: Vec<(usize, D)>,
    counters: BatchCounters,
}

impl<'a, D: Copy> ObjectBatcher<'a, D> {
    /// An empty batcher over `reader`.
    pub fn new(reader: &'a dyn AuthenticatedObjects, budget: ReadBudget) -> Self {
        Self {
            reader,
            budget,
            sized: None,
            ids: Vec::with_capacity(WAVE_OBJECTS),
            slots: HashMap::new(),
            demands: Vec::with_capacity(WAVE_OBJECTS),
            counters: BatchCounters::default(),
        }
    }

    /// The calls made so far.
    pub fn counters(&self) -> BatchCounters {
        self.counters
    }

    /// The objects and demands held before the next call.
    fn limits(&self) -> (usize, usize) {
        match self.sized {
            Some(false) => (WAVE_OBJECTS, WAVE_DEMANDS),
            _ => (
                self.budget.ids.max(WAVE_OBJECTS + 1),
                self.budget.demands.max(WAVE_DEMANDS),
            ),
        }
    }

    /// The index of `id` among the held objects.
    fn slot(&self, id: &ObjectId) -> Option<usize> {
        if self.ids.len() <= WAVE_OBJECTS {
            self.ids.iter().position(|held| held == id)
        } else {
            self.slots.get(id).copied()
        }
    }

    /// Holds `id`, which is not held yet, and returns its index.
    fn hold(&mut self, id: ObjectId) -> usize {
        let slot = self.ids.len();
        self.ids.push(id);
        if slot >= WAVE_OBJECTS {
            for at in self.slots.len()..=slot {
                self.slots.insert(self.ids[at], at);
            }
        }
        slot
    }

    /// Adds one demand of `id`; serves what is held when it is full.
    pub fn push(
        &mut self,
        id: ObjectId,
        demand: D,
        scope: &TimingScope<'_, Active>,
        out: &mut dyn Served<D>,
    ) -> ContentResult<()> {
        let slot = match self.slot(&id) {
            Some(slot) => slot,
            None => {
                while self.ids.len() >= self.limits().0 {
                    self.drain(true, scope, out)?;
                }
                self.hold(id)
            }
        };
        self.demands.push((slot, demand));
        if self.demands.len() >= self.limits().1 {
            self.drain(true, scope, out)?;
        }
        Ok(())
    }

    /// Serves every held demand.
    pub fn finish(
        &mut self,
        scope: &TimingScope<'_, Active>,
        out: &mut dyn Served<D>,
    ) -> ContentResult<()> {
        self.drain(false, scope, out)
    }

    /// Serves the held demands. When `more` demands may follow, a full
    /// lookahead served in waves keeps its last wave open, as a wave read
    /// keeps it.
    fn drain(
        &mut self,
        more: bool,
        scope: &TimingScope<'_, Active>,
        out: &mut dyn Served<D>,
    ) -> ContentResult<()> {
        let ids = std::mem::take(&mut self.ids);
        let demands = std::mem::take(&mut self.demands);
        self.slots.clear();
        if demands.is_empty() {
            return Ok(());
        }
        // A full wave is served whole; a full lookahead served in waves
        // keeps its open one.
        let lookahead = self.sized != Some(false);
        let mut lengths = None;
        if lookahead && ids.len() > WAVE_OBJECTS {
            self.counters.lookups = self.counters.lookups.saturating_add(1);
            self.counters.looked_up = self.counters.looked_up.saturating_add(ids.len() as u64);
            let reader = self.reader;
            lengths = scope
                .child("mapping.lengths")
                .run(|_| reader.canonical_lengths(&ids))?;
            if let Some(lengths) = &lengths {
                if lengths.len() != ids.len() {
                    return Err(ContentError::BatchCardinality {
                        requested: ids.len(),
                        returned: lengths.len(),
                    });
                }
                if let Some(&actual) = lengths.iter().find(|len| **len > self.budget.bytes) {
                    return Err(ContentError::ObjectLimitExceeded {
                        limit: self.budget.bytes,
                        actual,
                    });
                }
            }
            self.sized = Some(lengths.is_some());
        }
        let mut group = Group::new(ids.len(), demands.len());
        for (slot, demand) in demands {
            if !group.holds(slot) {
                let full = match &lengths {
                    Some(lengths) => {
                        !group.slots.is_empty()
                            && (group.slots.len() >= self.budget.ids.max(1)
                                || group.bytes.saturating_add(lengths[slot]) > self.budget.bytes)
                    }
                    None => group.slots.len() >= WAVE_OBJECTS,
                };
                if full {
                    self.call(&ids, lengths.as_deref(), &mut group, scope, out)?;
                }
                group.add(slot, lengths.as_ref().map_or(0, |lengths| lengths[slot]));
            }
            group.served.push((group.local[slot], demand));
            if lengths.is_none() && group.served.len() >= WAVE_DEMANDS {
                self.call(&ids, None, &mut group, scope, out)?;
            }
        }
        if group.served.is_empty() {
            return Ok(());
        }
        if more && lookahead && lengths.is_none() {
            // The open wave stays held: its slots are its own indices.
            self.ids = group.slots.iter().map(|slot| ids[*slot]).collect();
            self.demands = group.served;
            return Ok(());
        }
        self.call(&ids, lengths.as_deref(), &mut group, scope, out)
    }

    /// Fetches `group`'s objects in one call, checks them, serves its
    /// demands and empties it.
    fn call(
        &mut self,
        ids: &[ObjectId],
        lengths: Option<&[usize]>,
        group: &mut Group<D>,
        scope: &TimingScope<'_, Active>,
        out: &mut dyn Served<D>,
    ) -> ContentResult<()> {
        // A wave usually names consecutive lookahead slots. Later waves
        // can revisit earlier objects in a different order, even at full size.
        let start = group.slots[0];
        let range = start..start + group.slots.len();
        let gathered: Vec<_>;
        let wanted = if group.slots.iter().copied().eq(range.clone()) {
            &ids[range]
        } else {
            gathered = group.slots.iter().map(|slot| ids[*slot]).collect();
            &gathered
        };
        let payload = scope.child("mapping.payload");
        let values = match lengths {
            Some(_) => {
                self.reader
                    .read_canonical_shared_batch_within(wanted, group.bytes, payload)?
            }
            None => self
                .reader
                .read_canonical_shared_batch_scoped(wanted, payload)?,
        };
        if values.len() != wanted.len() {
            return Err(ContentError::BatchCardinality {
                requested: wanted.len(),
                returned: values.len(),
            });
        }
        let mut bytes = 0_usize;
        for (slot, value) in group.slots.iter().zip(&values) {
            if lengths.is_some_and(|lengths| lengths[*slot] != value.len()) {
                return Err(ContentError::InvalidRecord("canonical length"));
            }
            bytes = bytes.saturating_add(value.len());
        }
        let counters = &mut self.counters;
        counters.calls = counters.calls.saturating_add(1);
        counters.ids = counters.ids.saturating_add(wanted.len() as u64);
        counters.max_ids = counters.max_ids.max(wanted.len() as u64);
        counters.max_bytes = counters.max_bytes.max(bytes as u64);
        out.serve(&values, &group.served)?;
        group.clear();
        Ok(())
    }
}

/// The objects and demands of the call being cut.
struct Group<D> {
    /// Lookahead slots of its objects, in call order.
    slots: Vec<usize>,
    /// Each lookahead slot's index in the call, [`usize::MAX`] when absent.
    local: Vec<usize>,
    served: Vec<(usize, D)>,
    bytes: usize,
}

impl<D> Group<D> {
    fn new(slots: usize, demands: usize) -> Self {
        Self {
            slots: Vec::with_capacity(slots.min(WAVE_OBJECTS)),
            local: vec![usize::MAX; slots],
            served: Vec::with_capacity(demands.min(WAVE_DEMANDS)),
            bytes: 0,
        }
    }
    fn holds(&self, slot: usize) -> bool {
        self.local[slot] != usize::MAX
    }
    fn add(&mut self, slot: usize, bytes: usize) {
        self.local[slot] = self.slots.len();
        self.slots.push(slot);
        self.bytes = self.bytes.saturating_add(bytes);
    }
    fn clear(&mut self) {
        for slot in self.slots.drain(..) {
            self.local[slot] = usize::MAX;
        }
        self.served.clear();
        self.bytes = 0;
    }
}

//! Positive locator retention with bounded second-chance victim selection.
use super::hints::Hints;
use crate::{encoding::PackCache, location::LocatedObject, policy::READ_OBJECT_LIMIT, read::Fetch};
use layerfs_content::{ObjectId, ObjectRole};
use std::{cell::Cell, collections::BTreeMap, ops::Bound};

const SECOND_CHANCE: u8 = 1;
/// Pooled inode reads can rediscover the same ancestors in several waves.
const INODE_CHANCES: u8 = 3;
/// Hinted entries noted one by one, 8 KiB of ids. A file's chain has at most 50
/// of them; those of a demand that binds more are found by a scan.
const HINTED_IDS: usize = 256;
/// Locators an eviction looks at for a spent one before it takes the clock's.
const SPENT_PROBES: usize = 64;

struct Entry {
    row: LocatedObject,
    chances: Cell<u8>,
    /// Bound from a chain member (#758), not located authoritatively.
    hinted: bool,
    /// Its object is with a caller that keeps it ([`Fetch::spend_locators`]),
    /// and no demand has asked for it since.
    spent: Cell<bool>,
}
#[derive(Default)]
pub(crate) struct LocatorCache {
    entries: BTreeMap<ObjectId, Entry>,
    hand: Option<ObjectId>,
    prefer_inodes: bool,
    /// The entries bound as hinted since [`Self::remove_hinted`], as many as
    /// [`HINTED_IDS`], so that a demand removes them without a scan.
    hinted: Vec<ObjectId>,
    /// Entries that are spent, so an eviction looks for one only among enough.
    spent: Cell<u32>,
}
#[derive(Default)]
pub(crate) struct EvictionWork {
    pub(crate) removed: u64,
    pub(crate) probes: u64,
    pub(crate) second_chances: u64,
}
impl LocatorCache {
    pub(super) fn retain_inodes(&mut self) {
        self.prefer_inodes = true;
    }
    fn chances(&self, role: ObjectRole, hinted: bool) -> u8 {
        if self.prefer_inodes
            && !hinted
            && matches!(role, ObjectRole::InodeLeaf | ObjectRole::InodeBranch)
        {
            INODE_CHANCES
        } else {
            SECOND_CHANCE
        }
    }
    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }
    pub(crate) fn get(&self, id: &ObjectId) -> Option<&LocatedObject> {
        let entry = self.entries.get(id)?;
        let minimum = self.chances(entry.row.location.role, entry.hinted);
        entry.chances.set(entry.chances.get().max(minimum));
        self.mark_spent(entry, false);
        Some(&entry.row)
    }
    pub(crate) fn contains_key(&self, id: &ObjectId) -> bool {
        self.get(id).is_some()
    }
    fn mark_spent(&self, entry: &Entry, spent: bool) {
        if entry.spent.replace(spent) != spent {
            let count = self.spent.get();
            self.spent.set(if spent { count + 1 } else { count - 1 });
        }
    }
    /// Presence only: unlike [`Self::contains_key`], sets no referenced bit,
    /// so the second-chance order is left as it was.
    pub(crate) fn holds(&self, id: &ObjectId) -> bool {
        self.entries.contains_key(id)
    }
    pub(crate) fn remove(&mut self, id: &ObjectId) {
        if let Some(entry) = self.entries.remove(id) {
            self.mark_spent(&entry, false);
        }
    }
    pub(crate) fn clear(&mut self) {
        self.entries.clear();
        self.hand = None;
        self.hinted.clear();
        self.spent.set(0);
    }
    pub(crate) fn insert_as(&mut self, id: ObjectId, row: LocatedObject, hinted: bool) {
        let chances = Cell::new(self.chances(row.location.role, hinted));
        let entry = Entry {
            row,
            chances,
            hinted,
            spent: Cell::new(false),
        };
        if let Some(old) = self.entries.insert(id, entry) {
            self.mark_spent(&old, false);
        }
        if hinted && self.hinted.len() < HINTED_IDS {
            self.hinted.push(id);
        }
    }
    /// A locator located or published authoritatively, without touching recency.
    pub(crate) fn authoritative(&self, id: &ObjectId) -> Option<LocatedObject> {
        self.entries
            .get(id)
            .filter(|entry| !entry.hinted)
            .map(|entry| entry.row)
    }
    pub(crate) fn is_hinted(&self, id: &ObjectId) -> bool {
        self.entries.get(id).is_some_and(|entry| entry.hinted)
    }
    /// Removes every hinted locator; returns how many there were.
    pub(crate) fn remove_hinted(&mut self) -> usize {
        let before = self.entries.len();
        let noted = std::mem::take(&mut self.hinted);
        if noted.len() == HINTED_IDS {
            let spent = &self.spent;
            self.entries.retain(|_, entry| {
                let gone = entry.hinted && entry.spent.get();
                spent.set(spent.get() - u32::from(gone));
                !entry.hinted
            });
            return before - self.entries.len();
        }
        for id in &noted {
            // One located or evicted since is not hinted any more.
            if self.is_hinted(id) {
                self.remove(id);
            }
        }
        before - self.entries.len()
    }
    /// Fixed/live field bytes beyond the original map and LocatedObject values.
    /// BTree node capacity and allocator overhead are not included in this count.
    pub(crate) fn bookkeeping_bytes(&self) -> usize {
        std::mem::size_of::<Self>() - std::mem::size_of::<BTreeMap<ObjectId, LocatedObject>>()
            + self.len() * (std::mem::size_of::<Entry>() - std::mem::size_of::<LocatedObject>())
            + self.hinted.capacity() * std::mem::size_of::<ObjectId>()
    }
    /// Evicts until `needed` more entries fit. `protected` is sorted: each
    /// probe searches it, so a demand larger than the cache costs a probe a
    /// logarithmic search, not a scan of the whole demand.
    pub(crate) fn make_room(&mut self, needed: usize, protected: &[ObjectId]) -> EvictionWork {
        let mut work = EvictionWork::default();
        while self.len().saturating_add(needed) > READ_OBJECT_LIMIT {
            if !self.evict_spent(protected, &mut work) && !self.evict_one(protected, &mut work) {
                break;
            }
        }
        work
    }
    /// Takes a spent locator from near the clock's hand, if at least one in
    /// [`SPENT_PROBES`] is spent. The others keep their passes.
    fn evict_spent(&mut self, protected: &[ObjectId], work: &mut EvictionWork) -> bool {
        if self.spent.get() as usize * SPENT_PROBES < self.len() {
            return false;
        }
        let after = self.hand.map_or(Bound::Unbounded, Bound::Excluded);
        let onward = self.entries.range((after, Bound::Unbounded));
        let found = (onward.chain(&self.entries).take(SPENT_PROBES)).find(|(id, entry)| {
            work.probes += 1;
            entry.spent.get() && protected.binary_search(id).is_err()
        });
        let Some(id) = found.map(|(id, _)| *id) else {
            return false;
        };
        self.hand = Some(id);
        self.remove(&id);
        work.removed += 1;
        true
    }
    fn evict_one(&mut self, protected: &[ObjectId], work: &mut EvictionWork) -> bool {
        // Every unprotected entry can be evicted within this many revolutions.
        // If all entries are protected, the existing oversized-frontier guard acts.
        let chances = if self.prefer_inodes {
            INODE_CHANCES
        } else {
            SECOND_CHANCE
        };
        for _ in 0..self.len().saturating_mul(usize::from(chances) + 1) {
            let next = self
                .hand
                .and_then(|hand| {
                    self.entries
                        .range((Bound::Excluded(hand), Bound::Unbounded))
                        .next()
                        .map(|(id, _)| *id)
                })
                .or_else(|| self.entries.first_key_value().map(|(id, _)| *id));
            let Some(id) = next else {
                return false;
            };
            self.hand = Some(id);
            work.probes += 1;
            if protected.binary_search(&id).is_ok() {
                continue;
            }
            let credit = &self.entries[&id].chances;
            let old = credit.get();
            if old != 0 {
                credit.set(old - 1);
                work.second_chances += 1;
                continue;
            }
            self.remove(&id);
            work.removed += 1;
            return true;
        }
        false
    }
}
impl Hints {
    /// Makes room for `coming` chains. A located file keeps its chain, since
    /// without it its bases would be read level by level and pack by pack. So
    /// there may be 1,024 chains more than locators before those whose locator
    /// is gone are looked for and dropped.
    pub(super) fn make_room(&mut self, coming: usize, locators: &LocatorCache) {
        let most = READ_OBJECT_LIMIT / 4 * 5;
        if self.chains.len() + coming > most {
            self.chains.retain(|root, _| locators.holds(root));
        }
        if self.chains.len() + coming > most {
            self.chains.clear();
        }
    }
}
impl Fetch {
    /// Drops the locators of the chunks `ids`, which came with their locate
    /// and would again. Kept, they are allocated after the chunks and stay when
    /// those go, so the end of the heap could not be given back. Not a chunk's
    /// whose group `packs` holds: see [`Self::spend_locators`].
    pub(crate) fn drop_carried<'a>(
        &self,
        ids: impl Iterator<Item = &'a ObjectId>,
        packs: &PackCache,
    ) {
        let mut cache = self.locators.borrow_mut();
        for id in ids {
            let at = cache.entries.get(id).map(|entry| entry.row.location);
            if at.is_some_and(|at| packs.held(at.pack_id, at.group_number).is_none()) {
                cache.remove(id);
            }
        }
    }
    /// A mount's demand answered `ids`, whose bytes its own cache keeps: when
    /// room is needed their locators go first, so those a listing located for
    /// the files read next stay. Not a chunk's whose group `packs` holds: with
    /// both, the same part of the file is read again without the Store.
    pub(crate) fn spend_locators(&self, ids: &[ObjectId], packs: &PackCache) {
        let cache = self.locators.borrow();
        for entry in ids.iter().filter_map(|id| cache.entries.get(id)) {
            let at = entry.row.location;
            if at.role == ObjectRole::Chunk && packs.held(at.pack_id, at.group_number).is_some() {
                continue;
            }
            entry.chances.set(0);
            cache.mark_spent(entry, true);
        }
    }
}

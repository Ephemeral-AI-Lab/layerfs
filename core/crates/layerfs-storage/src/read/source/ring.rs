//! Locators of the similarity ring's FULL files, for the Save that proposes
//! them as bases (#414).
//!
//! A ring proposal names a FULL whole file stored by this Save or an earlier
//! one, long after its wave: one locate of one id each, about 4,500 of one
//! large Commit's 6,217. While a Save is open, each FULL file it admitted to
//! the ring is kept here when its publication is acknowledged
//! (`Fetch::keep_ring_winners`), one row per ring slot, so the newest
//! [`SAVE_RING_LOCATORS`] are always here; the ring's entries of earlier
//! Saves (up to 8,191) are located once, together, in pages of
//! [`FILL_PAGE`] ids (`Fetch::fill_ring`), once the Save has located as
//! many proposals alone as the fill has pages (`Fetch::ring_fill_due`): a
//! Commit with few ring proposals sends what main sends, and one with more
//! never more than twice main's statements before the fill answers the
//! rest. A row is the Store's winner, read the same way as
//! the window's (`window.rs`), never put in the shared locator cache until
//! a demand takes it; a lost or invalidated id leaves. Everything is
//! dropped when the Save ends, so nothing outlives a catalog the Save held.
use super::fetch::Fetch;
use crate::{
    error::StorageResult,
    location::LocatedObject,
    policy::{READ_OBJECT_LIMIT, SAVE_RING_LOCATORS},
};
use layerfs_content::ObjectId;
use std::collections::{BTreeSet, HashMap};

#[derive(Default)]
pub(crate) struct Ring {
    open: bool,
    /// The earlier Saves' entries were located (or there were none).
    filled: bool,
    /// Ring proposals located alone while the fill waited.
    misses: u64,
    slots: Vec<Option<LocatedObject>>,
    index: HashMap<ObjectId, u16>,
    next: usize,
    hits: u64,
    filled_ids: u64,
    peak_bytes: u64,
}
/// Ids a fill locates in one statement: half a cache, so the cache keeps
/// every row it locates.
const FILL_PAGE: usize = READ_OBJECT_LIMIT / 2;
const _: () = assert!(SAVE_RING_LOCATORS <= u16::MAX as usize);
impl Ring {
    fn keep(&mut self, row: LocatedObject) {
        let id = row.location.object_id;
        if let Some(at) = self.index.get(&id) {
            self.slots[*at as usize] = Some(row);
            return;
        }
        if self.slots.is_empty() {
            self.slots = vec![None; SAVE_RING_LOCATORS];
        }
        let at = self.next;
        if let Some(old) = self.slots[at].replace(row) {
            self.index.remove(&old.location.object_id);
        }
        self.index.insert(id, at as u16);
        self.next = (at + 1) % SAVE_RING_LOCATORS;
        let bytes = self.slots.capacity() * std::mem::size_of::<Option<LocatedObject>>()
            + super::window::table_bytes::<(ObjectId, u16)>(self.index.capacity());
        self.peak_bytes = self.peak_bytes.max(bytes as u64);
    }
    fn get(&self, id: &ObjectId) -> Option<LocatedObject> {
        self.slots[*self.index.get(id)? as usize]
    }
}

impl Fetch {
    pub(super) fn open_ring(&self) {
        *self.ring.borrow_mut() = Ring {
            open: true,
            ..Ring::default()
        };
    }
    /// Drops the ring locators; returns their hits, the earlier entries
    /// located, and the peak bytes they allocated.
    pub(crate) fn close_ring(&self) -> (u64, u64, u64) {
        let ring = std::mem::take(&mut *self.ring.borrow_mut());
        (ring.hits, ring.filled_ids, ring.peak_bytes)
    }
    /// After an acknowledged publication: keeps the winners of the non-lost
    /// FULL files it admitted to the ring.
    pub(crate) fn keep_ring_winners(
        &self,
        batch: &crate::port::Publication,
        lost: &BTreeSet<ObjectId>,
    ) {
        let mut ring = self.ring.borrow_mut();
        if !ring.open || batch.signatures.is_empty() {
            return;
        }
        let indexed: BTreeSet<_> = batch.signatures.iter().map(|row| row.object_id).collect();
        for row in &batch.objects {
            if row.role != layerfs_content::ObjectRole::WholeFile
                || row.base.is_some()
                || !indexed.contains(&row.object_id)
                || lost.contains(&row.object_id)
            {
                continue;
            }
            let pack = batch.packs.iter().map(|pack| pack.info());
            if let Some(pack) = pack.clone().find(|info| info.pack_id == row.pack_id) {
                ring.keep(LocatedObject {
                    location: *row,
                    pack,
                });
            }
        }
    }
    /// Locates, once a Save, the ring entries earlier Saves admitted that
    /// the ring locators lack (`ids`, which the caller does not hold),
    /// keeping their rows here and none in the shared cache.
    pub(crate) fn fill_ring(&self, ids: &[ObjectId]) -> StorageResult<()> {
        {
            let mut ring = self.ring.borrow_mut();
            if !ring.open || ring.filled {
                return Ok(());
            }
            ring.filled = true;
        }
        let wanted: Vec<_> = ids
            .iter()
            .filter(|id| !self.ring_holds(id))
            .copied()
            .collect();
        for page in wanted.chunks(FILL_PAGE) {
            let cached: Vec<bool> = {
                let cache = self.locators.borrow();
                page.iter().map(|id| cache.holds(id)).collect()
            };
            self.locate(page)?;
            let mut cache = self.locators.borrow_mut();
            let mut ring = self.ring.borrow_mut();
            for (id, cached) in page.iter().zip(cached) {
                if let Some(row) = cache.get(id).copied() {
                    ring.keep(row);
                    ring.filled_ids += 1;
                    if !cached {
                        cache.remove(id);
                    }
                }
            }
        }
        Ok(())
    }
    /// Takes the ids the ring locators hold out of `missing`, their rows
    /// appended to `rows`.
    pub(super) fn ring_locations(
        &self,
        missing: &mut BTreeSet<ObjectId>,
        rows: &mut Vec<LocatedObject>,
    ) {
        let mut ring = self.ring.borrow_mut();
        if ring.index.is_empty() {
            return;
        }
        let found: Vec<_> = missing.iter().filter_map(|id| ring.get(id)).collect();
        ring.hits += found.len() as u64;
        for row in found {
            missing.remove(&row.location.object_id);
            rows.push(row);
        }
    }
    /// Whether a proposal of `id` would send a locate that the one fill of
    /// the ring's earlier entries should take instead: the open Save has
    /// not filled them yet, nothing it holds answers `id`, and the provider
    /// locates many ids in one statement (a provider without batched reads
    /// would spend a statement on each page of a few ids).
    pub(crate) fn ring_needs_fill(&self, id: &ObjectId) -> bool {
        {
            let ring = self.ring.borrow();
            if !ring.open || ring.filled || !self.metadata.batched_chain_reads() {
                return false;
            }
        }
        !self.locators.borrow().holds(id)
            && !self.absent.borrow().contains(id)
            && !self.window_holds(id)
    }
    /// Whether the one fill of `entries` earlier ring entries is due, at a
    /// ring proposal that would locate ([`Self::ring_needs_fill`]): only
    /// after the Save located as many proposals alone as the fill has pages.
    /// A proposal that is not due is located alone, as main locates it.
    pub(crate) fn ring_fill_due(&self, entries: usize) -> bool {
        let mut ring = self.ring.borrow_mut();
        ring.misses += 1;
        ring.misses > entries.div_ceil(FILL_PAGE) as u64
    }
    /// Whether the ring locators hold `id`.
    pub(crate) fn ring_holds(&self, id: &ObjectId) -> bool {
        self.ring.borrow().index.contains_key(id)
    }
    pub(super) fn ring_forget(&self, id: &ObjectId) {
        let mut ring = self.ring.borrow_mut();
        if let Some(at) = ring.index.remove(id) {
            ring.slots[at as usize] = None;
        }
    }
}

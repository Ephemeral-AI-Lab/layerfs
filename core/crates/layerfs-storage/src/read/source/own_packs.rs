//! The packs a Save published, kept for its own later reads (#414).
//!
//! A Save's ring proposals name FULL files it stored earlier, and selection
//! reads the base's pack for its chain cost; its pooled-leaf, program-page
//! and verified bases name its own earlier metadata. While a Save is open,
//! every acknowledged metadata pack it published, and each WholeFile-lane
//! pack holding a FULL file it admitted to the ring, stays here as the
//! publication's own `Arc` (nothing is copied), least recently used dropped
//! first past [`SAVE_OWN_PACK_BYTES`]. Chunk-lane packs stay out: no Save
//! proposes a chunk it just wrote. A pack is served as the published bodies
//! are (`Fetch::published_body`), and everything is dropped when the Save
//! ends.
//!
//! A dropped pack goes to the Save's spill when the handle has one
//! ([`crate::port::PackSpills`], a private file on the local disk of the
//! process doing the Save). The Save decides once, at the first pack it
//! drops, whether it spills (`PackSpills::open`: the folder is there and
//! its disk has room); a Save that does not reads dropped packs from the
//! Store as before, counted `spill_off`. A spilling Save writes each pack
//! it drops once (pack bytes never change; written on the Save thread, a
//! local insert) until a bound: [`crate::policy::SAVE_SPILL_BYTES`] or
//! [`crate::policy::SAVE_SPILL_PACKS`] of its own, or
//! [`crate::policy::SPILL_PROCESS_BYTES`] of every Save's spill in the
//! process. Past a bound it spills no more packs and still serves those it
//! spilled. A read of a spilled pack is answered from the spill,
//! authenticated against the pack's descriptor as a Store reply is (length
//! and SHA-256; nothing is hashed when it is written), and kept in memory
//! again. Every refused spill call, and a record that is missing or does
//! not authenticate (`Integrity`), fails the Save: there is no switch to
//! Store reads on an error. A pack neither kept nor spilled is read from
//! the Store and kept again (a popular ring base is proposed many times).
//! The spill goes with the Save however it ends; it holds only
//! acknowledged published packs, as memory does.
//!
//! The Store pack reads the Save still makes are counted by site, origin,
//! lane, repeat and age (`OwnPacksProfile`).
use super::fetch::Fetch;
use crate::{
    error::{StorageError, StorageResult},
    location::{PackDomain, PackInfo},
    pack::layout::{self, PackLane},
    policy::{SAVE_OWN_PACK_BYTES, SAVE_SPILL_PACKS},
    port::{PackSpill, PackSpills, PersistedPack},
    save::OwnPacksProfile,
};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::Arc,
};

/// Upper ends of the age buckets, in packs the Save published since.
const AGES: [u64; 5] = [64, 256, 1_024, 4_096, 16_384];
/// Own packs whose lane and order are noted for the counters, and Store
/// reads remembered to count repeats: two tables of at most 131,072
/// buckets, about 4 MiB together.
const NOTED: usize = 65_536;

#[derive(Default)]
pub(crate) struct OwnPacks {
    open: bool,
    /// Each kept pack with the stamp of its last use.
    bodies: HashMap<i64, (u64, PackInfo, Arc<Vec<u8>>)>,
    /// Stamps in use order; a stamp the map no longer holds is skipped.
    order: VecDeque<(u64, i64)>,
    stamp: u64,
    bytes: usize,
    /// Each pack the Save published: its order and lane.
    published: HashMap<i64, (u64, u8)>,
    count: u64,
    read: HashSet<i64>,
    /// Whether the Save has decided to spill or not (at its first drop).
    spill_decided: bool,
    /// The Save's spill, when it decided to spill.
    spill: Option<Box<dyn PackSpill>>,
    /// The packs in it with their descriptors: at most
    /// [`SAVE_SPILL_PACKS`], about 5 MiB of table.
    spilled: HashMap<i64, PackInfo>,
    spill_bytes: usize,
    /// The spill reached a bound and takes no more packs.
    spill_full: bool,
    profile: OwnPacksProfile,
}
fn lane_index(lane: PackLane) -> u8 {
    match lane {
        PackLane::Ordinary => 0,
        PackLane::Chunk => 1,
        PackLane::WholeFile => 2,
        PackLane::Singleton => 3,
    }
}
fn age_bucket(age: u64) -> usize {
    AGES.iter().position(|end| age < *end).unwrap_or(AGES.len())
}
impl OwnPacks {
    fn age(&self, id: i64) -> Option<(usize, u8)> {
        let (order, lane) = self.published.get(&id)?;
        Some((age_bucket(self.count - order), *lane))
    }
    /// Marks pack `id` used now.
    fn touch(&mut self, id: i64) {
        self.stamp += 1;
        let stamp = self.stamp;
        if let Some(kept) = self.bodies.get_mut(&id) {
            kept.0 = stamp;
            self.order.push_back((stamp, id));
        }
        // Stale stamps are dropped once they outnumber the packs.
        if self.order.len() > 4 * self.bodies.len() + 64 {
            let bodies = &self.bodies;
            self.order
                .retain(|(stamp, id)| bodies.get(id).is_some_and(|kept| kept.0 == *stamp));
        }
    }
    fn keep(
        &mut self,
        info: PackInfo,
        body: &Arc<Vec<u8>>,
        spills: Option<&dyn PackSpills>,
    ) -> StorageResult<()> {
        if body.len() > SAVE_OWN_PACK_BYTES || self.bodies.contains_key(&info.pack_id) {
            return Ok(());
        }
        while self.bytes + body.len() > SAVE_OWN_PACK_BYTES {
            let Some((stamp, old)) = self.order.pop_front() else {
                break;
            };
            if self.bodies.get(&old).is_some_and(|kept| kept.0 == stamp) {
                if let Some((_, old_info, old)) = self.bodies.remove(&old) {
                    self.bytes -= old.len();
                    self.profile.dropped += 1;
                    self.spill(old_info, &old, spills)?;
                }
            }
        }
        self.bodies.insert(info.pack_id, (0, info, body.clone()));
        self.touch(info.pack_id);
        self.bytes += body.len();
        self.profile.kept += 1;
        self.profile.kept_bytes += body.len() as u64;
        self.profile.peak_bytes = self.profile.peak_bytes.max(self.bytes as u64);
        Ok(())
    }
    /// Writes a pack dropped from memory to the spill, once, deciding at
    /// the first drop whether this Save spills.
    fn spill(
        &mut self,
        info: PackInfo,
        body: &[u8],
        spills: Option<&dyn PackSpills>,
    ) -> StorageResult<()> {
        let Some(spills) = spills else {
            return Ok(());
        };
        if !self.spill_decided {
            self.spill_decided = true;
            self.spill = spills.open()?;
            if self.spill.is_none() {
                self.profile.spill_off += 1;
            }
        }
        let Some(spill) = self.spill.as_mut() else {
            return Ok(());
        };
        if self.spill_full || self.spilled.contains_key(&info.pack_id) {
            return Ok(());
        }
        // A bound, not an error: no more packs go in; those in it serve on.
        if self.spill_bytes + body.len() > spills.limit()
            || self.spilled.len() >= SAVE_SPILL_PACKS
            || !spill.put(info.pack_id, body)?
        {
            self.spill_full = true;
            self.profile.spill_over += 1;
            return Ok(());
        }
        self.spilled.insert(info.pack_id, info);
        self.spill_bytes += body.len();
        self.profile.spilled += 1;
        self.profile.spilled_bytes += body.len() as u64;
        self.profile.spill_peak_bytes = self.profile.spill_peak_bytes.max(self.spill_bytes as u64);
        Ok(())
    }
}

impl Fetch {
    /// Starts keeping the packs of a Save that starts on this handle.
    pub(crate) fn open_own_packs(&self) {
        *self.own.borrow_mut() = OwnPacks {
            open: true,
            ..OwnPacks::default()
        };
    }
    /// Drops the kept packs and the spill, and returns the Save's counts.
    pub(crate) fn close_own_packs(&self) -> OwnPacksProfile {
        std::mem::take(&mut *self.own.borrow_mut()).profile
    }
    /// After an acknowledged publication: keeps its metadata packs and the
    /// WholeFile-lane packs that hold a FULL file it admitted to the
    /// similarity ring (only those are proposed as bases; a pack read back
    /// is kept again whatever it holds), and notes every pack's lane and
    /// order. A FULL file this Save lost keeps no pack: no locator names it.
    pub(super) fn keep_own_packs(
        &self,
        batch: &crate::port::Publication,
        lost: &std::collections::BTreeSet<layerfs_content::ObjectId>,
    ) -> StorageResult<()> {
        let mut own = self.own.borrow_mut();
        if !own.open {
            return Ok(());
        }
        let spills = self.spills.as_deref();
        let indexed: std::collections::BTreeSet<_> =
            batch.signatures.iter().map(|row| row.object_id).collect();
        let ring: HashSet<i64> = batch
            .objects
            .iter()
            .filter(|row| {
                row.base.is_none()
                    && indexed.contains(&row.object_id)
                    && !lost.contains(&row.object_id)
            })
            .map(|row| row.pack_id)
            .collect();
        for pack in &batch.packs {
            let info = pack.info();
            let lane = layout::parse_header(pack.body())?.lane;
            own.count += 1;
            if own.published.len() < NOTED {
                let order = own.count;
                own.published
                    .insert(info.pack_id, (order, lane_index(lane)));
            }
            if info.domain == PackDomain::Metadata
                || matches!(lane, PackLane::WholeFile) && ring.contains(&info.pack_id)
            {
                own.keep(info, pack.body(), spills)?;
            }
        }
        Ok(())
    }
    /// A kept pack of the open Save, counted as a hit: from memory, else
    /// from the spill, authenticated and kept in memory again.
    pub(super) fn own_body(&self, id: i64) -> StorageResult<Option<(PackInfo, Arc<Vec<u8>>)>> {
        let mut own = self.own.borrow_mut();
        if let Some((_, info, body)) = own.bodies.get(&id).cloned() {
            own.touch(id);
            own.profile.hits += 1;
            if let Some((age, _)) = own.age(id) {
                own.profile.hit_ages[age] += 1;
            }
            return Ok(Some((info, body)));
        }
        let Some(info) = own.spilled.get(&id).copied() else {
            return Ok(None);
        };
        // Only a spilling Save lists packs as spilled. A record that is gone
        // or damaged fails as a bad Store reply does.
        let read = match own.spill.as_mut() {
            Some(spill) => spill.get(id)?,
            None => None,
        };
        let Some(body) = read else {
            return Err(StorageError::Integrity("spilled pack"));
        };
        let (info, body) = PersistedPack::authenticate(info, body)
            .map_err(|_| StorageError::Integrity("spilled pack"))?
            .into_parts();
        own.profile.spill_hits += 1;
        own.profile.spill_read_bytes += body.len() as u64;
        let body = Arc::new(body);
        own.keep(info, &body, self.spills.as_deref())?;
        Ok(Some((info, body)))
    }
    /// A whole pack the open Save published and read back from the Store:
    /// kept again if it is of a kept lane.
    pub(super) fn keep_read_pack(&self, info: PackInfo, body: &[u8]) -> StorageResult<()> {
        let mut own = self.own.borrow_mut();
        if own.open
            && own
                .published
                .get(&info.pack_id)
                .is_some_and(|(_, lane)| *lane == 0 || *lane == 2)
        {
            own.keep(info, &Arc::new(body.to_vec()), self.spills.as_deref())?;
            own.profile.kept_again += 1;
        }
        Ok(())
    }
    /// Whether [`Self::own_body`] would answer pack `id` from memory.
    pub(super) fn own_holds(&self, id: i64) -> bool {
        self.own.borrow().bodies.contains_key(&id)
    }
    /// The packs [`Self::own_body`] would answer from memory, for a joined
    /// locate's resident list (at most [`SAVE_OWN_PACK_BYTES`] of packs).
    /// Spilled packs are not listed, nor reported by `published_has`: a
    /// resident list of up to [`SAVE_SPILL_PACKS`] ids would ride on every
    /// locate. A joined reply or a planned page read may return a spilled
    /// metadata pack from the Store, admitted as any Store reply (the same
    /// bytes); the 19 GB bench made none.
    pub(super) fn own_ids(&self) -> Vec<i64> {
        self.own.borrow().bodies.keys().copied().collect()
    }
    /// One Store pack read of `ids`, counted while a Save is open.
    pub(super) fn note_pack_read(&self, ids: &[i64]) {
        let mut own = self.own.borrow_mut();
        if !own.open {
            return;
        }
        let site = self.site.get();
        own.profile.sites.note(site, ids.len());
        for id in ids {
            if own.read.contains(id) {
                own.profile.repeats += 1;
            } else if own.read.len() < NOTED {
                own.read.insert(*id);
            }
            match own.age(*id) {
                Some((age, lane)) => {
                    own.profile.own_reads[lane as usize] += 1;
                    own.profile.read_ages[age] += 1;
                }
                None => own.profile.other_reads += 1,
            }
        }
    }
}

//! Contents of many files at once, as cheaply as the format allows (first scan, layerfs-project#461).
//!
//! [`Scan`] takes the objects a walk will want next, in its order, and hands
//! each one's payload on as soon as it is rebuilt. It differs from
//! [`super::objects::ReadState::read_each`] in what it does not do: it reads
//! records and not packs, rebuilds a base once for all its children of one
//! window and allocates nothing for an object. It makes every check that the
//! other readers make of a pack's front, a group's directory, a record, a frame
//! and a chain, with their functions. It never serves a Save.
use super::{objects::duplicate, source::fetch::bad_position, window_records::SAME};
use crate::{
    encoding::codec::DecompressionWorkspace,
    encoding::delta::record,
    encoding::{limits, PackCache},
    error::{StorageError, StorageResult},
    location::ObjectLocation,
    pack::layout::PackLane,
    policy::StorageCapacities,
    storage::Storage,
};
use layerfs_content::{object::IdentityMap, ObjectId, ObjectRole};
use std::time::Instant;

/// Canonical bytes of one window's files. It bounds the stored records held.
pub const WINDOW_BYTES: usize = 1024 * 1024;
/// Canonical bytes of the objects a window keeps because another needs them.
pub const KEPT_BYTES: usize = 1024 * 1024;
/// Records less than this apart in a pack are read in one piece.
pub(super) const GAP: usize = 4096;
/// Room before a payload for what its hash covers first.
pub(super) const FRONT: usize = 64;
pub(super) const NONE: u32 = u32::MAX;
/// An item that has not failed.
pub(super) const SOUND: u32 = u32::MAX;
/// An item that is not stored.
pub(super) const ABSENT: u32 = u32::MAX - 1;
/// An item whose record was not read, or not yet: the window's first failure.
pub(super) const UNREAD: u32 = 0;

/// Where an object is stored, as a locate or a length answer gave it: 24 bytes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Place {
    /// The pack.
    pub pack: i64,
    /// Canonical length.
    pub canonical: u32,
    /// Group in the pack.
    pub group: u16,
    /// Record in the group.
    pub record: u16,
    /// Role: a whole file or a chunk.
    pub role: ObjectRole,
}
impl Place {
    /// Bytes of the file or chunk.
    pub fn payload_length(&self) -> StorageResult<usize> {
        let over = match self.role {
            ObjectRole::WholeFile => crate::policy::WHOLE_FILE_CANONICAL_OVERHEAD,
            ObjectRole::Chunk => 21,
            _ => return Err(integrity("scan role")),
        };
        (self.canonical as usize)
            .checked_sub(over)
            .filter(|length| *length > 0)
            .ok_or(integrity("scan length"))
    }
    /// A number too large for its field stays out of bounds ([`Self::sound`]).
    fn of(row: &ObjectLocation) -> Self {
        let short = |number: usize| u16::try_from(number).unwrap_or(u16::MAX);
        Self {
            pack: row.pack_id,
            canonical: u32::try_from(row.canonical_length).unwrap_or(u32::MAX),
            group: short(row.group_number),
            record: short(row.record_number),
            role: row.role,
        }
    }
    /// The bounds of a row, as for every reader.
    pub(super) fn sound(&self) -> StorageResult<()> {
        let (group, record) = (usize::from(self.group), usize::from(self.record));
        match self.pack <= 0 || bad_position(group, record, self.canonical as usize) {
            true => Err(integrity("port locator")),
            false => Ok(()),
        }
    }
}

/// What a scan did, for benches and diagnostics.
#[derive(Clone, Copy, Debug, Default)]
pub struct ScanWork {
    /// Windows.
    pub windows: u64,
    /// Calls to the Store: id lookups, and visits of packs.
    pub calls: u64,
    /// Ids looked up in the Store.
    pub located: u64,
    /// Packs opened.
    pub packs: u64,
    /// Offset reads.
    pub reads: u64,
    /// Bytes read from packs.
    pub read_bytes: u64,
    /// Objects rebuilt.
    pub rebuilt: u64,
    /// Bytes of them.
    pub rebuilt_bytes: u64,
    /// Objects hashed.
    pub hashed: u64,
    /// Bytes hashed.
    pub hashed_bytes: u64,
    /// Wall time in id lookups, the session's turn included.
    pub locate_ns: u64,
    /// Wall time in pack reads, the session's turn included.
    pub read_ns: u64,
    /// The longest single call to the Store.
    pub longest_ns: u64,
    /// Wall time in zstd.
    pub unzip_ns: u64,
    /// Wall time in BLAKE3.
    pub hash_ns: u64,
    /// Wall time in copies of payloads.
    pub copy_ns: u64,
    /// Wall time in the caller's `take`.
    pub take_ns: u64,
    /// Most bytes of payloads kept for others in one window.
    pub kept_peak: u64,
    /// Most bytes of stored records held in one window.
    pub records_peak: u64,
}

impl ScanWork {
    fn located_in(&mut self, started: Instant) {
        let took = nanos(started);
        self.locate_ns += took;
        self.longest_ns = self.longest_ns.max(took);
    }
}

pub(super) fn nanos(since: Instant) -> u64 {
    since.elapsed().as_nanos() as u64
}

pub(super) struct Item {
    pub(super) id: ObjectId,
    pub(super) place: Option<Place>,
    /// The first position of the window that needs it.
    pub(super) slot: u32,
    pub(super) tag: u8,
    pub(super) lane: PackLane,
    pub(super) base: u32,
    /// Its frame in `records`.
    pub(super) at: u32,
    pub(super) len: u32,
    /// Its whole record's bytes.
    pub(super) width: u32,
    /// Once it is rebuilt: what it and its bases cost.
    pub(super) chain: Chain,
    /// Children and repeated positions still to come.
    pub(super) uses: u32,
    /// Where its payload is kept, once it is rebuilt and while used.
    pub(super) kept: u32,
    /// [`SOUND`], [`ABSENT`], or its failure's place in the window's.
    pub(super) failed: u32,
}

/// An object and its bases: how many bases, the canonical bytes, the stored.
#[derive(Clone, Copy, Default)]
pub(super) struct Chain {
    pub(super) depth: u8,
    pub(super) canonical: u64,
    pub(super) encoded: u64,
}

/// One caller's buffers and decoder, kept between its calls.
pub struct Scan {
    pub(super) decoder: DecompressionWorkspace,
    /// Stored records of the window.
    pub(super) records: Vec<u8>,
    /// Valid prefix length in `records` for the active window.
    pub(super) records_len: usize,
    /// Payloads that other objects of the window need.
    pub(super) kept: Vec<u8>,
    /// The object being rebuilt: its base, then room for what the hash covers
    /// first, written over the base's end, then its payload.
    pub(super) room: Vec<u8>,
    pub(super) items: Vec<Item>,
    /// Why items failed ([`Item::failed`]).
    pub(super) failures: Vec<StorageError>,
    known: IdentityMap<u32>,
    level: Vec<u32>,
    next: Vec<u32>,
    ask: Vec<(ObjectId, u32)>,
    found: Vec<(u32, Option<Place>)>,
    pub(super) chain: Vec<u32>,
    window: usize,
    keep: usize,
    /// Of the Store the window was filled from.
    pub(super) capacities: Option<StorageCapacities>,
    /// Whether per-window and per-file nanosecond timings are recorded.
    pub(super) timed: bool,
    /// Counts since it was made.
    pub work: ScanWork,
}

pub(super) fn integrity(what: &'static str) -> StorageError {
    StorageError::Integrity(what)
}

impl Scan {
    /// Buffers for windows of [`WINDOW_BYTES`].
    pub fn new() -> StorageResult<Self> {
        Self::sized(WINDOW_BYTES, KEPT_BYTES)
    }
    /// The same with other bounds, for benches.
    pub fn sized(window: usize, keep: usize) -> StorageResult<Self> {
        Ok(Self {
            decoder: DecompressionWorkspace::decoder_only()?,
            records: Vec::new(),
            records_len: 0,
            kept: Vec::new(),
            room: Vec::new(),
            items: Vec::new(),
            failures: Vec::new(),
            known: IdentityMap::default(),
            level: Vec::new(),
            next: Vec::new(),
            ask: Vec::new(),
            found: Vec::new(),
            chain: Vec::new(),
            window,
            keep,
            capacities: None,
            timed: false,
            work: ScanWork::default(),
        })
    }
    /// Enables nanosecond timing fields in [`Self::work`] for benches and diagnostics.
    pub fn timed(mut self) -> Self {
        self.timed = true;
        self
    }
    /// Bytes its buffers hold now.
    pub fn held_bytes(&self) -> usize {
        self.records.capacity() + self.kept.capacity() + self.room.capacity()
    }

    fn add(&mut self, id: ObjectId, place: Option<Place>, slot: u32) -> u32 {
        let at = self.items.len() as u32;
        self.items.push(Item {
            id,
            place,
            slot,
            tag: 0,
            lane: PackLane::Ordinary,
            base: NONE,
            at: 0,
            len: 0,
            width: 0,
            chain: Chain::default(),
            uses: 0,
            kept: NONE,
            failed: SOUND,
        });
        at
    }
}

impl Storage {
    /// Hands on the payload of each of `files`, in their order, each as soon as
    /// it is rebuilt and its hash is its id: a whole file's bytes or a chunk's.
    /// `places` are their places where the caller knows them; the others are
    /// looked up together. An object that is absent, damaged or of another role
    /// is handed on as its own failure; a failed Store call ends the scan.
    /// `take` answers whether to go on.
    pub fn scan(
        &self,
        scan: &mut Scan,
        files: &[ObjectId],
        places: &mut Vec<Option<Place>>,
        take: &mut dyn FnMut(usize, StorageResult<&[u8]>) -> bool,
    ) -> StorageResult<()> {
        places.resize(files.len(), None);
        self.fill(scan, files, places)?;
        let mut from = 0;
        while from < files.len() {
            let mut bytes = 0;
            let mut to = from;
            while to < files.len() {
                bytes += places[to].map_or(0, |place| place.canonical as usize);
                if to > from && bytes > scan.window {
                    break;
                }
                to += 1;
            }
            scan.work.windows += 1;
            let done = self.gather(scan, &files[from..to], &places[from..to])?;
            if !scan.unpack(from, done, take) {
                return Ok(());
            }
            from += done;
        }
        Ok(())
    }

    /// All the Store work of one window: reads the stored records of `files`
    /// and of every base under them into `scan`, and answers how many of
    /// `files` they serve, at least one. [`Scan::unpack`] then needs no Store.
    pub fn load(
        &self,
        scan: &mut Scan,
        files: &[ObjectId],
        places: &[Option<Place>],
    ) -> StorageResult<usize> {
        self.load_with_packs(scan, files, places, None)
    }
    /// Like [`Self::load`], serving and populating `kept`'s existing 2 MiB
    /// `PackCache` for whole packs `<= PACK_LIMIT` (`H101`).
    pub fn load_kept(
        &self,
        kept: &mut crate::KeptReads,
        scan: &mut Scan,
        files: &[ObjectId],
        places: &[Option<Place>],
    ) -> StorageResult<usize> {
        self.load_with_packs(scan, files, places, Some(kept.packs_mut()))
    }
    fn load_with_packs(
        &self,
        scan: &mut Scan,
        files: &[ObjectId],
        places: &[Option<Place>],
        packs: Option<&mut PackCache>,
    ) -> StorageResult<usize> {
        let mut bytes = 0;
        let mut to = 0;
        while to < files.len() {
            bytes += places[to].map_or(0, |place| place.canonical as usize);
            if to > 0 && bytes > scan.window {
                break;
            }
            to += 1;
        }
        scan.work.windows += 1;
        if places[..to].iter().all(Option::is_some) {
            return self.gather_with_packs(scan, &files[..to], &places[..to], packs);
        }
        let mut places = places[..to].to_vec();
        self.fill(scan, &files[..to], &mut places)?;
        // Chunks whose lengths were not known: cut again, now that they are.
        let mut bytes = 0;
        let fits = places.iter().take_while(|place| {
            bytes += place.map_or(0, |place| place.canonical as usize);
            bytes <= scan.window
        });
        let to = fits.count().max(1);
        self.gather_with_packs(scan, &files[..to], &places[..to], packs)
    }
    /// Marks `ids` locators spent after a window finishes unpacking (`H049`).
    pub fn spend_window_locators(&self, ids: &[ObjectId], kept: Option<&crate::KeptReads>) {
        match kept {
            Some(kept) => self.source.spend_locators(ids, kept.packs_ref()),
            None => self.source.spend_locators(ids, &PackCache::default()),
        }
    }
    /// Evicts any failed window packs from `kept` alongside `doubt_window` (`H101`).
    pub fn doubt_window_kept(&self, scan: &Scan, kept: Option<&mut crate::KeptReads>) {
        self.doubt_window(scan);
        let Some(kept) = kept else {
            return;
        };
        let packs = kept.packs_mut();
        for item in &scan.items {
            if item.failed != SOUND {
                if let Some(place) = item.place {
                    packs.evict_whole(place.pack);
                }
            }
        }
    }

    /// Where each of `ids` is, in their order; `None` where this Store has no
    /// range reads. [`Scan`] hands on whole files and chunks only.
    pub fn places(&self, ids: &[ObjectId]) -> StorageResult<Option<Vec<Option<Place>>>> {
        let Some(places) = self.places_unspent(ids)? else {
            return Ok(None);
        };
        self.source.spend_locators(ids, &PackCache::default());
        Ok(Some(places))
    }
    /// Like [`Self::places`], without marking locators spent before the scan
    /// reads them.
    pub fn places_unspent(&self, ids: &[ObjectId]) -> StorageResult<Option<Vec<Option<Place>>>> {
        if !self.source.metadata.reads_ranges() {
            return Ok(None);
        }
        let mut asked: Vec<(ObjectId, u32)> = (0..).zip(ids).map(|(at, id)| (*id, at)).collect();
        let mut places = vec![None; ids.len()];
        self.look_up(&mut asked, |at, place| places[at as usize] = place)?;
        Ok(Some(places))
    }
    /// What failed in the last window may be a row that is put right later: then
    /// the next read asks the Store where things are, as after other readers.
    pub fn doubt_window(&self, scan: &Scan) {
        for item in &scan.items {
            let error = match item.failed {
                SOUND => continue,
                ABSENT => StorageError::ObjectMissing(item.id),
                failure => duplicate(&scan.failures[failure as usize]),
            };
            if item.failed != ABSENT {
                if let Some(place) = item.place {
                    self.source.forget_payload_directory(place.pack);
                }
            }
            (self.source).doubt(&[item.id], &error);
            if let Some(root) = scan.items.get(item.slot as usize) {
                if root.id != item.id {
                    (self.source).doubt(&[root.id], &error);
                }
            }
        }
    }

    /// Looks up the places that are missing.
    fn fill(
        &self,
        scan: &mut Scan,
        files: &[ObjectId],
        places: &mut [Option<Place>],
    ) -> StorageResult<()> {
        let missing =
            (files.iter().zip(places.iter()).enumerate()).filter(|(_, (_, place))| place.is_none());
        let mut ids: Vec<(ObjectId, u32)> = missing.map(|(at, (id, _))| (*id, at as u32)).collect();
        if ids.is_empty() {
            return Ok(());
        }
        scan.work.calls += 1;
        scan.work.located += ids.len() as u64;
        let started = scan.timed.then(Instant::now);
        self.look_up(&mut ids, |at, place| places[at as usize] = place)?;
        if let Some(started) = started {
            scan.work.located_in(started);
        }
        Ok(())
    }

    /// Finds `ids` in the Store, which are sorted for it, and gives each place.
    fn look_up(
        &self,
        ids: &mut [(ObjectId, u32)],
        mut place: impl FnMut(u32, Option<Place>),
    ) -> StorageResult<()> {
        ids.sort_unstable_by_key(|(id, _)| *id);
        let mut keys = Vec::with_capacity(ids.len());
        for (id, _) in ids.iter() {
            if keys.last() != Some(id) {
                keys.push(*id);
            }
        }
        // What this handle located before, for the files' lengths most often, is
        // not asked again, as for every reader.
        let mut rows = self.source.located(keys.iter().copied());
        if !rows.is_empty() {
            if !rows
                .windows(2)
                .all(|pair| pair[0].object_id <= pair[1].object_id)
            {
                rows.sort_unstable_by_key(|row| row.object_id);
            }
            let mut held = 0;
            keys.retain(|id| {
                while held < rows.len() && rows[held].object_id < *id {
                    held += 1;
                }
                rows.get(held).is_none_or(|row| row.object_id != *id)
            });
        }
        let mut told = Vec::new();
        if !keys.is_empty() {
            self.source
                .told_places(&mut keys, |id, found| told.push((id, found)));
        }
        for page in keys.chunks(crate::policy::READ_OBJECT_LIMIT) {
            self.source.metadata.locate_places(page, &mut rows)?;
        }
        rows.sort_unstable_by_key(|row: &ObjectLocation| row.object_id);
        let (mut r, mut t) = (0, 0);
        for (id, slot) in ids.iter() {
            while r < rows.len() && rows[r].object_id < *id {
                r += 1;
            }
            while t < told.len() && told[t].0 < *id {
                t += 1;
            }
            let found = rows
                .get(r)
                .filter(|row| row.object_id == *id)
                .map(Place::of)
                .or_else(|| {
                    told.get(t)
                        .filter(|(tid, _)| *tid == *id)
                        .map(|(_, found)| *found)
                });
            place(*slot, found);
        }
        Ok(())
    }

    /// Reads the records of a window and of every base under them. Answers how
    /// many of `files` it took: fewer when their bases pass the bound.
    fn gather(
        &self,
        scan: &mut Scan,
        files: &[ObjectId],
        places: &[Option<Place>],
    ) -> StorageResult<usize> {
        self.gather_with_packs(scan, files, places, None)
    }

    fn gather_with_packs(
        &self,
        scan: &mut Scan,
        files: &[ObjectId],
        places: &[Option<Place>],
        mut packs_cache: Option<&mut PackCache>,
    ) -> StorageResult<usize> {
        scan.capacities = Some(self.capacities());
        scan.items.clear();
        scan.failures.clear();
        scan.failures.push(integrity("scan record"));
        scan.known.clear();
        scan.records_len = 0;
        let mut level = std::mem::take(&mut scan.level);
        level.clear();
        level.reserve(files.len());
        let mut next = std::mem::take(&mut scan.next);
        let mut ask = std::mem::take(&mut scan.ask);
        let mut found = std::mem::take(&mut scan.found);
        let result = (|| -> StorageResult<usize> {
            // The first `files.len()` items are the positions, in order.
            for (slot, (id, place)) in files.iter().zip(places).enumerate() {
                let first = scan.known.get(id).copied();
                let at = scan.add(*id, *place, slot as u32);
                match first {
                    Some(first) => {
                        scan.items[first as usize].uses += 1;
                        scan.items[at as usize].base = first;
                        scan.items[at as usize].tag = SAME;
                    }
                    None => {
                        scan.known.insert(*id, at);
                        level.push(at);
                    }
                }
            }
            let mut cut = files.len() as u32;
            let mut kept = 0;
            for depth in 0..=layerfs_content::MAXIMUM_DELTA_MAX_DEPTH {
                if level.is_empty() {
                    break;
                }
                let started = scan.timed.then(Instant::now);
                self.read_records(scan, &mut level, packs_cache.as_deref_mut())?;
                if let Some(started) = started {
                    let took = nanos(started);
                    scan.work.read_ns += took;
                    scan.work.longest_ns = scan.work.longest_ns.max(took);
                }
                // Bases in the order of the positions that need them.
                level.sort_unstable();
                next.clear();
                ask.clear();
                for &at in &level {
                    let item = &scan.items[at as usize];
                    if item.failed != SOUND || item.tag != record::PREFIX_TAG || item.slot >= cut {
                        continue;
                    }
                    let (slot, from) = (item.slot, item.at as usize);
                    let base = ObjectId::from_bytes(&scan.records[from - 32..from])?;
                    let target = match scan
                        .known
                        .get(&base)
                        .copied()
                        .filter(|&found| scan.items[found as usize].slot < cut)
                    {
                        Some(found) => {
                            let mut cur = found;
                            while cur != NONE && scan.items[cur as usize].slot > slot {
                                scan.items[cur as usize].slot = slot;
                                cur = scan.items[cur as usize].base;
                            }
                            found
                        }
                        None => {
                            let root_id = scan.items[slot as usize].id;
                            let hinted = self
                                .source
                                .told_base_place(&root_id, usize::from(depth) + 1);
                            let target = scan.add(base, hinted, slot);
                            scan.known.insert(base, target);
                            if hinted.is_none() {
                                ask.push((base, target));
                            }
                            next.push(target);
                            target
                        }
                    };
                    scan.items[at as usize].base = target;
                    scan.items[target as usize].uses += 1;
                }
                found.clear();
                if !ask.is_empty() {
                    scan.work.calls += 1;
                    scan.work.located += ask.len() as u64;
                    let started = scan.timed.then(Instant::now);
                    self.look_up(&mut ask, |at, place| found.push((at, place)))?;
                    if let Some(started) = started {
                        scan.work.located_in(started);
                    }
                }
                for (at, place) in found.drain(..) {
                    scan.items[at as usize].place = place;
                }
                next.sort_unstable_by_key(|&at| (scan.items[at as usize].slot, at));
                for &at in &next {
                    let item = &scan.items[at as usize];
                    if item.slot >= cut {
                        break;
                    }
                    kept += item.place.map_or(0, |place| place.canonical as usize);
                    if kept > scan.keep && item.slot > 0 {
                        cut = cut.min(item.slot);
                    }
                }
                next.retain(|&at| {
                    let keep_item = scan.items[at as usize].slot < cut;
                    if !keep_item {
                        let id = scan.items[at as usize].id;
                        if scan.known.get(&id) == Some(&at) {
                            scan.known.remove(&id);
                        }
                    }
                    keep_item
                });
                if depth == layerfs_content::MAXIMUM_DELTA_MAX_DEPTH && !next.is_empty() {
                    scan.failures.push(integrity(limits::PAYLOAD_DEPTH));
                    for at in next.drain(..) {
                        scan.items[at as usize].failed = scan.failures.len() as u32 - 1;
                    }
                    break;
                }
                std::mem::swap(&mut level, &mut next);
            }
            scan.work.records_peak = scan.work.records_peak.max(scan.records_len as u64);
            Ok(cut as usize)
        })();
        scan.level = level;
        scan.next = next;
        scan.ask = ask;
        scan.found = found;
        result
    }
}

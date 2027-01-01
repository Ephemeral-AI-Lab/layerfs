//! Contents of many files at once, as cheaply as the format allows (first scan, layerfs-project#461).
//!
//! [`Scan`] takes the objects a walk will want next, in its order, and hands
//! each one's payload on as soon as it is rebuilt. It differs from
//! [`super::objects::ReadState::read_each`] in what it does not do: it reads
//! records and not packs, rebuilds a base once for all its children of one
//! window and allocates nothing for an object. It makes every check that the
//! other readers make of a pack's front, a group's directory, a record, a frame
//! and a chain, with their functions. It never serves a Save.
use super::{
    objects::{call_failure, duplicate},
    source::fetch::bad_position,
};
use crate::{
    encoding::codec::{CodecProfile, DecompressionWorkspace},
    encoding::delta::{edge::RecordDirectory, record},
    encoding::{limits, PackCache},
    error::{StorageError, StorageResult},
    location::{ObjectLocation, PackDomain},
    pack::layout::{self, PackLane},
    policy::StorageCapacities,
    port::{PersistenceError, ReadAt, PACK_READ_PREFIX_BYTES},
    storage::Storage,
};
use layerfs_content::{object::IdentityMap, ObjectId, ObjectRole};
use std::{collections::BTreeSet, ops::Range, time::Instant};

/// Canonical bytes of one window's files. It bounds the stored records held.
pub const WINDOW_BYTES: usize = 1024 * 1024;
/// Canonical bytes of the objects a window keeps because another needs them.
pub const KEPT_BYTES: usize = 1024 * 1024;
/// Records less than this apart in a pack are read in one piece.
const GAP: usize = 4096;
/// Room before a payload for what its hash covers first.
const FRONT: usize = 64;
const NONE: u32 = u32::MAX;
/// An item that has not failed.
const SOUND: u32 = u32::MAX;
/// An item that is not stored.
const ABSENT: u32 = u32::MAX - 1;
/// An item whose record was not read, or not yet: the window's first failure.
const UNREAD: u32 = 0;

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
    fn sound(&self) -> StorageResult<()> {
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

fn nanos(since: Instant) -> u64 {
    since.elapsed().as_nanos() as u64
}

struct Item {
    id: ObjectId,
    place: Option<Place>,
    /// The first position of the window that needs it.
    slot: u32,
    tag: u8,
    lane: PackLane,
    base: u32,
    /// Its frame in `records`.
    at: u32,
    len: u32,
    /// Its whole record's bytes.
    width: u32,
    /// Once it is rebuilt: what it and its bases cost.
    chain: Chain,
    /// Children and repeated positions still to come.
    uses: u32,
    /// Where its payload is kept, once it is rebuilt and while used.
    kept: u32,
    /// [`SOUND`], [`ABSENT`], or its failure's place in the window's.
    failed: u32,
}

/// An object and its bases: how many bases, the canonical bytes, the stored.
#[derive(Clone, Copy, Default)]
struct Chain {
    depth: u8,
    canonical: u64,
    encoded: u64,
}

/// One caller's buffers and decoder, kept between its calls.
pub struct Scan {
    decoder: DecompressionWorkspace,
    /// Stored records of the window.
    records: Vec<u8>,
    /// Payloads that other objects of the window need.
    kept: Vec<u8>,
    /// The object being rebuilt: its base, then room for what the hash covers
    /// first, written over the base's end, then its payload.
    room: Vec<u8>,
    items: Vec<Item>,
    /// Why items failed ([`Item::failed`]).
    failures: Vec<StorageError>,
    known: IdentityMap<u32>,
    window: usize,
    keep: usize,
    /// Of the Store the window was filled from.
    capacities: Option<StorageCapacities>,
    /// Counts since it was made.
    pub work: ScanWork,
}

fn integrity(what: &'static str) -> StorageError {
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
            kept: Vec::new(),
            room: Vec::new(),
            items: Vec::new(),
            failures: Vec::new(),
            known: IdentityMap::default(),
            window,
            keep,
            capacities: None,
            work: ScanWork::default(),
        })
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
        self.known.insert(id, at);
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
            return self.gather(scan, &files[..to], &places[..to]);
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
        self.gather(scan, &files[..to], &places[..to])
    }

    /// Where each of `ids` is, in their order; `None` where this Store has no
    /// range reads. [`Scan`] hands on whole files and chunks only.
    pub fn places(&self, ids: &[ObjectId]) -> StorageResult<Option<Vec<Option<Place>>>> {
        if !self.source.metadata.reads_ranges() {
            return Ok(None);
        }
        let mut asked: Vec<(ObjectId, u32)> = (0..).zip(ids).map(|(at, id)| (*id, at)).collect();
        let mut places = vec![None; ids.len()];
        self.look_up(&mut asked, |at, place| places[at as usize] = place)?;
        self.source.spend_locators(ids, &PackCache::default());
        Ok(Some(places))
    }
    /// What failed in the last window may be a row that is put right later: then
    /// the next read asks the Store where things are, as after other readers.
    pub fn doubt_window(&self, scan: &Scan) {
        for item in &scan.items {
            match item.failed {
                SOUND => {}
                ABSENT => (self.source).doubt(&[item.id], &StorageError::ObjectMissing(item.id)),
                failure => (self.source).doubt(&[item.id], &scan.failures[failure as usize]),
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
        let started = Instant::now();
        self.look_up(&mut ids, |at, place| places[at as usize] = place)?;
        scan.work.located_in(started);
        Ok(())
    }

    /// Finds `ids` in the Store, which are sorted for it, and gives each place.
    fn look_up(
        &self,
        ids: &mut [(ObjectId, u32)],
        mut place: impl FnMut(u32, Option<Place>),
    ) -> StorageResult<()> {
        ids.sort_unstable_by_key(|(id, _)| *id);
        let mut keys: Vec<ObjectId> = ids.iter().map(|(id, _)| *id).collect();
        keys.dedup();
        // What this handle located before, for the files' lengths most often, is
        // not asked again, as for every reader.
        let mut rows = self.source.located(keys.iter().copied());
        if !rows.is_empty() {
            let held: BTreeSet<ObjectId> = rows.iter().map(|row| row.object_id).collect();
            keys.retain(|id| !held.contains(id));
        }
        for page in keys.chunks(crate::policy::READ_OBJECT_LIMIT) {
            self.source.metadata.locate_places(page, &mut rows)?;
        }
        rows.sort_unstable_by_key(|row: &ObjectLocation| row.object_id);
        let mut at = 0;
        for (id, slot) in ids.iter() {
            while at < rows.len() && rows[at].object_id < *id {
                at += 1;
            }
            let found = rows.get(at).filter(|row| row.object_id == *id);
            place(*slot, found.map(Place::of));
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
        scan.capacities = Some(self.capacities());
        scan.items.clear();
        scan.failures.clear();
        scan.failures.push(integrity("scan record"));
        scan.known.clear();
        scan.records.clear();
        let mut level = Vec::with_capacity(files.len());
        // The first `files.len()` items are the positions, in order.
        for (slot, (id, place)) in files.iter().zip(places).enumerate() {
            let first = scan.known.get(id).copied();
            let at = scan.add(*id, *place, slot as u32);
            match first {
                Some(first) => {
                    scan.known.insert(*id, first);
                    scan.items[first as usize].uses += 1;
                    scan.items[at as usize].base = first;
                    scan.items[at as usize].tag = SAME;
                }
                None => level.push(at),
            }
        }
        let mut cut = files.len() as u32;
        let mut kept = 0;
        for depth in 0..=layerfs_content::MAXIMUM_DELTA_MAX_DEPTH {
            if level.is_empty() {
                break;
            }
            let started = Instant::now();
            self.read_records(scan, &mut level)?;
            let took = nanos(started);
            scan.work.read_ns += took;
            scan.work.longest_ns = scan.work.longest_ns.max(took);
            // Bases in the order of the positions that need them.
            level.sort_unstable();
            let mut next = Vec::new();
            let mut ask = Vec::new();
            for &at in &level {
                let item = &scan.items[at as usize];
                if item.failed != SOUND || item.tag != record::PREFIX_TAG || item.slot >= cut {
                    continue;
                }
                let (slot, from) = (item.slot, item.at as usize);
                let base = ObjectId::from_bytes(&scan.records[from - 32..from])?;
                let found = match scan.known.get(&base) {
                    Some(found) => *found,
                    None => {
                        let found = scan.add(base, None, slot);
                        ask.push((base, found));
                        next.push(found);
                        found
                    }
                };
                scan.items[at as usize].base = found;
                scan.items[found as usize].uses += 1;
            }
            let mut found = Vec::with_capacity(ask.len());
            if !ask.is_empty() {
                scan.work.calls += 1;
                scan.work.located += ask.len() as u64;
                let started = Instant::now();
                self.look_up(&mut ask, |at, place| found.push((at, place)))?;
                scan.work.located_in(started);
            }
            for (at, place) in found {
                scan.items[at as usize].place = place;
            }
            for &at in &next {
                let item = &scan.items[at as usize];
                kept += item.place.map_or(0, |place| place.canonical as usize);
                if kept > scan.keep && item.slot > 0 {
                    cut = cut.min(item.slot);
                }
            }
            next.retain(|at| scan.items[*at as usize].slot < cut);
            if depth == layerfs_content::MAXIMUM_DELTA_MAX_DEPTH && !next.is_empty() {
                scan.failures.push(integrity(limits::PAYLOAD_DEPTH));
                for at in next {
                    scan.items[at as usize].failed = scan.failures.len() as u32 - 1;
                }
                break;
            }
            level = next;
        }
        scan.work.records_peak = scan.work.records_peak.max(scan.records.len() as u64);
        Ok(cut as usize)
    }

    /// Reads the records of `level`, pack by pack, into the window's records.
    /// What a pack, a group or a record lacks fails the objects that need it;
    /// only a failure of the call ([`call_failure`]) ends it.
    fn read_records(&self, scan: &mut Scan, level: &mut [u32]) -> StorageResult<()> {
        let Scan {
            items,
            records,
            failures,
            work,
            ..
        } = scan;
        level.sort_unstable_by_key(|at| match items[*at as usize].place {
            Some(place) => (place.pack, place.group, place.record),
            None => (0, 0, 0),
        });
        let absent = level
            .iter()
            .take_while(|at| items[**at as usize].place.is_none())
            .count();
        for at in level.iter() {
            let item = &mut items[*at as usize];
            item.failed = match item.place.map(|place| place.sound()) {
                None => ABSENT,
                Some(Ok(())) => UNREAD,
                Some(Err(error)) => {
                    failures.push(error);
                    failures.len() as u32 - 1
                }
            };
        }
        let level = &level[absent..];
        let pack = |items: &[Item], at: u32| items[at as usize].place.map_or(0, |place| place.pack);
        let mut packs: Vec<(i64, usize)> = Vec::new();
        for (n, at) in level.iter().enumerate() {
            let id = pack(items, *at);
            if packs.last().is_none_or(|(last, _)| *last != id) {
                packs.push((id, n));
            }
        }
        let ids: Vec<i64> = packs.iter().map(|(id, _)| *id).collect();
        work.calls += 1;
        let mut into = Records {
            items,
            records,
            failures,
            work,
            table: Vec::new(),
        };
        let mut ended = Ok(());
        self.source.metadata.visit_packs(&ids, &mut |n, pack| {
            let end = packs.get(n + 1).map_or(level.len(), |(_, at)| *at);
            let wanted = &level[packs[n].1..end];
            if pack.as_ref().err() == Some(&PersistenceError::Missing) {
                // As an object that no row names.
                for &at in wanted {
                    into.items[at as usize].failed = ABSENT;
                }
                return true;
            }
            let read = pack
                .map_err(StorageError::from)
                .and_then(|(length, read_at)| into.pack(length, read_at, wanted));
            ended = into.owned(read, wanted);
            ended.is_ok()
        })?;
        ended
    }
}

/// Where the records of one level go.
struct Records<'a> {
    items: &'a mut [Item],
    records: &'a mut Vec<u8>,
    failures: &'a mut Vec<StorageError>,
    work: &'a mut ScanWork,
    /// The start of a group: where its records end.
    table: Vec<u8>,
}
impl Records<'_> {
    /// Leaves a failure with the objects of `wanted` whose records are not read,
    /// or ends the call with it.
    fn owned(&mut self, read: StorageResult<()>, wanted: &[u32]) -> StorageResult<()> {
        let Err(error) = read else {
            return Ok(());
        };
        if call_failure(&error) {
            return Err(error);
        }
        for &at in wanted {
            let item = &mut self.items[at as usize];
            if item.failed == UNREAD {
                item.failed = self.failures.len() as u32;
            }
        }
        self.failures.push(error);
        Ok(())
    }

    fn read(&mut self, read_at: &mut ReadAt<'_>, at: usize, into: &mut [u8]) -> StorageResult<()> {
        self.work.reads += 1;
        self.work.read_bytes += into.len() as u64;
        Ok(read_at(at, into)?)
    }

    /// The records `wanted` of one pack of `length` bytes.
    fn pack(
        &mut self,
        length: usize,
        read_at: &mut ReadAt<'_>,
        wanted: &[u32],
    ) -> StorageResult<()> {
        self.work.packs += 1;
        // The control area and the longest directory of a payload pack.
        let mut front =
            [0; layout::HEADER_LEN + layout::DIRECTORY_ENTRY_LEN * layout::TIGHT_GROUPS];
        let most = front.len().min(length);
        let front = &mut front[..most];
        self.read(read_at, 0, front)?;
        let header =
            layout::parse_control_header(front, length).map_err(|_| PersistenceError::Malformed)?;
        if header.body_offset > PACK_READ_PREFIX_BYTES {
            return Err(PersistenceError::Malformed.into());
        }
        let mut long = Vec::new();
        let directory = match header.body_offset <= front.len() {
            true => &front[..header.body_offset],
            // A directory of the older, reserved width.
            false => {
                long.extend_from_slice(front);
                long.resize(header.body_offset, 0);
                self.read(read_at, front.len(), &mut long[front.len()..])?;
                &long[..]
            }
        };
        let views = layout::directory_group_views(directory, header)?;
        if PackDomain::for_lane(header.lane) != PackDomain::for_lane(PackLane::WholeFile) {
            return Err(PersistenceError::Malformed.into());
        }
        let mut from = 0;
        while from < wanted.len() {
            let group = self.place(wanted[from]).0;
            let many = (wanted[from..].iter())
                .take_while(|at| self.place(**at).0 == group)
                .count();
            let wanted = &wanted[from..from + many];
            from += many;
            let read = match views.get(usize::from(group)) {
                Some(view) => self.group(view.start..view.end, header.lane, read_at, wanted),
                None => Err(PersistenceError::Malformed.into()),
            };
            self.owned(read, wanted)?;
        }
        Ok(())
    }

    /// The records `wanted` of the group at `view` of its pack. Those near each
    /// other are read in one piece.
    fn group(
        &mut self,
        view: Range<usize>,
        lane: PackLane,
        read_at: &mut ReadAt<'_>,
        wanted: &[u32],
    ) -> StorageResult<()> {
        let size = view.len();
        let mut table = std::mem::take(&mut self.table);
        table.resize(size.min(1024), 0);
        self.read(read_at, view.start, &mut table)?;
        let area = RecordDirectory::area(&table, size)?;
        if area > table.len() {
            let had = table.len();
            table.resize(area, 0);
            self.read(read_at, view.start + had, &mut table[had..])?;
        }
        // Checked whole, as every reader of a group checks it: with one wrong
        // end no record of the group is given.
        let directory = RecordDirectory::of_front(&table, size)?;
        let mut at = 0;
        while at < wanted.len() {
            let (start, mut end) = match directory.range(self.place(wanted[at]).1.into()) {
                Ok(range) => range,
                Err(error) => {
                    self.owned(Err(error), &wanted[at..=at])?;
                    at += 1;
                    continue;
                }
            };
            let mut to = at + 1;
            while to < wanted.len() {
                match directory.range(self.place(wanted[to]).1.into()) {
                    Ok((next, stop)) if next <= end + GAP => end = stop,
                    _ => break,
                }
                to += 1;
            }
            let base = self.records.len();
            self.records.resize(base + end - start, 0);
            // What the table's read already brought is not read again.
            let held = table.len().min(end).saturating_sub(start);
            if held > 0 {
                self.records[base..base + held].copy_from_slice(&table[start..start + held]);
            }
            if start + held < end {
                self.work.reads += 1;
                self.work.read_bytes += (end - start - held) as u64;
                read_at(view.start + start + held, &mut self.records[base + held..])?;
            }
            for at in &wanted[at..to] {
                let (from, to) = directory.range(self.place(*at).1.into())?;
                let read = match lane == PackLane::Singleton && self.place(*at).1 != 0 {
                    true => Err(integrity("singleton record ordinal")),
                    false => self.record(*at, lane, base + from - start..base + to - start),
                };
                self.owned(read, &[*at])?;
            }
            at = to;
        }
        self.table = table;
        Ok(())
    }

    /// Takes the record at `bytes` of what was read for an object.
    fn record(&mut self, at: u32, lane: PackLane, bytes: Range<usize>) -> StorageResult<()> {
        let item = &mut self.items[at as usize];
        let place = item.place.ok_or(StorageError::ObjectMissing(item.id))?;
        let record = &self.records[bytes.clone()];
        let record = record::parse(lane, record, place.canonical as usize)?;
        if record.raw_length != place.payload_length()? {
            return Err(integrity("record length"));
        }
        if item.failed == UNREAD {
            item.failed = SOUND;
        }
        (item.tag, item.lane, item.width) = (record.tag, lane, bytes.len() as u32);
        item.len = record.frame.len() as u32;
        item.at = bytes.end as u32 - item.len;
        Ok(())
    }

    /// Group and record of an object.
    fn place(&self, at: u32) -> (u16, u16) {
        (self.items[at as usize].place).map_or((0, 0), |place| (place.group, place.record))
    }
}

impl Scan {
    /// Rebuilds the first `count` positions in order and hands each one on.
    ///
    /// It touches no Store: the records are in the window already.
    pub fn unpack(
        &mut self,
        first: usize,
        count: usize,
        take: &mut dyn FnMut(usize, StorageResult<&[u8]>) -> bool,
    ) -> bool {
        let (mut used, mut chain) = (0, Vec::new());
        for slot in 0..count {
            let answer = self.rebuild(slot, &mut used, &mut chain);
            let answer = answer.map(|payload| &self.room[payload]);
            let started = Instant::now();
            let go_on = take(first + slot, answer);
            self.work.take_ns += nanos(started);
            if !go_on {
                return false;
            }
        }
        self.work.kept_peak = self.work.kept_peak.max(used as u64);
        true
    }

    /// Whether an object of this window failed, or one under it.
    pub fn failed(&self) -> bool {
        self.items.iter().any(|item| item.failed != SOUND)
    }

    /// Rebuilds the object of position `slot` and answers where in the room its
    /// payload is. What fails here fails this object, not the window.
    fn rebuild(
        &mut self,
        slot: usize,
        used: &mut usize,
        chain: &mut Vec<u32>,
    ) -> StorageResult<Range<usize>> {
        // A repeated object is its first position's, from what that one kept.
        let own = match self.items[slot].tag {
            SAME => self.items[slot].base,
            _ => slot as u32,
        };
        chain.clear();
        let mut at = own;
        loop {
            let item = &self.items[at as usize];
            // An object fails as the first one under it that is not to be had.
            match item.failed {
                SOUND => {}
                ABSENT => return Err(StorageError::ObjectMissing(item.id)),
                failure => return Err(duplicate(&self.failures[failure as usize])),
            }
            if item.kept != NONE {
                break;
            }
            if chain.len() > usize::from(layerfs_content::MAXIMUM_DELTA_MAX_DEPTH) {
                return Err(integrity(limits::PAYLOAD_DEPTH));
            }
            chain.push(at);
            if item.base == NONE {
                break;
            }
            at = item.base;
        }
        if chain.is_empty() {
            // Rebuilt and kept before: hashed again, for it leaves again.
            let item = &self.items[own as usize];
            let (from, length) = (item.kept as usize, payload_length(item)?);
            let at = place_front(&mut self.room, 0, length);
            self.room[at..at + length].copy_from_slice(&self.kept[from..from + length]);
            return self.hash(own, at, length);
        }
        let mut payload = 0..0;
        for &part in chain.iter().rev() {
            payload = match self.build(part, used) {
                Ok(payload) => payload,
                Err(error) => {
                    self.items[part as usize].failed = self.failures.len() as u32;
                    self.failures.push(duplicate(&error));
                    return Err(error);
                }
            };
        }
        Ok(payload)
    }

    /// Rebuilds one object from its record and its base, which is kept, and
    /// keeps it if another needs it. A chain may be as long and as large as for
    /// every other reader, and each object of it is hashed, as there: a base
    /// that is damaged fails all that stands on it.
    fn build(&mut self, part: u32, used: &mut usize) -> StorageResult<Range<usize>> {
        let Scan {
            decoder,
            records,
            kept,
            room,
            items,
            work,
            capacities,
            ..
        } = self;
        let capacities = capacities.ok_or(integrity("scan window"))?;
        let item = &items[part as usize];
        let place = item.place.ok_or(StorageError::ObjectMissing(item.id))?;
        let length = place.payload_length()?;
        let frame = &records[item.at as usize..(item.at + item.len) as usize];
        let mut below = Chain::default();
        let mut base = 0..0;
        if item.base != NONE {
            let under = &items[item.base as usize];
            let its = under.place.ok_or(StorageError::ObjectMissing(under.id))?;
            if its.role != place.role {
                return Err(integrity("dependency role"));
            }
            below = under.chain;
            below.depth += 1;
            if below.depth > capacities.delta_depth_for_role(place.role) {
                return Err(integrity(limits::PAYLOAD_DEPTH));
            }
            if below.canonical > capacities.chain_canonical_limit {
                return Err(integrity(limits::PAYLOAD_CANONICAL));
            }
            if below.encoded > capacities.chain_encoded_limit {
                return Err(integrity(limits::PAYLOAD_ENCODED));
            }
            base = under.kept as usize..under.kept as usize + its.payload_length()?;
        }
        work.rebuilt += 1;
        work.rebuilt_bytes += length as u64;
        let started = Instant::now();
        let under = base.len();
        let at = place_front(room, under, length);
        room[at - under..at].copy_from_slice(&kept[base]);
        let copied = Instant::now();
        work.copy_ns += (copied - started).as_nanos() as u64;
        match item.tag {
            record::STORED_TAG if frame.len() == length && under == 0 => {
                room[at..at + length].copy_from_slice(frame);
            }
            record::STORED_TAG => return Err(integrity("stored record length")),
            _ => {
                let profile = match item.lane {
                    PackLane::Chunk => CodecProfile::chunk(),
                    _ => CodecProfile::whole_file(&capacities),
                };
                decoder.decompress_after(profile, frame, room, at - under, at, length)?;
            }
        }
        work.unzip_ns += nanos(copied);
        let payload = self.hash(part, at, length)?;
        let item = &mut self.items[part as usize];
        item.chain = Chain {
            depth: below.depth,
            canonical: below.canonical + u64::from(place.canonical),
            encoded: below.encoded + u64::from(item.width),
        };
        if item.uses > 0 {
            let started = Instant::now();
            if self.kept.len() < *used + length {
                self.kept.resize(*used + length, 0);
            }
            self.kept[*used..*used + length].copy_from_slice(&self.room[payload.clone()]);
            item.kept = *used as u32;
            *used += length;
            self.work.copy_ns += nanos(started);
        }
        Ok(payload)
    }

    /// Checks the payload at `at` in the room, an item's, against its id.
    fn hash(&mut self, item: u32, at: usize, length: usize) -> StorageResult<Range<usize>> {
        let item = &self.items[item as usize];
        let chunk = item.place.map(|place| place.role) == Some(ObjectRole::Chunk);
        let start = front(&mut self.room, at, length, chunk)?;
        self.work.hashed += 1;
        self.work.hashed_bytes += length as u64;
        let started = Instant::now();
        let id = ObjectId::for_separated(&self.room[start..at + length]);
        self.work.hash_ns += nanos(started);
        match id == item.id {
            true => Ok(at..at + length),
            false => Err(integrity("dependency identity")),
        }
    }
}

/// Tag of a position whose object an earlier position of the window has.
const SAME: u8 = 255;

fn payload_length(item: &Item) -> StorageResult<usize> {
    item.place.ok_or(integrity("scan place"))?.payload_length()
}

/// Room for a base of `under` bytes, what the hash covers first, and `length`
/// bytes of payload; answers where the payload goes.
fn place_front(room: &mut Vec<u8>, under: usize, length: usize) -> usize {
    let at = under.max(FRONT).next_multiple_of(64);
    if room.len() < at + length {
        room.resize(at + length, 0);
    }
    at
}

/// Writes what the hash of an object covers before its payload right before
/// that payload, over the end of its base's copy, and answers where it starts.
fn front(room: &mut [u8], at: usize, length: usize, chunk: bool) -> StorageResult<usize> {
    let (bytes, skip) = layerfs_content::payload_front(length, chunk)?;
    let start = at - (bytes.len() - skip);
    room[start..at].copy_from_slice(&bytes[skip..]);
    Ok(start)
}

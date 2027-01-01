//! Pack record reading and object reconstruction for [`super::window::Scan`].
use super::{
    objects::{call_failure, duplicate},
    source::fetch::Fetch,
    window::{
        integrity, nanos, Chain, Item, Scan, ScanWork, ABSENT, FRONT, GAP, NONE, SOUND, UNREAD,
    },
};
use crate::{
    encoding::codec::CodecProfile,
    encoding::delta::{edge::RecordDirectory, record},
    encoding::{limits, PackCache},
    error::{StorageError, StorageResult},
    location::PackDomain,
    pack::layout::{self, PackLane},
    port::{PersistenceError, ReadAt, PACK_READ_PREFIX_BYTES},
    storage::Storage,
};
use layerfs_content::{ObjectId, ObjectRole};
use std::{ops::Range, time::Instant};

impl Storage {
    /// Reads the records of `level`, pack by pack, into the window's records.
    /// What a pack, a group or a record lacks fails the objects that need it;
    /// only a failure of the call ([`call_failure`]) ends it.
    pub(super) fn read_records(
        &self,
        scan: &mut Scan,
        level: &mut [u32],
        mut packs_cache: Option<&mut PackCache>,
    ) -> StorageResult<()> {
        let Scan {
            items,
            records,
            records_len,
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
        let mut into = Records {
            items,
            records,
            records_len,
            failures,
            work,
            source: &self.source,
            table: Vec::new(),
        };
        let mut ended = Ok(());
        let mut miss_packs: Vec<(i64, usize, usize)> = Vec::new();
        for (n, &(pack_id, start)) in packs.iter().enumerate() {
            let end = packs.get(n + 1).map_or(level.len(), |(_, at)| *at);
            if let Some(body) = packs_cache
                .as_deref()
                .and_then(|cache| cache.get(&pack_id))
                .cloned()
            {
                let wanted = &level[start..end];
                let len = body.len();
                let mut read_at = |offset: usize, dst: &mut [u8]| -> Result<(), PersistenceError> {
                    let stop = offset
                        .checked_add(dst.len())
                        .ok_or(PersistenceError::Malformed)?;
                    let slice = body.get(offset..stop).ok_or(PersistenceError::Malformed)?;
                    dst.copy_from_slice(slice);
                    Ok(())
                };
                let read = into.pack(pack_id, len, &mut read_at, wanted);
                ended = into.owned(read, wanted);
                if ended.is_err() {
                    if let Some(cache) = packs_cache.as_deref_mut() {
                        cache.evict_whole(pack_id);
                    }
                    return ended;
                }
            } else {
                miss_packs.push((pack_id, start, end));
            }
        }
        if miss_packs.is_empty() {
            return ended;
        }
        let ids: Vec<i64> = miss_packs.iter().map(|(id, _, _)| *id).collect();
        into.work.calls += 1;
        let cache_packs = packs_cache.is_some();
        self.source.metadata.visit_packs(&ids, &mut |n, pack| {
            let (pack_id, start, end) = miss_packs[n];
            let wanted = &level[start..end];
            if pack.as_ref().err() == Some(&PersistenceError::Missing) {
                // As an object that no row names.
                for &at in wanted {
                    into.items[at as usize].failed = ABSENT;
                }
                return true;
            }
            let read = pack
                .map_err(StorageError::from)
                .and_then(|(length, read_at)| {
                    if cache_packs && (32..=crate::policy::PACK_LIMIT).contains(&length) {
                        let mut full = vec![0u8; length];
                        read_at(0, &mut full).map_err(StorageError::from)?;
                        let mut slice_read =
                            |offset: usize, dst: &mut [u8]| -> Result<(), PersistenceError> {
                                let stop = offset
                                    .checked_add(dst.len())
                                    .ok_or(PersistenceError::Malformed)?;
                                let slice =
                                    full.get(offset..stop).ok_or(PersistenceError::Malformed)?;
                                dst.copy_from_slice(slice);
                                Ok(())
                            };
                        let res = into.pack(pack_id, length, &mut slice_read, wanted);
                        if res.is_ok()
                            && wanted
                                .iter()
                                .all(|&at| into.items[at as usize].failed == SOUND)
                        {
                            if let Some(cache) = packs_cache.as_deref_mut() {
                                let _ = cache.insert(pack_id, full);
                            }
                        }
                        res
                    } else {
                        into.pack(pack_id, length, read_at, wanted)
                    }
                });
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
    records_len: &'a mut usize,
    failures: &'a mut Vec<StorageError>,
    work: &'a mut ScanWork,
    source: &'a Fetch,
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
        pack_id: i64,
        length: usize,
        read_at: &mut ReadAt<'_>,
        wanted: &[u32],
    ) -> StorageResult<()> {
        self.work.packs += 1;
        let cached = self
            .source
            .with_payload_directory(pack_id, length, |directory| {
                let header = layout::parse_control_header(directory, length)
                    .map_err(|_| PersistenceError::Malformed)?;
                if header.body_offset > PACK_READ_PREFIX_BYTES
                    || directory.len() != header.body_offset
                {
                    return Err(StorageError::from(PersistenceError::Malformed));
                }
                let views = layout::directory_group_views(directory, header)?;
                if PackDomain::for_lane(header.lane) != PackDomain::for_lane(PackLane::WholeFile) {
                    return Err(PersistenceError::Malformed.into());
                }
                Ok((header, views))
            });
        let (header, views) = match cached {
            Some(parsed) => parsed?,
            None => {
                // The control area and the longest directory of a payload pack.
                let mut front =
                    [0; layout::HEADER_LEN + layout::DIRECTORY_ENTRY_LEN * layout::TIGHT_GROUPS];
                let most = front.len().min(length);
                let front = &mut front[..most];
                self.read(read_at, 0, front)?;
                let header = layout::parse_control_header(front, length)
                    .map_err(|_| PersistenceError::Malformed)?;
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
                self.source
                    .remember_payload_directory(pack_id, length, directory);
                (header, views)
            }
        };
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
            let base = *self.records_len;
            let new_end = base + end - start;
            if self.records.len() < new_end {
                self.records.resize(new_end, 0);
            }
            *self.records_len = new_end;
            // What the table's read already brought is not read again.
            let held = table.len().min(end).saturating_sub(start);
            if held > 0 {
                self.records[base..base + held].copy_from_slice(&table[start..start + held]);
            }
            if start + held < end {
                self.work.reads += 1;
                self.work.read_bytes += (end - start - held) as u64;
                read_at(
                    view.start + start + held,
                    &mut self.records[base + held..new_end],
                )?;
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
        let mut used = 0;
        let mut chain = std::mem::take(&mut self.chain);
        let mut completed = true;
        for slot in 0..count {
            let answer = self.rebuild(slot, &mut used, &mut chain);
            let answer = answer.map(|payload| match payload {
                Payload::Room(range) => &self.room[range],
                Payload::Kept(range) => &self.kept[range],
                Payload::Records(range) => &self.records[range],
            });
            let started = self.timed.then(Instant::now);
            let go_on = take(first + slot, answer);
            if let Some(started) = started {
                self.work.take_ns += nanos(started);
            }
            if !go_on {
                completed = false;
                break;
            }
        }
        self.chain = chain;
        if completed {
            self.work.kept_peak = self.work.kept_peak.max(used as u64);
        }
        completed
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
    ) -> StorageResult<Payload> {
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
            // Kept earlier in this window; hash again so every answer carries its own check.
            let item = &self.items[own as usize];
            let (from, length) = (item.kept as usize, payload_length(item)?);
            let chunk = item.place.map(|place| place.role) == Some(ObjectRole::Chunk);
            let expected = item.id;
            let (front_bytes, skip) = layerfs_content::payload_front(length, chunk)?;
            self.work.hashed += 1;
            self.work.hashed_bytes += length as u64;
            let started = self.timed.then(Instant::now);
            let mut hasher = ObjectId::stream();
            hasher.update(&front_bytes[skip + layerfs_content::OBJECT_DOMAIN.len()..]);
            hasher.update(&self.kept[from..from + length]);
            let id = hasher.finish();
            if let Some(started) = started {
                self.work.hash_ns += nanos(started);
            }
            if id != expected {
                return Err(integrity("dependency identity"));
            }
            return Ok(Payload::Kept(from..from + length));
        }
        let mut payload = Payload::Room(0..0);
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
    fn build(&mut self, part: u32, used: &mut usize) -> StorageResult<Payload> {
        let Scan {
            decoder,
            records,
            kept,
            room,
            items,
            work,
            capacities,
            timed,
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
        if item.tag == record::STORED_TAG && base.is_empty() && item.uses == 0 {
            if frame.len() != length {
                return Err(integrity("stored record length"));
            }
            let chunk = place.role == ObjectRole::Chunk;
            let (front_bytes, skip) = layerfs_content::payload_front(length, chunk)?;
            work.hashed += 1;
            work.hashed_bytes += length as u64;
            let started = (*timed).then(Instant::now);
            let mut hasher = ObjectId::stream();
            hasher.update(&front_bytes[skip + layerfs_content::OBJECT_DOMAIN.len()..]);
            hasher.update(frame);
            let id = hasher.finish();
            if let Some(started) = started {
                work.hash_ns += nanos(started);
            }
            if id != item.id {
                return Err(integrity("dependency identity"));
            }
            let range = item.at as usize..(item.at + item.len) as usize;
            let item = &mut items[part as usize];
            item.chain = Chain {
                depth: below.depth,
                canonical: below.canonical + u64::from(place.canonical),
                encoded: below.encoded + u64::from(item.width),
            };
            return Ok(Payload::Records(range));
        }
        let started = (*timed).then(Instant::now);
        let under = base.len();
        let at = place_front(room, under, length);
        if under > 0 {
            room[at - under..at].copy_from_slice(&kept[base]);
        }
        let copied = started.map(|started| {
            let copied = Instant::now();
            work.copy_ns += (copied - started).as_nanos() as u64;
            copied
        });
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
        if let Some(copied) = copied {
            work.unzip_ns += nanos(copied);
        }
        let payload = self.hash(part, at, length)?;
        let item = &mut self.items[part as usize];
        item.chain = Chain {
            depth: below.depth,
            canonical: below.canonical + u64::from(place.canonical),
            encoded: below.encoded + u64::from(item.width),
        };
        if item.uses > 0 {
            let started = self.timed.then(Instant::now);
            if self.kept.len() < *used + length {
                self.kept.resize(*used + length, 0);
            }
            self.kept[*used..*used + length].copy_from_slice(&self.room[payload.clone()]);
            item.kept = *used as u32;
            *used += length;
            if let Some(started) = started {
                self.work.copy_ns += nanos(started);
            }
        }
        Ok(Payload::Room(payload))
    }

    /// Checks the payload at `at` in the room, an item's, against its id.
    fn hash(&mut self, item: u32, at: usize, length: usize) -> StorageResult<Range<usize>> {
        let item = &self.items[item as usize];
        let chunk = item.place.map(|place| place.role) == Some(ObjectRole::Chunk);
        let start = front(&mut self.room, at, length, chunk)?;
        self.work.hashed += 1;
        self.work.hashed_bytes += length as u64;
        let started = self.timed.then(Instant::now);
        let id = ObjectId::for_separated(&self.room[start..at + length]);
        if let Some(started) = started {
            self.work.hash_ns += nanos(started);
        }
        match id == item.id {
            true => Ok(at..at + length),
            false => Err(integrity("dependency identity")),
        }
    }
}

/// Where a rebuilt object's verified payload bytes live during `unpack`.
enum Payload {
    Room(Range<usize>),
    Kept(Range<usize>),
    Records(Range<usize>),
}

/// Tag of a position whose object an earlier position of the window has.
pub(super) const SAME: u8 = 255;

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

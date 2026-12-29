//! One writer alone, and what it says of the chain under each delta it stores
//! (#1477): nobody but the Save counts it. Every depth sent to the provider is
//! compared with the stored records themselves, walked here from the bytes of
//! their packs, with none of the Save's tables, lists or readers; and every
//! object is read back by a new handle.
//!
//! The base is mostly where a count one too small would do harm, at the cap or
//! one below it. Around it: handles kept and new, Saves refused and made again,
//! the table of counts emptied within a walk, a chain memo too small for the
//! chains, lists that are short or gone, and random runs of all of these.
#![allow(dead_code)]
use crate::race_script::leaf_of;
use crate::turn::{this_turn, turn};
use layerfs_content::{
    file::{encode_whole_file_payload, mapping::encode_chunk_object},
    object::encode_bytes_object,
    AdvisoryPredecessors, FinalizedConsumer, FinalizedObject, ObjectId, ObjectRole,
};
use layerfs_storage::{
    encoding::{delta::record::stored_base, framed_record, DecompressionWorkspace},
    location::{InodeValueRow, LocatedChains, LocatedObject, ObjectLocation, SignatureRow},
    pack::{group_view, parse_header, GroupCodec, PackLane},
    policy::StoragePolicy,
    port::*,
    Storage, StorageError,
};
use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
    sync::{
        atomic::{AtomicUsize, Ordering},
        mpsc::Receiver,
        Arc, Mutex,
    },
};

pub type Provider = Arc<dyn PackPersistence>;
type Done = Result<(), PersistenceError>;

/// Every role that is stored as a delta, and the bytes of its versions, or the
/// rows of a leaf. The last ones reach a byte budget before the cap.
const ROLES: [(ObjectRole, usize); 14] = [
    (ObjectRole::WholeFile, 8 << 10),
    (ObjectRole::WholeFile, 24 << 10),
    (ObjectRole::Chunk, 16 << 10),
    (ObjectRole::Chunk, 30 << 10),
    (ObjectRole::DirectoryLeaf, 2_000),
    (ObjectRole::DirectoryLeaf, 5_000),
    (ObjectRole::DirectoryBranch, 5_000),
    (ObjectRole::ExtentLeaf, 5_000),
    (ObjectRole::ExtentBranch, 2_000),
    (ObjectRole::InodeBranch, 5_000),
    (ObjectRole::InodeLeaf, 20),
    (ObjectRole::InodeLeaf, 60),
    (ObjectRole::WholeFile, 120 << 10),
    (ObjectRole::InodeBranch, 7_900),
];
pub const KINDS: usize = ROLES.len();
/// The roles whose counts are kept in the Save's table.
pub const TABLED: [ObjectRole; 3] = [
    ObjectRole::WholeFile,
    ObjectRole::Chunk,
    ObjectRole::InodeLeaf,
];
/// The kinds that can be at the cap.
pub const DEEP: usize = 12;

fn name_of(kind: usize) -> String {
    format!("{:?}", ROLES[kind].0)
}
/// Version `at` of an object: the one before it with a small edit.
fn version_of(kind: usize, tag: u64, at: usize) -> FinalizedObject {
    edited(kind, tag, at, 0)
}
/// The same, and where `last` is given another small edit at the end.
fn edited(kind: usize, tag: u64, at: usize, last: u64) -> FinalizedObject {
    let (role, len) = ROLES[kind];
    if role == ObjectRole::InodeLeaf {
        // Each edit gives one row a new value, over and over.
        let edits = |row: u64| {
            (0..at)
                .filter(|edit| (edit * 13 % len) as u64 == row)
                .count()
        };
        return leaf_of(tag, len as u64, |row| {
            let last = if row + 1 == len as u64 { last } else { 0 };
            format!("{tag} {row} {} {last}", edits(row))
        });
    }
    let mut bytes = Dice::new(tag).bytes(len);
    for edit in 0..at {
        let place = edit * 131 % (len - 16);
        bytes[place..][..8].copy_from_slice(&(edit as u64 + 1).to_le_bytes());
    }
    if last > 0 {
        bytes[len - 8..].copy_from_slice(&last.to_be_bytes());
    }
    let canonical = match role {
        ObjectRole::WholeFile => encode_whole_file_payload(&bytes).unwrap(),
        ObjectRole::Chunk => encode_chunk_object(&bytes).unwrap(),
        _ => encode_bytes_object(&bytes).unwrap(),
    };
    FinalizedObject::new(role, canonical).unwrap()
}

/// A Save says itself that it had counted a base too short.
const SHORT: &str = "a base counted short, stored whole";

/// What a publication meets, once.
#[derive(Clone, Copy, Debug)]
pub enum Fault {
    /// Nothing is stored, and the Save is told so.
    Refused,
    /// All is stored, and the Save is told that nobody knows.
    Uncertain,
}

/// What the Saves sent and the Store kept.
#[derive(Default)]
pub struct Sent {
    /// The base and counted depth of each row inserted since the last check.
    rows: Mutex<BTreeMap<ObjectId, (Option<ObjectId>, u8)>>,
    publications: AtomicUsize,
    /// Meets the publication of this number.
    fault: Mutex<Option<(usize, Fault)>>,
    met: AtomicUsize,
}
impl Sent {
    /// Has the `nth` publication from now on fail.
    fn fail(&self, nth: usize, fault: Fault) {
        let at = self.publications.load(Ordering::SeqCst) + nth;
        *self.fault.lock().unwrap() = Some((at, fault));
    }
    fn around(
        &self,
        batch: &Publication,
        send: impl FnOnce() -> Result<Published, PersistenceError>,
    ) -> Result<Published, PersistenceError> {
        let at = self.publications.fetch_add(1, Ordering::SeqCst);
        let fault = {
            let mut fault = self.fault.lock().unwrap();
            let due = fault.is_some_and(|(due, _)| due == at);
            due.then(|| fault.take().unwrap().1)
        };
        if fault.is_some() {
            self.met.fetch_add(1, Ordering::SeqCst);
        }
        if let Some(Fault::Refused) = fault {
            return Err(PersistenceError::Busy);
        }
        let answer = send()?;
        let mut rows = self.rows.lock().unwrap();
        for (nth, row) in batch.objects.iter().enumerate() {
            if !answer.lost.contains(&row.object_id) {
                rows.insert(row.object_id, (row.base, batch.depths[nth]));
            }
        }
        match fault {
            Some(_) => Err(PersistenceError::Uncertain),
            None => Ok(answer),
        }
    }
}

/// A provider that keeps what is sent through it.
pub struct Watched {
    inner: Provider,
    sent: Arc<Sent>,
    /// Of a provider without peers of its own, a peer in its place.
    stand_in: bool,
}
impl Watched {
    fn over(inner: Provider, stand_in: bool) -> (Provider, Arc<Sent>) {
        let sent = Arc::new(Sent::default());
        let watched = Self {
            inner,
            sent: sent.clone(),
            stand_in,
        };
        (Arc::new(watched), sent)
    }
}
macro_rules! forward {
    ($(fn $name:ident(&self $(, $arg:ident: $kind:ty)*) -> $out:ty;)*) => {
        $(fn $name(&self $(, $arg: $kind)*) -> $out { self.inner.$name($($arg),*) })*
    };
}
impl PackPersistence for Watched {
    forward! {
        fn policy(&self) -> Result<StoragePolicy, PersistenceError>;
        fn locate(&self, ids: &[ObjectId], out: &mut Vec<LocatedObject>) -> Done;
        fn locate_chains(&self, roots: &[ObjectId], rows: &mut Vec<LocatedObject>, chains: &mut LocatedChains) -> Done;
        fn locate_chains_with_packs(&self, roots: &[ObjectId], resident: &[i64], rows: &mut Vec<LocatedObject>, chains: &mut LocatedChains, bodies: &mut Vec<PersistedPack>) -> Done;
        fn locate_chains_with_all_packs(&self, roots: &[ObjectId], resident: &[i64], rows: &mut Vec<LocatedObject>, chains: &mut LocatedChains, bodies: &mut Vec<PersistedPack>, groups: Option<GroupTaker<'_>>) -> Done;
        fn locate_chains_each(&self, roots: &[ObjectId], rows: &mut Vec<LocatedObject>, chains: &mut LocatedChains, unpacked: &mut Vec<ObjectId>) -> Done;
        fn read_groups(&self, reads: &[GroupRead], out: &mut Vec<GroupReadAnswer>) -> Done;
        fn read_groups_classified(&self, reads: &[GroupRead], out: &mut Vec<Result<GroupReadAnswer, PersistenceError>>) -> Done;
        fn read_packs(&self, ids: &[i64], out: &mut Vec<PersistedPack>) -> Done;
        fn read_pack_selection(&self, id: i64, plan: &mut dyn PackReadPlan) -> Result<PersistedPackRead, PersistenceError>;
        fn read_scoped_pack(&self, id: i64, plan: &mut dyn PackReadPlan) -> Result<AcquiredPackRead, PersistenceError>;
        fn inode_values(&self, ordinals: &[u32], out: &mut Vec<InodeValueRow>) -> Done;
        fn inode_values_pair(&self, ordinals: [&[u32]; 2], out: &mut [Vec<InodeValueRow>; 2]) -> Result<bool, PersistenceError>;
        fn signatures(&self, out: &mut Vec<SignatureRow>) -> Done;
        fn reserve(&self, request: Reserve) -> Result<Reserved, PersistenceError>;
        fn whole_pack_bytes(&self) -> usize;
        fn batched_chain_reads(&self) -> bool;
        fn captured_locator_generation(&self) -> Option<u64>;
        fn publication_bytes(&self) -> u64;
        fn publication_pack_cost(&self, pack: &PublishedPack) -> Result<(usize, u64), PersistenceError>;
    }
    fn publish(&self, batch: &Publication) -> Result<Published, PersistenceError> {
        self.sent.around(batch, || self.inner.publish(batch))
    }
    fn publish_captured(&self, batch: &Publication) -> Result<Published, PersistenceError> {
        let send = || self.inner.publish_captured(batch);
        self.sent.around(batch, send)
    }
    fn publish_captured_tail(&self, batch: &Publication) -> Result<Published, PersistenceError> {
        let send = || self.inner.publish_captured_tail(batch);
        self.sent.around(batch, send)
    }
    fn publish_captured_after(
        &self,
        batch: &Publication,
        after: Option<Receiver<bool>>,
    ) -> Result<Published, PersistenceError> {
        if self.stand_in {
            previous_committed(after)?;
            return self.publish(batch);
        }
        let send = || self.inner.publish_captured_after(batch, after);
        self.sent.around(batch, send)
    }
    fn publication_peer(&self) -> Result<Option<Provider>, PersistenceError> {
        let inner = match self.stand_in {
            true => Some(self.inner.clone()),
            false => self.inner.publication_peer()?,
        };
        Ok(inner.map(|inner| {
            Arc::new(Self {
                inner,
                sent: self.sent.clone(),
                stand_in: self.stand_in,
            }) as Provider
        }))
    }
}

/// The stored records as their packs have them. A record never changes, so a
/// base once read is kept.
pub struct Records {
    store: Provider,
    bases: BTreeMap<ObjectId, (ObjectRole, Option<ObjectId>)>,
    decode: DecompressionWorkspace,
}
impl Records {
    pub fn of(store: &Provider) -> Self {
        Self {
            store: store.clone(),
            bases: BTreeMap::new(),
            decode: DecompressionWorkspace::new().unwrap(),
        }
    }
    /// Reads the records of `ids` and of all below them.
    fn read(&mut self, ids: impl Iterator<Item = ObjectId>) {
        let new = |ids: &mut dyn Iterator<Item = ObjectId>, known: &BTreeMap<_, _>| {
            ids.filter(|id| !known.contains_key(id))
                .collect::<BTreeSet<_>>()
        };
        let mut ids = ids;
        let mut wanted = new(&mut ids, &self.bases);
        while !wanted.is_empty() {
            let mut packs = BTreeMap::<i64, Vec<ObjectLocation>>::new();
            for some in wanted.iter().copied().collect::<Vec<_>>().chunks(1_000) {
                let mut rows = Vec::new();
                self.store.locate(some, &mut rows).unwrap();
                assert_eq!(rows.len(), some.len(), "a record or its base is not stored");
                for row in rows {
                    packs
                        .entry(row.pack.pack_id)
                        .or_default()
                        .push(row.location);
                }
            }
            let mut below = Vec::new();
            for (pack, mut rows) in packs {
                let mut read = Vec::new();
                self.store.read_packs(&[pack], &mut read).unwrap();
                let body = read[0].body();
                let header = parse_header(body).unwrap();
                // Decode each group once, still checking every record in it.
                rows.sort_unstable_by_key(|row| row.group_number);
                for group in rows.chunk_by(|a, b| a.group_number == b.group_number) {
                    let view = group_view(body, header, group[0].group_number).unwrap();
                    let bytes = &body[view.start..view.end];
                    let decoded;
                    let bytes = match view.codec {
                        GroupCodec::Raw => bytes,
                        GroupCodec::Zstandard => {
                            decoded = self
                                .decode
                                .decompress_group(bytes, view.decoded_length)
                                .unwrap();
                            &decoded
                        }
                    };
                    for row in group {
                        let nth = match header.lane {
                            PackLane::Singleton => 0,
                            _ => row.record_number,
                        };
                        let record = framed_record(bytes, nth).unwrap();
                        let len = row.canonical_length;
                        let base = stored_base(header.lane, record, len, row.role).unwrap();
                        self.bases.insert(row.object_id, (row.role, base));
                        below.extend(base);
                    }
                }
            }
            wanted = new(&mut below.into_iter(), &self.bases);
        }
    }
    /// How many deltas lie from `id` down to the whole record.
    fn depth(&self, id: ObjectId) -> usize {
        let (mut depth, mut at) = (0, id);
        while let Some(base) = self.bases[&at].1 {
            (depth, at) = (depth + 1, base);
            assert!(depth <= self.bases.len(), "a ring");
        }
        depth
    }
}

/// One Store with one writer, and what it was told.
pub struct Alone {
    pub store: Provider,
    watched: Provider,
    sent: Arc<Sent>,
    records: Records,
    checked: BTreeSet<ObjectId>,
    /// All that was offered, by id.
    offered: BTreeMap<ObjectId, FinalizedObject>,
    /// Objects offered on a base at the cap, and records stored there, by role.
    on_the_cap: BTreeMap<String, usize>,
    at_the_cap: BTreeMap<String, usize>,
    /// The deepest record.
    deepest: usize,
    /// Every way a count or a record was wrong.
    pub broken: Vec<String>,
}
impl Alone {
    pub fn new(store: Provider, stand_in: bool) -> Self {
        let (watched, sent) = Watched::over(store.clone(), stand_in);
        Self {
            records: Records::of(&store),
            store,
            watched,
            sent,
            checked: BTreeSet::new(),
            offered: BTreeMap::new(),
            on_the_cap: BTreeMap::new(),
            at_the_cap: BTreeMap::new(),
            deepest: 0,
            broken: Vec::new(),
        }
    }
    pub fn handle(&self) -> Storage {
        Storage::new(self.watched.clone()).unwrap()
    }
    fn cap(&self, role: ObjectRole) -> usize {
        let policy = self.store.policy().unwrap();
        usize::from(match role {
            ObjectRole::WholeFile => policy.whole_file_delta_max_depth(),
            ObjectRole::Chunk => policy.chunk_delta_max_depth(),
            _ => policy.metadata_delta_max_depth(),
        })
    }
    /// One Save of `objects` on `storage`, then [`Self::check`].
    pub fn save(
        &mut self,
        storage: &Storage,
        objects: &[FinalizedObject],
        captured: bool,
    ) -> Result<(), StorageError> {
        for object in objects {
            let base = object.predecessors().ids().next();
            let stored = base.filter(|base| self.records.bases.contains_key(base));
            if stored.is_some_and(|base| self.records.depth(base) >= self.cap(object.role())) {
                let role = format!("{:?}", object.role());
                *self.on_the_cap.entry(role).or_default() += 1;
            }
            self.offered.insert(object.id(), object.clone());
        }
        let ended = (|| {
            let save = storage.begin_save()?;
            for object in objects {
                let object = object.clone();
                if !captured {
                    save.accept(object)?;
                } else if save.captured_sink().accept(object).is_err() {
                    return Err(save.take_failure().expect("the failure of the Save"));
                }
            }
            save.finish()
        })();
        self.check();
        let outcome = ended?;
        let short = outcome.delta.counted_short + outcome.pool.counted_short;
        (0..short).for_each(|_| self.broken.push(SHORT.to_owned()));
        Ok(())
    }
    fn cap_of(&self, kind: usize) -> usize {
        self.cap(ROLES[kind].0)
    }
    /// Saves each of `objects` by itself: a page, chunk or leaf has no base in
    /// the wave it is in.
    fn each(&mut self, storage: &Storage, objects: &[FinalizedObject], captured: bool) {
        for object in objects {
            let one = std::slice::from_ref(object);
            self.save(storage, one, captured).unwrap();
        }
    }
    /// Fails if no object of `role` was offered on a base at the cap, or no
    /// record is there: the run then says nothing.
    fn reached(&self, role: ObjectRole) {
        let name = format!("{role:?}");
        let reached = [&self.on_the_cap, &self.at_the_cap].map(|at| at.get(&name).is_some());
        assert_eq!(
            reached, [true; 2],
            "{name} never got to its cap: {} deep",
            self.deepest
        );
    }
    /// Compares what was sent since the last time with the records.
    pub fn check(&mut self) {
        // Each Save appends a batch. Do not clone and rescan the entire history.
        let sent = std::mem::take(&mut *self.sent.rows.lock().unwrap());
        let new = |id: &ObjectId| !self.checked.contains(id);
        let ids: Vec<ObjectId> = sent.keys().copied().filter(new).collect();
        self.records.read(ids.iter().copied());
        for id in ids {
            let (base, counted) = sent[&id];
            let (role, stored) = self.records.bases[&id];
            let depth = self.records.depth(id);
            if base != stored {
                self.broken.push(format!("{role:?}: another base was sent"));
            }
            if usize::from(counted) != depth {
                let said = format!("{role:?}: {counted} counted, {depth} stored");
                self.broken.push(said);
            }
            self.deepest = self.deepest.max(depth);
            if depth > self.cap(role) {
                self.broken
                    .push(format!("{role:?}: {depth} is past the cap"));
            }
            if depth == self.cap(role) {
                *self.at_the_cap.entry(format!("{role:?}")).or_default() += 1;
            }
            self.checked.insert(id);
        }
    }
    /// Reads all that is stored back on a new handle, and answers what broke.
    pub fn end(self, what: &str) -> Vec<String> {
        self.read_back(what, 16)
    }
    fn read_back(mut self, what: &str, batch: usize) -> Vec<String> {
        self.check();
        let fresh = Storage::new(self.store.clone()).unwrap();
        let reader = fresh.reader().unwrap();
        let all: Vec<ObjectId> = self.checked.iter().copied().collect();
        let same = |ids: &[ObjectId]| {
            let offered = ids.iter().map(|id| self.offered[id].canonical());
            let read = reader.read_objects(ids);
            read.is_ok_and(|bytes| bytes.iter().map(Vec::as_slice).eq(offered))
        };
        // One by one where a few together do not read back.
        let some: Vec<ObjectId> = all
            .chunks(batch)
            .filter(|ids| !same(ids))
            .flatten()
            .copied()
            .collect();
        for id in some {
            let object = &self.offered[&id];
            match reader.read_objects(&[id]) {
                Ok(bytes) if bytes[0] == object.canonical() => {}
                answer => {
                    let answer = answer.map(|_| "other bytes");
                    let role = object.role();
                    self.broken.push(format!("{role:?} read back: {answer:?}"));
                }
            }
        }
        println!(
            "COUNTS {what}: {} records, at most {} deep, offered on a base at the cap {:?}, stored at the cap {:?}, \
             faults {}, broken {}",
            self.checked.len(),
            self.deepest,
            self.on_the_cap,
            self.at_the_cap,
            self.sent.met.load(Ordering::SeqCst),
            self.broken.len(),
        );
        self.broken
            .iter()
            .take(8)
            .for_each(|said| println!("COUNTS_BROKEN {what}: {said}"));
        self.broken
    }
}

pub fn on(object: FinalizedObject, base: &FinalizedObject) -> FinalizedObject {
    on_id(object, base.id())
}
fn on_id(object: FinalizedObject, base: ObjectId) -> FinalizedObject {
    object.with_predecessors(AdvisoryPredecessors::explicit(base).unwrap())
}
/// Versions `from..to` of one object, each on the one before it.
fn run(kind: usize, tag: u64, from: usize, to: usize) -> Vec<FinalizedObject> {
    let version = |at: usize| match at {
        0 => version_of(kind, tag, 0),
        at => on(version_of(kind, tag, at), &version_of(kind, tag, at - 1)),
    };
    (from..to).map(version).collect()
}

/// A chain past its cap twice, a Save for each version on a kept, a new or now
/// this and now that handle; then as many versions in one Save; then three
/// objects on each of the versions from two below the cap to the cap.
pub fn climb(mut alone: Alone, kind: usize, captured: bool) -> Vec<String> {
    let cap = alone.cap_of(kind);
    let kept = alone.handle();
    let (first, all) = (2 * cap + 4, 3 * cap + 7);
    for (way, tag) in [(0, 11), (1, 12), (2, 13)] {
        for at in 0..first {
            let fresh = alone.handle();
            let storage = [&kept, &fresh, if at % 3 == 1 { &fresh } else { &kept }][way];
            let next = run(kind, tag, at, at + 1);
            alone.save(storage, &next, captured).unwrap();
        }
        let rest = run(kind, tag, first, all);
        alone.save(&kept, &rest, captured).unwrap();
        let near = |at: &usize| {
            let base = version_of(kind, tag, *at).id();
            alone.records.depth(base) + 2 >= cap
        };
        let near: Vec<usize> = (0..all).filter(near).collect();
        let siblings = |at: usize| {
            let base = version_of(kind, tag, at);
            (1..=3).map(move |nth| on(edited(kind, tag, at, nth), &base))
        };
        let siblings: Vec<_> = near.into_iter().flat_map(siblings).collect();
        for some in siblings.chunks(4) {
            alone.save(&kept, some, captured).unwrap();
        }
    }
    if kind < DEEP {
        alone.reached(ROLES[kind].0);
    }
    alone.end(&format!(
        "climb {}/{kind} captured {captured}",
        name_of(kind)
    ))
}

/// A Save of the versions around the cap fails, before or after its rows were
/// stored; the next one on the same handle makes them again and goes on.
pub fn made_again(mut alone: Alone, kind: usize, captured: bool) -> Vec<String> {
    let cap = alone.cap_of(kind);
    let mut tag = 20;
    for fault in [Fault::Refused, Fault::Uncertain] {
        for below in 0..3 {
            for nth in 0..2 {
                tag += 1;
                let from = cap - below;
                let storage = alone.handle();
                alone.each(&storage, &run(kind, tag, 0, from), captured);
                // The next version and, in the same Save, one beside it.
                let mut next = run(kind, tag, from, from + 1);
                next.push(on(
                    edited(kind, tag, from, 9),
                    &version_of(kind, tag, from - 1),
                ));
                alone.sent.fail(nth, fault);
                let failed = alone.save(&storage, &next, captured);
                assert!(failed.is_err() || nth > 0, "no fault was met");
                *alone.sent.fault.lock().unwrap() = None;
                alone.save(&storage, &next, captured).unwrap();
                let more = run(kind, tag, from + 1, from + 3);
                alone.each(&storage, &more, captured);
            }
        }
    }
    alone.reached(ROLES[kind].0);
    alone.end(&format!(
        "made again {}/{kind} captured {captured}",
        name_of(kind)
    ))
}

/// A small object of the roles whose counts are kept in the Save's table.
fn small(role: ObjectRole, tag: u64, at: usize) -> FinalizedObject {
    if role == ObjectRole::InodeLeaf {
        let value = |row: u64| format!("{tag} {row} {}", if row == 0 { at } else { 0 });
        return leaf_of(tag, 12, value);
    }
    let mut bytes = Dice::new(tag).bytes(600);
    bytes[200..208].copy_from_slice(&(at as u64).to_le_bytes());
    let canonical = match role {
        ObjectRole::Chunk => encode_chunk_object(&bytes).unwrap(),
        _ => encode_whole_file_payload(&bytes).unwrap(),
    };
    FinalizedObject::new(role, canonical).unwrap()
}
/// Saves that each walk so many chains that the table of counts, 4,096 entries,
/// is full once and emptied: the walks follow each other without a gap, so it
/// happens within one, and `phase` moves it through every place of a chain.
pub fn emptied(mut alone: Alone, role: ObjectRole, phases: std::ops::Range<usize>) -> Vec<String> {
    let cap = alone.cap(role);
    let chains = 4_096 / (cap + 1) + 40;
    let kept = alone.handle();
    // Keep just the ids so the next level and each phase can name a base
    // without rebuilding and hashing its entire canonical object.
    let mut levels: Vec<Vec<ObjectId>> = Vec::new();
    for at in 0..=cap {
        let level: Vec<_> = (0..chains)
            .map(|tag| {
                let object = small(role, tag as u64, at);
                match levels.last() {
                    Some(ids) => on_id(object, ids[tag]),
                    None => object,
                }
            })
            .collect();
        alone.save(&kept, &level, false).unwrap();
        levels.push(level.iter().map(FinalizedObject::id).collect());
    }
    for phase in this_turn(&format!("emptied {role:?}"), phases) {
        // Its walk leaves `phase` entries and one before the others begin.
        let objects: Vec<_> = (0..chains)
            .map(|tag| {
                let base = if tag == 0 {
                    phase % (cap + 1)
                } else {
                    cap - usize::from((tag + phase) % 2 == 0)
                };
                on_id(small(role, tag as u64, 1_000 + phase), levels[base][tag])
            })
            .collect();
        alone.save(&kept, &objects, phase % 2 == 1).unwrap();
    }
    alone.reached(role);
    // Thousands of small objects: amortize each read demand over 128 ids.
    alone.read_back(&format!("emptied table {role:?}"), 128)
}

/// More chains of pages than the memo holds, and the next versions of each in
/// two Saves of one Commit, which hands the memo on.
pub fn evicted(mut alone: Alone, kind: usize) -> Vec<String> {
    let cap = alone.cap_of(kind);
    let (kept, chains) = (alone.handle(), 260);
    let level = |at: usize| (0..chains).map(move |tag| run(kind, 100 + tag, at, at + 1).remove(0));
    for at in 0..cap - 1 {
        alone
            .save(&kept, &level(at).collect::<Vec<_>>(), false)
            .unwrap();
    }
    for round in 0..3 {
        let carried = kept.carrying_pages();
        for half in 0..2 {
            let from = cap - 1 + 2 * round + half;
            // Up and down, so that the last chains are still held at the turn.
            let mut next: Vec<_> = level(from).collect();
            if half == 1 {
                next.reverse();
            }
            alone.save(&kept, &next, true).unwrap();
        }
        drop(carried);
    }
    alone.reached(ROLES[kind].0);
    alone.end(&format!("evicted memo {}/{kind}", name_of(kind)))
}

/// A small generator: a run is its seed.
struct Dice(u64);
impl Dice {
    fn new(seed: u64) -> Self {
        Self(seed.wrapping_add(1).wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1)
    }
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d) >> 16
    }
    fn of(&mut self, below: usize) -> usize {
        (self.next() % below as u64) as usize
    }
    fn bytes(&mut self, len: usize) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(len + 6);
        while bytes.len() < len {
            bytes.extend_from_slice(&self.next().to_le_bytes()[..6]);
        }
        bytes.truncate(len);
        bytes
    }
}

/// One random history of one writer. `disturb` changes what is no record: it
/// is given a number between the Saves.
pub fn random(mut alone: Alone, seed: u64, disturb: Option<&dyn Fn(u64)>) -> Vec<String> {
    let mut dice = Dice::new(seed);
    // The kind, the tag and the next version of each object. Half of them start
    // with a chain that is up to two versions from the cap.
    let mut families: Vec<(usize, u64, usize)> = (0..3 + dice.of(4))
        .map(|nth| (dice.of(KINDS), seed * 1_000 + nth as u64, 0))
        .collect();
    let mut handles = vec![alone.handle(), alone.handle()];
    let mut stored: Vec<FinalizedObject> = Vec::new();
    for (kind, tag, at) in &mut families {
        if dice.of(2) == 0 {
            *at = alone.cap_of(*kind) - dice.of(3) + 1;
            alone.each(&handles[0], &run(*kind, *tag, 0, *at), false);
        }
    }
    for step in 0..14 + dice.of(10) {
        if dice.of(5) == 0 {
            handles[dice.of(2)] = alone.handle();
        }
        let storage = &handles[usize::from(dice.of(4) == 0)];
        if let (Some(disturb), 0) = (disturb, dice.of(3)) {
            disturb(dice.next());
        }
        // A reader of the handle binds the places of lists.
        if !stored.is_empty() && dice.of(3) == 0 {
            let some = &stored[dice.of(stored.len())];
            if let Ok(read) = storage.reader().unwrap().read_objects(&[some.id()]) {
                assert!(read[0] == some.canonical());
            }
        }
        let carried = (dice.of(4) == 0).then(|| storage.carrying_pages());
        for _ in 0..1 + usize::from(carried.is_some()) {
            let mut objects = Vec::new();
            let mut next = families.clone();
            for (kind, tag, at) in &mut next {
                if dice.of(4) == 0 {
                    continue;
                }
                let many = [1, 1, 2, 3, alone.cap_of(*kind) + 2][dice.of(5)];
                if *at + many >= 60 {
                    (*tag, *at) = (*tag + 100, 0);
                }
                for version in *at..*at + many {
                    let object = version_of(*kind, *tag, version);
                    let below = match dice.of(12) {
                        _ if version == 0 => None,
                        0 => None,
                        1 | 2 => Some(dice.of(version)),
                        _ => Some(version - 1),
                    };
                    objects.push(match below {
                        Some(below) => on(object, &version_of(*kind, *tag, below)),
                        None => object,
                    });
                }
                *at += many;
                // Others of the role between them, so that packs fill.
                if dice.of(3) == 0 {
                    let others = [4, 40, 160][dice.of(3)];
                    let role = objects.last().unwrap().role();
                    if matches!(role, ObjectRole::WholeFile | ObjectRole::Chunk) {
                        let tag = dice.next();
                        objects.extend((0..others).map(|nth| small(role, tag + nth, 0)));
                    }
                }
            }
            if dice.of(5) == 0 {
                let fault = [Fault::Refused, Fault::Uncertain][dice.of(2)];
                alone.sent.fail(dice.of(3), fault);
            }
            let ended = alone.save(storage, &objects, dice.of(2) == 0);
            let fault = alone.sent.fault.lock().unwrap().take();
            match ended {
                Ok(()) => {}
                // It met the fault; most are made again.
                Err(_) if fault.is_none() && dice.of(4) > 0 => {
                    if let Err(error) = alone.save(storage, &objects, dice.of(2) == 0) {
                        alone
                            .broken
                            .push(format!("step {step}, made again: {error:?}"));
                    }
                }
                Err(_) if fault.is_none() => continue,
                Err(error) => alone.broken.push(format!("step {step}: {error:?}")),
            }
            families = next;
            stored.extend(objects);
        }
    }
    alone.check();
    AT_THE_CAPS.with_borrow_mut(|[offered, stored]| {
        offered.extend(alone.on_the_cap.keys().cloned());
        stored.extend(alone.at_the_cap.keys().cloned());
    });
    alone.end(&format!("random {seed}"))
}

thread_local! {
    /// The roles the random runs of a thread offered an object of on a base at
    /// the cap, and those they stored a record of there.
    static AT_THE_CAPS: RefCell<[BTreeSet<String>; 2]> = const {
        RefCell::new([BTreeSet::new(), BTreeSet::new()])
    };
}

/// Runs the seeds, or `LAYERFS_COUNT_SEEDS` of them from `LAYERFS_COUNT_FIRST`
/// (0) on, and fails with all that broke. The seeds asked for here, all of them,
/// must get to the cap of a file, a page and a leaf: elsewhere a wrong count
/// does no harm. A run's turn of them must store something at a cap.
pub fn randoms(what: &str, seeds: std::ops::Range<u64>, each: impl Fn(u64) -> Vec<String>) {
    let knob = |name: &str| std::env::var(name).ok().map(|value| value.parse().unwrap());
    let first: u64 = knob("LAYERFS_COUNT_FIRST").unwrap_or(0);
    let asked = knob("LAYERFS_COUNT_SEEDS").map(|count: u64| first..first + count);
    let (own, every) = (asked.is_none(), turn().is_none());
    AT_THE_CAPS.take();
    let seeds: Vec<u64> = match asked {
        Some(asked) => asked.collect(),
        None => this_turn(what, seeds),
    };
    let mut broken = Vec::new();
    for &seed in &seeds {
        broken.extend(
            each(seed)
                .into_iter()
                .map(|said| format!("seed {seed}: {said}")),
        );
    }
    println!("COUNTS {what}: seeds {seeds:?}, broken {}", broken.len());
    AT_THE_CAPS.with_borrow(|caps| {
        println!("COUNTS {what}: offered on a base at the cap and stored there {caps:?}");
        for role in ["WholeFile", "DirectoryLeaf", "InodeLeaf"] {
            let reached = caps.iter().all(|roles| roles.contains(role));
            let kept = !(own && every) || reached;
            assert!(kept, "{role} never got to its cap: {caps:?}");
        }
        assert!(!own || !caps[1].is_empty(), "nothing was stored at a cap");
    });
    none(broken);
}
/// `run` for each of `kinds`, by a plain Save and a captured one, and all that
/// broke.
pub fn each(
    kinds: std::ops::Range<usize>,
    run: impl Fn(usize, bool) -> Vec<String>,
) -> Vec<String> {
    let both = |kind| [(kind, false), (kind, true)];
    let runs = this_turn("kinds", kinds.flat_map(both));
    runs.into_iter()
        .flat_map(|(kind, captured)| run(kind, captured))
        .collect()
}
/// Fails with what broke.
pub fn none(broken: Vec<String>) {
    let some = &broken[..broken.len().min(20)];
    assert!(broken.is_empty(), "{} broken: {some:#?}", broken.len());
}

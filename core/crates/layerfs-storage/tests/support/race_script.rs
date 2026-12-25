//! One random race over a Store, any provider (#1439): a captured Save of
//! objects of every delta role, sizes near the byte budgets, each declared on
//! an earlier version, while one to three other writers store chains of the same
//! versions, at random depths and with inode ordinals of other ranges. A seed
//! names the race; only the threads' timing is not its own.
//!
//! Afterwards every object the Store has reads back with its bytes, and the
//! Save succeeded, or was refused and succeeds when made again.
#![allow(dead_code)]
use layerfs_content::{
    file::{encode_whole_file_payload, mapping::encode_chunk_object},
    inode_leaf::{encode_inode_value, InodeKind, InodeLeaf, InodeLeafRow, InodeValue},
    object::{
        encode_bytes_object,
        inode_leaf::{InodeMetadata, LEAF_ROW_BYTES},
    },
    AdvisoryPredecessors, FinalizedConsumer, FinalizedObject, ObjectId, ObjectRole,
};
use layerfs_storage::{
    location::{InodeValueRow, LocatedChains, LocatedObject, SignatureRow},
    policy::StoragePolicy,
    port::*,
    Storage, StorageError,
};
use std::{
    collections::BTreeMap,
    sync::{
        atomic::{AtomicUsize, Ordering},
        mpsc::Receiver,
        Arc, Mutex, OnceLock,
    },
    time::{Duration, Instant},
};

type Provider = Arc<dyn PackPersistence>;
type Done = Result<(), PersistenceError>;

/// A small generator: the race is its seed.
pub struct Dice(u64);
impl Dice {
    pub fn new(seed: u64) -> Self {
        Self(seed.wrapping_add(1).wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1)
    }
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d) >> 16
    }
    /// One of `0..below`.
    fn of(&mut self, below: usize) -> usize {
        (self.next() % below as u64) as usize
    }
    fn bytes(&mut self, len: usize) -> Vec<u8> {
        let mut bytes: Vec<u8> = (0..len / 6 + 1)
            .flat_map(|_| self.next().to_le_bytes()[..6].to_vec())
            .collect();
        bytes.truncate(len);
        bytes
    }
}

/// How the bytes of a family's objects are framed, their size and the cap of
/// their chains by the default policy.
#[derive(Clone, Copy, Debug)]
struct Kind {
    role: ObjectRole,
    len: usize,
    cap: usize,
}
const KINDS: [Kind; 12] = [
    kind(ObjectRole::WholeFile, 8 << 10, 16),
    kind(ObjectRole::WholeFile, 120 << 10, 16),
    kind(ObjectRole::Chunk, 16 << 10, 8),
    kind(ObjectRole::Chunk, 30 << 10, 8),
    kind(ObjectRole::DirectoryLeaf, 2_000, 8),
    kind(ObjectRole::DirectoryLeaf, 7_900, 8),
    kind(ObjectRole::DirectoryBranch, 7_300, 8),
    kind(ObjectRole::ExtentLeaf, 7_900, 8),
    kind(ObjectRole::ExtentBranch, 2_000, 8),
    kind(ObjectRole::InodeBranch, 7_300, 8),
    kind(ObjectRole::InodeLeaf, 64, 8),
    kind(ObjectRole::InodeLeaf, 90, 8),
];
const fn kind(role: ObjectRole, len: usize, cap: usize) -> Kind {
    Kind { role, len, cap }
}

/// Versions of one object, each a small edit of the one before.
#[derive(Clone)]
struct Family {
    kind: Kind,
    tag: u64,
}
impl Family {
    fn version(&self, at: usize) -> FinalizedObject {
        let Kind { role, len, .. } = self.kind;
        if role == ObjectRole::InodeLeaf {
            return leaf(self.tag, len as u64, at as u64);
        }
        let mut bytes = Dice::new(self.tag).bytes(len);
        for edit in 0..at {
            let place = edit * 131 % (len - 8);
            bytes[place..][..8].copy_from_slice(&(edit as u64 + 1).to_le_bytes());
        }
        let canonical = match role {
            ObjectRole::WholeFile => encode_whole_file_payload(&bytes).unwrap(),
            ObjectRole::Chunk => encode_chunk_object(&bytes).unwrap(),
            _ => encode_bytes_object(&bytes).unwrap(),
        };
        FinalizedObject::new(role, canonical).unwrap()
    }
}

impl Family {
    /// Unlike objects of the same role, enough to fill a pack. The leaves share
    /// one value: this Save numbers the values of its versions near each other.
    fn fillers(&self) -> impl Iterator<Item = FinalizedObject> + '_ {
        let (count, len) = match self.kind.role {
            ObjectRole::Chunk => (36, 30 << 10),
            ObjectRole::InodeLeaf => (220, 64),
            _ => (150, 2_000),
        };
        (1..=count).map(move |nth| {
            let tag = self.tag + (nth << 32);
            match self.kind.role {
                ObjectRole::InodeLeaf => leaf_of(tag, len as u64, |_| "one".to_owned()),
                role => Family {
                    kind: Kind { role, len, cap: 0 },
                    tag,
                }
                .version(0),
            }
        })
    }
}

/// A leaf of `rows` rows, `at` of which have new values.
fn leaf(tag: u64, rows: u64, at: u64) -> FinalizedObject {
    leaf_of(tag, rows, |row| {
        format!("{tag} {row} {}", (row * 13 % rows) < at)
    })
}

/// A leaf of `rows` rows, each value named by `named`.
pub fn leaf_of(tag: u64, rows: u64, named: impl Fn(u64) -> String) -> FinalizedObject {
    let first = (tag ^ (tag >> 25)) % 100_000_000 * 128;
    let rows: Vec<_> = (0..rows)
        .map(|row| InodeLeafRow {
            serial: first + row + 1,
            value: encode_inode_value(InodeValue {
                kind: InodeKind::RegularFile,
                namespace_ref_count: 1,
                content_root: ObjectId::for_bytes(named(row).as_bytes()),
                metadata_root: InodeMetadata::Root(ObjectId::for_bytes(b"metadata")),
            }),
        })
        .collect();
    let subtree_bytes = rows.len() as u64 * LEAF_ROW_BYTES as u64;
    let canonical = InodeLeaf {
        subtree_bytes,
        rows,
    }
    .encode()
    .unwrap();
    FinalizedObject::new(ObjectRole::InodeLeaf, canonical).unwrap()
}

fn on(object: FinalizedObject, base: ObjectId) -> FinalizedObject {
    object.with_predecessors(AdvisoryPredecessors::explicit(base).unwrap())
}

/// What `stale_lists.rs` takes of one kind.
pub fn cap_of(kind: usize) -> usize {
    KINDS[kind].cap
}
pub fn name_of(kind: usize) -> String {
    format!("{:?}", KINDS[kind].role)
}
pub fn version_of(kind: usize, tag: u64, at: usize) -> FinalizedObject {
    let kind = KINDS[kind];
    Family { kind, tag }.version(at)
}

/// Files unlike any other, which fill the waves.
fn unlike() -> &'static [FinalizedObject] {
    static FILES: OnceLock<Vec<FinalizedObject>> = OnceLock::new();
    FILES.get_or_init(|| {
        (0..400)
            .map(|nth| {
                let bytes = Dice::new((1 << 40) | nth).bytes((128 << 10) - 1);
                let canonical = encode_whole_file_payload(&bytes).unwrap();
                FinalizedObject::new(ObjectRole::WholeFile, canonical).unwrap()
            })
            .collect()
    })
}

/// What another writer stores, one Save each, and when.
struct Other {
    /// Before the Save sends this wave, else before it takes this object.
    wave: bool,
    at: usize,
    objects: Vec<FinalizedObject>,
}

#[derive(Default)]
struct Script {
    others: Mutex<Vec<Other>>,
    sent: AtomicUsize,
    /// Objects whose registration another writer's preceded.
    lost: AtomicUsize,
    failed: Mutex<Vec<String>>,
    after: Option<Box<dyn Fn() + Send + Sync>>,
}
impl Script {
    /// Runs the writers due at wave or object `at`.
    fn run(&self, to: &Provider, wave: bool, at: usize) {
        let mut due = Vec::new();
        self.others.lock().unwrap().retain_mut(|other| {
            let now = other.wave == wave && other.at <= at;
            if now {
                due.push(std::mem::take(&mut other.objects));
            }
            !now
        });
        if due.is_empty() {
            return;
        }
        std::thread::scope(|scope| {
            for objects in due {
                scope.spawn(move || {
                    let ended = Storage::new(to.clone()).and_then(|storage| {
                        for object in objects {
                            let save = storage.begin_save()?;
                            if save.accept(object).is_err() {
                                return Err(save.take_failure().unwrap());
                            }
                            save.finish()?;
                        }
                        Ok(())
                    });
                    if let Err(error) = ended {
                        self.failed.lock().unwrap().push(format!("{error:?}"));
                    }
                });
            }
        });
        if let Some(after) = &self.after {
            after();
        }
        // The wave stays in flight while the Save goes on for a while.
        if wave {
            let limit = Instant::now() + Duration::from_millis(150);
            while self.sent.load(Ordering::SeqCst) < at + 4 && Instant::now() < limit {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
    }
}

/// The provider the Save uses: it sends its waves on `peer`.
struct Scripted {
    inner: Provider,
    /// Another session of the same Store, for the other writers.
    other: Provider,
    script: Arc<Script>,
    /// Of a provider without peers of its own, a peer in its place.
    stand_in: bool,
    peer: bool,
}

impl Scripted {
    /// Counts what a publication of the Save lost.
    fn counted(
        &self,
        answer: Result<Published, PersistenceError>,
    ) -> Result<Published, PersistenceError> {
        let lost = answer.as_ref().map_or(0, |answer| answer.lost.len());
        self.script.lost.fetch_add(lost, Ordering::SeqCst);
        answer
    }
}

macro_rules! forward {
    ($(fn $name:ident(&self $(, $arg:ident: $kind:ty)*) -> $out:ty;)*) => {
        $(fn $name(&self $(, $arg: $kind)*) -> $out {
            self.inner.$name($($arg),*)
        })*
    };
}
impl PackPersistence for Scripted {
    forward! {
        fn policy(&self) -> Result<StoragePolicy, PersistenceError>;
        fn locate(&self, ids: &[ObjectId], out: &mut Vec<LocatedObject>) -> Done;
        fn locate_chains(&self, roots: &[ObjectId], rows: &mut Vec<LocatedObject>, chains: &mut LocatedChains) -> Done;
        fn locate_chains_with_packs(&self, roots: &[ObjectId], resident: &[i64], rows: &mut Vec<LocatedObject>, chains: &mut LocatedChains, bodies: &mut Vec<PersistedPack>) -> Done;
        fn locate_chains_with_all_packs(&self, roots: &[ObjectId], resident: &[i64], rows: &mut Vec<LocatedObject>, chains: &mut LocatedChains, bodies: &mut Vec<PersistedPack>) -> Done;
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
        self.counted(self.inner.publish(batch))
    }
    fn publish_captured(&self, batch: &Publication) -> Result<Published, PersistenceError> {
        self.counted(self.inner.publish_captured(batch))
    }
    fn publish_captured_tail(&self, batch: &Publication) -> Result<Published, PersistenceError> {
        self.counted(self.inner.publish_captured_tail(batch))
    }
    fn publish_captured_after(
        &self,
        batch: &Publication,
        after: Option<Receiver<bool>>,
    ) -> Result<Published, PersistenceError> {
        if self.peer {
            let at = self.script.sent.fetch_add(1, Ordering::SeqCst);
            self.script.run(&self.other, true, at);
        }
        if self.stand_in {
            previous_committed(after)?;
            return self.publish(batch);
        }
        self.counted(self.inner.publish_captured_after(batch, after))
    }
    fn publication_peer(&self) -> Result<Option<Provider>, PersistenceError> {
        let inner = match self.stand_in {
            true => Some(self.inner.clone()),
            false => self.inner.publication_peer()?,
        };
        Ok(inner.map(|inner| {
            Arc::new(Self {
                inner,
                other: self.other.clone(),
                script: self.script.clone(),
                stand_in: self.stand_in,
                peer: true,
            }) as Provider
        }))
    }
}

/// How the Save ended.
#[derive(Clone, Debug, Default)]
pub struct Ended {
    /// It was refused, with these words, and made again.
    pub refused: Option<String>,
    /// Registrations another writer's preceded: not what the Save found
    /// stored before it made a record.
    pub lost: u64,
    /// Every way the race broke the rule, the seed's role and size first.
    pub broken: Vec<String>,
}

/// Who sends the waves of the Save.
#[derive(Clone, Copy, PartialEq)]
pub enum Peers {
    /// The provider's own peers.
    Own,
    /// A provider without peers is given one.
    StandIn,
    /// Nobody: there is one connection, and nothing is in flight.
    None,
}

/// The Store of a race: two sessions of it.
pub struct Setup {
    pub mine: Provider,
    pub other: Provider,
    pub peers: Peers,
    /// About how many unlike files one wave carries.
    pub full: usize,
    /// Runs after each time other writers stored something.
    pub after: Option<Box<dyn Fn() + Send + Sync>>,
}

/// The race `seed`. `prepare` sets the Save's handle up, for the first try or
/// the next; with `may_refuse` a refused Save is made again.
pub fn race(seed: u64, setup: Setup, prepare: impl Fn(&Storage, bool), may_refuse: bool) -> Ended {
    let Setup {
        mine,
        other,
        peers,
        full,
        after,
    } = setup;
    let mut dice = Dice::new(seed);
    let families: Vec<_> = (0..3 + dice.of(3))
        .map(|nth| Family {
            kind: KINDS[dice.of(KINDS.len())],
            tag: seed * 64 + nth as u64,
        })
        .collect();
    let mut every: BTreeMap<ObjectId, (FinalizedObject, String)> = BTreeMap::new();
    let mut note = |family: &Family, at: usize, object: &FinalizedObject| {
        let name = format!("{:?}/{} v{at}", family.kind.role, family.kind.len);
        every.insert(object.id(), (object.clone(), name));
    };
    // The Save's own objects: versions of each family, on an earlier one.
    let mut objects: Vec<FinalizedObject> = Vec::new();
    let mut others = Vec::new();
    let waves = 3;
    let span = waves * full;
    let mut placed: Vec<(usize, FinalizedObject)> = Vec::new();
    let mut before = Vec::new();
    for family in &families {
        let cap = family.kind.cap;
        // Late enough that a chain to it can be at the cap.
        let mut at = cap + dice.of(4);
        let mut place = dice.of(span / 2);
        let start = place;
        let mut own = Vec::new();
        for _ in 0..2 + dice.of(6) {
            let mut object = family.version(at);
            let base = match (own.last(), dice.of(8)) {
                (Some(last), 0..=4) => Some(*last),
                (Some(_), 5) => Some(own[dice.of(own.len())]),
                (_, 7) => None,
                _ => Some(at - 1),
            };
            if let Some(base) = base {
                object = on(object, family.version(base).id());
            }
            note(family, at, &object);
            placed.push((place, object));
            own.push(at);
            at += 1 + dice.of(2);
            place += dice.of(full);
        }
        // Its pack is full, and so in flight, only with others of its kind.
        // With nothing in flight it can only lose while its pack stays open.
        if family.kind.role != ObjectRole::WholeFile && peers != Peers::None {
            placed.extend(family.fillers().map(|object| (start, object)));
        }
        // Another writer's chain to one of the first of them, often at the
        // cap or with as many bytes as a chain may have, and on past it.
        for _ in 0..1 + dice.of(2) {
            let target = own[[0, 0, 0, 1][dice.of(4)].min(own.len() - 1)];
            let deep = match dice.of(3) {
                0 => dice.of(cap + 1),
                1 => cap,
                _ => cap - 1,
            };
            let from = target.saturating_sub(deep);
            let to = target + [0, 0, 1, 2][dice.of(4)];
            // Leaves of its own first: its ordinals are of another range.
            let mut theirs: Vec<_> = (0..dice.of(8) as u64)
                .map(|nth| leaf(seed * 64 + 40 + nth, 64, 0))
                .collect();
            for at in from..=to {
                let mut object = family.version(at);
                if at > from {
                    object = on(object, family.version(at - 1).id());
                }
                note(family, at, &object);
                theirs.push(object);
            }
            match dice.of(6) {
                0 => before.extend(theirs),
                when => {
                    let wave = when < 5 && peers != Peers::None;
                    // Mostly just before the wave with the target commits, or
                    // while the target waits to be sent.
                    let at = match (wave, dice.of(4)) {
                        (true, 0) => dice.of(waves),
                        (true, _) => start / full,
                        // Looked for, and its pack still open.
                        (false, _) if peers == Peers::None => start + full + dice.of(full),
                        (false, _) => start + 1 + dice.of(full),
                    };
                    others.push(Other {
                        wave,
                        at,
                        objects: theirs,
                    });
                }
            }
        }
    }
    placed.sort_by_key(|(place, _)| *place);
    let mut placed = placed.into_iter().peekable();
    for (nth, file) in unlike()[..span].iter().enumerate() {
        while placed.peek().is_some_and(|(place, _)| *place <= nth) {
            objects.push(placed.next().unwrap().1);
        }
        objects.push(file.clone());
    }
    objects.extend(placed.map(|(_, object)| object));
    let script = Arc::new(Script {
        after,
        ..Script::default()
    });
    script.others.lock().unwrap().push(Other {
        wave: false,
        at: 0,
        objects: before,
    });
    script.run(&other, false, 0);
    *script.others.lock().unwrap() = others;
    let storage = Storage::new(Arc::new(Scripted {
        inner: mine,
        other: other.clone(),
        script: script.clone(),
        stand_in: peers == Peers::StandIn,
        peer: false,
    }))
    .unwrap();
    prepare(&storage, true);
    let mut ended = Ended::default();
    let save = |script: Option<&Script>| {
        let save = storage.begin_save()?;
        let mut sink = save.captured_sink();
        for (at, object) in objects.iter().enumerate() {
            if let Some(script) = script {
                script.run(&other, false, at);
            }
            if sink.accept(object.clone()).is_err() {
                return Err(save.take_failure().expect("the failure of the Save"));
            }
        }
        save.finish()
    };
    let first = save(Some(&script));
    if let Ok(outcome) = &first {
        let short = outcome.delta.counted_short + outcome.pool.counted_short;
        if short > 0 {
            let said = format!("{short} bases counted short (#1477)");
            ended.broken.push(said);
        }
    }
    ended.lost = script.lost.load(Ordering::SeqCst) as u64;
    let read = |ended: &mut Ended, all: bool| {
        let storage = Storage::new(other.clone()).unwrap();
        let reader = storage.reader().unwrap();
        for (id, (object, name)) in &every {
            match reader.read_objects(&[*id]) {
                Ok(bytes) if bytes[0] == object.canonical() => {}
                Err(StorageError::ObjectMissing(missing)) if missing == *id && !all => {}
                answer => ended
                    .broken
                    .push(format!("{name}: {:?}", answer.map(|_| "other bytes"))),
            }
        }
    };
    match first {
        Ok(_) => {
            read(&mut ended, false);
            let own = Storage::new(other.clone()).unwrap();
            let reader = own.reader().unwrap();
            for object in &objects {
                if let Err(StorageError::ObjectMissing(_)) = reader.read_objects(&[object.id()]) {
                    ended.broken.push(format!("missing: {:?}", object.role()));
                }
            }
        }
        Err(error @ (StorageError::Integrity(_) | StorageError::Unreadable { .. }))
            if may_refuse =>
        {
            ended.refused = Some(error.to_string());
            read(&mut ended, false);
            prepare(&storage, false);
            if let Err(error) = save(None) {
                ended.broken.push(format!("made again: {error:?}"));
            }
            read(&mut ended, false);
        }
        Err(error) => ended.broken.push(format!("the Save failed: {error:?}")),
    }
    let failed = std::mem::take(&mut *script.failed.lock().unwrap());
    ended.broken.extend(
        failed
            .into_iter()
            .map(|error| format!("another writer: {error}")),
    );
    ended
}

/// Runs the races `seeds`, or `LAYERFS_RACE_SEEDS` races from
/// `LAYERFS_RACE_FIRST` (0) on, and fails with every one that broke.
pub fn races(what: &str, seeds: &[u64], each: impl Fn(u64) -> Ended) {
    let knob = |name: &str| std::env::var(name).ok().map(|value| value.parse().unwrap());
    let first: u64 = knob("LAYERFS_RACE_FIRST").unwrap_or(0);
    let seeds = knob("LAYERFS_RACE_SEEDS").map_or(seeds.to_vec(), |count: u64| {
        (first..first + count).collect()
    });
    let (mut refused, mut lost, mut raced, mut broken) = (BTreeMap::new(), 0, 0, 0);
    for seed in &seeds {
        let ended = each(*seed);
        lost += ended.lost;
        raced += u64::from(ended.lost > 0 || ended.refused.is_some());
        if let Some(words) = ended.refused {
            *refused.entry(words).or_insert(0) += 1;
        }
        for error in &ended.broken {
            println!("RACE_BROKEN {what} seed {seed}: {error}");
        }
        broken += u64::from(!ended.broken.is_empty());
    }
    println!(
        "RACES {what}: {} seeds, {raced} lost an object ({lost} in all), refused {refused:?}, broken {broken}",
        seeds.len()
    );
    assert_eq!(broken, 0, "races broke");
    assert!(raced > 0, "no race was lost");
}

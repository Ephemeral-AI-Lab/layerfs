//! #1439: a captured Save selects an object against a delta base whose wave is
//! still in flight, while another session stores that base first, on a deeper
//! chain, on a real Store. The Save succeeds, so every object it stored must
//! read back.
//!
//! `Raced` only holds the first wave back until the next one was sent (or the
//! Save stands still, waiting for the first), as a slow server would, and then
//! lets the other session save: every call goes to the real PostgreSQL handle.
//! It names a smaller publication than PostgreSQL's, so that a race needs a
//! quarter of the files to fill its waves; one race has the provider's own.
//!
//! The tests `backstop_alone_…` run with selection's own checks off
//! (`Storage::set_save_settles`): a record on a base in flight that nobody
//! could read is then stored again whole before it is sent
//! (`save/publish/unsettled.rs`), and one on a chain that passes through such
//! an object refuses the Save (`save/publish/backstop.rs`). The tests `the_statement_…` show the second
//! limit in the statement that inserts the row, by the depth the Save counted.
//!
//! Needs `LAYERFS_TEST_POSTGRES_URL`; NOT_RUN without it.
use crate::chains::{decode, hinted, lists, noise, row, storage, url, whole, Store};
use layerfs_content::{
    file::mapping::encode_chunk_object, FinalizedConsumer, FinalizedObject, ObjectId, ObjectRole,
};
use layerfs_storage::{
    location::{InodeValueRow, LocatedChains, LocatedObject, SignatureRow},
    policy::{StoragePolicy, TRANSACTION_CANONICAL_BYTES_LIMIT},
    port::*,
    Storage, StorageError, WriteOutcome,
};
use std::cell::Cell;
use std::sync::{
    atomic::{AtomicBool, AtomicUsize, Ordering},
    mpsc::Receiver,
    Arc, Mutex,
};
use std::time::{Duration, Instant};

pub(crate) type Step = Box<dyn FnOnce() + Send>;
type Done = Result<(), PersistenceError>;

#[derive(Default)]
pub(crate) struct Race {
    /// The policy the Save is told instead of the Store's.
    policy: Option<StoragePolicy>,
    /// The Save publishes as much at once as the provider takes, 16 MiB; else
    /// the least there is, 4 MiB.
    wide: bool,
    /// Runs on the first wave's peer, before that wave reaches the server.
    pub(crate) before: Mutex<Option<Step>>,
    /// Waves handed to a peer so far.
    sent: AtomicUsize,
    /// Waves sent when the first one was let go: 2 or more when a later wave
    /// was selected and sent while the first was in flight.
    pub(crate) sent_at_release: AtomicUsize,
    /// Objects handed to the Save, now and when the first wave was let go.
    given: AtomicUsize,
    given_at_release: AtomicUsize,
    /// The place of the object the first wave is held for ([`Self::until`]).
    later: AtomicUsize,
    /// The other session saves as soon as the first wave is sent, and the
    /// Save under test goes on once it did; else just before that wave is
    /// let go.
    early: bool,
    stored: AtomicBool,
    /// Objects this Save sent whose registration another writer's preceded:
    /// not those it found stored before it made a record.
    lost: Mutex<Vec<ObjectId>>,
}

impl Race {
    /// Notes that the Save is handed one more object.
    pub(crate) fn gives(&self) {
        self.given.fetch_add(1, Ordering::SeqCst);
    }
    /// Holds the first wave until the Save was handed the object at `later`,
    /// however slow it is.
    pub(crate) fn until(&self, later: usize) {
        self.later.store(later, Ordering::SeqCst);
    }
    /// Waits until the Save was handed the object at `later`, and then until a
    /// second wave is sent, or the Save takes no more: it waits for the first
    /// one. Five seconds at most; [`Self::assert_reached`] tells.
    fn wait_for_the_next(&self) {
        const STILL: Duration = Duration::from_millis(400);
        let limit = Instant::now() + Duration::from_secs(5);
        let later = self.later.load(Ordering::SeqCst);
        let (mut given, mut since) = (0, Instant::now());
        while Instant::now() < limit {
            let now = self.given.load(Ordering::SeqCst);
            if now != given {
                (given, since) = (now, Instant::now());
            }
            let taken = given > later;
            if taken && (self.sent.load(Ordering::SeqCst) > 1 || since.elapsed() > STILL) {
                return;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    }
    /// The race happened: the first wave was held until the Save had been
    /// handed the object at `later`. Then either the Save went on and sent
    /// its next wave, or it was waiting for the first one; or it was refused
    /// while that one is still held.
    pub(crate) fn assert_reached(&self, later: usize) {
        assert!(self.sent.load(Ordering::SeqCst) > 0, "no wave was sent");
        let given = match self.given_at_release.load(Ordering::SeqCst) {
            0 => self.given.load(Ordering::SeqCst),
            at_release => at_release,
        };
        assert!(given > later, "{given} objects while it was in flight");
    }
    /// Each object the Save did not insert was one it made and sent, which
    /// lost: none was found stored before the Save handled it.
    pub(crate) fn assert_all_lost(&self, outcome: &WriteOutcome) {
        let lost = self.lost.lock().unwrap().len() as u64;
        assert_eq!(outcome.reused, lost, "found stored, not lost in a race");
    }
}

pub(crate) struct Raced {
    pub(crate) inner: Arc<dyn PackPersistence>,
    pub(crate) race: Arc<Race>,
}

impl Raced {
    /// Notes what a publication of the Save lost.
    fn noted(
        &self,
        answer: Result<Published, PersistenceError>,
    ) -> Result<Published, PersistenceError> {
        if let Ok(answer) = &answer {
            self.race.lost.lock().unwrap().extend(&answer.lost);
        }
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

impl PackPersistence for Raced {
    forward! {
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
        fn publication_pack_cost(&self, pack: &PublishedPack) -> Result<(usize, u64), PersistenceError>;
    }
    fn publish(&self, batch: &Publication) -> Result<Published, PersistenceError> {
        self.noted(self.inner.publish(batch))
    }
    fn publish_captured(&self, batch: &Publication) -> Result<Published, PersistenceError> {
        self.noted(self.inner.publish_captured(batch))
    }
    fn publish_captured_tail(&self, batch: &Publication) -> Result<Published, PersistenceError> {
        self.noted(self.inner.publish_captured_tail(batch))
    }
    fn publication_bytes(&self) -> u64 {
        match self.race.wide {
            true => self.inner.publication_bytes(),
            false => TRANSACTION_CANONICAL_BYTES_LIMIT,
        }
    }
    fn policy(&self) -> Result<StoragePolicy, PersistenceError> {
        self.race.policy.map_or_else(|| self.inner.policy(), Ok)
    }
    fn publish_captured_after(
        &self,
        batch: &Publication,
        after: Option<Receiver<bool>>,
    ) -> Result<Published, PersistenceError> {
        self.race.sent.fetch_add(1, Ordering::SeqCst);
        let before = self.race.before.lock().unwrap().take();
        if let Some(mut other) = before {
            if self.race.early {
                other();
                other = Box::new(|| ());
                self.race.stored.store(true, Ordering::SeqCst);
            }
            self.race.wait_for_the_next();
            let sent = self.race.sent.load(Ordering::SeqCst);
            self.race.sent_at_release.store(sent, Ordering::SeqCst);
            let given = self.race.given.load(Ordering::SeqCst);
            self.race.given_at_release.store(given, Ordering::SeqCst);
            other();
        }
        self.noted(self.inner.publish_captured_after(batch, after))
    }
    fn publication_peer(&self) -> Result<Option<Arc<dyn PackPersistence>>, PersistenceError> {
        Ok(self.inner.publication_peer()?.map(|inner| {
            Arc::new(Self {
                inner,
                race: self.race.clone(),
            }) as Arc<dyn PackPersistence>
        }))
    }
}

/// Version `at` of one 8 KiB file, eight bytes from the version before.
pub(crate) fn version(at: usize) -> FinalizedObject {
    let mut bytes = noise(7, 8 * 1024);
    for edit in 0..at {
        bytes[edit * 97 % 8000..][..8].copy_from_slice(&(edit as u64 + 1).to_le_bytes());
    }
    whole(&bytes)
}

thread_local! {
    /// Set while all a Save made is stored between a choice and its check.
    static KEPT: Cell<bool> = const { Cell::new(false) };
    /// Set while selection's own checks are off and nothing may be refused.
    static ALONE: Cell<bool> = const { Cell::new(false) };
}

/// Runs `race` with each choice kept across a landing (`set_lands_late`).
pub(crate) fn kept(race: impl FnOnce()) {
    KEPT.set(true);
    race();
    KEPT.set(false);
}

pub(crate) fn is_kept() -> bool {
    KEPT.get()
}

/// Runs `race` with selection's own checks off: the Save must succeed by what
/// is checked before a record is sent (`save/publish/unsettled.rs`).
pub(crate) fn alone(race: impl FnOnce()) {
    ALONE.set(true);
    race();
    ALONE.set(false);
}

pub(crate) fn is_alone() -> bool {
    ALONE.get()
}

/// Selection's own checks for the Save under test: off where it is to be
/// refused, and in [`alone`].
pub(crate) fn checks(storage: &Storage, on: bool) {
    storage.set_save_settles(on && !is_alone());
    storage.set_lands_late(u32::from(is_kept()));
}

/// How the later object comes to its base.
#[derive(Clone, Copy, Debug)]
enum Named {
    /// The caller declares it.
    Declared,
    /// The Store's own similarity index proposes it.
    Similar,
}

/// The place of the later object: with unlike files of 128 KiB before it,
/// past the first wave's 4 MiB and inside the second.
pub(crate) const LATER: usize = 40;

/// Unlike files of 128 KiB, enough for three waves of 4 MiB.
pub(crate) fn unlike() -> impl Iterator<Item = FinalizedObject> {
    unlike_files(0..100)
}
pub(crate) fn unlike_files(seeds: std::ops::Range<u64>) -> impl Iterator<Item = FinalizedObject> {
    seeds.map(|seed| whole(&noise(seed + 31, 128 * 1024 - 1)))
}

/// Versions of 120 KiB: four are all the bytes one chain may rebuild.
fn large(at: usize) -> FinalizedObject {
    let mut bytes = noise(9, 120 * 1024);
    for edit in 0..at {
        bytes[edit * 97..][..8].copy_from_slice(&(edit as u64 + 1).to_le_bytes());
    }
    whole(&bytes)
}

/// One captured Save of `version(depth)`, unlike files enough for several
/// waves and, among the second wave's, `version(depth + 1)`; another session
/// stores `version(depth)` at chain depth `depth` while the first wave is in
/// flight. The Save succeeds, and then every object reads back.
///
/// With `refusal` selection's checks are off: the Save fails with those
/// words, and what the Store has of the objects reads back.
fn a_base_in_flight_loses_at(tag: &str, depth: usize, named: Named, refusal: Option<&str>) {
    let Some(url) = url() else { return };
    let version: fn(usize) -> FinalizedObject = match tag.starts_with("large") {
        true => large,
        false => version,
    };
    let store = Store::with_policy(&url, tag, StoragePolicy::default());
    let other = store.open();
    let forget = tag.ends_with("no_list").then(|| store.admin());
    let wide = tag.starts_with("wide");
    let race = Arc::new(Race {
        early: tag.starts_with("early"),
        wide,
        ..Race::default()
    });
    // A wide wave has four times the bytes.
    let (later_at, files) = if wide { (4 * LATER, 400) } else { (LATER, 100) };
    *race.before.lock().unwrap() = Some(Box::new(move || {
        let theirs = storage(&other);
        let mut last: Option<FinalizedObject> = None;
        for at in 0..=depth {
            let mut object = version(at);
            if let Some(last) = &last {
                object = hinted(object, last);
            }
            last = Some(object.clone());
            crate::chains::save(&theirs, vec![object]);
        }
        if let Some(mut client) = forget {
            client
                .batch_execute("UPDATE object_location SET ancestors = NULL")
                .unwrap();
        }
    }));
    let mine = Storage::new(Arc::new(Raced {
        inner: store.handles.storage.clone(),
        race: race.clone(),
    }))
    .unwrap();
    checks(&mine, refusal.is_none());
    let (base, mut later) = (version(depth), version(depth + 1));
    if let Named::Declared = named {
        later = hinted(later, &base);
    }
    let mut objects = vec![base.clone()];
    objects.extend(unlike_files(0..files));
    objects.insert(later_at, later.clone());
    if tag.starts_with("large") {
        // A reader charges a file's bases, not the file: two are too many.
        objects.insert(later_at + 1, hinted(version(depth + 2), &later));
    }
    race.until(later_at);
    let ended = saved(&mine, &race, &objects, |_| ());
    if refused(&store, &mine, &objects, ended, refusal) {
        return race.assert_reached(later_at);
    }
    let depth_of = |object: &FinalizedObject| depth_of(&store, object);
    eprintln!(
        "RACED {{\"case\":\"{tag}\",\"named\":\"{named:?}\",\"waves_sent\":{},\"sent_at_release\":{},\"base_depth\":{},\"later_depth\":{}}}",
        race.sent.load(Ordering::SeqCst),
        race.sent_at_release.load(Ordering::SeqCst),
        depth_of(&base),
        depth_of(&later),
    );
    race.assert_reached(later_at);
    match tag.ends_with("no_list") {
        // Its list was forgotten; this Save's own whole record has one.
        true => assert!(row(&store, base.id()).ancestors.is_none(), "not theirs"),
        false => assert_eq!(depth_of(&base), depth, "the other session stored the base"),
    }
    // Asked of the rows. Sent with the place this Save had of the base, the
    // statement would have refused the wave.
    let noted = mine.save_work().recent[0].selection.index.unsettled;
    if !tag.starts_with("large") {
        let expected = if depth < cap() { depth + 1 } else { 0 };
        assert_eq!(depth_of(&later), expected, "{noted:?}");
    }
    if is_alone() {
        assert!(is_whole(&store, &later), "on the winner");
    }
    assert_reads_back(&store, &objects);
}

/// Version `at` of one 16 KiB chunk.
pub(crate) fn chunk_version(at: usize) -> FinalizedObject {
    let mut bytes = noise(11, 16 * 1024);
    for edit in 0..at {
        bytes[edit * 197..][..8].copy_from_slice(&(edit as u64 + 1).to_le_bytes());
    }
    FinalizedObject::new(ObjectRole::Chunk, encode_chunk_object(&bytes).unwrap()).unwrap()
}

/// Versions 0 to `depth` of the chunk, each on the one before.
pub(crate) fn chunk_chain(depth: usize) -> Vec<FinalizedObject> {
    let mut objects = vec![chunk_version(0)];
    for at in 1..=depth {
        objects.push(hinted(chunk_version(at), &objects[at - 1]));
    }
    objects
}

/// Chunks under a cap of 4: this Save's own whole chunk is in flight, and
/// another session stores it at depth 3 with one more on it, at the cap. The
/// Save's next chunk is declared on that one.
fn a_chunk_on_one_whose_base_in_flight_loses(tag: &str, refusal: Option<&str>) {
    let Some(url) = url() else { return };
    let store = Store::with_policy(&url, tag, StoragePolicy::new(1, 131_072, 16, 4));
    let other = store.open();
    // A recorded list shows the Save the chain as it is stored.
    let forget = tag.ends_with("no_list").then(|| store.admin());
    let race = Arc::new(Race {
        early: true,
        ..Race::default()
    });
    *race.before.lock().unwrap() = Some(Box::new(move || {
        for object in chunk_chain(4) {
            crate::chains::save(&storage(&other), vec![object]);
        }
        if let Some(mut client) = forget {
            client
                .batch_execute("UPDATE object_location SET ancestors = NULL")
                .unwrap();
        }
    }));
    let mine = Storage::new(Arc::new(Raced {
        inner: store.handles.storage.clone(),
        race: race.clone(),
    }))
    .unwrap();
    checks(&mine, refusal.is_none());
    // Enough chunks to fill its pack, which the first wave carries.
    let mut objects = vec![chunk_version(3)];
    objects.extend((0..40).map(|seed| {
        let bytes = encode_chunk_object(&noise(seed + 900, 32 * 1024)).unwrap();
        FinalizedObject::new(ObjectRole::Chunk, bytes).unwrap()
    }));
    objects.extend(unlike());
    let later = hinted(chunk_version(5), &chunk_version(4));
    objects.insert(41 + LATER, later);
    race.until(41 + LATER);
    let ended = saved(&mine, &race, &objects, |at| {
        // The first wave is sent by now; go on once the other session saved.
        let limit = Instant::now() + Duration::from_secs(20);
        while at == 40 + LATER && !race.stored.load(Ordering::SeqCst) {
            assert!(Instant::now() < limit, "the first wave is in flight");
            std::thread::sleep(Duration::from_millis(2));
        }
    });
    if ended.is_ok() {
        assert_reads_back(&store, &objects);
    }
    if !refused(&store, &mine, &objects, ended, refusal) {
        assert_reads_back(&store, &objects);
    }
    race.assert_reached(41 + LATER);
}

#[test]
fn a_chunk_is_not_built_on_one_whose_base_in_flight_loses() {
    a_chunk_on_one_whose_base_in_flight_loses("chunk_4", None);
}

#[test]
fn a_chunk_is_not_built_on_one_whose_base_in_flight_loses_with_no_list() {
    a_chunk_on_one_whose_base_in_flight_loses("chunk_4_no_list", None);
}

#[test]
fn kept_a_chunk_on_one_whose_base_in_flight_loses() {
    kept(|| a_chunk_on_one_whose_base_in_flight_loses("kept_chunk_4_no_list", Some(UNREADABLE)));
}

/// One captured Save of `objects`, `before` called with the place of each
/// just before it is handed over.
fn saved(
    storage: &Storage,
    race: &Race,
    objects: &[FinalizedObject],
    before: impl Fn(usize),
) -> Result<WriteOutcome, StorageError> {
    let save = storage.begin_save().unwrap();
    let mut sink = save.captured_sink();
    for (at, object) in objects.iter().enumerate() {
        before(at);
        race.gives();
        if sink.accept(object.clone()).is_err() {
            return Err(save.take_failure().expect("the failure of the Save"));
        }
    }
    let ended = save.finish();
    if let Ok(outcome) = &ended {
        race.assert_all_lost(outcome);
    }
    ended
}

/// Whether the Save was refused with the words `refusal`, as it must be when
/// there are any; every one of `objects` the Store has then reads back, and
/// the Save made again on `storage` succeeds.
fn refused(
    store: &Store,
    storage: &Storage,
    objects: &[FinalizedObject],
    ended: Result<WriteOutcome, StorageError>,
    refusal: Option<&str>,
) -> bool {
    let Some(words) = refusal else {
        ended.expect("the Save succeeds");
        return false;
    };
    let error = ended.expect_err("a record nobody could read").to_string();
    assert!(error.contains(words), "refused for another reason: {error}");
    // By the check at packing, not by the statement.
    assert!(!error.contains("nothing was stored"), "{error}");
    let session = store.open();
    let mut rows = Vec::new();
    for some in objects.chunks(100) {
        let ids: Vec<ObjectId> = some.iter().map(FinalizedObject::id).collect();
        session.storage.locate(&ids, &mut rows).unwrap();
    }
    let has =
        |object: &&FinalizedObject| rows.iter().any(|row| row.location.object_id == object.id());
    let stored: Vec<_> = objects.iter().filter(has).cloned().collect();
    eprintln!("ALONE {error}; {} objects stored", stored.len());
    assert_reads_back(store, &stored);
    // The same objects again, on the same handle: now each base is stored.
    let save = storage.begin_save().unwrap();
    for object in objects {
        save.accept(object.clone()).unwrap();
    }
    save.finish().unwrap();
    assert_reads_back(store, objects);
    true
}

/// Whether `object` is stored whole: its list is known, and names nothing.
fn is_whole(store: &Store, object: &FinalizedObject) -> bool {
    row(store, object.id())
        .ancestors
        .is_some_and(|list| list.is_empty())
}

/// The stored chain depth of `object`.
fn depth_of(store: &Store, object: &FinalizedObject) -> usize {
    let row = row(store, object.id());
    decode(row.location.pack_id, &row.ancestors.unwrap_or_default()).len()
}

/// Every one of `objects` reads back from a session of its own, as a product
/// session reads (no strict chain hints).
fn assert_reads_back(store: &Store, objects: &[FinalizedObject]) {
    let session = store.open();
    let reader = Storage::new(session.storage.clone()).unwrap();
    let mut failures = Vec::new();
    for (at, object) in objects.iter().enumerate() {
        match reader.reader().unwrap().read_objects(&[object.id()]) {
            Ok(read) => assert!(read[0] == object.canonical(), "object {at}: other bytes"),
            Err(error) => failures.push(format!("object {at}: {error:?}")),
        }
    }
    assert!(
        failures.is_empty(),
        "the Save succeeded, but {} of {} objects do not read back: {failures:?}",
        failures.len(),
        objects.len()
    );
}

/// A Save that has not read the similarity index yet: its first object has
/// a stored base, and all but one of the others are chunks, which never ask
/// the index. The other session meanwhile stores the same first object at
/// chain depth `edited`, and versions after it up to `last`, each found by
/// the index alone, so all are in it. Then the Save reaches a new file like
/// them, with no base declared: the index it reads now proposes an object
/// this Save has in flight (`last == edited`), or one whose chain passes
/// through it.
fn a_late_read_index_proposes(tag: &str, edited: usize, last: usize, refusal: Option<&str>) {
    let Some(url) = url() else { return };
    let store = Store::with_policy(&url, tag, StoragePolicy::default());
    crate::chains::save(&storage(&store.handles), vec![version(0)]);
    let other = store.open();
    let forget = tag.ends_with("no_list").then(|| store.admin());
    let race = Arc::new(Race {
        early: true,
        ..Race::default()
    });
    *race.before.lock().unwrap() = Some(Box::new(move || {
        let theirs = storage(&other);
        for at in 1..=last {
            crate::chains::save(&theirs, vec![version(at)]);
        }
        if let Some(mut client) = forget {
            client
                .batch_execute("UPDATE object_location SET ancestors = NULL")
                .unwrap();
        }
    }));
    let mine = Storage::new(Arc::new(Raced {
        inner: store.handles.storage.clone(),
        race: race.clone(),
    }))
    .unwrap();
    checks(&mine, refusal.is_none());
    let chunk = |seed: u64| {
        let bytes = encode_chunk_object(&noise(seed + 31, 32 * 1024)).unwrap();
        FinalizedObject::new(ObjectRole::Chunk, bytes).unwrap()
    };
    let (base, later) = (hinted(version(edited), &version(0)), version(last + 1));
    let mut objects = vec![base.clone()];
    objects.extend((0..400).map(chunk));
    objects.insert(4 * LATER, later.clone());
    race.until(4 * LATER);
    let ended = saved(&mine, &race, &objects, |at| {
        // The first wave is sent by now; go on once the other session saved.
        let limit = Instant::now() + Duration::from_secs(20);
        while at == 4 * LATER - 1 && !race.stored.load(Ordering::SeqCst) {
            assert!(Instant::now() < limit, "the first wave is in flight");
            std::thread::sleep(Duration::from_millis(2));
        }
    });
    if refused(&store, &mine, &objects, ended, refusal) {
        return race.assert_reached(4 * LATER);
    }
    let proposed = version(last);
    eprintln!(
        "RACED {{\"case\":\"{tag}\",\"waves_sent\":{},\"sent_at_release\":{},\"base_depth\":{},\"proposed_depth\":{},\"later_depth\":{}}}",
        race.sent.load(Ordering::SeqCst),
        race.sent_at_release.load(Ordering::SeqCst),
        depth_of(&store, &base),
        depth_of(&store, &proposed),
        depth_of(&store, &later),
    );
    race.assert_reached(4 * LATER);
    assert_eq!(
        depth_of(&store, &base),
        edited,
        "the other session stored the base"
    );
    assert_eq!(
        depth_of(&store, &proposed),
        last,
        "and the versions after it"
    );
    if is_alone() {
        assert!(is_whole(&store, &later), "on the winner");
    }
    assert_reads_back(&store, &objects);
}

#[test]
fn an_index_read_late_proposes_a_base_in_flight() {
    a_late_read_index_proposes("race_late", cap(), cap(), None);
}

#[test]
fn an_index_read_late_proposes_a_base_whose_chain_passes_through_one_in_flight() {
    a_late_read_index_proposes("race_through", cap() - 1, cap(), None);
}

pub(crate) fn cap() -> usize {
    usize::from(StoragePolicy::default().whole_file_delta_max_depth())
}

#[test]
fn a_declared_base_in_flight_loses_to_a_full_chain() {
    // This one with waves of 16 MiB, as PostgreSQL has them.
    a_base_in_flight_loses_at("wide_declared", cap(), Named::Declared, None);
}

/// The other session has the base before the later object is chosen; this
/// Save has not asked how its wave ended.
#[test]
fn a_base_lost_before_the_choice_is_checked_at_the_send() {
    a_base_in_flight_loses_at("early_race", cap(), Named::Declared, None);
    a_base_in_flight_loses_at("early_below", cap() - 1, Named::Declared, None);
}

/// Full by its bytes, at depth 3.
#[test]
fn a_large_base_in_flight_loses_to_a_chain_full_of_bytes() {
    a_base_in_flight_loses_at("large_declared", 3, Named::Declared, None);
}

#[test]
fn a_similar_base_in_flight_loses_to_a_full_chain() {
    a_base_in_flight_loses_at("race_similar", cap(), Named::Similar, None);
}

#[test]
fn a_declared_base_in_flight_loses_to_a_chain_below_the_cap() {
    a_base_in_flight_loses_at("race_below", cap() - 1, Named::Declared, None);
}

/// The refusal of the check before a pack is sent. A file made on a file in
/// flight is noted and checked before it is sent, with selection's checks on
/// or off, so no race refuses it.
pub(crate) const UNSTORED: &str = "delta base not stored yet";
pub(crate) const UNREADABLE: &str = "delta does not read back on its stored chain";

#[test]
fn backstop_alone_a_declared_base_in_flight() {
    alone(|| a_base_in_flight_loses_at("alone_declared", cap(), Named::Declared, None));
}

#[test]
fn backstop_alone_a_similar_base_in_flight() {
    alone(|| a_base_in_flight_loses_at("alone_similar", cap(), Named::Similar, None));
}

#[test]
fn backstop_alone_an_index_read_late_proposes_a_base_in_flight() {
    alone(|| a_late_read_index_proposes("alone_late", cap(), cap(), None));
}

/// The base is stored; only its chain passes through an object in flight.
#[test]
fn backstop_alone_an_index_read_late_proposes_a_chain_through_one_in_flight() {
    a_late_read_index_proposes("alone_through", cap() - 1, cap(), Some(UNREADABLE));
}

/// Forgets the recorded ancestor lists of the whole Store, as a publication
/// clears those that named a base which lost inside it (`publish.rs`, R5).
fn forget_lists(store: &Store) {
    let mut client = store.admin();
    client
        .batch_execute("UPDATE object_location SET ancestors = NULL")
        .unwrap();
}

/// The same with no ancestor list recorded: PostgreSQL cannot count such a
/// chain; the Save walks it, and still refuses.
#[test]
fn backstop_alone_a_chain_through_one_in_flight_with_no_list_recorded() {
    a_late_read_index_proposes("alone_no_list", cap() - 1, cap(), Some(UNREADABLE));
}

/// PostgreSQL has no list to count the winner's chain by.
#[test]
fn kept_a_declared_base_in_flight_with_no_list() {
    kept(|| {
        alone(|| {
            let tag = "kept_declared_no_list";
            a_base_in_flight_loses_at(tag, cap(), Named::Declared, None);
        });
    });
}

#[test]
fn kept_a_similar_base_in_flight_with_no_list() {
    kept(|| {
        alone(|| {
            let tag = "kept_similar_no_list";
            a_base_in_flight_loses_at(tag, cap(), Named::Similar, None);
        });
    });
}

#[test]
fn kept_a_chain_through_one_in_flight_with_no_list() {
    kept(|| {
        let tag = "kept_through_no_list";
        a_late_read_index_proposes(tag, cap() - 1, cap(), Some(UNREADABLE));
    });
}

/// The recorded list of the last delta's base.
#[derive(Clone, Copy, PartialEq)]
enum List {
    AsStored,
    /// None.
    Forgotten,
    /// 848 bytes, in 212 entries of the least four: with the next one the
    /// list is over the 850 bytes of its column.
    Long,
}

/// Counts the statements that insert rows from now on, refused ones too: a
/// sequence keeps its value when they are rolled back. Of the two, only the
/// captured one (`sql/postgresql/fused/rows.sql`) names `layerfs.attempt`.
fn count_statements(store: &Store) {
    let sql = "CREATE SEQUENCE {s}.plain_rows; CREATE SEQUENCE {s}.captured_rows;
        CREATE FUNCTION {s}.count_rows() RETURNS trigger LANGUAGE plpgsql AS $$
        BEGIN
            PERFORM CASE WHEN current_query() LIKE '%layerfs.attempt%'
                THEN nextval('{s}.captured_rows') ELSE nextval('{s}.plain_rows') END;
            RETURN NULL;
        END $$;
        CREATE TRIGGER count_rows BEFORE INSERT ON {s}.object_location
            FOR EACH STATEMENT EXECUTE FUNCTION {s}.count_rows();";
    let sql = sql.replace("{s}", &store.name);
    store.observe().batch_execute(&sql).unwrap();
}

/// The plain and the captured statements counted so far.
fn statements(store: &Store) -> [i64; 2] {
    ["plain_rows", "captured_rows"].map(|name| {
        let used = "CASE WHEN is_called THEN last_value ELSE 0 END";
        store.scalar(&format!("SELECT {used} FROM {name}"))
    })
}

/// A chain of `cap() + 1` deltas by Saves that are told a cap of 50, so only
/// the statement stands between the last one and the Store: the plain one, or
/// with `captured` the one a Commit's last batch goes by.
fn told_a_higher_cap(tag: &str, captured: bool, list: List) {
    let Some(url) = url() else { return };
    let store = Store::with_policy(&url, tag, StoragePolicy::default());
    let own = StoragePolicy::default();
    let policy = StoragePolicy::new(
        own.format_profile(),
        own.small_file_threshold_bytes(),
        50,
        50,
    );
    let storage = Storage::new(Arc::new(Raced {
        inner: store.handles.storage.clone(),
        race: Arc::new(Race {
            policy: Some(policy),
            ..Race::default()
        }),
    }))
    .unwrap();
    count_statements(&store);
    let save = |object: FinalizedObject| {
        let before = statements(&store);
        let save = storage.begin_save().unwrap();
        let ended = match captured {
            true => {
                assert!(save.captured_sink().accept(object).is_ok());
                save.finish_prepared()?.publish_captured_overflow()
            }
            false => {
                save.accept(object).unwrap();
                save.finish()
            }
        };
        let [plain, fused] = statements(&store);
        let ran = [plain - before[0], fused - before[1]];
        assert_eq!(ran, [i64::from(!captured), i64::from(captured)]);
        ended
    };
    let mut versions = vec![version(0)];
    for at in 1..=cap() + 1 {
        versions.push(hinted(version(at), &versions[at - 1]));
    }
    for object in &versions[..=cap()] {
        save(object.clone()).unwrap();
    }
    assert_eq!(depth_of(&store, &versions[cap()]), cap());
    let set_list = |list: &[u8]| {
        let id = versions[cap()].id();
        let sql = "UPDATE object_location SET ancestors = $1 WHERE object_id = $2";
        let changed = store
            .observe()
            .execute(sql, &[&list, &id.as_bytes().as_slice()]);
        assert_eq!(changed.unwrap(), 1);
    };
    let stored = row(&store, versions[cap()].id()).ancestors.unwrap();
    match list {
        List::AsStored => {}
        List::Forgotten => forget_lists(&store),
        List::Long => set_list(&[0; 848]),
    }
    let last = &versions[cap() + 1];
    let ended = save(last.clone());
    if list == List::Long {
        set_list(&stored);
    }
    let mut rows = Vec::new();
    let session = store.open();
    session.storage.locate(&[last.id()], &mut rows).unwrap();
    match list {
        List::AsStored | List::Long => {
            let error = format!("{:?}", ended.unwrap_err());
            assert!(
                error.contains("past its depth cap; nothing was stored"),
                "{error}"
            );
            assert!(rows.is_empty(), "nothing was stored");
            assert_reads_back(&store, &versions[..=cap()]);
        }
        // The depth is the Save's own count, so the record is refused as with
        // a list, and one within the cap goes in on a base with none.
        List::Forgotten => {
            let error = format!("{:?}", ended.unwrap_err());
            assert!(
                error.contains("past its depth cap; nothing was stored"),
                "{error}"
            );
            assert!(rows.is_empty(), "nothing was stored");
            let base = &versions[cap() - 1];
            assert_eq!(row(&store, base.id()).ancestors, None);
            let within = hinted(version(cap() + 2), base);
            save(within.clone()).unwrap();
            let pack = row(&store, within.id()).location.pack_id;
            let (list, chain) = lists(&store).remove(&within.id()).unwrap();
            assert_eq!(list, None);
            assert_eq!(decode(pack, &chain).len(), cap(), "by its records");
            assert_reads_back(&store, &versions[..=cap()]);
            assert_reads_back(&store, &[within]);
        }
    }
}

#[test]
fn the_statement_refuses_a_chain_past_the_cap() {
    told_a_higher_cap("deep_plain", false, List::AsStored);
}

#[test]
fn the_captured_statement_refuses_a_chain_past_the_cap() {
    told_a_higher_cap("deep_captured", true, List::AsStored);
}

#[test]
fn the_statement_holds_the_cap_on_a_base_with_no_list() {
    told_a_higher_cap("deep_no_list", false, List::Forgotten);
}

/// The same for a delta chosen on a base in flight, whole there, which another
/// writer stored first at the Store's cap: the statement is told the depth on
/// that chain, not the one the choice was made at.
#[test]
fn the_statement_refuses_a_chain_past_the_cap_below_a_base_that_lost() {
    let Some(url) = url() else { return };
    let store = Store::with_policy(&url, "deep_lost", StoragePolicy::default());
    let other = store.open();
    let own = StoragePolicy::default();
    let told = StoragePolicy::new(
        own.format_profile(),
        own.small_file_threshold_bytes(),
        50,
        50,
    );
    let race = Arc::new(Race {
        policy: Some(told),
        ..Race::default()
    });
    *race.before.lock().unwrap() = Some(Box::new(move || {
        let theirs = storage(&other);
        crate::chains::save(&theirs, vec![version(0)]);
        for at in 1..=cap() {
            crate::chains::save(&theirs, vec![hinted(version(at), &version(at - 1))]);
        }
    }));
    let mine = Storage::new(Arc::new(Raced {
        inner: store.handles.storage.clone(),
        race: race.clone(),
    }))
    .unwrap();
    let late = hinted(version(cap() + 1), &version(cap()));
    let mut objects = vec![version(cap())];
    objects.extend(unlike());
    objects.insert(LATER, late.clone());
    race.until(LATER);
    let ended = saved(&mine, &race, &objects, |_| ());
    race.assert_reached(LATER);
    assert_eq!(depth_of(&store, &version(cap())), cap(), "fixture");
    let mut rows = Vec::new();
    let session = store.open();
    session.storage.locate(&[late.id()], &mut rows).unwrap();
    if !rows.is_empty() {
        let reader = storage(&store.open());
        let read = reader.reader().unwrap().read_objects(&[late.id()]);
        panic!("stored past the cap, read: {:?}", read.map(|_| "bytes"));
    }
    let error = format!("{:?}", ended.unwrap_err());
    assert!(
        error.contains("past its depth cap; nothing was stored"),
        "{error}"
    );
}

/// The same where the list would be too long for its column.
#[test]
fn the_statement_refuses_a_list_too_long_to_record() {
    told_a_higher_cap("deep_long", false, List::Long);
}

#[test]
fn the_captured_statement_refuses_a_list_too_long_to_record() {
    told_a_higher_cap("deep_long_captured", true, List::Long);
}

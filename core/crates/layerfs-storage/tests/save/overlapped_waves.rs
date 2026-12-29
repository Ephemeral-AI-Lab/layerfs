//! A captured Save publishes each wave on the provider's publication peer and
//! prepares the next one meanwhile (#342). These tests script the peer's
//! publications: one that blocks, one that fails, one that another writer
//! wins first, and a Save dropped while one is in flight. Several waves are
//! in flight at once, and they commit in the order they were sent, so none
//! before what its objects name.
use crate::metadata;
use crate::support;
use crate::trials_ahead::on_workers;
use layerfs_content::{
    AdvisoryPredecessors, FinalizedConsumer, FinalizedObject, ObjectId, ObjectRole,
    PredecessorProvenance,
};
use layerfs_storage::{port::*, Storage, StorageError};
use metadata::MemoryMetadata;
use std::{
    collections::{BTreeMap, VecDeque},
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, Condvar, Mutex,
    },
    thread::{self, ThreadId},
    time::Duration,
};

const FILE_BYTES: usize = 128 * 1024 - 1;
const GATE: Duration = Duration::from_secs(10);

/// What the peer does at one publication, in order; then it passes.
pub(crate) enum Step {
    /// Waits until the test opens the gate (or [`GATE`] passes).
    Gate,
    /// Sleeps, then publishes.
    Slow(Duration),
    /// Refuses with this error, writing nothing.
    Fail(PersistenceError),
    /// Runs another writer to completion first.
    Other(Box<dyn FnOnce() + Send>),
}

/// What a fixture runs once, at one moment of the Save.
pub(crate) type Hook = Box<dyn FnOnce() + Send>;

/// Given the call that is about to read.
pub(crate) type AtRead = Box<dyn FnMut(&'static str) -> Result<(), PersistenceError> + Send>;

#[derive(Default)]
pub(crate) struct Script {
    pub(crate) steps: Mutex<VecDeque<Step>>,
    /// Publications sent on the peer, and the threads they ran on.
    pub(crate) sent: AtomicUsize,
    threads: Mutex<Vec<ThreadId>>,
    /// A gated publication is waiting; the gate is open; it timed out.
    pub(crate) waiting: AtomicBool,
    gate: (Mutex<bool>, Condvar),
    timed_out: AtomicBool,
    /// Publications through the peer that returned.
    returned: AtomicUsize,
    /// Publications inside the peer now, and the most at once.
    inside: AtomicUsize,
    most: AtomicUsize,
    /// Rows committed with a delta base, and every row or signature that
    /// would have committed before what it names.
    based: AtomicUsize,
    pub(crate) broken: Mutex<Vec<String>>,
    /// Objects this Save sent whose registration another writer's preceded:
    /// not those it found stored before it made a record.
    pub(crate) lost: Mutex<Vec<ObjectId>>,
    /// Runs just before each read of the Save, which fails with its error.
    pub(crate) at_read: Mutex<Option<AtRead>>,
    /// By object: what another writer stores first when a wave of the Save
    /// carries it.
    pub(crate) rivals: Mutex<BTreeMap<ObjectId, Vec<FinalizedObject>>>,
    /// Runs just before the Save reads the similarity index, once.
    pub(crate) at_index: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    /// The publication that carries this object waits at the gate, whichever
    /// publication thread runs first.
    pub(crate) gated: Mutex<Option<ObjectId>>,
    /// A pack, and whether the Save has read it.
    awaited: Mutex<Option<i64>>,
    has_read: AtomicBool,
    /// Runs when the Save locates this object once the gate is open, before
    /// the answer, once.
    at_located: Mutex<Option<(ObjectId, Hook)>>,
}

impl Script {
    pub(crate) fn open(&self) {
        *self.gate.0.lock().unwrap() = true;
        self.gate.1.notify_all();
    }
    pub(crate) fn is_open(&self) -> bool {
        *self.gate.0.lock().unwrap()
    }
    fn reads(&self, pack: i64) {
        if *self.awaited.lock().unwrap() == Some(pack) {
            self.has_read.store(true, Ordering::SeqCst);
        }
    }
    pub(crate) fn timed_out(&self) -> bool {
        self.timed_out.load(Ordering::SeqCst)
    }
    /// Waits until the gate opens; records a timeout.
    pub(crate) fn wait(&self) {
        self.waiting.store(true, Ordering::SeqCst);
        let (open, wake) = &self.gate;
        let (_open, waited) = wake
            .wait_timeout_while(open.lock().unwrap(), GATE, |open| !*open)
            .unwrap();
        if waited.timed_out() {
            self.timed_out.store(true, Ordering::SeqCst);
        }
    }
}

/// Forwards to one in-memory Store. The handle a Save uses offers a peer:
/// the same Store with the script applied to its publications.
pub(crate) struct Peered {
    inner: Arc<MemoryMetadata>,
    script: Arc<Script>,
    peer: Option<Arc<Peered>>,
}

impl Peered {
    pub(crate) fn new(inner: Arc<MemoryMetadata>) -> (Arc<Self>, Arc<Script>) {
        let script = Arc::new(Script::default());
        let peer = Arc::new(Self {
            inner: inner.clone(),
            script: script.clone(),
            peer: None,
        });
        let handle = Arc::new(Self {
            inner,
            script: script.clone(),
            peer: Some(peer),
        });
        (handle, script)
    }
    /// A handle without peers: one connection, nothing in flight.
    pub(crate) fn alone(inner: Arc<MemoryMetadata>) -> (Arc<Self>, Arc<Script>) {
        let script = Arc::new(Script::default());
        let handle = Arc::new(Self {
            inner,
            script: script.clone(),
            peer: None,
        });
        (handle, script)
    }
}

impl PackPersistence for Peered {
    fn policy(&self) -> Result<layerfs_storage::policy::StoragePolicy, PersistenceError> {
        self.inner.policy()
    }
    fn locate(
        &self,
        ids: &[ObjectId],
        out: &mut Vec<layerfs_storage::location::LocatedObject>,
    ) -> Result<(), PersistenceError> {
        self.reads("locate")?;
        if self.script.is_open() {
            let asked = |of: &mut (ObjectId, _)| ids.contains(&of.0);
            let then = self.script.at_located.lock().unwrap().take_if(asked);
            if let Some((_, then)) = then {
                then();
            }
        }
        self.inner.locate(ids, out)
    }
    fn read_packs(
        &self,
        ids: &[i64],
        out: &mut Vec<PersistedPack>,
    ) -> Result<(), PersistenceError> {
        self.reads("read_packs")?;
        ids.iter().for_each(|id| self.script.reads(*id));
        self.inner.read_packs(ids, out)
    }
    fn read_pack_selection(
        &self,
        id: i64,
        plan: &mut dyn PackReadPlan,
    ) -> Result<PersistedPackRead, PersistenceError> {
        self.reads("read_pack_selection")?;
        self.script.reads(id);
        self.inner.read_pack_selection(id, plan)
    }
    fn read_scoped_pack(
        &self,
        id: i64,
        plan: &mut dyn PackReadPlan,
    ) -> Result<AcquiredPackRead, PersistenceError> {
        self.reads("read_scoped_pack")?;
        self.script.reads(id);
        self.inner.read_scoped_pack(id, plan)
    }
    fn inode_values(
        &self,
        ordinals: &[u32],
        out: &mut Vec<layerfs_storage::location::InodeValueRow>,
    ) -> Result<(), PersistenceError> {
        self.reads("inode_values")?;
        self.inner.inode_values(ordinals, out)
    }
    fn signatures(
        &self,
        out: &mut Vec<layerfs_storage::location::SignatureRow>,
    ) -> Result<(), PersistenceError> {
        let other = self.script.at_index.lock().unwrap().take();
        if let Some(other) = other {
            other();
        }
        self.inner.signatures(out)
    }
    fn reserve(&self, request: Reserve) -> Result<Reserved, PersistenceError> {
        self.inner.reserve(request)
    }
    fn publish(&self, batch: &Publication) -> Result<Published, PersistenceError> {
        self.scripted(batch, None)
    }
    fn publish_captured_after(
        &self,
        batch: &Publication,
        after: Option<std::sync::mpsc::Receiver<bool>>,
    ) -> Result<Published, PersistenceError> {
        self.scripted(batch, after)
    }
    fn publication_peer(&self) -> Result<Option<Arc<dyn PackPersistence>>, PersistenceError> {
        Ok(self
            .peer
            .clone()
            .map(|peer| peer as Arc<dyn PackPersistence>))
    }
}

impl Peered {
    /// Before a read of the Save's own handle.
    fn reads(&self, call: &'static str) -> Result<(), PersistenceError> {
        match self.script.at_read.lock().unwrap().as_mut() {
            Some(at_read) if self.peer.is_some() => at_read(call),
            _ => Ok(()),
        }
    }
    /// The Save's own handle publishes at once. The peer applies the next
    /// step of the script (its upload), then waits for the previous wave and
    /// commits after it, as a PostgreSQL peer does (`run_ordered`).
    fn scripted(
        &self,
        batch: &Publication,
        after: Option<std::sync::mpsc::Receiver<bool>>,
    ) -> Result<Published, PersistenceError> {
        if self.peer.is_some() {
            // The Save's own handle: the tail and every synchronous publication.
            return self.after_commit(batch, after);
        }
        let script = &self.script;
        script.sent.fetch_add(1, Ordering::SeqCst);
        let now = script.inside.fetch_add(1, Ordering::SeqCst) + 1;
        script.most.fetch_max(now, Ordering::SeqCst);
        script.threads.lock().unwrap().push(thread::current().id());
        let gated = *script.gated.lock().unwrap();
        if gated.is_some_and(|id| batch.objects.iter().any(|row| row.object_id == id)) {
            script.wait();
        }
        let step = script.steps.lock().unwrap().pop_front();
        let result = match step {
            Some(Step::Gate) => {
                script.wait();
                self.after_commit(batch, after)
            }
            Some(Step::Slow(pause)) => {
                thread::sleep(pause);
                self.after_commit(batch, after)
            }
            Some(Step::Fail(error)) => Err(error),
            Some(Step::Other(other)) => {
                other();
                self.after_commit(batch, after)
            }
            None => {
                let carried = batch.objects.iter().map(|row| row.object_id);
                let theirs: Vec<_> = carried
                    .filter_map(|id| script.rivals.lock().unwrap().remove(&id))
                    .collect();
                crate::unsettled_bases::other_stores(&self.inner, &theirs.concat());
                self.after_commit(batch, after)
            }
        };
        script.inside.fetch_sub(1, Ordering::SeqCst);
        script.returned.fetch_add(1, Ordering::SeqCst);
        result
    }
    fn after_commit(
        &self,
        batch: &Publication,
        after: Option<std::sync::mpsc::Receiver<bool>>,
    ) -> Result<Published, PersistenceError> {
        previous_committed(after)?;
        self.commit(batch)
    }
}

impl Peered {
    /// Publishes `batch`, first noting any delta base or signature object
    /// that is neither in it nor already in the Store.
    fn commit(&self, batch: &Publication) -> Result<Published, PersistenceError> {
        let here: std::collections::BTreeSet<ObjectId> =
            batch.objects.iter().map(|row| row.object_id).collect();
        let named = batch
            .objects
            .iter()
            .filter_map(|row| row.base)
            .chain(batch.signatures.iter().map(|row| row.object_id))
            .filter(|id| !here.contains(id));
        let based = batch
            .objects
            .iter()
            .filter(|row| row.base.is_some())
            .count();
        self.script.based.fetch_add(based, Ordering::SeqCst);
        for id in named {
            let mut found = Vec::new();
            self.inner.locate(&[id], &mut found)?;
            if found.is_empty() {
                self.script.broken.lock().unwrap().push(format!("{id:?}"));
            }
        }
        let answer = self.inner.publish(batch)?;
        self.script.lost.lock().unwrap().extend(&answer.lost);
        Ok(answer)
    }
}

pub(crate) fn payloads(count: usize, seed: usize) -> Vec<FinalizedObject> {
    support::noise_at(FILE_BYTES * seed, FILE_BYTES * count)
        .chunks_exact(FILE_BYTES)
        .map(|bytes| {
            FinalizedObject::new(
                ObjectRole::WholeFile,
                support::assembled_small_object(bytes),
            )
            .unwrap()
        })
        .collect()
}

/// Every object reads back whole from a fresh handle on the Store.
pub(crate) fn reads_back(store: &Arc<MemoryMetadata>, objects: &[FinalizedObject]) {
    let reader = Storage::new(store.clone()).unwrap();
    let ids: Vec<_> = objects.iter().map(FinalizedObject::id).collect();
    let read = reader.reader().unwrap().read_objects(&ids).unwrap();
    let expected = objects.iter().map(FinalizedObject::canonical);
    assert!(
        read.iter().map(Vec::as_slice).eq(expected),
        "objects read back differ"
    );
}

/// Captured Save of `objects`: the first accept error with the Save's failure.
fn captured(storage: &Storage, objects: &[FinalizedObject]) -> Result<(), StorageError> {
    let save = storage.begin_save().unwrap();
    let mut sink = save.captured_sink();
    for object in objects {
        if sink.accept(object.clone()).is_err() {
            return Err(save
                .take_failure()
                .expect("a failed accept keeps its error"));
        }
    }
    save.finish().map(|_| ())
}

/// The profile counts each publication the peer acknowledged, with the wall
/// of its call (#343).
#[test]
fn the_profile_counts_the_peers_publications_and_their_call_walls() {
    const SLOW: Duration = Duration::from_millis(20);
    let store = Arc::new(MemoryMetadata::default());
    let (handle, script) = Peered::new(store.clone());
    script
        .steps
        .lock()
        .unwrap()
        .extend((0..3).map(|_| Step::Slow(SLOW)));
    let storage = Storage::new(handle).unwrap();
    let objects = payloads(240, 0);
    captured(&storage, &objects).unwrap();
    let sent = script.sent.load(Ordering::SeqCst);
    let history = storage.save_work();
    let off_thread = history.recent[(history.completed as usize - 1) % 4]
        .selection
        .off_thread;
    println!("PEER_PROFILE sent={sent} {off_thread:?}");
    assert!(sent >= 3, "fixture: {sent} waves on the peer");
    assert_eq!(off_thread.published, sent as u64);
    assert!(
        off_thread.publish_ns >= 3 * SLOW.as_nanos() as u64,
        "{off_thread:?}"
    );
    reads_back(&store, &objects);
}

/// A chunk whose declared base is in a wave still in flight is left to
/// selection: no trial is prepared ahead against a record another writer may
/// still replace (#433).
#[test]
fn a_chunk_against_a_base_in_flight_has_no_trial_ahead() {
    let store = Arc::new(MemoryMetadata::default());
    store.state.lock().unwrap().policy = layerfs_storage::StoragePolicy::default();
    let (handle, script) = Peered::new(store.clone());
    let storage = Storage::new(handle).unwrap();
    let chunk = |bytes: &[u8]| {
        let canonical = layerfs_content::file::mapping::encode_chunk_object(bytes).unwrap();
        FinalizedObject::new(ObjectRole::Chunk, canonical).unwrap()
    };
    let noise = support::noise(16 * 1024 * 2_200);
    let mut objects: Vec<_> = noise.chunks_exact(16 * 1024).map(chunk).collect();
    let mut bytes = noise[..16 * 1024].to_vec();
    bytes[8 * 1024] ^= 1;
    let first = AdvisoryPredecessors::explicit(objects[0].id()).unwrap();
    *script.gated.lock().unwrap() = Some(objects[0].id());
    // The base in the first wave's first pack, its edit in the second wave.
    objects.insert(1_100, chunk(&bytes).with_predecessors(first));
    let opener = script.clone();
    let opened = thread::spawn(move || {
        // The second wave is sent once the edit is selected.
        let until = std::time::Instant::now() + Duration::from_secs(2);
        while opener.sent.load(Ordering::SeqCst) < 2 && std::time::Instant::now() < until {
            thread::sleep(Duration::from_millis(1));
        }
        opener.open();
    });
    let save = storage.begin_save().unwrap();
    let mut sink = save.captured_sink();
    for object in &objects {
        sink.accept(object.clone())
            .unwrap_or_else(|_| panic!("accept: {:?}", save.take_failure()));
    }
    let outcome = save.finish().unwrap();
    opened.join().unwrap();
    assert!(
        script.waiting.load(Ordering::SeqCst),
        "fixture: no wave held"
    );
    assert_eq!(outcome.delta.trials, 1, "{:?}", outcome.delta);
    let index = storage.save_work().recent[0].selection.index;
    assert_eq!(
        [
            index.trials_by_workers,
            index.trials_by_save,
            index.trials_unused
        ],
        [0; 3],
        "{index:?}"
    );
    for some in objects.chunks(1_000) {
        reads_back(&store, some);
    }
}

#[test]
fn captured_waves_publish_on_the_peer_while_the_next_is_prepared() {
    let store = Arc::new(MemoryMetadata::default());
    let (handle, script) = Peered::new(store.clone());
    script.steps.lock().unwrap().push_back(Step::Gate);
    let storage = Storage::new(handle).unwrap();
    let objects = payloads(120, 0);
    let save = storage.begin_save().unwrap();
    let mut sink = save.captured_sink();
    let mut after_gate = 0;
    for object in &objects {
        sink.accept(object.clone()).unwrap();
        // While the first wave waits on the peer, a few more objects (far
        // fewer than a wave) are accepted: a synchronous publication would
        // hold this thread inside the first accept until the gate timed out.
        if script.waiting.load(Ordering::SeqCst) {
            after_gate += 1;
            if after_gate == 4 {
                script.open();
            }
        }
    }
    save.finish().unwrap();
    assert!(after_gate >= 4, "the first wave never reached the peer");
    assert!(
        !script.timed_out.load(Ordering::SeqCst),
        "the Save waited for the gated wave"
    );
    assert!(
        script.sent.load(Ordering::SeqCst) >= 2,
        "waves published on the peer"
    );
    let me = thread::current().id();
    assert!(script.threads.lock().unwrap().iter().all(|id| *id != me));
    reads_back(&store, &objects);
}

#[test]
fn a_wave_that_fails_in_flight_fails_the_save_and_the_handle_recovers() {
    for error in [PersistenceError::Malformed, PersistenceError::Uncertain] {
        let store = Arc::new(MemoryMetadata::default());
        let (handle, script) = Peered::new(store.clone());
        script
            .steps
            .lock()
            .unwrap()
            .push_back(Step::Fail(error.clone()));
        let storage = Storage::new(handle).unwrap();
        let lost = payloads(120, 0);
        let failed = captured(&storage, &lost);
        assert!(failed.is_err(), "{error:?}: the failed wave fails the Save");
        // Every later wave was sent after the failed one, so none committed.
        let ids: Vec<_> = lost.iter().map(FinalizedObject::id).collect();
        let mut found = Vec::new();
        for page in ids.chunks(64) {
            store.locate(page, &mut found).unwrap();
        }
        assert!(
            found.is_empty(),
            "{error:?}: {} objects committed after the failed wave",
            found.len()
        );
        assert_eq!(
            script.sent.load(Ordering::SeqCst),
            script.returned.load(Ordering::SeqCst),
            "{error:?}: no publication left running"
        );
        // The same handle Saves again, and everything reads back.
        let objects = payloads(120, 200);
        captured(&storage, &objects).unwrap();
        reads_back(&store, &objects);
    }
}

#[test]
fn a_wave_in_flight_that_another_writer_wins_settles_as_reused() {
    let store = Arc::new(MemoryMetadata::default());
    let (handle, script) = Peered::new(store.clone());
    let objects = payloads(120, 0);
    // Another writer stores the first wave's objects (and more) just
    // before this Save's first wave registers on the peer.
    let (other_store, theirs) = (store.clone(), objects[..60].to_vec());
    script
        .steps
        .lock()
        .unwrap()
        .push_back(Step::Other(Box::new(move || {
            let other = Storage::new(other_store).unwrap();
            let save = other.begin_save().unwrap();
            for object in theirs {
                save.accept(object).unwrap();
            }
            save.finish().unwrap();
        })));
    let storage = Storage::new(handle).unwrap();
    let save = storage.begin_save().unwrap();
    let mut sink = save.captured_sink();
    for object in &objects {
        sink.accept(object.clone())
            .unwrap_or_else(|_| panic!("accept: {:?}", save.take_failure()));
    }
    let outcome = save.finish().unwrap();
    assert!(
        outcome.reused > 0,
        "the other writer's objects are reuses: {outcome:?}"
    );
    assert_eq!(outcome.reused + outcome.inserted, objects.len() as u64);
    reads_back(&store, &objects);
}

#[test]
fn a_save_dropped_with_a_wave_in_flight_waits_for_it() {
    let store = Arc::new(MemoryMetadata::default());
    let (handle, script) = Peered::new(store.clone());
    script
        .steps
        .lock()
        .unwrap()
        .extend((0..16).map(|_| Step::Slow(Duration::from_millis(200))));
    let storage = Storage::new(handle).unwrap();
    {
        let save = storage.begin_save().unwrap();
        let mut sink = save.captured_sink();
        // However a wave splits into publications, every one takes a while:
        // stop at the first accept that returns with one still in flight.
        let mut in_flight = false;
        for object in payloads(160, 0) {
            sink.accept(object).unwrap();
            // An accept that closes no wave takes microseconds: give a
            // publication thread just sent the time to start.
            thread::sleep(Duration::from_millis(1));
            if script.sent.load(Ordering::SeqCst) > script.returned.load(Ordering::SeqCst) {
                in_flight = true;
                break;
            }
        }
        assert!(in_flight, "no publication in flight between accepts");
        // Dropped unfinished, with a publication in flight.
    }
    assert_eq!(
        script.returned.load(Ordering::SeqCst),
        script.sent.load(Ordering::SeqCst),
        "the drop waited for the publication in flight"
    );
    // The handle Saves again afterwards.
    let objects = payloads(120, 200);
    captured(&storage, &objects).unwrap();
    reads_back(&store, &objects);
}

/// `count` 8 KiB whole files that differ from one noise file in a byte or
/// two, each from the 600th on declaring the one 600 before it (an earlier
/// wave) as its predecessor, so it is stored as a delta on it.
fn similar(count: usize) -> Vec<FinalizedObject> {
    let first = support::noise(8 * 1024);
    let mut objects: Vec<FinalizedObject> = Vec::with_capacity(count);
    for index in 0..count {
        let mut bytes = first.clone();
        bytes[index % 1024 * 7] ^= 0x5a;
        bytes[index * 3 % 8000] = bytes[index * 3 % 8000].wrapping_add(1 + (index / 1024) as u8);
        let object = FinalizedObject::new(
            ObjectRole::WholeFile,
            support::assembled_small_object(&bytes),
        )
        .unwrap();
        let object = match index.checked_sub(600) {
            Some(base) => object
                .with_predecessors(AdvisoryPredecessors::explicit(objects[base].id()).unwrap()),
            None => object,
        };
        objects.push(object);
    }
    objects
}

#[test]
fn several_waves_are_in_flight_at_once() {
    let store = Arc::new(MemoryMetadata::default());
    let (handle, script) = Peered::new(store.clone());
    script
        .steps
        .lock()
        .unwrap()
        .extend((0..3).map(|_| Step::Gate));
    // Opens the gate once three gated waves wait together; a Save that
    // published one at a time would never get there.
    let watcher = {
        let script = script.clone();
        thread::spawn(move || {
            for _ in 0..1000 {
                if script.inside.load(Ordering::SeqCst) >= 3 {
                    break;
                }
                thread::sleep(Duration::from_millis(5));
            }
            script.open();
        })
    };
    let storage = Storage::new(handle).unwrap();
    let objects = payloads(240, 0);
    captured(&storage, &objects).unwrap();
    watcher.join().unwrap();
    assert!(
        script.most.load(Ordering::SeqCst) >= 3,
        "waves in flight at once: {}",
        script.most.load(Ordering::SeqCst)
    );
    assert!(
        !script.timed_out.load(Ordering::SeqCst),
        "the gate timed out"
    );
    assert_eq!(script.inside.load(Ordering::SeqCst), 0);
    reads_back(&store, &objects);
}

#[test]
fn no_wave_commits_before_a_delta_base_in_flight() {
    let store = Arc::new(MemoryMetadata::default());
    store.state.lock().unwrap().policy = layerfs_storage::StoragePolicy::default();
    let (handle, script) = Peered::new(store.clone());
    // The first publication is slow and every later one fast: a later wave
    // sent while the first is in flight would commit first unless the Save
    // waits for what its objects name.
    let mut steps = script.steps.lock().unwrap();
    steps.push_back(Step::Slow(Duration::from_millis(300)));
    steps.extend((0..64).map(|_| Step::Slow(Duration::from_millis(1))));
    drop(steps);
    let storage = Storage::new(handle).unwrap();
    let objects = similar(2400);
    let save = storage.begin_save().unwrap();
    let mut sink = save.captured_sink();
    for object in &objects {
        sink.accept(object.clone())
            .unwrap_or_else(|_| panic!("accept: {:?}", save.take_failure()));
    }
    let outcome = save.finish().unwrap();
    assert!(
        script.based.load(Ordering::SeqCst) > 0,
        "fixture: no delta records: {outcome:?}"
    );
    assert!(script.sent.load(Ordering::SeqCst) >= 2, "fixture: one wave");
    let broken = script.broken.lock().unwrap();
    assert!(broken.is_empty(), "committed before its base: {broken:?}");
    reads_back(&store, &objects);
}

/// What `n` names and when the wave in flight lands: at an earlier object's
/// admission, or at `n`'s own, for a second base this Save still holds.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Lands {
    Before,
    AtItself,
}

/// What leaves no room for `n` over the stored chain of `x`.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Full {
    /// `x` is at the depth cap.
    Depth,
    /// Far below the cap, the chain rebuilds as many bytes as a read may.
    Bytes,
}

/// Another writer stores `y` over a chain, and `x` on it, which leaves no room
/// for one more record, while this Save's own FULL `y` is in flight. `n`, a
/// later chunk on `x`, is judged through that `y` until the wave lands and `y`
/// is lost: it must be stored where a read can rebuild it.
/// So must a chunk stored on `n`: a read charges a chain's bases and not the
/// object itself, so by bytes a wrong cost of `n` is first felt there.
///
/// Once more with selection's own checks off: then only dropping the trial at
/// the landing, and the reading back before a pack is sent, stand between it
/// and the Store.
fn a_chunk_over_a_base_that_loses(lands: Lands, full: Full) {
    for settles in [true, false] {
        a_chunk_over_a_losing_base(lands, full, settles, false, None);
    }
}

/// Holds the worker that has the trial of the chunk `apart` from the lost
/// chain (`tests/trial_fault.rs`).
pub(crate) trait Hold: std::fmt::Debug + Send + Sync {
    /// Before the Save, with the id of that chunk.
    fn arm(&self, storage: &Storage, chunk: ObjectId);
    /// Before the wave lands: returns once a worker has the trial.
    fn wait_claimed(&self);
    /// What the Save runs right after it dropped the trial.
    fn at_drop(&self) -> Hook;
    /// After the Save.
    fn end(&self);
}

/// Each stored object's base, in the order of the ids.
pub(crate) type Stored = Vec<(ObjectId, Option<ObjectId>)>;

/// `apart` adds one chunk after `n`, on a base of its own that was stored
/// before: a trial of `n` is not kept, for its walk meets this Save's `y`, but
/// that chunk's is, until the landing that loses `y` drops all of them.
pub(crate) fn a_chunk_over_a_losing_base(
    lands: Lands,
    full: Full,
    settles: bool,
    apart: bool,
    held: Option<Arc<dyn Hold>>,
) -> Stored {
    assert!(apart || held.is_none(), "fixture: no trial to hold");
    const CHUNK: usize = 16 * 1024;
    // A chain rebuilds at most four cutoffs: at 128 KiB, 31 chunks.
    const CUTOFF: u64 = 131_072;
    let (depth_cap, edits_of_x) = match full {
        Full::Depth => (4, 4),
        Full::Bytes => (50, 30),
    };
    let store = Arc::new(MemoryMetadata::default());
    store.state.lock().unwrap().policy =
        layerfs_storage::StoragePolicy::new(1, CUTOFF, 16, depth_cap as u8);
    let (handle, script) = Peered::new(store.clone());
    let storage = Storage::new(handle).unwrap();
    storage.set_save_settles(settles);
    let chunk = |bytes: &[u8]| {
        let canonical = layerfs_content::file::mapping::encode_chunk_object(bytes).unwrap();
        FinalizedObject::new(ObjectRole::Chunk, canonical).unwrap()
    };
    let on = |object: FinalizedObject, bases: &[&FinalizedObject]| {
        let mut named = AdvisoryPredecessors::new();
        for base in bases {
            named
                .push(base.id(), PredecessorProvenance::OriginalBase)
                .unwrap();
        }
        object.with_predecessors(named)
    };
    let noise = support::noise(CHUNK * 2_300);
    let at = |from: usize, to: usize| noise[CHUNK * from..CHUNK * to].chunks_exact(CHUNK);
    let version = |edits: usize| {
        let mut bytes = noise[CHUNK * 2_299..].to_vec();
        (0..edits).for_each(|edit| bytes[edit * 500 + 250] ^= 1);
        chunk(&bytes)
    };
    let [y, x, n] = [edits_of_x - 1, edits_of_x, edits_of_x + 1].map(version);
    let next = version(edits_of_x + 2);
    *script.gated.lock().unwrap() = Some(y.id());
    let mut first: Vec<_> = at(0, 1_060).map(chunk).collect();
    first.insert(0, y.clone());
    // An object of this Save in the second wave: naming it lands the first.
    let own = chunk(at(1_100, 1_101).next().unwrap());
    let mut second: Vec<_> = at(1_200, 2_200).map(chunk).collect();
    second.insert(100, own.clone());
    match lands {
        Lands::Before => {
            let mut bytes = at(1_100, 1_101).next().unwrap().to_vec();
            bytes[9_000] ^= 1;
            second.insert(150, on(chunk(&bytes), &[&own]));
            second.insert(170, on(n.clone(), &[&x]));
        }
        Lands::AtItself => second.insert(170, on(n.clone(), &[&x, &own])),
    }
    let base_apart = chunk(at(2_250, 2_251).next().unwrap());
    let chunk_apart = {
        let mut bytes = at(2_250, 2_251).next().unwrap().to_vec();
        bytes[9_000] ^= 1;
        on(chunk(&bytes), &[&base_apart])
    };
    if apart {
        let place = second.iter().position(|object| object.id() == n.id());
        second.insert(place.unwrap() + 1, chunk_apart.clone());
        let other = Storage::new(store.clone()).unwrap();
        let save = other.begin_save().unwrap();
        save.accept(base_apart.clone()).unwrap();
        save.finish().unwrap();
    }
    // Later, once `n` is stored: naming an object still unsent lands it all.
    // With the checks off nothing does, and a chunk on `n` is refused.
    if settles {
        let own = chunk(at(1_102, 1_103).next().unwrap());
        let mut bytes = at(1_102, 1_103).next().unwrap().to_vec();
        bytes[9_000] ^= 1;
        let on_own = on(chunk(&bytes), &[&own]);
        second.splice(600..600, [own, on_own, on(next.clone(), &[&n])]);
    }

    // The Save asks for the winner of `y` right after it dropped what it had
    // prepared.
    if let Some(held) = &held {
        held.arm(&storage, chunk_apart.id());
        *script.at_located.lock().unwrap() = Some((y.id(), held.at_drop()));
    }

    let save = storage.begin_save().unwrap();
    let mut sink = save.captured_sink();
    let mut accept = |object: &FinalizedObject| {
        sink.accept(object.clone())
            .unwrap_or_else(|_| panic!("accept: {:?}", save.take_failure()));
    };
    first.iter().for_each(&mut accept);
    while !script.waiting.load(Ordering::SeqCst) {
        thread::sleep(Duration::from_millis(1));
    }
    let mut chain = vec![version(0)];
    for edits in 1..=edits_of_x {
        chain.push(on(version(edits), &[&chain[edits - 1]]));
    }
    for object in &chain {
        let other = Storage::new(store.clone()).unwrap();
        let save = other.begin_save().unwrap();
        save.accept(object.clone()).unwrap();
        save.finish().unwrap();
    }
    let stored = store.state.lock().unwrap().objects[&x.id()].pack_id;
    *script.awaited.lock().unwrap() = Some(stored);
    let has = |id| store.state.lock().unwrap().objects.contains_key(&id);
    assert_eq!(has(base_apart.id()), apart, "fixture: the base apart");
    let opened = if on_workers() {
        // The Save reads x while preparing n's trial.
        let (opener, holds) = (script.clone(), held.clone());
        Some(thread::spawn(move || {
            let until = std::time::Instant::now() + Duration::from_secs(5);
            while !opener.has_read.load(Ordering::SeqCst) && std::time::Instant::now() < until {
                thread::sleep(Duration::from_millis(1));
            }
            if let Some(holds) = holds {
                holds.wait_claimed();
            }
            opener.open();
        }))
    } else {
        // Synchronous admission reads x only after the gated wave lands.
        // Release it at the next wave's first read, after the rival won y.
        let mut opener = Some(Arc::downgrade(&script));
        *script.at_read.lock().unwrap() = Some(Box::new(move |_| {
            if let Some(weak) = opener.take() {
                weak.upgrade().unwrap().open();
            }
            Ok(())
        }));
        None
    };
    second.iter().for_each(&mut accept);
    let outcome = save.finish().unwrap();
    if let Some(opened) = opened {
        opened.join().unwrap();
    }
    assert!(!script.timed_out(), "the gate timed out");
    if let Some(held) = &held {
        held.end();
    }
    assert!(outcome.reused > 0, "fixture: `y` was not lost: {outcome:?}");
    let depth = |of: &FinalizedObject| {
        let state = store.state.lock().unwrap();
        std::iter::successors(state.objects[&of.id()].base, |id| state.objects[id].base).count()
    };
    let judged: Vec<_> = std::iter::once(&n)
        .chain(settles.then_some(&next))
        .collect();
    println!(
        "STALE_TRIAL {lands:?} {full:?} settles {settles} worker {held:?} depths y {} x {} n, next {:?}",
        depth(&y),
        depth(&x),
        judged.iter().map(|of| depth(of)).collect::<Vec<_>>()
    );
    assert_eq!(depth(&y), edits_of_x - 1, "fixture");
    assert_eq!(depth(&x), edits_of_x, "fixture");
    if settles {
        assert!(depth(&next) > 0, "fixture: nothing was stored on `n`");
    }
    reads_back(&store, &[y, x]);
    if apart {
        let base = store.state.lock().unwrap().objects[&chunk_apart.id()].base;
        assert_eq!(base, Some(base_apart.id()), "the chunk apart");
        reads_back(&store, &[chunk_apart]);
    }
    for of in judged {
        reads_back(&store, std::slice::from_ref(of));
        // As selection counts them, the object itself included: a read of it
        // rebuilds its bases alone, and would let one more pass.
        let chained = (depth(of) + 1) * of.canonical().len();
        assert!(depth(of) <= depth_cap, "{lands:?}: stored past the cap");
        assert!(chained <= 4 * CUTOFF as usize, "{lands:?}: {chained} bytes");
    }
    if on_workers() {
        let index = storage.save_work().recent[0].selection.index;
        assert!(index.trials_unused > 0, "fixture: no trial was dropped");
        if held.is_some() {
            // `n`'s, which was not kept, and the held one, dropped at the landing.
            let used = index.trials_by_workers + index.trials_by_save;
            let trials = (index.trials_unused, used);
            assert_eq!(trials, (2, 0), "the held trial was not dropped");
        }
    }
    let state = store.state.lock().unwrap();
    (state.objects.iter())
        .map(|(id, row)| (*id, row.base))
        .collect()
}

/// A trial prepared before a landing that loses its base's base is not used
/// after it (#433).
#[test]
fn a_chunk_prepared_before_its_chain_is_lost_is_judged_again() {
    a_chunk_over_a_base_that_loses(Lands::Before, Full::Depth);
}

/// The same for a chain that is over the bytes a read may rebuild, at a depth
/// far below the cap.
#[test]
fn a_chunk_prepared_before_its_chain_is_lost_is_judged_again_by_bytes() {
    a_chunk_over_a_base_that_loses(Lands::Before, Full::Bytes);
}

/// The same when the chunk's own admission lands the wave.
#[test]
fn a_chunk_whose_own_admission_loses_its_chain_is_judged_again() {
    a_chunk_over_a_base_that_loses(Lands::AtItself, Full::Depth);
}

/// The same by bytes.
#[test]
fn a_chunk_whose_own_admission_loses_its_chain_is_judged_again_by_bytes() {
    a_chunk_over_a_base_that_loses(Lands::AtItself, Full::Bytes);
}

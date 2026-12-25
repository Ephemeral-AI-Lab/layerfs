//! A captured Save publishes each wave on the provider's publication peer and
//! prepares the next one meanwhile (#342). These tests script the peer's
//! publications: one that blocks, one that fails, one that another writer
//! wins first, and a Save dropped while one is in flight. Several waves are
//! in flight at once, and they commit in the order they were sent, so none
//! before what its objects name.
use crate::metadata;
use crate::support;
use layerfs_content::{
    AdvisoryPredecessors, FinalizedConsumer, FinalizedObject, ObjectId, ObjectRole,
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
}

impl Script {
    pub(crate) fn open(&self) {
        *self.gate.0.lock().unwrap() = true;
        self.gate.1.notify_all();
    }
    pub(crate) fn is_open(&self) -> bool {
        *self.gate.0.lock().unwrap()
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
        self.inner.locate(ids, out)
    }
    fn read_packs(
        &self,
        ids: &[i64],
        out: &mut Vec<PersistedPack>,
    ) -> Result<(), PersistenceError> {
        self.reads("read_packs")?;
        self.inner.read_packs(ids, out)
    }
    fn read_pack_selection(
        &self,
        id: i64,
        plan: &mut dyn PackReadPlan,
    ) -> Result<PersistedPackRead, PersistenceError> {
        self.reads("read_pack_selection")?;
        self.inner.read_pack_selection(id, plan)
    }
    fn read_scoped_pack(
        &self,
        id: i64,
        plan: &mut dyn PackReadPlan,
    ) -> Result<AcquiredPackRead, PersistenceError> {
        self.reads("read_scoped_pack")?;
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
    support::noise(FILE_BYTES * (count + seed))
        .chunks_exact(FILE_BYTES)
        .skip(seed)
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
    let expected: Vec<_> = objects.iter().map(|o| o.canonical().to_vec()).collect();
    assert!(read == expected, "objects read back differ");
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

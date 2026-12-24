//! #1409, #414: the chain memo keeps the Store's representation of a page,
//! and is asked by identity. While this Save has a copy of its own of that
//! page in flight, a chain on it must be measured on that copy: with the
//! facts of another writer's chain a legal Save was refused.
use crate::metadata::MemoryMetadata;
use crate::support;
use layerfs_content::{
    object::codec::encode_bytes_object, AdvisoryPredecessors, FinalizedConsumer, FinalizedObject,
    ObjectId, ObjectRole,
};
use layerfs_storage::{policy::StoragePolicy, port::*, Storage};
use std::{
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst},
        Arc, Condvar, Mutex,
    },
    thread,
    time::{Duration, Instant},
};

/// Forwards to one Store. On its peer the wave that carries `held` commits
/// only once the test opens the gate.
struct Gated {
    inner: Arc<MemoryMetadata>,
    held: ObjectId,
    /// Whether that wave waits, and whether the gate is open.
    gate: Arc<(Mutex<(bool, bool)>, Condvar)>,
    peer: bool,
}
type Done = Result<(), PersistenceError>;
macro_rules! forward {
    ($(fn $name:ident(&self $(, $arg:ident: $kind:ty)*) -> $out:ty;)*) => {
        $(fn $name(&self $(, $arg: $kind)*) -> $out {
            self.inner.$name($($arg),*)
        })*
    };
}
impl PackPersistence for Gated {
    forward! {
        fn policy(&self) -> Result<StoragePolicy, PersistenceError>;
        fn locate(&self, ids: &[ObjectId], out: &mut Vec<layerfs_storage::location::LocatedObject>) -> Done;
        fn read_packs(&self, ids: &[i64], out: &mut Vec<PersistedPack>) -> Done;
        fn read_pack_selection(&self, id: i64, plan: &mut dyn PackReadPlan) -> Result<PersistedPackRead, PersistenceError>;
        fn read_scoped_pack(&self, id: i64, plan: &mut dyn PackReadPlan) -> Result<AcquiredPackRead, PersistenceError>;
        fn inode_values(&self, ordinals: &[u32], out: &mut Vec<layerfs_storage::location::InodeValueRow>) -> Done;
        fn signatures(&self, out: &mut Vec<layerfs_storage::location::SignatureRow>) -> Done;
        fn reserve(&self, request: Reserve) -> Result<Reserved, PersistenceError>;
    }
    fn publish(&self, batch: &Publication) -> Result<Published, PersistenceError> {
        if self.peer && batch.objects.iter().any(|row| row.object_id == self.held) {
            let (state, wake) = &*self.gate;
            let mut state = state.lock().unwrap();
            state.0 = true;
            wake.notify_all();
            let limit = Duration::from_secs(20);
            let wait = wake.wait_timeout_while(state, limit, |state| !state.1);
            assert!(!wait.unwrap().1.timed_out(), "the gate was never opened");
        }
        self.inner.publish(batch)
    }
    fn publication_peer(&self) -> Result<Option<Arc<dyn PackPersistence>>, PersistenceError> {
        let peer = Self {
            inner: self.inner.clone(),
            held: self.held,
            gate: self.gate.clone(),
            peer: true,
        };
        Ok(Some(Arc::new(peer)))
    }
}

/// `len` bytes of page `nth`, `edits` places of it changed.
fn page(nth: usize, edits: usize, len: usize) -> FinalizedObject {
    let mut bytes = support::noise(7_900 * (nth + 1)).split_off(7_900 * nth);
    for edit in 0..edits {
        bytes[100 + edit * 90..][..8].copy_from_slice(&(edit as u64 + 1).to_le_bytes());
    }
    bytes.truncate(len);
    let canonical = encode_bytes_object(&bytes).unwrap();
    FinalizedObject::new(ObjectRole::DirectoryLeaf, canonical).unwrap()
}

fn on(object: FinalizedObject, base: &FinalizedObject) -> FinalizedObject {
    object.with_predecessors(AdvisoryPredecessors::explicit(base.id()).unwrap())
}

/// Files unlike any other, which fill waves and share no lane with a page.
fn files(count: usize, skip: usize) -> impl Iterator<Item = FinalizedObject> {
    let bytes = support::noise(128 * 1024 * (count + skip));
    (skip..skip + count).map(move |nth| {
        let raw = &bytes[128 * 1024 * nth..][..128 * 1024 - 1];
        let canonical = support::assembled_small_object(raw);
        FinalizedObject::new(ObjectRole::WholeFile, canonical).unwrap()
    })
}

/// Small stored objects: a Save offered them locates each.
fn small(count: usize) -> Vec<FinalizedObject> {
    let object = |nth: usize| {
        let bytes = encode_bytes_object(&nth.to_le_bytes()).unwrap();
        FinalizedObject::new(ObjectRole::FileState, bytes).unwrap()
    };
    (0..count).map(object).collect()
}

/// 1. This Save's page X waits whole in its open group.
/// 2. Another writer stores X at the end of a chain with no room for one
///    more page of its size, and a small page C on it.
/// 3. This Save stores a page declared on C: it reads that chain, and keeps
///    the stored X.
/// 4. With `forgets`, it locates so many objects that it forgets where the
///    stored X is.
/// 5. X is sent, and stays in flight.
/// 6. A page declared on X, as large as X: on this Save's whole X it fits, so
///    the Save waits until X is stored (#1439) and chooses again: on the
///    stored X there is no room.
fn a_page_on_ones_own_copy(forgets: bool) {
    let store = Arc::new(MemoryMetadata::default());
    store.state.lock().unwrap().policy = StoragePolicy::default();
    let others = Storage::new(store.clone()).unwrap();
    let other_stores = |objects: &[FinalizedObject], together: bool| {
        for some in objects.chunks(if together { objects.len() } else { 1 }) {
            let save = others.begin_save().unwrap();
            for object in some {
                save.accept(object.clone()).unwrap();
            }
            save.finish().unwrap();
        }
    };
    let many = small(if forgets { 20_000 } else { 0 });
    if forgets {
        other_stores(&many, true);
    }
    let x = page(0, 7, 7_900);
    let mut theirs = vec![page(0, 0, 7_900)];
    for at in 1..=7 {
        theirs.push(on(page(0, at, 7_900), &theirs[at - 1]));
    }
    let c = on(page(0, 7, 1_000), &x);
    theirs.push(c.clone());

    let gate = Arc::new((Mutex::new((false, false)), Condvar::new()));
    let storage = Storage::new(Arc::new(Gated {
        inner: store.clone(),
        held: x.id(),
        gate: gate.clone(),
        peer: false,
    }))
    .unwrap();
    let mut accepted = Vec::new();
    let save = storage.begin_save().unwrap();
    let mut sink = save.captured_sink();
    let open = || {
        gate.0.lock().unwrap().1 = true;
        gate.1.notify_all();
    };
    let taken = AtomicUsize::new(0);
    let mut accept = |object: FinalizedObject| {
        accepted.push(object.clone());
        if sink.accept(object).is_err() {
            open();
            panic!("the Save failed: {:?}", save.take_failure());
        }
        taken.fetch_add(1, SeqCst);
    };
    let base_of = |object: &FinalizedObject| {
        let state = store.state.lock().unwrap();
        state.objects.get(&object.id()).map(|row| row.base)
    };
    accept(x.clone());
    files(66, 0).for_each(&mut accept);
    assert_eq!(base_of(&x), None, "X was sent too early");
    other_stores(&theirs, false);
    assert_eq!(
        base_of(&x),
        Some(Some(theirs[6].id())),
        "fixture: the stored X"
    );
    assert_eq!(base_of(&c), Some(Some(x.id())), "fixture: C");
    accept(on(page(0, 9, 900), &c));
    files(66, 66).for_each(&mut accept);
    many.iter().cloned().for_each(&mut accept);
    // X's group and pack fill, and its wave is sent.
    (1..=40).for_each(|nth| accept(page(nth, 0, 7_900)));
    files(33, 132).for_each(&mut accept);
    {
        let (state, wake) = &*gate;
        let limit = Duration::from_secs(10);
        let wait = wake.wait_timeout_while(state.lock().unwrap(), limit, |state| !state.0);
        assert!(!wait.unwrap().1.timed_out(), "fixture: X was not sent");
    }
    let q = on(page(0, 8, 7_900), &x);
    let rest: Vec<_> = files(33, 165).collect();
    let before = taken.load(SeqCst);
    // The gate opens once the Save has taken nothing for a while: it waits.
    let done = AtomicBool::new(false);
    let waited = thread::scope(|scope| {
        let opener = scope.spawn(|| {
            let mut last = (taken.load(SeqCst), Instant::now());
            while !done.load(SeqCst) {
                thread::sleep(Duration::from_millis(10));
                let now = taken.load(SeqCst);
                if now != last.0 {
                    last = (now, Instant::now());
                } else if last.1.elapsed() > Duration::from_millis(500) {
                    open();
                    return Some(now - before);
                }
            }
            None
        });
        accept(q.clone());
        rest.into_iter().for_each(&mut accept);
        done.store(true, SeqCst);
        opener.join().unwrap()
    });
    let waited = waited.expect("the Save did not wait for X");
    let outcome = save.finish().unwrap();
    println!(
        "OWN_COPY forgets {forgets}: the Save stood after {waited} of Q and 33 files, Q on {:?}, {:?}",
        base_of(&q),
        outcome.delta.directory
    );
    let reader = Storage::new(store.clone()).unwrap();
    let reader = reader.reader().unwrap();
    for some in accepted.chunks(50) {
        let ids: Vec<_> = some.iter().map(FinalizedObject::id).collect();
        let read = reader.read_objects(&ids).unwrap();
        assert!(read
            .iter()
            .zip(some)
            .all(|(read, object)| read == object.canonical()));
    }
}

#[test]
fn a_page_on_ones_own_copy_in_flight_is_measured_on_that_copy() {
    a_page_on_ones_own_copy(false);
}

#[test]
fn the_same_once_the_stored_copys_place_is_forgotten() {
    a_page_on_ones_own_copy(true);
}

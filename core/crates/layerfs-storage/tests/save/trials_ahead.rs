//! Chunk delta trials run on the encode workers just ahead of admission
//! (#433). They change neither what is stored nor what selection counts, and
//! none is prepared that admission then does not want. The digests here are
//! of the packs a Save without workers stores (one CPU available).
use crate::{chains::ChainProvider, metadata::MemoryMetadata};
use layerfs_content::{AdvisoryPredecessors, FinalizedObject, ObjectId, ObjectRole};
use layerfs_storage::{
    port::ObjectKey, save::IndexProfile, Storage, StorageError, StoragePolicy, WriteOutcome,
};
use std::sync::Arc;

const CHUNK: usize = 16 * 1024;

fn noise(seed: u64, len: usize) -> Vec<u8> {
    let mut state = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
    (0..len)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state as u8
        })
        .collect()
}

/// Version `version` of chunk `n`: compressible bytes, each version changing
/// 64 of them.
pub(crate) fn chunk_bytes(n: u64, version: u64) -> Vec<u8> {
    let words = noise(n, 512);
    let mut bytes: Vec<u8> = (0..CHUNK)
        .map(|at| words[(at * 7 + at / 512 * n as usize) % words.len()] & 0x3f)
        .collect();
    for change in 1..=version {
        let at = (change as usize * 1_931 + n as usize * 97) % (CHUNK - 64);
        bytes[at..at + 64].copy_from_slice(&noise((n << 8) | change, 64));
    }
    bytes
}

pub(crate) fn chunk(raw: &[u8], base: Option<ObjectId>) -> FinalizedObject {
    let canonical = layerfs_content::file::mapping::encode_chunk_object(raw).unwrap();
    let object = FinalizedObject::new(ObjectRole::Chunk, canonical).unwrap();
    match base {
        Some(base) => object.with_predecessors(AdvisoryPredecessors::explicit(base).unwrap()),
        None => object,
    }
}

pub(crate) struct Store(pub(crate) Arc<MemoryMetadata>);

impl Store {
    pub(crate) fn new() -> Self {
        let metadata = Arc::new(MemoryMetadata::default());
        metadata.state.lock().unwrap().policy = StoragePolicy::new(1, 131_072, 16, 4);
        Self(metadata)
    }

    /// One Save of `objects`, which then all read back whole.
    pub(crate) fn save(&self, objects: &[FinalizedObject]) -> (WriteOutcome, IndexProfile) {
        let storage = Storage::new(self.0.clone()).unwrap();
        let save = storage.begin_save().unwrap();
        for object in objects {
            save.accept(object.clone()).unwrap();
        }
        let outcome = save.finish().unwrap();
        let index = storage.save_work().recent[0].selection.index;
        let reader = Storage::new(self.0.clone()).unwrap();
        let reader = reader.reader().unwrap();
        for object in objects {
            let read = reader.read_objects(&[object.id()]).unwrap();
            assert!(
                read[0] == object.canonical(),
                "an object reads back changed"
            );
        }
        (outcome, index)
    }

    /// Identity of every stored pack, in pack order.
    pub(crate) fn digest(&self) -> String {
        let mut bytes = Vec::new();
        for (id, pack) in &self.0.state.lock().unwrap().packs {
            bytes.extend_from_slice(&id.to_le_bytes());
            bytes.extend_from_slice(&pack.body);
        }
        ObjectId::for_bytes(&bytes).to_string()[..16].to_owned()
    }
}

/// A Save needs two encode workers in addition to producer and admission.
pub(crate) fn on_workers() -> bool {
    std::thread::available_parallelism().map_or(1, usize::from) > 3
}

#[test]
fn a_chain_of_versions_stores_the_same_packs_with_no_trial_wasted() {
    let store = Store::new();
    let mut last: Vec<FinalizedObject> =
        (0..200).map(|n| chunk(&chunk_bytes(n, 0), None)).collect();
    store.save(&last);
    // Past the policy's chain depth of 4, so the last versions are re-based.
    for version in 1..=7 {
        last = (0..200)
            .map(|n| chunk(&chunk_bytes(n, version), Some(last[n as usize].id())))
            .collect();
        let (outcome, index) = store.save(&last);
        assert_eq!(outcome.delta.trials, 200, "{:?}", outcome.delta);
        assert_eq!([index.trials_unused, index.trials_skipped], [0; 2]);
        if on_workers() {
            assert_eq!(index.trials_by_workers + index.trials_by_save, 200);
        }
    }
    assert_eq!(store.digest(), "3f193d784632911a");
}

#[test]
fn a_mixed_save_stores_the_same_packs_with_no_trial_wasted() {
    let store = Store::new();
    let bases: Vec<FinalizedObject> = (0..40).map(|n| chunk(&chunk_bytes(n, 0), None)).collect();
    store.save(&bases);
    let absent = ObjectId::from_bytes(&[9; 32]).unwrap();
    let mut objects = Vec::new();
    for n in 0..40_u64 {
        let base = bases[n as usize].id();
        // A trial that wins, and the same object offered twice.
        let edited = chunk(&chunk_bytes(n, 1), Some(base));
        objects.push(edited.clone());
        objects.push(edited.clone());
        // An object the Store already holds.
        objects.push(bases[n as usize].clone());
        // Trials that all lose against one base, so the Save skips some.
        objects.push(chunk(&noise(1_000 + n, CHUNK), Some(bases[0].id())));
        // A base no one stored, and one this Save itself holds.
        objects.push(chunk(&chunk_bytes(500 + n, 0), Some(absent)));
        objects.push(chunk(&chunk_bytes(n, 2), Some(edited.id())));
        // No base at all.
        objects.push(chunk(&chunk_bytes(900 + n, 0), None));
    }
    let (outcome, index) = store.save(&objects);
    assert_eq!([index.trials_unused, index.trials_skipped], [0; 2]);
    assert!(outcome.delta.losing_skipped > 0, "{:?}", outcome.delta);
    assert!(outcome.delta.full_losses > 0, "{:?}", outcome.delta);
    assert!(outcome.delta.prefix_selected >= 40, "{:?}", outcome.delta);
    if on_workers() {
        assert!(
            index.trials_by_workers + index.trials_by_save >= 40,
            "{index:?}"
        );
    }
    let delta = outcome.delta;
    assert_eq!(
        [
            delta.trials,
            delta.prefix_selected,
            delta.full_losses,
            delta.losing_skipped,
            delta.absent_candidates,
        ],
        [71, 59, 12, 28, 61]
    );
    assert_eq!(store.digest(), "f2db14f1b87a83b3");
}

/// Chunks after one another that name one base, as a shifted file's do, share
/// the read of it for the first of them.
#[test]
fn neighbours_with_one_base_share_it_and_store_the_same_packs() {
    let store = Store::new();
    let bases: Vec<FinalizedObject> = (0..60).map(|n| chunk(&chunk_bytes(n, 0), None)).collect();
    store.save(&bases);
    let objects: Vec<FinalizedObject> = (0..180_u64)
        .map(|n| {
            chunk(
                &chunk_bytes(n / 3, 1 + n % 3),
                Some(bases[n as usize / 3].id()),
            )
        })
        .collect();
    let (outcome, index) = store.save(&objects);
    assert_eq!(outcome.delta.trials, 180, "{:?}", outcome.delta);
    assert_eq!(outcome.delta.prefix_selected, 180, "{:?}", outcome.delta);
    assert_eq!([index.trials_unused, index.trials_skipped], [0; 2]);
    if on_workers() {
        assert_eq!(index.trials_by_workers + index.trials_by_save, 180);
        // Two of each three, less those a page of chains ended between.
        assert!((100..=120).contains(&index.trial_bases_shared), "{index:?}");
    }
    assert_eq!(store.digest(), "eab58a7aa86104f0");
}

/// A Save of 32 chunks of `len` bytes that lose against their bases, of the
/// file state after them, which the Store holds, and of one more chunk with a
/// base, whose pack is gone when `damaged`: how many it left out untried.
fn over_a_stored_file_state(len: usize, damaged: bool) -> Result<u64, String> {
    let store = Store::new();
    let last = chunk(&noise(999, len), None);
    let state = layerfs_content::object::codec::encode_bytes_object(&noise(5, 200)).unwrap();
    let state = FinalizedObject::new(ObjectRole::FileState, state).unwrap();
    let mut bases: Vec<_> = (0..32).map(|n| chunk(&noise(100 + n, len), None)).collect();
    store.save(std::slice::from_ref(&last));
    let mut objects: Vec<_> = (0..32)
        .map(|n| chunk(&noise(200 + n, len), Some(bases[n as usize].id())))
        .collect();
    bases.push(state.clone());
    store.save(&bases);
    objects.push(state);
    objects.push(chunk(&noise(300, len), Some(last.id())));
    objects.extend((0..8).map(|n| chunk(&noise(400 + n, len), None)));
    let pack = store.0.state.lock().unwrap().objects[&last.id()].pack_id;
    let provider = ChainProvider::new(store.0.clone());
    *provider.gone.lock().unwrap() = damaged.then_some(pack);
    let storage = Storage::new(Arc::new(provider)).unwrap();
    let save = storage.begin_save().unwrap();
    let outcome = objects
        .into_iter()
        .try_for_each(|object| save.accept(object))
        .and_then(|()| save.finish())
        .map_err(|error| format!("{error:?}"))?;
    let index = storage.save_work().recent[0].selection.index;
    assert_eq!([index.trials_unused, index.trials_skipped], [0; 2]);
    Ok(outcome.delta.losing_skipped)
}

/// A file state the Store holds is reused and never selected, so the file it
/// belongs to does not end: its next chunk is left out as one before it would
/// be, and its base is not read ahead. Slices of 8 KiB chunks have no workers.
#[test]
fn a_stored_file_state_does_not_end_the_file_ahead() {
    for damaged in [false, true] {
        assert_eq!(over_a_stored_file_state(8 * 1024, damaged), Ok(1));
        assert_eq!(over_a_stored_file_state(CHUNK * 2, damaged), Ok(1));
    }
}

/// A trial a losing landing drops is found again at its chunk's admission, and
/// what finding it counts is counted once.
#[test]
fn a_trial_dropped_and_found_again_counts_once() {
    let store = Store::new();
    // At the policy's chain depth of 4, so an edit of it is re-based.
    let mut top = chunk(&chunk_bytes(0, 0), None);
    store.save(std::slice::from_ref(&top));
    for version in 1..=4 {
        top = chunk(&chunk_bytes(0, version), Some(top.id()));
        store.save(std::slice::from_ref(&top));
    }
    // The edit of `own`, which is not sent yet, lands all before it, and
    // another writer has just stored the first of them.
    let raw = |n: u64| noise(3_000 + n, CHUNK);
    let (lost, own) = (chunk(&raw(0), None), chunk(&raw(1), None));
    let mut edited = raw(1);
    edited[100] ^= 1;
    let mut objects = vec![lost.clone(), own.clone()];
    objects.extend((2..12).map(|n| chunk(&raw(n), None)));
    objects.push(chunk(&edited, Some(own.id())));
    objects.push(chunk(&chunk_bytes(0, 5), Some(top.id())));
    objects.extend((12..60).map(|n| chunk(&raw(n), None)));
    let provider = Arc::new(ChainProvider::new(store.0.clone()));
    let other = Store(store.0.clone());
    *provider.before_publish.lock().unwrap() = Some(Box::new(move || {
        other.save(std::slice::from_ref(&lost));
    }));
    let storage = Storage::new(provider).unwrap();
    let save = storage.begin_save().unwrap();
    for object in &objects {
        save.accept(object.clone()).unwrap();
    }
    let outcome = save.finish().unwrap();
    let index = storage.save_work().recent[0].selection.index;
    assert_eq!(outcome.reused, 1, "fixture: `lost` was not lost");
    if on_workers() {
        assert_eq!(index.trials_unused, 1, "fixture: no trial was dropped");
    }
    let delta = outcome.delta;
    assert_eq!(
        [delta.trials, delta.depth_capped, delta.rebased],
        [2, 1, 1],
        "{delta:?}"
    );
}

/// The error of a Save of 40 edits, one of whose stored bases no longer
/// hashes to its id: it fails with the trials after that one in flight.
fn save_over_a_corrupt_base() -> StorageError {
    let store = Store::new();
    let raw = |n: u64| noise(7_000 + n, CHUNK);
    let bases: Vec<FinalizedObject> = (0..40).map(|n| chunk(&raw(n), None)).collect();
    store.save(&bases);
    {
        // Flip one payload byte of a record stored verbatim and re-seal its
        // pack, so only the object's own hash can tell.
        let mut state = store.0.state.lock().unwrap();
        let pack_id = state.objects[&bases[25].id()].pack_id;
        let pack = state.packs.get_mut(&pack_id).unwrap();
        let mut body = pack.body.as_ref().clone();
        let payload = raw(25);
        let at = body
            .windows(64)
            .position(|window| window == &payload[4_096..4_160])
            .expect("the record stores its payload verbatim");
        body[at] ^= 1;
        pack.info.key = ObjectKey::for_bytes(&body);
        pack.body = Arc::new(body);
    }
    let storage = Storage::new(store.0.clone()).unwrap();
    let save = storage.begin_save().unwrap();
    let mut edited = (0..40_u64).map(|n| {
        let mut bytes = raw(n);
        bytes[100] ^= 1;
        chunk(&bytes, Some(bases[n as usize].id()))
    });
    edited
        .try_for_each(|object| save.accept(object))
        .and_then(|()| save.finish().map(drop))
        .unwrap_err()
}

/// A stored base that no longer hashes to its id fails the Save, whichever
/// thread decodes it.
#[test]
fn a_corrupt_base_fails_the_save() {
    let error = save_over_a_corrupt_base();
    assert!(
        matches!(error, StorageError::Integrity("dependency identity")),
        "{error:?}"
    );
}

/// Saves at once share the workers, some of them failing with trials in
/// flight: each other one stores what it stores alone.
#[test]
fn saves_at_once_store_the_same_packs_while_others_fail() {
    let digests: Vec<String> = std::thread::scope(|scope| {
        let saves: Vec<_> = (0..8)
            .map(|run| {
                scope.spawn(move || {
                    let store = Store::new();
                    let mut last: Vec<FinalizedObject> =
                        (0..200).map(|n| chunk(&chunk_bytes(n, 0), None)).collect();
                    store.save(&last);
                    for version in 1..=7 {
                        if run % 2 == 1 {
                            save_over_a_corrupt_base();
                        }
                        last = (0..200)
                            .map(|n| chunk(&chunk_bytes(n, version), Some(last[n as usize].id())))
                            .collect();
                        store.save(&last);
                    }
                    store.digest()
                })
            })
            .collect();
        saves.into_iter().map(|save| save.join().unwrap()).collect()
    });
    assert!(
        digests.iter().all(|digest| digest == "3f193d784632911a"),
        "{digests:?}"
    );
}

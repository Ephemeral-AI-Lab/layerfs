//! #414: a Save answers its own objects from its index in every state they
//! pass through (open group, queue, sealed pack, the window of rows it
//! published) and asks the Store only for what it does not hold. A random
//! Save of chunks, pages naming earlier objects, similar whole files with
//! declared bases and repeats is checked against a model of what it
//! accepted, every few accepts: lengths and bytes from the Save, an absent
//! id answered as absent, and no locate for an object it published itself
//! after more of its own rows than the locator cache holds.
use crate::{metadata, support};
use layerfs_content::{
    file::mapping::encode_chunk_object, object::codec::encode_bytes_object, AdvisoryPredecessors,
    FinalizedObject, ObjectId, ObjectRole,
};
use layerfs_storage::{policy, Storage, StorageError};
use std::{collections::BTreeMap, sync::Arc};

/// A fixed xorshift sequence: the same Save every run.
struct Random(u64);
impl Random {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % n as u64) as usize
    }
}

/// Bytes unique to `n`: noise of `len` bytes under an 8-byte tag.
fn tagged(n: usize, len: usize) -> Vec<u8> {
    let mut bytes = support::noise(len.max(8));
    bytes[..8].copy_from_slice(&(n as u64).to_be_bytes());
    bytes
}

/// The `n`th object: a chunk, a page naming earlier objects, or a whole
/// file similar to an earlier one, declared as its base.
fn object(random: &mut Random, n: usize, earlier: &[FinalizedObject]) -> FinalizedObject {
    match random.below(10) {
        0..=4 => FinalizedObject::new(
            ObjectRole::Chunk,
            encode_chunk_object(&tagged(n, 64 + random.below(4_000))).unwrap(),
        )
        .unwrap(),
        5..=7 if !earlier.is_empty() => {
            let mut named: Vec<ObjectId> = (0..1 + random.below(8))
                .map(|_| earlier[random.below(earlier.len())].id())
                .collect();
            named.sort_unstable();
            named.dedup();
            FinalizedObject::new(
                ObjectRole::FileState,
                encode_bytes_object(&tagged(n, 16 + random.below(200))).unwrap(),
            )
            .unwrap()
            .with_references(named)
        }
        _ => {
            // Ten families of similar files: a byte apart from each other.
            let family = random.below(10);
            let mut raw = support::noise(6_000 + family * 101);
            raw[n % 5_000] ^= 0x5a;
            raw[5_000 + n % 900] ^= (n >> 8) as u8 | 1;
            let file =
                FinalizedObject::new(ObjectRole::WholeFile, support::assembled_small_object(&raw))
                    .unwrap();
            match earlier
                .iter()
                .rev()
                .find(|object| object.role() == ObjectRole::WholeFile)
            {
                Some(base) if random.below(2) == 0 => {
                    file.with_predecessors(AdvisoryPredecessors::explicit(base.id()).unwrap())
                }
                _ => file,
            }
        }
    }
}

/// The `locate` port calls since the last look.
fn locates(metadata: &metadata::MemoryMetadata) -> Vec<usize> {
    std::mem::take(&mut *metadata.calls.lock().unwrap())
        .into_iter()
        .filter(|(name, _)| *name == "locate")
        .map(|(_, ids)| ids)
        .collect()
}

#[test]
fn a_save_answers_its_own_objects_in_every_state() {
    let metadata = Arc::new(metadata::MemoryMetadata::default());
    let storage = Storage::new(metadata.clone()).unwrap();
    let save = storage.begin_save().unwrap();
    let mut random = Random(0x414_0414_0414_0414);
    // Enough objects that the first ones' rows leave the locator cache's
    // bound: published, they are answered from the Save's window.
    let count = policy::READ_OBJECT_LIMIT * 3 / 2;
    let mut accepted: Vec<FinalizedObject> = Vec::new();
    let mut model = BTreeMap::<ObjectId, FinalizedObject>::new();
    let mut repeats = 0_u64;
    let absent = FinalizedObject::new(
        ObjectRole::Chunk,
        encode_chunk_object(&tagged(usize::MAX, 99)).unwrap(),
    )
    .unwrap()
    .id();
    for n in 0..count {
        let next = match random.below(20) {
            0 if !accepted.is_empty() => {
                repeats += 1;
                accepted[random.below(accepted.len())].clone()
            }
            _ => object(&mut random, n, &accepted),
        };
        save.accept(next.clone()).unwrap();
        if model.insert(next.id(), next.clone()).is_none() {
            accepted.push(next);
        }
        if n % 97 != 96 {
            continue;
        }
        let sample: Vec<&FinalizedObject> = (0..32)
            .map(|_| &accepted[random.below(accepted.len())])
            .collect();
        let ids: Vec<ObjectId> = sample.iter().map(|object| object.id()).collect();
        let lengths: Vec<usize> = sample.iter().map(|object| object.canonical_len()).collect();
        assert_eq!(
            save.canonical_lengths(&ids).unwrap(),
            Some(lengths),
            "after {n}"
        );
        let mut with_absent = ids.clone();
        with_absent.push(absent);
        assert_eq!(
            save.canonical_lengths(&with_absent).unwrap(),
            None,
            "after {n}"
        );
        let read = save.read_objects(&ids[..4]).unwrap();
        for (bytes, object) in read.iter().zip(&sample) {
            assert_eq!(bytes.as_slice(), object.canonical(), "after {n}");
        }
    }
    // The first objects were published long ago, more of the Save's own
    // rows since than the locator cache holds; the Save still answers them
    // without asking the Store.
    let first: Vec<&FinalizedObject> = accepted[..256].iter().collect();
    let ids: Vec<ObjectId> = first.iter().map(|object| object.id()).collect();
    locates(&metadata);
    assert_eq!(
        save.canonical_lengths(&ids).unwrap(),
        Some(first.iter().map(|object| object.canonical_len()).collect())
    );
    assert_eq!(locates(&metadata), Vec::<usize>::new());
    let outcome = save.finish().unwrap();
    assert_eq!(outcome.inserted, model.len() as u64);
    assert_eq!(outcome.reused, repeats);
    let reader = Storage::new(metadata).unwrap();
    let reader = reader.reader().unwrap();
    for objects in accepted.chunks(512) {
        let ids: Vec<ObjectId> = objects.iter().map(FinalizedObject::id).collect();
        let read = reader.read_objects(&ids).unwrap();
        for (bytes, object) in read.iter().zip(objects) {
            assert_eq!(bytes.as_slice(), object.canonical());
        }
    }
}

#[test]
fn a_reference_the_save_never_held_is_still_missing() {
    let metadata = Arc::new(metadata::MemoryMetadata::default());
    let storage = Storage::new(metadata).unwrap();
    let save = storage.begin_save().unwrap();
    let mut random = Random(0x0414);
    let mut accepted = Vec::new();
    for n in 0..700 {
        let next = object(&mut random, n, &accepted);
        save.accept(next.clone()).unwrap();
        accepted.push(next);
    }
    let missing = FinalizedObject::new(
        ObjectRole::Chunk,
        encode_chunk_object(&tagged(usize::MAX, 77)).unwrap(),
    )
    .unwrap()
    .id();
    let page = FinalizedObject::new(
        ObjectRole::FileState,
        encode_bytes_object(&tagged(usize::MAX - 1, 40)).unwrap(),
    )
    .unwrap()
    .with_references(vec![accepted[3].id(), missing]);
    let page_id = page.id();
    let refused = save.accept(page).and_then(|()| save.finish().map(|_| ()));
    assert!(
        matches!(
            refused,
            Err(StorageError::MissingDependency { object, reference })
                if object == page_id && reference == missing
        ),
        "{refused:?}"
    );
}

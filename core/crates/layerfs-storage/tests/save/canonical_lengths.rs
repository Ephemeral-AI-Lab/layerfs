//! #272: canonical length lookups. A lookup answers from one authoritative
//! locate and fetches no body; a Save answers its own objects from memory
//! and never seals or reserves for a lookup; a budgeted read refuses before
//! it acquires a pack.
use crate::metadata;
use layerfs_content::{FinalizedObject, ObjectId, ObjectRole};
use layerfs_storage::{Storage, StorageError};
use std::sync::Arc;

/// `count` distinct objects of `size` bytes each.
fn objects(count: usize, size: usize) -> Vec<FinalizedObject> {
    (0..count)
        .map(|index| {
            let bytes: Vec<u8> = (0..size)
                .map(|at| (at as u8).wrapping_mul(7).wrapping_add(index as u8) ^ (index >> 8) as u8)
                .collect();
            FinalizedObject::new(
                ObjectRole::FileState,
                layerfs_content::object::codec::encode_bytes_object(&bytes).unwrap(),
            )
            .unwrap()
        })
        .collect()
}

/// A Store holding `objects`, and its metadata.
fn stored(objects: &[FinalizedObject]) -> Arc<metadata::MemoryMetadata> {
    let metadata = Arc::new(metadata::MemoryMetadata::default());
    let storage = Storage::new(metadata.clone()).unwrap();
    let save = storage.begin_save().unwrap();
    for object in objects {
        save.accept(object.clone()).unwrap();
    }
    save.finish().unwrap();
    metadata
}

fn calls(metadata: &metadata::MemoryMetadata) -> Vec<(&'static str, usize)> {
    std::mem::take(&mut *metadata.calls.lock().unwrap())
}

#[test]
fn a_lookup_locates_once_and_reads_no_pack() {
    let objects = objects(40, 3_000);
    let metadata = stored(&objects);
    let storage = Storage::new(metadata.clone()).unwrap();
    let reader = storage.reader().unwrap();
    // Request order, a duplicate kept.
    let mut ids: Vec<ObjectId> = objects.iter().map(FinalizedObject::id).collect();
    ids.push(ids[3]);
    calls(&metadata);
    metadata.acquired_pack_ids.lock().unwrap().clear();
    let lengths = reader.canonical_lengths(&ids).unwrap().unwrap();
    let mut expected: Vec<usize> = objects.iter().map(FinalizedObject::canonical_len).collect();
    expected.push(expected[3]);
    assert_eq!(lengths, expected);
    assert_eq!(calls(&metadata), [("locate", 40)]);
    assert!(metadata.acquired_pack_ids.lock().unwrap().is_empty());

    // The read that follows locates nothing again, within its exact budget.
    let total: usize = lengths.iter().sum();
    let read = reader.read_objects_within(&ids, total).unwrap();
    assert_eq!(read.len(), ids.len());
    assert!(calls(&metadata).iter().all(|(call, _)| *call != "locate"));
}

#[test]
fn a_budgeted_read_refuses_before_it_acquires_a_pack() {
    let objects = objects(8, 3_000);
    let metadata = stored(&objects);
    let storage = Storage::new(metadata.clone()).unwrap();
    let reader = storage.reader().unwrap();
    let ids: Vec<ObjectId> = objects.iter().map(FinalizedObject::id).collect();
    let total: usize = objects.iter().map(FinalizedObject::canonical_len).sum();
    metadata.acquired_pack_ids.lock().unwrap().clear();
    assert!(matches!(
        reader.read_objects_within(&ids, total - 1),
        Err(StorageError::CapacityExceeded {
            what: "storage.read_canonical_bytes",
            limit,
            actual,
        }) if limit == (total - 1) as u64 && actual == total as u64
    ));
    assert!(metadata.acquired_pack_ids.lock().unwrap().is_empty());
}

#[test]
fn an_absent_object_has_no_answer_and_too_many_ids_are_refused() {
    let absent = objects(5, 999).pop().unwrap().id();
    let held = objects(4, 1_000);
    let metadata = stored(&held);
    let storage = Storage::new(metadata.clone()).unwrap();
    let reader = storage.reader().unwrap();
    let ids = [held[0].id(), absent, held[1].id()];
    assert_eq!(reader.canonical_lengths(&ids).unwrap(), None);
    let limit = storage.capacities().read_objects;
    assert!(matches!(
        reader.canonical_lengths(&vec![held[0].id(); limit + 1]),
        Err(StorageError::CapacityExceeded {
            what: "storage.canonical_lengths",
            ..
        })
    ));
}

#[test]
fn a_save_answers_its_own_objects_without_sealing_or_reserving() {
    let stored_objects = objects(6, 2_000);
    let metadata = stored(&stored_objects);
    let storage = Storage::new(metadata.clone()).unwrap();
    let save = storage.begin_save().unwrap();
    let pending = objects(300, 2_500).split_off(290);
    for object in &pending {
        save.accept(object.clone()).unwrap();
    }
    let ids: Vec<ObjectId> = pending
        .iter()
        .chain(&stored_objects)
        .map(FinalizedObject::id)
        .collect();
    calls(&metadata);
    let lengths = save.canonical_lengths(&ids).unwrap().unwrap();
    let expected: Vec<usize> = pending
        .iter()
        .chain(&stored_objects)
        .map(FinalizedObject::canonical_len)
        .collect();
    assert_eq!(lengths, expected);
    // Only the stored objects are located; nothing is reserved or sealed.
    assert_eq!(calls(&metadata), [("locate", stored_objects.len())]);
    // The read that follows serves exactly the lengths the lookup gave.
    let read = save.read_objects(&ids).unwrap();
    let served: Vec<usize> = read.iter().map(Vec::len).collect();
    assert_eq!(served, expected);
    save.finish().unwrap();
}

#[test]
fn a_failed_lookup_makes_the_save_terminal_and_is_not_attempted_again() {
    let held = objects(4, 1_000);
    let metadata = stored(&held);
    let storage = Storage::new(metadata.clone()).unwrap();
    let save = storage.begin_save().unwrap();
    let ids: Vec<ObjectId> = held.iter().map(FinalizedObject::id).collect();
    // A located row whose pack the catalogue lost: the locate itself fails.
    metadata.state.lock().unwrap().packs.clear();
    calls(&metadata);
    assert!(save.canonical_lengths(&ids).is_err());
    assert_eq!(calls(&metadata), [("locate", 4)]);
    assert!(matches!(
        save.read_objects(&ids),
        Err(StorageError::Aborted)
    ));
    assert!(matches!(
        save.canonical_lengths(&ids),
        Err(StorageError::Aborted)
    ));
    assert!(calls(&metadata).is_empty());
}

//! #272: canonical length lookups. A lookup answers from one authoritative
//! locate and fetches no body; a Save answers its own objects from memory
//! and never seals or reserves for a lookup; a budgeted read refuses before
//! it acquires a pack.
use crate::metadata;
use layerfs_content::{FinalizedObject, ObjectId, ObjectRole};
use layerfs_storage::{policy, Storage, StorageError};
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

/// What a Save of `pending` beside a stored set does between its accepts
/// and its finish, before `finish` writes.
#[derive(Clone, Copy)]
enum Between {
    Nothing,
    Lookup,
}

/// The metadata calls `finish` makes after `between`, and the packs the
/// Store then holds.
fn finish_after(between: Between) -> (Vec<(&'static str, usize)>, usize) {
    let stored_objects = objects(6, 2_000);
    let metadata = stored(&stored_objects);
    let storage = Storage::new(metadata.clone()).unwrap();
    let save = storage.begin_save().unwrap();
    // More than one batch: the first batch's objects move into the packer,
    // the rest stay pending.
    let pending = objects(600.max(policy::BATCH_OBJECT_LIMIT + 1), 2_500);
    for object in &pending {
        save.accept(object.clone()).unwrap();
    }
    let limit = storage.capacities().read_objects - stored_objects.len();
    let sampled: Vec<&FinalizedObject> = if pending.len() <= limit {
        pending.iter().collect()
    } else {
        let head = limit / 2;
        let tail = limit - head;
        pending
            .iter()
            .take(head)
            .chain(pending[pending.len() - tail..].iter())
            .collect()
    };
    let ids: Vec<ObjectId> = sampled
        .iter()
        .copied()
        .chain(&stored_objects)
        .map(FinalizedObject::id)
        .collect();
    let expected: Vec<usize> = sampled
        .iter()
        .copied()
        .chain(&stored_objects)
        .map(FinalizedObject::canonical_len)
        .collect();
    calls(&metadata);
    match between {
        Between::Nothing => {}
        Between::Lookup => {
            assert_eq!(save.canonical_lengths(&ids).unwrap().unwrap(), expected);
            // Only the stored objects are located: the packer's objects and
            // the pending ones are answered from memory.
            assert_eq!(calls(&metadata), [("locate", stored_objects.len())]);
        }
    }
    save.finish().unwrap();
    let packs = metadata.state.lock().unwrap().packs.len();
    (calls(&metadata), packs)
}

#[test]
fn a_save_answers_its_own_objects_without_sealing_or_reserving() {
    // A lookup leaves the Save exactly as it was: its finish makes the same
    // calls and writes the same packs.
    assert_eq!(
        finish_after(Between::Lookup),
        finish_after(Between::Nothing)
    );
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

#[test]
fn a_lookup_after_a_hinted_demand_answers_authoritative_lengths() {
    // Spec risk 2: a read over a chain port binds each base its walk decodes
    // to the chain's member, a hinted locator (#758). A later lookup begins
    // its own demand, so it drops them and locates the bases itself.
    let shape = crate::chains::Shape {
        files: 2,
        versions: 6,
        size: 24_000,
        rewrite: false,
        reopen: None,
    };
    let (memory, roots, _) = crate::chains::history(shape, |memory| memory);
    let port = Arc::new(crate::chains::ChainProvider::new(memory.clone()));
    let storage = Storage::new(port.clone()).unwrap();
    let reader = storage.reader().unwrap();
    reader.read_objects(&roots).unwrap();
    assert!(storage.diagnostics().chain_hinted_bases > 0, "bases hinted");
    let (bases, expected): (Vec<ObjectId>, Vec<usize>) = {
        let state = memory.state.lock().unwrap();
        roots
            .iter()
            .map(|root| state.objects[root].base.expect("a chained root"))
            .map(|base| (base, state.objects[&base].canonical_length))
            .unzip()
    };
    calls(&memory);
    assert_eq!(reader.canonical_lengths(&bases).unwrap().unwrap(), expected);
    assert_eq!(calls(&memory), [("locate", bases.len())]);
}

#[test]
fn a_budgeted_save_read_refuses_before_it_acquires_a_pack() {
    let objects = objects(8, 3_000);
    let metadata = stored(&objects);
    let storage = Storage::new(metadata.clone()).unwrap();
    let save = storage.begin_save().unwrap();
    let ids: Vec<ObjectId> = objects.iter().map(FinalizedObject::id).collect();
    let total: usize = objects.iter().map(FinalizedObject::canonical_len).sum();
    metadata.acquired_pack_ids.lock().unwrap().clear();
    assert!(save
        .read_captured_canonical_batch(&ids, None, total - 1)
        .is_err());
    assert!(matches!(
        save.take_failure(),
        Some(StorageError::CapacityExceeded {
            what: "storage.read_canonical_bytes",
            limit,
            actual,
        }) if limit == (total - 1) as u64 && actual == total as u64
    ));
    assert!(metadata.acquired_pack_ids.lock().unwrap().is_empty());
}

//! #272 P1b: a Save's stored reads are paged as the Reader's are. On a
//! provider that batches group reads, one demand whose objects lie in
//! several packs costs one `read_groups` call per page of at most
//! `DEPENDENCY_PACK_CACHE_BYTES`, not one acquisition per pack.
use crate::chains::ChainProvider;
use crate::metadata::MemoryMetadata;
use crate::support;
use layerfs_content::{FinalizedObject, ObjectId, ObjectRole};
use layerfs_storage::{policy::PACK_LIMIT, Storage, StorageError};
use std::sync::Arc;

const OBJECT_BYTES: usize = 30_000;

fn payloads(count: usize) -> Vec<FinalizedObject> {
    support::noise(OBJECT_BYTES * count)
        .chunks_exact(OBJECT_BYTES)
        .map(|bytes| {
            FinalizedObject::new(
                ObjectRole::WholeFile,
                support::assembled_small_object(bytes),
            )
            .unwrap()
        })
        .collect()
}

/// A batching provider over a Store holding `objects`.
fn stored(objects: &[FinalizedObject]) -> Arc<ChainProvider> {
    let memory = Arc::new(MemoryMetadata::default());
    let save_storage = Storage::new(memory.clone()).unwrap();
    let save = save_storage.begin_save().unwrap();
    for object in objects {
        save.accept(object.clone()).unwrap();
    }
    save.finish().unwrap();
    let mut port = ChainProvider::new(memory);
    port.batched = true;
    Arc::new(port)
}

fn packs_of(provider: &ChainProvider, ids: &[ObjectId]) -> usize {
    let state = provider.inner.state.lock().unwrap();
    let mut packs: Vec<i64> = ids.iter().map(|id| state.objects[id].pack_id).collect();
    packs.sort_unstable();
    packs.dedup();
    packs.len()
}

#[test]
fn a_save_demand_over_several_packs_is_one_group_read() {
    // 24 incompressible objects: about 720 KB, in several packs.
    let objects = payloads(24);
    let provider = stored(&objects);
    let ids: Vec<ObjectId> = objects.iter().map(FinalizedObject::id).collect();
    assert!(packs_of(&provider, &ids) > 1, "fixture spans packs");
    assert!(OBJECT_BYTES * objects.len() > PACK_LIMIT);

    let storage = Storage::new(provider.clone()).unwrap();
    let save = storage.begin_save().unwrap();
    provider.requests.lock().unwrap().clear();
    provider.inner.acquired_pack_ids.lock().unwrap().clear();
    let values = save.read_objects(&ids).unwrap();
    for (object, value) in objects.iter().zip(&values) {
        assert_eq!(object.canonical(), value.as_slice());
    }
    assert_eq!(provider.requests.lock().unwrap().len(), 1, "one group read");
    assert!(
        provider.inner.acquired_pack_ids.lock().unwrap().is_empty(),
        "no pack acquired alone"
    );
}

#[test]
fn a_save_demand_past_the_cache_bound_is_paged() {
    // About 2.9 MB: more than one page, each page one group read.
    let objects = payloads(96);
    let provider = stored(&objects);
    let ids: Vec<ObjectId> = objects.iter().map(FinalizedObject::id).collect();
    let storage = Storage::new(provider.clone()).unwrap();
    let save = storage.begin_save().unwrap();
    provider.requests.lock().unwrap().clear();
    provider.inner.acquired_pack_ids.lock().unwrap().clear();
    let values = save.read_objects(&ids).unwrap();
    for (object, value) in objects.iter().zip(&values) {
        assert_eq!(object.canonical(), value.as_slice());
    }
    let requests = provider.requests.lock().unwrap();
    assert_eq!(requests.len(), 2, "two pages");
    // A pack the page boundary splits is asked once per page, for its
    // other groups; every other pack once.
    let packs: usize = requests.iter().map(Vec::len).sum();
    assert!(packs <= packs_of(&provider, &ids) + 1, "{packs} pack reads");
    assert!(provider.inner.acquired_pack_ids.lock().unwrap().is_empty());
}

#[test]
fn a_paged_save_read_answers_in_demand_order() {
    // Two pages of stored objects read in reverse, with a repeat and an
    // object of this Save between them: each answer is at its own place.
    let objects = payloads(96);
    let provider = stored(&objects);
    let storage = Storage::new(provider.clone()).unwrap();
    let save = storage.begin_save().unwrap();
    let pending = FinalizedObject::new(
        ObjectRole::WholeFile,
        support::assembled_small_object(b"an object of this Save"),
    )
    .unwrap();
    save.accept(pending.clone()).unwrap();
    let mut demand: Vec<&FinalizedObject> = objects.iter().rev().collect();
    demand.insert(40, &pending);
    demand.insert(7, &objects[3]);
    let ids: Vec<ObjectId> = demand.iter().map(|object| object.id()).collect();
    provider.requests.lock().unwrap().clear();
    let values = save.read_objects(&ids).unwrap();
    assert_eq!(values.len(), demand.len());
    for (at, (object, value)) in demand.iter().zip(&values).enumerate() {
        assert_eq!(object.canonical(), value.as_slice(), "place {at}");
    }
    assert_eq!(provider.requests.lock().unwrap().len(), 2, "two pages");
}

#[test]
fn a_budgeted_paged_save_read_refuses_before_any_group_read() {
    let objects = payloads(24);
    let provider = stored(&objects);
    let storage = Storage::new(provider.clone()).unwrap();
    let save = storage.begin_save().unwrap();
    let ids: Vec<ObjectId> = objects.iter().map(FinalizedObject::id).collect();
    let total: usize = objects.iter().map(FinalizedObject::canonical_len).sum();
    provider.requests.lock().unwrap().clear();
    provider.inner.acquired_pack_ids.lock().unwrap().clear();
    assert!(save
        .read_captured_canonical_batch(&ids, None, total - 1)
        .is_err());
    assert!(matches!(
        save.take_failure(),
        Some(StorageError::CapacityExceeded {
            what: "storage.read_canonical_bytes",
            ..
        })
    ));
    assert!(provider.requests.lock().unwrap().is_empty());
    assert!(provider.inner.acquired_pack_ids.lock().unwrap().is_empty());
}

//! #272 P1b: a Save's stored reads are paged as the Reader's are. On a
//! provider that batches group reads, one demand whose objects lie in
//! several packs costs one `read_groups` call per page of at most
//! `DEPENDENCY_PACK_CACHE_BYTES`, not one acquisition per pack.
use crate::chains::ChainProvider;
use crate::metadata::MemoryMetadata;
use crate::support;
use layerfs_content::{AdvisoryPredecessors, FinalizedObject, ObjectId, ObjectRole};
use layerfs_storage::{
    encoding::delta::losing::LOSING_FILE_TRIALS,
    policy::{DEPENDENCY_PACK_CACHE_BYTES, PACK_LIMIT},
    port::{ObjectKey, PersistenceError},
    Storage, StorageError,
};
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

/// The packs of `memory`, in order: what a Save stored.
fn stored_packs(memory: &MemoryMetadata) -> Vec<(i64, Arc<Vec<u8>>)> {
    let state = memory.state.lock().unwrap();
    let packs = state.packs.iter();
    packs.map(|(id, pack)| (*id, pack.body.clone())).collect()
}

const CHUNK: usize = 16 * 1024;

/// 220 stored chunks, two pages of them, and an edit of each that names it.
fn two_pages() -> (Vec<FinalizedObject>, Vec<FinalizedObject>) {
    let chunk = |bytes: &[u8]| {
        let canonical = layerfs_content::file::mapping::encode_chunk_object(bytes).unwrap();
        FinalizedObject::new(ObjectRole::Chunk, canonical).unwrap()
    };
    let bytes = support::noise(CHUNK * 220);
    let bases: Vec<FinalizedObject> = bytes.chunks_exact(CHUNK).map(chunk).collect();
    let edited = bytes
        .chunks_exact(CHUNK)
        .zip(&bases)
        .map(|(bytes, base)| {
            let mut bytes = bytes.to_vec();
            bytes[CHUNK / 2] ^= 1;
            chunk(&bytes).with_predecessors(AdvisoryPredecessors::explicit(base.id()).unwrap())
        })
        .collect();
    (bases, edited)
}

/// A slice's base groups past one page: the next page comes with the first
/// (#433), and the packs stored are those of a provider that pages nothing.
#[test]
fn two_pages_of_bases_are_one_group_read() {
    let (bases, edited) = two_pages();
    let mut packs = Vec::new();
    for batched in [true, false] {
        let mut provider = ChainProvider::new(stored(&bases).inner.clone());
        provider.batched = batched;
        let provider = Arc::new(provider);
        let storage = Storage::new(provider.clone()).unwrap();
        let save = storage.begin_save().unwrap();
        for object in &edited {
            save.accept(object.clone()).unwrap();
        }
        let outcome = save.finish().unwrap();
        assert_eq!(outcome.delta.prefix_selected, 220, "{:?}", outcome.delta);
        if batched {
            let requests = provider.requests.lock().unwrap();
            assert_eq!(requests.len(), 1, "both pages in one read");
            let bytes = requests[0].iter().flat_map(|read| &read.ranges);
            let bytes: usize = bytes.map(|range| range.length).sum();
            assert!(bytes > DEPENDENCY_PACK_CACHE_BYTES, "{bytes} bytes");
            assert!(provider.inner.acquired_pack_ids.lock().unwrap().is_empty());
        }
        packs.push(stored_packs(&provider.inner));
    }
    assert!(packs[0] == packs[1], "the stored packs differ");
}

/// Seven pages of bases, in order and scattered over the packs: about half
/// the calls of a page each, and the packs of a provider that pages nothing.
#[test]
fn many_pages_of_bases_are_read_in_pairs() {
    let chunk = |bytes: &[u8]| {
        let canonical = layerfs_content::file::mapping::encode_chunk_object(bytes).unwrap();
        FinalizedObject::new(ObjectRole::Chunk, canonical).unwrap()
    };
    let bytes = support::noise(CHUNK * 700);
    let bases: Vec<FinalizedObject> = bytes.chunks_exact(CHUNK).map(chunk).collect();
    for step in [1_usize, 37, 101] {
        let edited: Vec<FinalizedObject> = (0..700)
            .map(|at| {
                let at = at * step % 700;
                let mut bytes = bytes[CHUNK * at..][..CHUNK].to_vec();
                bytes[CHUNK / 2] ^= 1;
                let named = AdvisoryPredecessors::explicit(bases[at].id()).unwrap();
                chunk(&bytes).with_predecessors(named)
            })
            .collect();
        let mut packs = Vec::new();
        for batched in [true, false] {
            let mut provider = ChainProvider::new(stored(&bases).inner.clone());
            provider.batched = batched;
            let provider = Arc::new(provider);
            let storage = Storage::new(provider.clone()).unwrap();
            let save = storage.begin_save().unwrap();
            for object in &edited {
                save.accept(object.clone()).unwrap();
            }
            save.finish().unwrap();
            if batched {
                let calls = provider.requests.lock().unwrap().len();
                println!("PAIRS step {step}: {calls} calls");
                assert!((1..=10).contains(&calls), "step {step}: {calls} calls");
                let alone = provider.inner.acquired_pack_ids.lock().unwrap().len();
                assert_eq!(alone, 0, "step {step}: packs read alone");
            }
            packs.push(stored_packs(&provider.inner));
        }
        assert!(packs[0] == packs[1], "step {step}: the stored packs differ");
    }
}

/// The error of a Save of `edited` over `provider`, and its group reads.
fn failed_save(provider: Arc<ChainProvider>, edited: &[FinalizedObject]) -> (String, usize) {
    let storage = Storage::new(provider.clone()).unwrap();
    let save = storage.begin_save().unwrap();
    let error = edited
        .iter()
        .try_for_each(|object| save.accept(object.clone()))
        .and_then(|()| save.finish().map(drop))
        .unwrap_err();
    let reads = provider.requests.lock().unwrap().len();
    (format!("{error:?}"), reads)
}

/// A base whose pack is located and whose body is gone fails the Save, and a
/// trial prepared ahead asks for it no more often than selection does: the
/// counts are those of a Save with no workers (one CPU available).
#[test]
fn a_base_whose_pack_is_gone_is_not_asked_for_again() {
    let (bases, edited) = two_pages();
    for (batched, at, asked) in [(true, 0, 1), (true, 200, 1), (false, 0, 1), (false, 200, 1)] {
        let mut provider = ChainProvider::new(stored(&bases).inner.clone());
        provider.batched = batched;
        let pack_id = provider.inner.state.lock().unwrap().objects[&bases[at].id()].pack_id;
        *provider.gone.lock().unwrap() = Some(pack_id);
        let provider = Arc::new(provider);
        let (failed, _) = failed_save(provider.clone(), &edited);
        assert!(failed.contains("Missing"), "{failed}");
        let sent = provider.sent.lock().unwrap();
        let times = sent.iter().filter(|id| **id == pack_id).count();
        println!("GONE batched {batched} base {at}: asked {times}");
        assert_eq!(times, asked, "batched {batched}, base {at}");
    }
}

/// A base in the page read ahead that no longer hashes to its id fails the
/// Save as it does when its page is read in its own turn.
#[test]
fn damage_in_the_page_ahead_fails_the_save_as_its_own_read_does() {
    let (bases, edited) = two_pages();
    {
        let mut errors = Vec::new();
        for batched in [true, false] {
            let mut provider = ChainProvider::new(stored(&bases).inner.clone());
            provider.batched = batched;
            {
                let mut state = provider.inner.state.lock().unwrap();
                let pack_id = state.objects[&bases[200].id()].pack_id;
                {
                    // One payload byte of a record stored verbatim, the pack
                    // sealed again: only the object's own hash can tell.
                    let pack = state.packs.get_mut(&pack_id).unwrap();
                    let mut body = pack.body.as_ref().clone();
                    let raw = support::noise(CHUNK * 220);
                    let raw = &raw[CHUNK * 200..][4_096..4_160];
                    let at = body.windows(64).position(|window| window == raw);
                    body[at.expect("a verbatim record")] ^= 1;
                    pack.info.key = ObjectKey::for_bytes(&body);
                    pack.body = Arc::new(body);
                }
            }
            errors.push(failed_save(Arc::new(provider), &edited).0);
        }
        assert!(errors[0].contains("dependency identity"), "{}", errors[0]);
        assert_eq!(errors[0], errors[1]);
    }
}

/// A base is read some chunks ahead of the one it is for. When the connection
/// is lost on that read, a landing in between that loses another object drops
/// what was prepared, and not the failure: the read is not made again.
#[test]
fn a_connection_lost_on_a_base_read_ahead_outlasts_a_losing_landing() {
    let chunk = |bytes: &[u8]| {
        let canonical = layerfs_content::file::mapping::encode_chunk_object(bytes).unwrap();
        FinalizedObject::new(ObjectRole::Chunk, canonical).unwrap()
    };
    let bytes = support::noise(CHUNK * 60);
    let at = |n: usize| bytes[CHUNK * n..][..CHUNK].to_vec();
    let edit = |n: usize, base: &FinalizedObject| {
        let mut bytes = at(n);
        bytes[CHUNK / 2] ^= 1;
        chunk(&bytes).with_predecessors(AdvisoryPredecessors::explicit(base.id()).unwrap())
    };
    let base = chunk(&at(0));
    let provider = Arc::new(ChainProvider::new(
        stored(std::slice::from_ref(&base)).inner.clone(),
    ));
    // The edit of `own`, whose group is full by then and not sent yet, has
    // all before it stored, and another writer stores the first of them just
    // before.
    let (lost, own) = (chunk(&at(1)), chunk(&at(2)));
    let mut objects = vec![lost.clone(), own.clone()];
    objects.extend((3..12).map(|n| chunk(&at(n))));
    objects.extend([edit(2, &own), edit(0, &base)]);
    // Enough of them for the encode workers, which run trials ahead.
    objects.extend((12..60).map(|n| chunk(&at(n))));
    // The base's pack alone: the landing reads the other writer's.
    let pack_id = provider.inner.state.lock().unwrap().objects[&base.id()].pack_id;
    let (inner, reads) = (provider.inner.clone(), provider.clone());
    *provider.before_publish.lock().unwrap() = Some(Box::new(move || {
        if std::thread::available_parallelism().map_or(1, usize::from) > 3 {
            let sent = reads.sent.lock().unwrap();
            assert!(sent.contains(&pack_id), "fixture: no trial was prepared");
        }
        let other = Storage::new(inner).unwrap();
        let save = other.begin_save().unwrap();
        save.accept(lost).unwrap();
        save.finish().unwrap();
    }));
    let failure = PersistenceError::BackendUnavailable;
    *provider.fail_pack.lock().unwrap() = Some((pack_id, failure));
    let (failed, _) = failed_save(provider.clone(), &objects);
    assert!(failed.contains("BackendUnavailable"), "{failed}");
    assert!(
        provider.before_publish.lock().unwrap().is_none(),
        "fixture: nothing landed before the edit"
    );
    let sent = provider.sent.lock().unwrap();
    let times = sent.iter().filter(|id| **id == pack_id).count();
    assert_eq!(times, 1, "reads of the base");
}

/// Objects scattered over the packs have two pages want groups of one pack:
/// taken whole for the first, it is not asked for again in the same call.
#[test]
fn a_pack_two_pages_share_is_asked_whole_once() {
    let (bases, edited) = two_pages();
    let mut provider = ChainProvider::new(stored(&bases).inner.clone());
    (provider.batched, provider.directories) = (true, false);
    let provider = Arc::new(provider);
    let storage = Storage::new(provider.clone()).unwrap();
    let save = storage.begin_save().unwrap();
    for at in 0..edited.len() {
        save.accept(edited[at * 37 % edited.len()].clone()).unwrap();
    }
    let outcome = save.finish().unwrap();
    assert_eq!(outcome.delta.prefix_selected, 220, "{:?}", outcome.delta);
    let requests = provider.requests.lock().unwrap();
    let whole = |read: &&layerfs_storage::port::GroupRead| read.ranges.is_empty();
    assert!(
        requests.iter().flatten().any(|read| whole(&read)),
        "fixture"
    );
    for request in requests.iter() {
        let mut packs: Vec<i64> = request.iter().map(|read| read.pack.pack_id).collect();
        println!("WHOLE {packs:?}");
        packs.sort_unstable();
        let asked = packs.len();
        packs.dedup();
        assert_eq!(packs.len(), asked, "a pack asked twice in one call");
    }
}

/// A connection lost on the read of a page of bases, or of one base where the
/// Store pages nothing, fails the Save: the read is not sent again, whole or
/// in part, though another thread was to use it.
#[test]
fn a_connection_lost_on_a_read_of_bases_is_one_attempt() {
    let (bases, edited) = two_pages();
    for error in [
        PersistenceError::BackendUnavailable,
        PersistenceError::Uncertain,
    ] {
        for batched in [true, false] {
            let mut provider = ChainProvider::new(stored(&bases).inner.clone());
            provider.batched = batched;
            let provider = Arc::new(provider);
            *provider.fail_read.lock().unwrap() = Some(error.clone());
            let (failed, reads) = failed_save(provider.clone(), &edited);
            assert!(failed.contains(&format!("{error:?}")), "{failed}");
            match batched {
                true => assert_eq!(reads, 1, "{error:?}"),
                false => assert_eq!(provider.sent.lock().unwrap().len(), 1, "{error:?}"),
            }
        }
    }
}

/// The base of a file's first chunk is read while the last chunk of the file
/// before it still waits. That chunk makes its file one that keeps losing, or
/// ends that, so the bases wanted from there on are looked at anew. When the
/// connection was lost on the read, that is the Save's failure all the same:
/// the read is not made again.
#[test]
fn a_connection_lost_on_a_base_read_ahead_outlasts_a_file_that_begins_to_lose_or_to_win() {
    let chunk = |bytes: &[u8]| {
        let canonical = layerfs_content::file::mapping::encode_chunk_object(bytes).unwrap();
        FinalizedObject::new(ObjectRole::Chunk, canonical).unwrap()
    };
    let bytes = support::noise(CHUNK * 140);
    let at = |n: usize| bytes[CHUNK * n..][..CHUNK].to_vec();
    let edit = |n: usize| {
        let mut bytes = at(n);
        bytes[CHUNK / 2] ^= 1;
        chunk(&bytes)
    };
    let on = |object: FinalizedObject, base: &FinalizedObject| {
        object.with_predecessors(AdvisoryPredecessors::explicit(base.id()).unwrap())
    };
    let losses = LOSING_FILE_TRIALS as usize;
    let bases: Vec<FinalizedObject> = (0..40).map(|n| chunk(&at(n))).collect();
    let base = chunk(&at(139));
    let with_bases = || {
        let store = stored(&bases);
        let save = Storage::new(store.inner.clone()).unwrap();
        let save = save.begin_save().unwrap();
        save.accept(base.clone()).unwrap();
        save.finish().unwrap();
        store
    };
    let mut outcomes = Vec::new();
    for wins in [false, true] {
        // Chunks unlike their bases, up to the last loss a file is allowed.
        let mut objects: Vec<_> = (0..losses)
            .map(|n| on(chunk(&at(40 + n)), &bases[n]))
            .collect();
        if wins {
            // One offer is left out then, and the next one tried again.
            objects.push(on(chunk(&at(40 + losses)), &bases[losses]));
            objects.push(on(edit(losses + 1), &bases[losses + 1]));
        }
        let state = layerfs_content::object::codec::encode_bytes_object(&at(138)).unwrap();
        objects.push(FinalizedObject::new(ObjectRole::FileState, state).unwrap());
        objects.push(on(edit(139), &base));
        objects.extend((100..120).map(|n| chunk(&at(n))));
        // With no failure, one trial is dropped where the page ends early. No
        // other chunk after the file has a base: it is that of the next file's
        // first, so its base was read before the last one here was admitted.
        let storage = Storage::new(with_bases().inner.clone()).unwrap();
        let save = storage.begin_save().unwrap();
        for object in &objects {
            save.accept(object.clone()).unwrap();
        }
        save.finish().unwrap();
        if std::thread::available_parallelism().map_or(1, usize::from) > 3 {
            let index = storage.save_work().recent[0].selection.index;
            assert_eq!(index.trials_unused, 1, "fixture: the base read ahead");
        }
        let store = with_bases();
        let provider = Arc::new(ChainProvider::new(store.inner.clone()));
        assert!(!provider.batched, "fixture");
        let pack_id = {
            let state = store.inner.state.lock().unwrap();
            let pack_id = state.objects[&base.id()].pack_id;
            let alone = state.objects.values().filter(|row| row.pack_id == pack_id);
            assert_eq!(alone.count(), 1, "fixture: the base is alone in its pack");
            pack_id
        };
        *provider.fail_pack.lock().unwrap() = Some((pack_id, PersistenceError::BackendUnavailable));
        let storage = Storage::new(provider.clone()).unwrap();
        let save = storage.begin_save().unwrap();
        let ended = objects
            .iter()
            .try_for_each(|object| save.accept(object.clone()))
            .and_then(|()| save.finish());
        let sent = provider.sent.lock().unwrap();
        let times = sent.iter().filter(|id| **id == pack_id).count();
        println!("LOST wins {wins}: reads of the base {times}, {ended:?}");
        let failed = ended.is_err_and(|error| format!("{error:?}").contains("BackendUnavailable"));
        outcomes.push((failed, times));
    }
    assert_eq!(outcomes, [(true, 1); 2], "the Save's failure, and reads");
}

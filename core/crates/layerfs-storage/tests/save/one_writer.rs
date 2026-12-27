//! What one writer's captured Save stores and asks, pinned: the checks of a
//! delta's base (#1439) are for what another writer may do. Waiting for a base
//! in flight changes when a wave is settled, never what is stored where. These
//! Saves ask the Store nothing more for it; a large one may ask a few
//! statements.
use crate::metadata::MemoryMetadata;
use crate::overlapped_waves::{payloads, Peered, Step};
use crate::support;
use crate::unsettled_bases::other_stores;
use layerfs_content::{
    file::mapping::encode_chunk_object, object::encode_bytes_object, AdvisoryPredecessors,
    FinalizedConsumer, FinalizedObject, ObjectId, ObjectRole,
};
use layerfs_storage::{
    policy::{StoragePolicy, SAVE_PUBLISHED_LOCATORS},
    Storage,
};
use std::sync::{atomic::Ordering, Arc};

/// Version `at` of one 8 KiB file: eight bytes from the version before.
fn version(at: usize) -> FinalizedObject {
    let mut bytes = support::noise(8 * 1024);
    for edit in 0..at {
        bytes[edit * 97 % 8000..][..8].copy_from_slice(&(edit as u64 + 1).to_le_bytes());
    }
    let canonical = support::assembled_small_object(&bytes);
    FinalizedObject::new(ObjectRole::WholeFile, canonical).unwrap()
}

fn on(object: FinalizedObject, base: &FinalizedObject) -> FinalizedObject {
    object.with_predecessors(AdvisoryPredecessors::explicit(base.id()).unwrap())
}

fn hex(id: &ObjectId) -> String {
    let digits = |byte: &u8| [byte >> 4, byte & 15];
    let digit = |half| char::from_digit(u32::from(half), 16).unwrap();
    id.as_bytes().iter().flat_map(digits).map(digit).collect()
}

/// Saves `objects`; prints and answers the outcome, the waves sent, the Store
/// calls by kind, and a digest of every record's base and place.
fn stores_and_asks(label: &str, objects: &[FinalizedObject]) -> String {
    let store = Arc::new(MemoryMetadata::default());
    store.state.lock().unwrap().policy = StoragePolicy::default();
    {
        let other = Storage::new(store.clone()).unwrap();
        for object in [
            version(0),
            on(version(1), &version(0)),
            on(version(2), &version(1)),
        ] {
            let save = other.begin_save().unwrap();
            save.accept(object).unwrap();
            save.finish().unwrap();
        }
    }
    let (handle, script) = Peered::new(store.clone());
    let storage = Storage::new(handle).unwrap();
    let save = storage.begin_save().unwrap();
    let mut sink = save.captured_sink();
    for object in objects {
        assert!(sink.accept(object.clone()).is_ok());
    }
    let outcome = save.finish().unwrap();
    let asked = storage.diagnostics();
    let mut placed = String::new();
    let state = store.state.lock().unwrap();
    for object in objects {
        let row = &state.objects[&object.id()];
        placed += &format!("{:?} {row:?}\n", object.id());
    }
    let seen = format!(
        "inserted {} prefix {} packs {} sent {} locates {} pack reads {} placed {}",
        outcome.inserted,
        outcome.prefix_records,
        outcome.packs,
        script.sent.load(Ordering::SeqCst),
        asked.locate,
        asked.payload_reads,
        hex(&ObjectId::for_bytes(placed.as_bytes())),
    );
    println!("ONE_WRITER {label}: {seen}");
    seen
}

/// A wave in flight that is answered with a malformed lost list is refused,
/// and what the handle held of it is released at once: a reader is not served
/// the wave's objects while the failed Save is still open. A Save that is
/// dropped releases everything, so the read comes before the drop.
#[test]
fn a_malformed_lost_list_releases_the_held_publication() {
    let store = Arc::new(MemoryMetadata::default());
    store.state.lock().unwrap().policy = StoragePolicy::default();
    store.state.lock().unwrap().malformed_lost = true;
    let (handle, script) = Peered::new(store.clone());
    let storage = Storage::new(handle).unwrap();
    let objects = payloads(600, 0);
    let save = storage.begin_save().unwrap();
    let refused = {
        let mut sink = save.captured_sink();
        objects
            .iter()
            .any(|object| sink.accept(object.clone()).is_err())
    };
    assert!(refused, "no wave was refused");
    assert!(script.sent.load(Ordering::SeqCst) > 0, "no wave was sent");
    let error = save.take_failure().unwrap().to_string();
    assert!(error.contains("registration lost identities"), "{error}");
    let read = storage.reader().unwrap().read_objects(&[objects[0].id()]);
    assert!(read.is_err(), "the held publication still serves an object");
    drop(save);
}

/// Edits of files stored before this Save, among unlike files.
#[test]
fn edits_of_stored_files() {
    let mut objects = Vec::new();
    for (round, unlike) in payloads(200, 0).chunks(20).enumerate() {
        objects.push(on(version(round + 40), &version(2)));
        objects.extend_from_slice(unlike);
    }
    assert_eq!(
        stores_and_asks("stored", &objects),
        "inserted 210 prefix 10 packs 200 sent 6 locates 9 pack reads 3 placed \
         6253a0b3b67ca26760394a368cb7ceb77c67b85a0bf6c0d277c8f561e464c264"
    );
}

/// Similar files of the same Save that the index alone proposes.
#[test]
fn similar_files_of_the_same_save() {
    let mut objects = Vec::new();
    for (round, unlike) in payloads(200, 0).chunks(20).enumerate() {
        objects.push(version(round + 3));
        objects.extend_from_slice(unlike);
    }
    assert_eq!(
        stores_and_asks("similar", &objects),
        "inserted 210 prefix 10 packs 200 sent 6 locates 8 pack reads 1 placed \
         5c4c0c0beeffc792c9ea40ef5089d5af9ac2288e169844add5721280ea1a63eb"
    );
}

/// Files declared on one of the same Save, of the same wave or an earlier one.
#[test]
fn files_declared_on_one_of_the_same_save() {
    let mut objects = vec![version(3)];
    for (round, unlike) in payloads(200, 0).chunks(20).enumerate() {
        objects.extend_from_slice(unlike);
        objects.push(on(version(round + 4), &version(round + 3)));
    }
    assert_eq!(
        stores_and_asks("declared", &objects),
        "inserted 211 prefix 11 packs 200 sent 10 locates 8 pack reads 1 placed \
         7a94c9af9979954893aeb05f49061258c33163ea5e0086701d2c8ff179555c95"
    );
}

/// What the second Save of a handle does and asks, whose first lost an object
/// to another writer, or did not; or what the first Save of a new handle does.
fn asked_after(first: Option<bool>) -> (u64, String) {
    let store = Arc::new(MemoryMetadata::default());
    store.state.lock().unwrap().policy = StoragePolicy::default();
    let stored = [
        version(0),
        on(version(1), &version(0)),
        on(version(2), &version(1)),
    ];
    other_stores(&store, &stored);
    let (handle, script) = Peered::new(store.clone());
    let storage = Storage::new(handle).unwrap();
    let save = |objects: &[FinalizedObject]| {
        let save = storage.begin_save().unwrap();
        let mut sink = save.captured_sink();
        for object in objects {
            assert!(sink.accept(object.clone()).is_ok());
        }
        save.finish().unwrap()
    };
    if let Some(loses) = first {
        let raced = version(20);
        if loses {
            let (other, raced) = (store.clone(), raced.clone());
            let wins = Box::new(move || other_stores(&other, &[raced]));
            script.steps.lock().unwrap().push_back(Step::Other(wins));
        }
        let mut objects = vec![raced];
        objects.extend(payloads(200, 400));
        objects.push(on(version(60), &version(2)));
        assert_eq!(save(&objects).reused, u64::from(loses));
        let read_back = storage.diagnostics().read_back;
        assert_eq!(read_back > 0, loses, "{read_back} records read back");
        // Not counted here: the packs a Save leaves to the next one
        // (`kept_reads.rs`), which a new handle has not.
        storage.forget_reads();
    }
    let before = storage.diagnostics();
    let mut objects = Vec::new();
    for (round, unlike) in payloads(200, 0).chunks(20).enumerate() {
        objects.push(on(version(round + 40), &version(2)));
        objects.extend_from_slice(unlike);
    }
    let outcome = save(&objects);
    let after = storage.diagnostics();
    let seen = format!(
        "inserted {} prefix {} packs read {} payload reads {} read back {}",
        outcome.inserted,
        outcome.prefix_records,
        after.read_packs - before.read_packs,
        after.payload_reads - before.payload_reads,
        after.read_back - before.read_back,
    );
    let locates = after.locate - before.locate;
    println!("NEXT_SAVE first Save lost {first:?}: {seen} locates {locates}");
    (locates, seen)
}

/// A Workspace keeps its handle from one Commit to the next: a race one Save
/// lost costs only that Save. The next one looks up once where the lost file
/// is, which the similarity index proposes to it; a new handle asks more.
#[test]
fn a_lost_race_costs_the_next_save_of_the_handle_nothing() {
    let [lost, won, new] = [Some(true), Some(false), None].map(asked_after);
    assert!(lost.1.ends_with("read back 0"), "{lost:?}");
    assert_eq!(lost.1, won.1, "a handle that lost nothing");
    assert_eq!(lost.1, new.1, "a new handle");
    assert_eq!(lost.0, won.0 + 1, "the lost file, once");
    assert!(lost.0 < new.0, "{lost:?}, a new handle {new:?}");
}

/// The locate statements, the ids they ask for, and the waves of one Save:
/// more objects than its window of own locators keeps
/// ([`SAVE_PUBLISHED_LOCATORS`]), then a file, then `last` and pages that name
/// old objects of the Save.
fn asked_by_a_large_save(last: FinalizedObject) -> (usize, usize, usize) {
    let store = Arc::new(MemoryMetadata::default());
    store.state.lock().unwrap().policy = StoragePolicy::default();
    let (handle, script) = Peered::new(store.clone());
    let storage = Storage::new(handle).unwrap();
    let small = |nth: u32| {
        let canonical = encode_chunk_object(&nth.to_be_bytes()).unwrap();
        FinalizedObject::new(ObjectRole::Chunk, canonical).unwrap()
    };
    let old: Vec<_> = (0..SAVE_PUBLISHED_LOCATORS as u32).map(small).collect();
    let mut objects = old.clone();
    objects.push(version(3));
    objects.extend((1_000_000..1_002_000).map(small));
    objects.push(last);
    for (nth, named) in old.chunks(64).enumerate() {
        let canonical = encode_bytes_object(&nth.to_be_bytes()).unwrap();
        let page = FinalizedObject::new(ObjectRole::FileState, canonical).unwrap();
        objects.push(page.with_references(vec![named[0].id()]));
    }
    let save = storage.begin_save().unwrap();
    let mut sink = save.captured_sink();
    for object in &objects {
        assert!(sink.accept(object.clone()).is_ok());
    }
    let outcome = save.finish().unwrap();
    assert_eq!(outcome.inserted, objects.len() as u64);
    assert_eq!(storage.diagnostics().read_back, 0);
    let calls = store.calls.lock().unwrap();
    let locates = calls.iter().filter(|(name, _)| *name == "locate");
    let (statements, ids) = locates.fold((0, 0), |(n, all), (_, ids)| (n + 1, all + ids));
    let waves = script.sent.load(Ordering::SeqCst);
    println!("LARGE_SAVE statements {statements} ids {ids} waves {waves}");
    (statements, ids, waves)
}

/// What the wait for a base costs one writer. Rows of a wave in flight are
/// answered from memory; the wait lands the waves up to the base's, and rows
/// past the window are asked for again where a later object names them. A
/// base located while its wave was in flight is kept in the window, so it
/// adds no locate of its own (#432 D7). Never a read back.
#[test]
fn a_large_save_that_waits_for_a_base_asks_a_few_statements_more() {
    let waits = asked_by_a_large_save(on(version(4), &version(3)));
    let never = asked_by_a_large_save(payloads(1, 0).remove(0));
    println!("LARGE_SAVE waits {waits:?} never {never:?}");
    assert_eq!(
        waits.2,
        never.2 + 1,
        "the base was waited for: {waits:?} {never:?}"
    );
    assert!(
        waits.0 >= never.0 && waits.0 <= never.0 + 1,
        "the wait adds at most the one statement the rows past the window cost: {waits:?} {never:?}"
    );
    assert!(
        waits.1 <= never.1 + 1,
        "D7: the base located in flight adds no locate; only the rows past the window cost one id: {waits:?} {never:?}"
    );
}

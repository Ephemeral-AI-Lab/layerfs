//! FULL records are encoded on the process's encode workers while a Save
//! admits each slice (#342, #345). Through the public Save: concurrent Saves
//! share the workers and every object reads back whole, and the workers
//! start once and stay, however many Saves and slices follow.
use crate::metadata::MemoryMetadata;
use crate::support;
use layerfs_content::{FinalizedConsumer, FinalizedObject, ObjectRole};
use layerfs_storage::Storage;
use std::sync::Arc;

const FILE_BYTES: usize = 128 * 1024 - 1;

fn payloads(count: usize, seed: usize) -> Vec<FinalizedObject> {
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

fn save(storage: &Storage, objects: &[FinalizedObject]) {
    let save = storage.begin_save().unwrap();
    let mut sink = save.captured_sink();
    for object in objects {
        sink.accept(object.clone()).unwrap();
    }
    save.finish().unwrap();
}

/// Every object reads back whole from a fresh handle on the Store.
fn reads_back(store: &Arc<MemoryMetadata>, objects: &[FinalizedObject]) {
    let reader = Storage::new(store.clone()).unwrap();
    let ids: Vec<_> = objects.iter().map(FinalizedObject::id).collect();
    let read = reader.reader().unwrap().read_objects(&ids).unwrap();
    let expected: Vec<_> = objects.iter().map(|o| o.canonical().to_vec()).collect();
    assert!(read == expected, "objects read back differ");
}
/// The profile of the last Save this handle completed.
fn last_profile(storage: &Storage) -> layerfs_storage::save::SaveProfile {
    let history = storage.save_work();
    history.recent[(history.completed as usize - 1) % 4].selection
}

/// The process's encode workers, by thread name; None without `/proc`.
fn encode_threads() -> Option<usize> {
    let tasks = std::fs::read_dir("/proc/self/task").ok()?;
    Some(
        tasks
            .filter_map(Result::ok)
            .filter(|task| {
                std::fs::read_to_string(task.path().join("comm"))
                    .is_ok_and(|name| name.trim() == "layerfs-encode")
            })
            .count(),
    )
}

#[test]
fn concurrent_saves_share_the_encode_workers_and_store_every_object() {
    let store = Arc::new(MemoryMetadata::default());
    let sets: Vec<Vec<FinalizedObject>> = (0..4).map(|at| payloads(40, at * 40)).collect();
    std::thread::scope(|scope| {
        for objects in &sets {
            let store = store.clone();
            scope.spawn(move || save(&Storage::new(store).unwrap(), objects));
        }
    });
    for objects in &sets {
        reads_back(&store, objects);
    }
}

#[test]
fn the_encode_workers_start_once_and_stay() {
    let store = Arc::new(MemoryMetadata::default());
    let storage = Storage::new(store.clone()).unwrap();
    let first = payloads(40, 0);
    save(&storage, &first);
    let Some(started) = encode_threads() else {
        // No /proc to count threads by name: the Save itself is the check.
        reads_back(&store, &first);
        return;
    };
    assert!((1..=8).contains(&started), "{started} encode workers");
    let mut all = first;
    for round in 1..4 {
        let objects = payloads(40, round * 40);
        save(&storage, &objects);
        assert_eq!(
            encode_threads(),
            Some(started),
            "no Save starts workers of its own"
        );
        all.extend(objects);
    }
    reads_back(&store, &all);
}

/// A Save with few new bytes is admitted without the workers: waking them
/// costs more CPU than its records take (#1440). A larger one is offered.
#[test]
fn a_small_save_is_not_offered_to_the_encode_workers() {
    let store = Arc::new(MemoryMetadata::default());
    let storage = Storage::new(store.clone()).unwrap();
    let small = payloads(3, 0);
    save(&storage, &small);
    let index = last_profile(&storage).index;
    assert_eq!(
        (index.ahead_by_workers, index.ahead_by_save),
        (0, 0),
        "384 KiB of new objects: {index:?}"
    );
    let large = payloads(16, 3);
    save(&storage, &large);
    let index = last_profile(&storage).index;
    assert!(
        index.ahead_by_workers + index.ahead_by_save > 0,
        "2 MiB of new objects: {index:?}"
    );
    reads_back(&store, &small);
    reads_back(&store, &large);
}

/// The workers' encode wall and the Save thread's wait for their records are
/// the Save's own observations, apart from its thread's walls (#343).
#[test]
fn the_profile_separates_the_workers_wall_from_the_save_threads_wait() {
    let store = Arc::new(MemoryMetadata::default());
    let storage = Storage::new(store.clone()).unwrap();
    let objects = payloads(240, 0);
    save(&storage, &objects);
    let profile = last_profile(&storage);
    let off_thread = profile.off_thread;
    println!(
        "WORKER_PROFILE ahead_by_workers={} ahead_by_save={} full_ns={} {off_thread:?}",
        profile.index.ahead_by_workers, profile.index.ahead_by_save, profile.full_ns
    );
    assert!(
        profile.index.ahead_by_workers > 0,
        "fixture: no record came from a worker: {profile:?}"
    );
    assert!(off_thread.encode_ns > 0, "{off_thread:?}");
    assert!(off_thread.wait_ns <= profile.full_ns, "{off_thread:?}");
    reads_back(&store, &objects);
}

#[test]
fn metadata_cannot_push_a_small_payload_slice_over_the_worker_threshold() {
    let store = Arc::new(MemoryMetadata::default());
    let storage = Storage::new(store.clone()).unwrap();
    let mut objects = payloads(3, 0);
    objects.extend((0..300).map(|i| crate::unsettled_pages::directory(i, 0)));
    save(&storage, &objects);
    let index = last_profile(&storage).index;
    assert_eq!((index.ahead_by_workers, index.ahead_by_save), (0, 0));
    reads_back(&store, &objects);
}

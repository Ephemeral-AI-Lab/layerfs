//! A file on one of the Save's own that is still in flight and is counted
//! shorter than it is, with one writer (#1477). Such a record is noted, but read
//! back only once another writer was met (`save/publish/unsettled.rs`), so
//! nobody but the read of its base can notice. The count is made wrong as in
//! `leaves_counted_short.rs`: by hand, in the Store, below the base in flight.
use crate::leaves_counted_short::others;
use crate::overlapped_waves::{payloads, Peered, Step};
use crate::unsettled_bases::{all_read_back, cap, chain, empty, on, other_stores, version};
use layerfs_content::{FinalizedConsumer, FinalizedObject};
use layerfs_storage::Storage;
use std::{
    sync::atomic::Ordering,
    thread,
    time::{Duration, Instant},
};

/// Saves a file on one in flight, which is `depth` deep and counted 1 deep.
/// Answers how many bases were counted short, and how many records were noted
/// on one in flight.
fn on_one_in_flight(depth: usize) -> (u64, u64) {
    let store = empty();
    let stored = version(depth - 1);
    let rewrite = |to| store.state.lock().unwrap().objects.insert(stored.id(), to);
    other_stores(&store, &[stored.clone()]);
    let whole = store.state.lock().unwrap().objects.remove(&stored.id());
    other_stores(&store, &chain(depth - 1));
    let deep = rewrite(whole.unwrap()).unwrap();
    // Stored before: only the places of stored objects push out that of the
    // base, and handed over again they add nothing to a wave.
    let others = others();
    let before = Storage::new(store.clone()).unwrap();
    let save = before.begin_save().unwrap();
    for other in &others {
        save.accept(other.clone()).unwrap();
    }
    save.finish().unwrap();

    let (handle, script) = Peered::new(store.clone());
    script.steps.lock().unwrap().push_back(Step::Gate);
    let storage = Storage::new(handle).unwrap();
    let save = storage.begin_save().unwrap();
    let mut sink = save.captured_sink();
    let mut hand = |objects: &[FinalizedObject]| {
        for object in objects {
            assert!(sink.accept(object.clone()).is_ok());
        }
    };
    hand(&[on(version(depth + 1), &stored)]);
    hand(&others);
    rewrite(deep).unwrap();
    let in_flight = on(version(depth), &stored);
    let next = on(version(depth + 2), &in_flight);
    hand(&[in_flight.clone()]);
    hand(&payloads(40, 0));
    hand(&[next.clone()]);
    // The Save handles what it is handed some at a time, and the rest when it
    // ends, where nothing is in flight. These bring it past `next`.
    hand(&others);
    let started = Instant::now();
    while !script.waiting.load(Ordering::SeqCst) {
        assert!(started.elapsed() < Duration::from_secs(8), "no wave sent");
        thread::sleep(Duration::from_millis(1));
    }
    let has = |object: &FinalizedObject| {
        let state = store.state.lock().unwrap();
        state.objects.contains_key(&object.id())
    };
    assert!(!has(&in_flight), "the base is stored already");
    script.open();
    let outcome = save.finish().unwrap();
    assert!(!script.timed_out());
    // The base names the place its own base was read from: not the one counted,
    // or the Save had not forgotten it and nothing here is proved.
    let place = store
        .state
        .lock()
        .unwrap()
        .registrations
        .iter()
        .find_map(|batch| {
            let mut rows = batch.objects.iter();
            batch.bases[rows.position(|row| row.object_id == in_flight.id())?]
        });
    let read = (deep.pack_id, deep.group_number, deep.record_number);
    assert_eq!(place, Some(read), "a kept place");
    all_read_back(&store, &[in_flight, next]);
    let noted = storage.save_work().recent[0].selection.index.unsettled;
    assert_eq!(noted[1..], [0, 0], "one writer reads nothing back");
    (outcome.delta.counted_short, noted[0])
}

/// Nobody could read a record on it: the file is stored whole.
#[test]
fn a_file_on_one_in_flight_at_the_cap_is_stored_whole_whatever_was_counted() {
    assert_eq!(on_one_in_flight(cap()), (1, 0));
}

/// The control, one record shorter: the file is stored on the one in flight, and
/// reads back.
#[test]
fn a_file_on_one_in_flight_below_the_cap_is_a_delta_whatever_was_counted() {
    assert_eq!(on_one_in_flight(cap() - 1), (0, 1));
}

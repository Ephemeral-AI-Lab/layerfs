//! A chunk whose base the Save counts shorter than it is, among chunks enough
//! for the encode workers: its base is read ahead of admission, and that read
//! is held to the depth cap and the byte budget as one at admission is (#1477,
//! #433). The count is made wrong as in `leaves_counted_short.rs`: by hand, in
//! the Store. Without workers the base is read at admission.
use crate::leaves_counted_short::others;
use crate::overlapped_waves::Peered;
use crate::support;
use crate::unsettled_bases::{all_read_back, empty, on, other_stores, unlike_chunks};
use layerfs_content::{
    file::mapping::encode_chunk_object, FinalizedConsumer, FinalizedObject, ObjectRole,
};
use layerfs_storage::{encoding::delta::select::DeltaCounters, policy::StoragePolicy, Storage};

/// Version `at` of one chunk of `len` bytes.
fn version(len: usize, at: usize) -> FinalizedObject {
    let mut bytes = support::noise(len);
    for edit in 0..at {
        bytes[edit * 197..][..8].copy_from_slice(&(edit as u64 + 1).to_le_bytes());
    }
    FinalizedObject::new(ObjectRole::Chunk, encode_chunk_object(&bytes).unwrap()).unwrap()
}

/// Under a chunk cap of `cap`, saves a chunk of `len` bytes on a base that is
/// stored `depth` deep and was counted whole, among sixty others, and says
/// whether it has a base then.
fn on_base(cap: u8, len: usize, depth: usize) -> (DeltaCounters, bool) {
    let store = empty();
    let base = version(len, depth);
    let rewrite = |to| store.state.lock().unwrap().objects.insert(base.id(), to);
    let policy =
        |cutoff, cap| store.state.lock().unwrap().policy = StoragePolicy::new(1, cutoff, 16, cap);
    // A budget and a cap that hold the whole chain.
    policy(1 << 20, 16);
    let before = Storage::new(store.clone()).unwrap();
    let save = before.begin_save().unwrap();
    for other in others() {
        save.accept(other).unwrap();
    }
    save.finish().unwrap();
    other_stores(&store, &[base.clone()]);
    let whole = store.state.lock().unwrap().objects.remove(&base.id());
    let mut below = vec![version(len, 0)];
    for at in 1..=depth {
        below.push(on(version(len, at), &below[at - 1]));
    }
    other_stores(&store, &below);
    let deep = rewrite(whole.unwrap()).unwrap();
    policy(128 << 10, cap);

    let (handle, _) = Peered::new(store.clone());
    let storage = Storage::new(handle).unwrap();
    let save = storage.begin_save().unwrap();
    let mut sink = save.captured_sink();
    let mut accept = |object: &FinalizedObject| {
        let accepted = sink.accept(object.clone()).is_ok();
        assert!(accepted, "{:?}", save.take_failure());
    };
    // Has the base counted; then its place is forgotten.
    accept(&on(version(len, depth + 1), &base));
    others().iter().for_each(&mut accept);
    rewrite(deep).unwrap();
    let next = on(version(len, depth + 2), &base);
    unlike_chunks(0, 30).iter().for_each(&mut accept);
    accept(&next);
    unlike_chunks(30, 30).iter().for_each(&mut accept);
    let outcome = save.finish().unwrap();
    all_read_back(&store, std::slice::from_ref(&next));
    let index = storage.save_work().recent[0].selection.index;
    let state = store.state.lock().unwrap();
    let based = state.objects[&next.id()].base.is_some();
    // A delta names the place its base was read from: not the one counted, or
    // the Save had not forgotten it and nothing here is proved.
    let place = state.registrations.iter().find_map(|batch| {
        let mut rows = batch.objects.iter();
        batch.bases[rows.position(|row| row.object_id == next.id())?]
    });
    let read = (deep.pack_id, deep.group_number, deep.record_number);
    assert!(place.is_none_or(|place| place == read), "a kept place");
    println!(
        "{len} bytes, {depth} deep: based {based}, {:?} {index:?}",
        outcome.delta
    );
    let workers = std::thread::available_parallelism().map_or(1, usize::from) > 3;
    if based && workers {
        let ahead = index.trials_by_workers + index.trials_by_save;
        assert!(ahead >= 1, "the later one was tried ahead: {index:?}");
    }
    let mut delta = outcome.delta;
    // The chunk that had the base counted.
    (delta.trials, delta.prefix_selected) = (delta.trials - 1, delta.prefix_selected - 1);
    (delta, based)
}

/// Nobody could read a record on it.
#[test]
fn a_chunk_on_a_base_at_the_cap_or_past_it_is_stored_whole() {
    for depth in 12..=14 {
        let (delta, based) = on_base(12, 16 << 10, depth);
        assert!(!based, "{depth} deep");
        assert_eq!((delta.counted_short, delta.trials), (1, 0), "{depth} deep");
    }
}

/// The base is below the cap, but sixteen chunks of the largest size are past
/// the byte budget: the read of the base refuses the sixteenth, and with
/// fifteen this chunk is it. The base is left out, and the Save goes on.
#[test]
fn a_chunk_on_a_base_past_the_byte_budget_is_stored_whole() {
    for depth in [14, 15] {
        let (delta, based) = on_base(16, 32 << 10, depth);
        assert!(!based, "{depth} deep");
        let refused = (delta.counted_short, delta.work_exceeded, delta.trials);
        assert_eq!(refused, (0, 1, 0), "{depth} deep");
    }
}

/// The control: a chain every reader reads is used, also on a wrong count.
#[test]
fn a_chunk_on_a_base_below_the_cap_is_a_delta_whatever_was_counted() {
    for (cap, len, depth) in [(12, 16 << 10, 11), (16, 32 << 10, 13)] {
        let (delta, based) = on_base(cap, len, depth);
        assert!(based, "{depth} deep");
        assert_eq!((delta.counted_short, delta.work_exceeded), (0, 0));
    }
}

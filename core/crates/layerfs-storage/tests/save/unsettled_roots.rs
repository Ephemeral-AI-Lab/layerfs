//! An object of this Save waits in its open pack while another writer stores
//! the same one as the root of a chain up to the depth cap. A later object of
//! this Save, declared on the top of that chain, is re-based to that root (#89),
//! which to this Save is its own object: no base before it is sealed (#414).
use crate::overlapped_waves::payloads;
use crate::unsettled_bases::{
    all_read_back, cap, chunk, chunk_cap, empty, on, other_stores, unlike_chunks, version,
};
use crate::unsettled_pages::directory;
use layerfs_content::{FinalizedObject, ObjectId};
use layerfs_storage::Storage;

/// What the Save made of the object that waits.
#[derive(Clone, Copy, PartialEq)]
enum Waits {
    /// Stored whole, in the open group.
    Whole,
    /// A delta on a stored object, in the open group: its chain cost is kept.
    Delta,
    /// In a pack the wave of the later object fills, not sent yet.
    Sealed,
}

/// The base of the later object in the Store, what the Save noted, and how
/// often it re-based an object and refused a payload's base before a trial.
fn a_root_waits(
    make: impl Fn(usize) -> FinalizedObject,
    cap: usize,
    waits: Waits,
    unlike: &[FinalizedObject],
    beside: Vec<FinalizedObject>,
) -> (Option<ObjectId>, [u64; 3], [u64; 2]) {
    let store = empty();
    let root = make(1);
    let mut objects = match waits {
        Waits::Delta => {
            other_stores(&store, &[make(0)]);
            // The other writer's index would propose it for the root.
            store.state.lock().unwrap().signatures.clear();
            vec![on(root.clone(), &make(0))]
        }
        _ => vec![root.clone()],
    };
    objects.extend(unlike.iter().cloned());
    let mut theirs = vec![root.clone()];
    for at in 2..=cap + 1 {
        theirs.push(on(make(at), &theirs[at - 2]));
    }
    let late = on(make(cap + 2), theirs.last().unwrap());

    let storage = Storage::new(store.clone()).unwrap();
    let save = storage.begin_save().unwrap();
    for object in &objects {
        save.accept(object.clone()).unwrap();
    }
    let stored = |object: &FinalizedObject| {
        let state = store.state.lock().unwrap();
        state.objects.get(&object.id()).map(|row| row.base)
    };
    assert_eq!(stored(&root), None, "it waits");
    other_stores(&store, &theirs);
    assert_eq!(stored(&root), Some(None), "the other writer's is whole");
    objects.extend(beside.iter().cloned());
    for object in beside.into_iter().chain([late.clone()]) {
        save.accept(object).unwrap();
    }
    let outcome = save.finish().unwrap();
    assert_eq!(outcome.reused, 1, "the root lost, and nothing else");
    let delta = &outcome.delta;
    let capped = delta.depth_capped + delta.directory.depth_capped;
    assert_eq!(
        capped, 1,
        "the later object was offered the top of the chain"
    );
    objects.push(late.clone());
    all_read_back(&store, &objects);
    all_read_back(&store, &theirs);
    let noted = storage.save_work().recent[0].selection.index.unsettled;
    let tried = [delta.rebased + delta.directory.rebased, delta.work_exceeded];
    (stored(&late).unwrap(), noted, tried)
}

/// Files of 8 KiB unlike any version, more than one pack of them.
fn small_files() -> Vec<FinalizedObject> {
    let small = |file: FinalizedObject| {
        let bytes = file.canonical()[64..][..8 * 1024].to_vec();
        let canonical = crate::support::assembled_small_object(&bytes);
        FinalizedObject::new(file.role(), canonical).unwrap()
    };
    payloads(50, 400).into_iter().map(small).collect()
}

#[test]
fn a_file_is_not_based_on_a_root_that_waits_whole_in_the_open_group() {
    let ended = a_root_waits(version, cap(), Waits::Whole, &unlike_chunks(0, 400), vec![]);
    assert_eq!(ended, (None, [0; 3], [0, 1]), "no trial, stored whole");
}

#[test]
fn a_file_is_not_based_on_a_root_that_waits_as_a_delta_in_the_open_group() {
    let ended = a_root_waits(version, cap(), Waits::Delta, &unlike_chunks(0, 400), vec![]);
    assert_eq!(ended, (None, [0; 3], [0, 1]), "no trial, stored whole");
}

#[test]
fn a_chunk_is_not_based_on_a_root_that_waits_whole_in_the_open_group() {
    let ended = a_root_waits(chunk, chunk_cap(), Waits::Whole, &payloads(100, 0), vec![]);
    assert_eq!(ended, (None, [0; 3], [0, 1]), "no trial, stored whole");
}

#[test]
fn a_chunk_is_not_based_on_a_root_that_waits_as_a_delta_in_the_open_group() {
    let ended = a_root_waits(chunk, chunk_cap(), Waits::Delta, &payloads(100, 0), vec![]);
    assert_eq!(ended, (None, [0; 3], [0, 1]), "no trial, stored whole");
}

/// A page with `waits`, whose own counts say nothing of a refused base.
fn a_page_whose_root_waits(waits: Waits) {
    let page = |at| directory(0, at as u64);
    let ended = a_root_waits(page, chunk_cap(), waits, &payloads(100, 0), vec![]);
    assert_eq!(ended, (None, [0; 3], [0, 0]), "stored whole");
}

#[test]
fn a_directory_page_is_not_based_on_a_root_that_waits_whole_in_the_open_group() {
    a_page_whose_root_waits(Waits::Whole);
}

#[test]
fn a_directory_page_is_not_based_on_a_root_that_waits_as_a_delta_in_the_open_group() {
    a_page_whose_root_waits(Waits::Delta);
}

/// Sealed, the object has a place: it is the base, still in the packer. The
/// record on it is noted, and read on the winner before it is sent.
#[test]
fn a_file_on_a_root_sealed_and_not_sent_is_noted_and_kept() {
    let chunks = unlike_chunks(0, 400);
    let ended = a_root_waits(version, cap(), Waits::Sealed, &chunks, small_files());
    assert_eq!(ended, (Some(version(1).id()), [1, 1, 0], [1, 0]));
}

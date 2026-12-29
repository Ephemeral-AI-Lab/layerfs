//! What a Save knows of its own unsent deltas once a wave of it lost
//! (`save/publish/unsettled.rs`): it can read each of them, also where not the
//! base lost but the one below it, and each is sent with the depth it has on
//! the stored chain. `root_to_restore.rs` has the cases where the base lost.
use crate::overlapped_waves::{payloads, Peered, Step};
use crate::unsettled_bases::{
    all_read_back, cap, chain, chunk, chunk_cap, empty, noted_as_first_wave_loses, on,
    other_stores, unlike_chunks, version,
};
use crate::unsettled_restore::medium;
use crate::{metadata::MemoryMetadata, support, unsettled_pages::directory};
use layerfs_content::{FinalizedConsumer, FinalizedObject, ObjectId, ObjectRole};
use layerfs_storage::{Save, Storage};
use std::sync::Arc;

/// The depth of `id`'s chain by the stored records.
pub(crate) fn stored_depth(store: &Arc<MemoryMetadata>, id: ObjectId) -> usize {
    let state = store.state.lock().unwrap();
    let below = |id: &ObjectId| state.objects[id].base;
    std::iter::successors(Some(id), below).take(100).count() - 1
}

/// The depth each publication gave for `id`.
pub(crate) fn sent_depths(store: &Arc<MemoryMetadata>, id: ObjectId) -> Vec<usize> {
    let state = store.state.lock().unwrap();
    let rows = state.registrations.iter().flat_map(|batch| {
        let ids = batch.objects.iter().map(|row| row.object_id);
        ids.zip(batch.depths.iter().copied())
    });
    rows.filter(|(sent, _)| *sent == id)
        .map(|(_, depth)| usize::from(depth))
        .collect()
}

/// `late` is chosen on `first[0]`, whole and in flight, which loses to the last
/// of `theirs`, and still fits there.
fn is_sent_with_its_stored_depth(
    theirs: Vec<FinalizedObject>,
    first: Vec<FinalizedObject>,
    late: FinalizedObject,
) {
    let store = empty();
    let depth = theirs.len();
    let late = [late];
    let (_, noted) = noted_as_first_wave_loses(&store, theirs, &first, &late);
    assert_eq!(noted, [1, 1, 0], "fixture: noted, and kept on the winner");
    assert_eq!(stored_depth(&store, late[0].id()), depth, "fixture");
    assert_eq!(sent_depths(&store, late[0].id()), [depth]);
    all_read_back(&store, &first);
    all_read_back(&store, &late);
}

#[test]
fn a_file_kept_on_a_winner_is_sent_with_its_depth_there() {
    let mut first = vec![version(cap() - 1)];
    first.extend(payloads(40, 0));
    let late = on(version(cap()), &first[0]);
    is_sent_with_its_stored_depth(chain(cap() - 1), first, late);
}

#[test]
fn a_page_kept_on_a_winner_is_sent_with_its_depth_there() {
    let cap = chunk_cap() as u64;
    let mut theirs = vec![directory(0, 0)];
    for at in 1..cap {
        theirs.push(on(directory(0, at), theirs.last().unwrap()));
    }
    let mut first = vec![directory(0, cap - 1)];
    first.extend((1..=200).map(|nth| directory(nth, 0)));
    first.extend(payloads(40, 0));
    let late = on(directory(0, cap), &first[0]);
    is_sent_with_its_stored_depth(theirs, first, late);
}

/// Hands `object` over, and then files until the Save handled a wave with it.
pub(crate) fn handled(
    save: &Save<'_>,
    objects: &mut Vec<FinalizedObject>,
    files: &mut impl Iterator<Item = FinalizedObject>,
    object: Vec<FinalizedObject>,
) -> Result<(), String> {
    let mut sink = save.captured_sink();
    let mut give = |object: FinalizedObject| {
        objects.push(object.clone());
        let before = save.pending_canonical_bytes();
        match sink.accept(object) {
            Ok(()) => Ok(save.pending_canonical_bytes() <= before),
            Err(_) => Err(format!("{:?}", save.take_failure())),
        }
    };
    for object in object {
        give(object)?;
    }
    while !give(files.next().expect("fixture: no wave"))? {}
    Ok(())
}

/// The first wave carries a chunk at depth 0, which loses to one just below the
/// cap. The root is chosen on it and waits in its open group; another writer
/// stores the root whole, and a chain on it to the cap. A chunk declared on the
/// top of that chain is made on this Save's root, which is sent only then: it
/// reads back on the winner of its base, at the cap, and is kept. The chunk on
/// it is one past the cap, and its own base did not lose. The Save reads it.
/// `seal` chunks go between, which seal the root's group in the last wave.
fn on_a_root_that_deepened(seal: usize) -> Result<bool, String> {
    let cap = chunk_cap();
    let store = empty();
    let (root, base) = (chunk(1), chunk(20));
    let mut deep = vec![chunk(20 + cap - 1)];
    for at in (20..20 + cap - 1).rev() {
        deep.push(on(chunk(at), deep.last().unwrap()));
    }
    let mut theirs = vec![root.clone()];
    for at in 2..=cap + 1 {
        theirs.push(on(chunk(at), theirs.last().unwrap()));
    }
    let late = on(chunk(cap + 2), theirs.last().unwrap());

    let (handle, script) = Peered::new(store.clone());
    script.steps.lock().unwrap().push_back(Step::Gate);
    let storage = Storage::new(handle).unwrap();
    let mut files = payloads(200, 0).into_iter();
    let mut objects = Vec::new();
    let ended = (|| {
        let save = storage.begin_save().unwrap();
        let mut wave = vec![base.clone()];
        wave.extend(unlike_chunks(0, 32));
        handled(&save, &mut objects, &mut files, wave)?;
        let wave = vec![on(root.clone(), &base)];
        handled(&save, &mut objects, &mut files, wave)?;
        other_stores(&store, &deep);
        other_stores(&store, &theirs);
        script.open();
        let mut wave = unlike_chunks(32, seal);
        wave.push(late.clone());
        handled(&save, &mut objects, &mut files, wave)?;
        let sent = store.state.lock().unwrap().objects.contains_key(&late.id());
        let read = save.read_objects(&[late.id()]);
        let read = read.map_err(|error| format!("read, stored {sent}: {error:?}"))?;
        assert_eq!(read[0], late.canonical());
        save.finish().map_err(|error| format!("{error:?}"))
    })();
    script.open();
    ended?;
    assert!(!script.timed_out(), "the wave was released by an event");
    assert!(script.lost.lock().unwrap().contains(&base.id()), "fixture");
    all_read_back(&store, &objects);
    let of = |object: &FinalizedObject| store.state.lock().unwrap().objects[&object.id()].base;
    let noted = storage.save_work().recent[0].selection.index.unsettled;
    println!("DEEPENED seal {seal}: late on {:?}, {noted:?}", of(&late));
    Ok(noted[0] == 2 && noted[2] == 1 && of(&late).is_none())
}

#[test]
fn a_save_reads_its_own_chunk_whose_base_deepened() {
    let ends = [0, 20, 35, 50, 70, 100].map(|seal| (seal, on_a_root_that_deepened(seal)));
    for (seal, ended) in &ends {
        println!("CASE seal {seal}: {ended:?}");
    }
    assert!(ends.iter().all(|(_, ended)| ended.is_ok()), "refused");
    let reached = ends.iter().any(|(_, ended)| ended == &Ok(true));
    assert!(reached, "fixture: no chunk was made on a root not sent yet");
}

/// One lost wave carried a chunk and a file, both lost to chains at their caps.
/// Six chunks were made on the chunk, in one group (`apart` 0) or with chunks
/// between them, and wait; a file on a file on a file on the file has them all
/// known to be lost. The Save reads a chunk, then all it has. Then each is
/// whole, and what stands on the first file made whole has its depth on it.
fn several_on_bases_that_lost(apart: usize) {
    let store = empty();
    let (handle, script) = Peered::new(store.clone());
    script.steps.lock().unwrap().push_back(Step::Gate);
    let storage = Storage::new(handle).unwrap();
    let mut files = payloads(300, 0).into_iter();
    let mut objects = Vec::new();
    let (cap, chunks) = (cap(), chunk_cap());
    let (file, base) = (version(cap), chunk(chunks));
    let edits: Vec<_> = (1..=6).map(|at| on(chunk(chunks + at), &base)).collect();
    let mut theirs = chain(cap);
    theirs.push(chunk(0));
    for at in 1..=chunks {
        theirs.push(on(chunk(at), theirs.last().unwrap()));
    }
    let save = storage.begin_save().unwrap();
    let ended = (|| {
        let wave = vec![file.clone(), base.clone()];
        handled(&save, &mut objects, &mut files, wave)?;
        let mut wave = Vec::new();
        for (at, edit) in edits.iter().enumerate() {
            wave.push(edit.clone());
            wave.extend(unlike_chunks(at * apart, apart));
        }
        wave.push(on(version(cap + 1), &file));
        other_stores(&store, &theirs);
        script.open();
        handled(&save, &mut objects, &mut files, wave)?;
        let wave = (2..=4).map(|at| on(version(cap + at), &version(cap + at - 1)));
        handled(&save, &mut objects, &mut files, wave.collect())?;
        for ids in [vec![edits[3].id()], edits.iter().map(|e| e.id()).collect()] {
            let read = save.read_objects(&ids);
            let read = read.map_err(|error| format!("read: {error:?}"))?;
            for (id, read) in ids.iter().zip(read) {
                let given = objects.iter().find(|object| object.id() == *id);
                assert_eq!(read, given.unwrap().canonical());
            }
        }
        Ok::<_, String>(())
    })();
    script.open();
    ended.unwrap_or_else(|error| panic!("apart {apart}: {error}"));
    save.finish().unwrap();
    assert!(!script.timed_out(), "the wave was released by an event");
    let lost = script.lost.lock().unwrap().clone();
    assert!(
        lost.contains(&base.id()) && lost.contains(&file.id()),
        "fixture"
    );
    all_read_back(&store, &objects);
    let noted = storage.save_work().recent[0].selection.index.unsettled;
    println!("SEVERAL apart {apart}: noted {noted:?}");
    for edit in &edits {
        assert_eq!(stored_depth(&store, edit.id()), 0, "past its cap");
    }
    let stored: Vec<_> = (1..=4)
        .map(|at| stored_depth(&store, version(cap + at).id()))
        .collect();
    assert_eq!(stored, [0, 1, 2, 3], "files on the one made whole");
    for (object, depth) in (1..=4).map(|at| version(cap + at)).zip(stored) {
        assert_eq!(sent_depths(&store, object.id()), [depth]);
    }
    assert!(noted[2] >= 4, "fixture: made again whole: {noted:?}");
}

#[test]
fn a_save_reads_several_chunks_of_one_group_on_a_chunk_that_lost() {
    several_on_bases_that_lost(0);
}

#[test]
fn a_save_reads_several_chunks_of_many_groups_on_a_chunk_that_lost() {
    several_on_bases_that_lost(1);
    several_on_bases_that_lost(12);
}

/// Two files made on one in flight wait, one in a group sealed before, one in
/// the open group, when a chunk's send lands that wave: the base lost to a
/// chain at the cap. The Save reads the first, and then both.
#[test]
fn a_save_reads_files_of_two_groups_on_a_file_that_lost() {
    let store = empty();
    let (handle, script) = Peered::new(store.clone());
    script.steps.lock().unwrap().push_back(Step::Gate);
    let storage = Storage::new(handle).unwrap();
    let mut files = payloads(300, 0).into_iter();
    let mut chunks = unlike_chunks(64, 1_500).into_iter();
    let mut objects = Vec::new();
    let base = version(cap());
    let noted = [1, 2].map(|at| on(version(cap() + at), &base));
    let edit = on(chunk(21), &chunk(20));
    let save = storage.begin_save().unwrap();
    // The chunks seal the group of the first.
    let mut wave = vec![base.clone(), chunk(20)];
    wave.extend(unlike_chunks(0, 32));
    handled(&save, &mut objects, &mut files, wave).unwrap();
    other_stores(&store, &chain(cap()));
    script.open();
    let [first, second] = noted.clone();
    let mut wave = vec![first];
    wave.extend(medium(0, 1));
    wave.extend([second, edit]);
    handled(&save, &mut objects, &mut chunks, wave).unwrap();
    assert!(
        script.lost.lock().unwrap().contains(&base.id()),
        "fixture: the loss is not known"
    );
    for file in &noted {
        assert!(sent_depths(&store, file.id()).is_empty(), "fixture: sent");
    }
    for ids in [vec![noted[0].id()], noted.iter().map(|f| f.id()).collect()] {
        for (file, read) in noted.iter().zip(save.read_objects(&ids).unwrap()) {
            assert_eq!(read, file.canonical());
        }
    }
    save.finish().unwrap();
    assert!(!script.timed_out(), "the wave was released by an event");
    all_read_back(&store, &objects);
    for file in &noted {
        assert_eq!(stored_depth(&store, file.id()), 0, "past its cap");
    }
    let counts = storage.save_work().recent[0].selection.index.unsettled;
    assert_eq!(counts[2], 2, "made again whole: {counts:?}");
}

/// Version `at` of the `nth` of many unlike files of 8 KiB.
fn small(nth: usize, at: usize) -> FinalizedObject {
    let canonical = support::assembled_small_object(&small_bytes(nth, at));
    FinalizedObject::new(ObjectRole::WholeFile, canonical).unwrap()
}
fn small_bytes(nth: usize, at: usize) -> Vec<u8> {
    let mut bytes = support::noise_at((nth + 1) * 8 * 1024, 8 * 1024);
    for edit in 0..at {
        bytes[edit * 97..][..8].copy_from_slice(&(edit as u64 + 1).to_le_bytes());
    }
    bytes
}

/// A file made on one in flight is sealed when the Save reads it, and its send
/// lands the wave. It is stored again whole, in the open group of its lane,
/// where a file waits whose own base was lost in the same wave: that one is
/// then sent too, and is checked before.
#[test]
fn a_file_sealed_with_one_stored_again_is_checked_too() {
    let store = empty();
    let (handle, script) = Peered::new(store.clone());
    script.steps.lock().unwrap().push_back(Step::Gate);
    let storage = Storage::new(handle).unwrap();
    let mut files = payloads(300, 0).into_iter();
    let mut chunks = unlike_chunks(64, 1_500).into_iter();
    let mut objects = Vec::new();
    // Unlike every file that fills the waves.
    let other = |at| {
        let bytes: Vec<_> = small_bytes(0, at).iter().map(|byte| byte ^ 0x5a).collect();
        let canonical = support::assembled_small_object(&bytes);
        FinalizedObject::new(ObjectRole::WholeFile, canonical).unwrap()
    };
    let mut theirs = vec![other(0)];
    for at in 1..=cap() {
        theirs.push(on(other(at), theirs.last().unwrap()));
    }
    let bases = [version(cap()), other(cap())];
    let sealed = on(version(cap() + 1), &bases[0]);
    let waits = on(other(cap() + 1), &bases[1]);
    let save = storage.begin_save().unwrap();
    handled(&save, &mut objects, &mut files, bases.to_vec()).unwrap();
    other_stores(&store, &chain(cap()));
    other_stores(&store, &theirs);
    script.open();
    // Two large files do not fit in one group.
    let mut wave = vec![sealed.clone()];
    wave.extend(medium(0, 2));
    wave.push(waits.clone());
    handled(&save, &mut objects, &mut chunks, wave).unwrap();
    let read = save.read_objects(&[sealed.id()]).unwrap();
    assert_eq!(read[0], sealed.canonical());
    handled(&save, &mut objects, &mut chunks, Vec::new()).unwrap();
    save.finish().unwrap();
    assert!(!script.timed_out(), "the wave was released by an event");
    all_read_back(&store, &objects);
    let lost = script.lost.lock().unwrap().clone();
    assert!(
        bases.iter().all(|base| lost.contains(&base.id())),
        "fixture"
    );
    let depths = [&sealed, &waits].map(|file| stored_depth(&store, file.id()));
    assert_eq!(depths, [0, 0]);
    let noted = storage.save_work().recent[0].selection.index.unsettled;
    assert_eq!(noted[2], 2, "made again whole: {noted:?}");
    // A group keeps the bytes of a record taken out of it, and no row for them.
    // Only these two were taken out, the first from a group sealed before.
    let state = store.state.lock().unwrap();
    let whole = &state.objects[&sealed.id()];
    let place = (whole.pack_id, whole.group_number);
    let rows = state.objects.values().filter(|row| {
        (row.pack_id, row.group_number) == place && row.record_number < whole.record_number
    });
    let taken_out = whole.record_number - rows.count();
    assert_eq!(taken_out, 1, "fixture: not sealed with the one that waits");
}

/// A file lost in flight, and a hundred edits made on it: they are stored
/// again whole, in common packs and not in one each.
#[test]
fn records_stored_again_together_share_packs() {
    let store = empty();
    let (handle, script) = Peered::new(store.clone());
    let storage = Storage::new(handle).unwrap();
    let mut files = payloads(300, 0).into_iter();
    let mut objects = Vec::new();
    let mut theirs = vec![small(0, 0)];
    for at in 1..=cap() {
        theirs.push(on(small(0, at), theirs.last().unwrap()));
    }
    let base = small(0, cap());
    script.rivals.lock().unwrap().insert(base.id(), theirs);
    let edits: Vec<_> = (0..100_usize)
        .map(|nth| {
            let mut bytes = small_bytes(0, cap());
            bytes[4_000 + nth * 40..][..8].copy_from_slice(&(nth as u64 + 1).to_le_bytes());
            let canonical = support::assembled_small_object(&bytes);
            let edit = FinalizedObject::new(ObjectRole::WholeFile, canonical).unwrap();
            on(edit, &base)
        })
        .collect();
    let save = storage.begin_save().unwrap();
    handled(&save, &mut objects, &mut files, vec![base]).unwrap();
    handled(&save, &mut objects, &mut files, edits.clone()).unwrap();
    save.finish().unwrap();
    all_read_back(&store, &objects);
    let noted = storage.save_work().recent[0].selection.index.unsettled;
    let state = store.state.lock().unwrap();
    let packs: std::collections::BTreeSet<_> = edits
        .iter()
        .map(|edit| state.objects[&edit.id()].pack_id)
        .collect();
    println!("TOGETHER {noted:?}, {} packs", packs.len());
    assert!(noted[2] >= 100, "made again whole: {noted:?}");
    assert!(packs.len() <= 10, "{} packs for 100 files", packs.len());
}

/// `waves` files, each in a wave of its own, each lost to a chain `below` the
/// cap, with three edits on it after it; twelve chunks made on a chunk wait in
/// their group from the first wave to the last. Answers the waves that lost,
/// and the records noted, checked and made again.
fn every_wave_loses(waves: usize, below: usize) -> (usize, [u64; 3]) {
    let store = empty();
    let (handle, script) = Peered::new(store.clone());
    let storage = Storage::new(handle).unwrap();
    let mut files = payloads(60 * (waves + 2), 0).into_iter();
    let mut objects = Vec::new();
    let depth = cap() - below;
    let save = storage.begin_save().unwrap();
    let base = chunk(20);
    let wave = std::iter::once(base.clone()).chain(unlike_chunks(0, 32));
    let mut wave: Vec<_> = wave.collect();
    for nth in 0..waves {
        let mut theirs = vec![small(nth, 0)];
        for at in 1..=depth {
            theirs.push(on(small(nth, at), theirs.last().unwrap()));
        }
        let ours = small(nth, depth);
        script.rivals.lock().unwrap().insert(ours.id(), theirs);
        wave.push(ours.clone());
        handled(&save, &mut objects, &mut files, wave).unwrap();
        wave = (1..=3)
            .map(|at| on(small(nth, depth + at), &ours))
            .collect();
        if nth == 0 {
            wave.extend((1..=12).map(|at| on(chunk(20 + at), &base)));
        }
    }
    handled(&save, &mut objects, &mut files, wave).unwrap();
    save.finish().unwrap();
    all_read_back(&store, &objects);
    let lost = script.lost.lock().unwrap().len();
    let noted = storage.save_work().recent[0].selection.index.unsettled;
    println!("EVERY_WAVE_LOSES {waves} waves, {below} below: lost {lost}, {noted:?}");
    (lost, noted)
}

/// A loss has the records noted before it checked, each at most once more; one
/// that waits unsealed is checked when it is sent, not once for each loss.
#[test]
fn a_loss_does_not_have_the_same_records_read_again() {
    check_loss_reads(&[6]);
}

#[test]
#[ignore = "load: tools/run_tests.py load"]
fn repeated_losses_across_twenty_four_waves() {
    check_loss_reads(&[24]);
}

fn check_loss_reads(counts: &[usize]) {
    for below in [0, 4] {
        for &waves in counts {
            let (lost, [noted, read, again]) = every_wave_loses(waves, below);
            assert_eq!(lost, waves, "fixture: each wave lost its file");
            assert!(noted >= 2 * waves as u64 + 12, "fixture: {noted} noted");
            assert!(read <= noted + 4, "{read} read of {noted} noted");
            assert_eq!(again > 0, below == 0, "{again} made again");
        }
    }
}

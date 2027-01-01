//! layerfs-project#544: where a read is a round trip, a project import's Save
//! (`Save::for_import`) keeps more in memory than a Commit's and takes larger
//! waves. It stores the same objects, as many of them as deltas, in fewer
//! publications, and reads none of its own packs back. An import into a local
//! database and a Commit's Save are not changed.
use crate::{
    import_rival::{
        an_import_loses_a_large_publication, an_import_loses_to_files_on_bases,
        an_import_refuses_another_role,
    },
    metadata::MemoryMetadata,
    overlapped_waves::reads_back,
    support,
};
use layerfs_content::{FinalizedObject, ObjectId, ObjectRole};
use layerfs_storage::{
    policy,
    port::PersistenceError,
    save::{IndexProfile, WriteOutcome},
    Storage,
};
use std::{
    collections::BTreeSet,
    sync::{atomic::Ordering::Relaxed, Arc},
};

/// A file of `len` incompressible bytes for each `family`, its versions one
/// byte apart, with no declared base: the similarity ring proposes one.
fn file(family: usize, version: u8, len: usize) -> FinalizedObject {
    let mut state = 0x9e37_79b9_7f4a_7c15_u64 ^ ((family as u64 + 1) << 17);
    let mut raw: Vec<u8> = (0..len)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state as u8
        })
        .collect();
    raw[len / 2] ^= version;
    FinalizedObject::new(ObjectRole::WholeFile, support::assembled_small_object(&raw)).unwrap()
}

/// As many random letters of four: no two files are alike, and each shrinks to
/// about a quarter.
fn letters(family: usize, len: usize) -> FinalizedObject {
    let mut state = 0x9e37_79b9_7f4a_7c15_u64 ^ ((family as u64 + 1) << 17);
    let raw: Vec<u8> = (0..len)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            b"acgt"[state as usize % 4]
        })
        .collect();
    FinalizedObject::new(ObjectRole::WholeFile, support::assembled_small_object(&raw)).unwrap()
}

struct Saved {
    store: Arc<MemoryMetadata>,
    outcome: WriteOutcome,
    index: IndexProfile,
    /// Rows of each publication that carried objects.
    rows: Vec<usize>,
}

fn saved(objects: &[FinalizedObject], import: bool) -> Saved {
    saved_where(objects, import, true)
}

/// By a provider whose reads are `round_trips`, or not.
fn saved_where(objects: &[FinalizedObject], import: bool, round_trips: bool) -> Saved {
    let store = Arc::new(MemoryMetadata::default());
    store.round_trips.store(round_trips, Relaxed);
    saved_by(
        &Storage::new(store.clone()).unwrap(),
        store,
        objects,
        import,
    )
}

fn saved_by(
    storage: &Storage,
    store: Arc<MemoryMetadata>,
    objects: &[FinalizedObject],
    import: bool,
) -> Saved {
    let before = store.state.lock().unwrap().registrations.len();
    let save = storage.begin_save().unwrap();
    let save = match import {
        true => save.for_import(),
        false => save,
    };
    for object in objects {
        save.accept(object.clone()).unwrap();
    }
    let outcome = save.finish().unwrap();
    let work = storage.save_work();
    let index = work.recent[(work.completed as usize - 1) % 4]
        .selection
        .index;
    let state = store.state.lock().unwrap();
    let rows = state.registrations[before..]
        .iter()
        .filter(|batch| !batch.objects.is_empty())
        .map(|batch| batch.objects.len() + batch.signatures.len() + batch.packs.len())
        .collect();
    drop(state);
    Saved {
        store,
        outcome,
        index,
        rows,
    }
}

fn ids(saved: &Saved) -> BTreeSet<ObjectId> {
    let state = saved.store.state.lock().unwrap();
    state.objects.keys().copied().collect()
}

/// Both Saves store the same objects, with as many deltas, and they read back.
fn same_objects(import: &Saved, commit: &Saved, objects: &[FinalizedObject]) {
    assert_eq!(ids(import), ids(commit));
    assert_eq!(import.outcome.prefix_records, commit.outcome.prefix_records);
    assert_eq!(import.outcome.full_records, commit.outcome.full_records);
    for some in objects.chunks(256) {
        reads_back(&import.store, some);
    }
}

/// A Commit's Save on a handle that imported before has a Commit's bounds,
/// whether the import finished, was dropped or failed.
#[test]
fn the_next_save_of_the_handle_has_the_ordinary_bounds() {
    // 21 MB of files, then a new version of each: 16 MiB cannot keep them.
    let mut objects: Vec<_> = (0..180).map(|family| file(family, 1, 120_000)).collect();
    objects.extend((0..180).map(|family| file(family, 2, 120_000)));
    objects.extend((1_000..2_200).map(|family| file(family, 1, 200)));
    let plain = saved_where(&objects, false, true);
    assert!(plain.index.own.dropped > 0, "fixture: {:#?}", plain.index);
    let files: Vec<_> = (10_000..14_000).map(|family| file(family, 1, 90)).collect();
    for ending in ["finished", "dropped", "failed"] {
        let store = Arc::new(MemoryMetadata::default());
        store.round_trips.store(true, Relaxed);
        let storage = Storage::new(store.clone()).unwrap();
        let save = storage.begin_save().unwrap().for_import();
        if ending == "failed" {
            store.state.lock().unwrap().fail_register = Some(PersistenceError::Busy);
        }
        let accepted = files.iter().try_for_each(|file| save.accept(file.clone()));
        assert_eq!(accepted.is_err(), ending == "failed", "{ending}");
        match ending {
            "finished" => drop(save.finish().unwrap()),
            _ => drop(save),
        }
        let next = saved_by(&storage, store, &objects, false);
        assert!(next.index.own.peak_bytes <= policy::SAVE_OWN_PACK_BYTES as u64);
        assert!(next.index.own.dropped > 0, "{ending}");
        assert_eq!(
            next.index.object_bound_waves, plain.index.object_bound_waves,
            "{ending}"
        );
        // The failed one stored nothing, as before the plain one.
        if ending == "failed" {
            assert_eq!(next.rows, plain.rows, "{ending}");
        }
    }
}

/// Another writer stores more files of one publication first than one read
/// answers: the import takes the stored ones. They are located a read's worth
/// at a time, not one by one.
#[test]
fn an_import_that_loses_a_large_publication_goes_on() {
    let store = Arc::new(MemoryMetadata::default());
    store.round_trips.store(true, Relaxed);
    an_import_loses_a_large_publication(store.clone(), store.clone());
    let calls = store.calls.lock().unwrap();
    let locates = calls.iter().filter(|(name, _)| *name == "locate").count();
    assert!(locates < 100, "{locates} locates");
}

/// As above, where the stored ones stand on two or eight bases each: these are
/// located a part at a time too. This provider records no chain, as a row may
/// on PostgreSQL.
#[test]
fn an_import_that_loses_to_longer_chains_reads_them_together() {
    for (files, bases) in [(1_100, 2), (600, 8)] {
        let store = Arc::new(MemoryMetadata::default());
        store.round_trips.store(true, Relaxed);
        let (most, calls) = an_import_loses_to_files_on_bases(store.clone(), store, files, bases);
        assert!(most > 512, "fixture: {most}");
        let locate = |(name, count): (&&str, &usize)| name.starts_with("locate").then_some(*count);
        let locates: usize = calls.iter().filter_map(locate).sum();
        assert!(locates < 300, "{bases} bases, {locates} locates: {calls:?}");
    }
}

/// More than 512 KiB of other files between a file and its next version: a
/// Commit's Save has let go of the first one's bytes and publishes it early.
#[test]
fn an_import_publishes_no_base_early() {
    const LEN: usize = 60_000;
    let mut objects = Vec::new();
    for ten in 0..6 {
        for version in [1, 2] {
            objects.extend((0..10).map(|family| file(ten * 10 + family, version, LEN)));
        }
    }
    let (import, commit) = (saved(&objects, true), saved(&objects, false));
    assert_eq!(import.outcome.prefix_records, 60, "{:?}", import.outcome);
    // Two waves of 4 MiB. Each publishes its bases; its deltas go with the
    // next publication.
    assert!(import.rows.len() <= 3, "{:?}", import.rows);
    assert!(
        commit.rows.len() >= 2 * import.rows.len(),
        "fixture: {:?}",
        commit.rows
    );
    same_objects(&import, &commit, &objects);
}

/// More than 16 MiB of whole files, then a new version of each: a Commit's
/// Save without a spill reads the packs of the first ones back.
#[test]
fn an_import_reads_none_of_its_own_packs_back() {
    const LEN: usize = 120_000;
    let mut objects: Vec<_> = (0..180).map(|family| file(family, 1, LEN)).collect();
    objects.extend((0..180).map(|family| file(family, 2, LEN)));
    let (import, commit) = (saved(&objects, true), saved(&objects, false));
    assert_eq!(import.index.own.own_reads, [0; 4], "{:#?}", import.index);
    assert_eq!(import.index.own.dropped, 0);
    assert!(import.index.own.peak_bytes > policy::SAVE_OWN_PACK_BYTES as u64);
    assert!(import.index.own.peak_bytes <= policy::IMPORT_OWN_PACK_BYTES as u64);
    assert!(
        commit.index.own.own_reads[2] > 0,
        "fixture: {:#?}",
        commit.index
    );
    assert!(commit.index.own.peak_bytes <= policy::SAVE_OWN_PACK_BYTES as u64);
    assert_eq!(import.outcome.prefix_records, 180, "{:?}", import.outcome);
    same_objects(&import, &commit, &objects);
}

/// Where a publication may carry more, as on PostgreSQL, a Commit's waves are
/// that long. An import's end earlier while its files shrink to half, and only
/// its first does when they do not.
#[test]
fn a_wave_of_an_import_ends_at_its_bytes() {
    let random: Vec<_> = (0..500).map(|family| file(family, 1, 120_000)).collect();
    let text: Vec<_> = (0..500).map(|family| letters(family, 120_000)).collect();
    let waves = |objects: &[FinalizedObject], import| {
        let store = Arc::new(MemoryMetadata::default());
        store.round_trips.store(true, Relaxed);
        store.takes.store(policy::PUBLICATION_BYTES_MAX, Relaxed);
        let storage = Storage::new(store.clone()).unwrap();
        let saved = saved_by(&storage, store, objects, import);
        saved.index.byte_bound_waves
    };
    let bytes: usize = random.iter().map(FinalizedObject::canonical_len).sum();
    let ended = |bytes: u64, limit: u64| bytes / limit;
    let (bytes, first) = (bytes as u64, policy::IMPORT_BATCH_BYTES);
    let most = ended(bytes, policy::PUBLICATION_BYTES_MAX);
    assert_eq!([waves(&random, false), waves(&text, false)], [most; 2]);
    assert_eq!(waves(&text, true), ended(bytes, first));
    let rest = ended(bytes - first, policy::PUBLICATION_BYTES_MAX);
    assert_eq!(waves(&random, true), 1 + rest);
}

/// An import into a local database sends what a Commit's Save sends.
#[test]
fn an_import_without_round_trips_has_the_ordinary_bounds() {
    let mut objects: Vec<_> = (0..180).map(|family| file(family, 1, 120_000)).collect();
    objects.extend((0..180).map(|family| file(family, 2, 120_000)));
    objects.extend((1_000..3_000).map(|family| file(family, 1, 200)));
    let (import, commit) = (
        saved_where(&objects, true, false),
        saved_where(&objects, false, false),
    );
    assert_eq!(import.rows, commit.rows);
    assert!(import.index.own.peak_bytes <= policy::SAVE_OWN_PACK_BYTES as u64);
    same_objects(&import, &commit, &objects);
}

/// A full wave of new small files goes out in one publication: each brings
/// its location and a ring row, and both fit the rows one may have.
#[test]
fn a_wave_of_an_import_is_one_publication() {
    let count = 2 * policy::IMPORT_BATCH_OBJECTS;
    let objects: Vec<_> = (0..count).map(|family| file(family, 1, 300)).collect();
    let (import, commit) = (saved(&objects, true), saved(&objects, false));
    assert_eq!(import.index.object_bound_waves, 1, "{:#?}", import.index);
    assert_eq!(import.rows.len(), 2, "{:?}", import.rows);
    let limit = policy::TRANSACTION_ROW_LIMIT as usize;
    assert!(
        import.rows.iter().all(|rows| *rows <= limit),
        "{:?}",
        import.rows
    );
    let waves = count / policy::BATCH_OBJECT_LIMIT;
    assert_eq!(commit.index.object_bound_waves, waves as u64);
    same_objects(&import, &commit, &objects);
}

#[test]
fn an_import_refuses_an_object_stored_under_another_role() {
    for at in [0, 255, 256, policy::IMPORT_BATCH_OBJECTS - 1] {
        let store = Arc::new(MemoryMetadata::default());
        store.round_trips.store(true, Relaxed);
        an_import_refuses_another_role(store.clone(), store, at);
    }
}

/// Files that wait for a base not sent yet are held up to a bound
/// (`SAVE_DEFERRED_BYTES`, 1 MiB here). Past it the base goes out first, in a
/// publication of its own, so a Save never holds more of them.
#[test]
fn files_waiting_for_their_bases_are_held_up_to_the_bound() {
    let publications = |versions: u8| {
        let objects: Vec<_> = (1..=versions)
            .flat_map(|version| (0..30).map(move |family| file(family, version, 8_000)))
            .collect();
        let saved = saved(&objects, false);
        assert_eq!(saved.outcome.full_records, 30, "{:?}", saved.outcome);
        saved.rows.len()
    };
    // 120 waiting files fit, 150 do not.
    assert_eq!([publications(5), publications(6)], [2, 3]);
}

/// A file that waits for its base is compressed once: the record made before
/// its trial is the one weighed against the delta (layerfs-project#544).
#[test]
fn a_file_that_waits_for_its_base_is_encoded_once() {
    let mut objects: Vec<_> = (0..40).map(|family| file(family, 1, 8_000)).collect();
    objects.extend((0..40).map(|family| file(family, 2, 8_000)));
    for import in [false, true] {
        let store = Arc::new(MemoryMetadata::default());
        store.round_trips.store(true, Relaxed);
        let storage = Storage::new(store.clone()).unwrap();
        let saved = saved_by(&storage, store, &objects, import);
        assert_eq!(saved.outcome.prefix_records, 40, "{:?}", saved.outcome);
        let work = storage.save_work();
        let made = work.recent[(work.completed as usize - 1) % 4]
            .selection
            .stored_records;
        assert_eq!(made, 80, "import {import}");
    }
}

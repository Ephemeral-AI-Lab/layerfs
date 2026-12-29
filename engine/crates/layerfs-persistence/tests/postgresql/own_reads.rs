//! #432: a Save reads an object it made and has not sent, whose delta base it
//! sent and lost meanwhile to another session's chain at the depth cap, on a
//! real Store. A Commit's producer reads its own pages back like this.
//!
//! Needs `LAYERFS_TEST_POSTGRES_URL`; NOT_RUN without it.
use crate::chains::{decode, hinted, lists_of, noise, row, storage, url, Store};
use crate::unsettled_bases::{cap, unlike_files, version, Race, Raced, LATER};
use layerfs_content::{
    file::mapping::encode_chunk_object, FinalizedConsumer, FinalizedObject, ObjectId, ObjectRole,
};
use layerfs_storage::{
    location::LocatedObject, policy::StoragePolicy, port::PackPersistence, Storage,
};
use std::sync::Arc;

/// One captured Save: a file, more than a wave of others, a second file on the
/// first, and chunks enough that the first wave lands before the file group
/// that holds the second one is sent. Then the Save reads the second one. The
/// other session has the first one at depth `theirs`, if at all.
fn reads_its_own(tag: &str, theirs: Option<usize>, held: bool) {
    let Some(url) = url() else { return };
    crate::support::pg::amcheck::install(&url);
    let store = Store::with_policy(&url, tag, StoragePolicy::default());
    let other = store.open();
    let race = Arc::new(Race::default());
    *race.before.lock().unwrap() = Some(Box::new(move || {
        let Some(depth) = theirs else { return };
        let theirs = storage(&other);
        let mut last: Option<FinalizedObject> = None;
        for at in cap() - depth..=cap() {
            let mut object = version(at);
            if let Some(last) = &last {
                object = hinted(object, last);
            }
            last = Some(object.clone());
            crate::chains::save(&theirs, vec![object]);
        }
    }));
    let mine = Storage::new(Arc::new(Raced {
        inner: store.handles.storage.clone(),
        race: race.clone(),
    }))
    .unwrap();
    let base = version(cap());
    let own = hinted(version(cap() + 1), &base);
    let mut objects = vec![base.clone()];
    objects.extend(unlike_files(0..LATER as u64));
    objects.push(own.clone());
    objects.extend((0..650).map(|seed| {
        let bytes = encode_chunk_object(&noise(seed + 5_000, 32 * 1024)).unwrap();
        FinalizedObject::new(ObjectRole::Chunk, bytes).unwrap()
    }));
    // The first wave is in flight until the Save was handed the second file.
    let place = LATER + 1;
    assert_eq!(objects[place].id(), own.id());
    race.until(place);
    let save = mine.begin_save().unwrap();
    let mut sink = save.captured_sink();
    for object in &objects {
        race.gives();
        assert!(
            sink.accept(object.clone()).is_ok(),
            "{:?}",
            save.take_failure()
        );
    }
    race.assert_reached(place);
    let mut rows = Vec::<LocatedObject>::new();
    let session = store.open();
    session
        .storage
        .locate(&[base.id(), own.id()], &mut rows)
        .unwrap();
    let stored = |id: ObjectId| rows.iter().any(|row| row.location.object_id == id);
    println!(
        "READ {tag}: base stored {}, own object stored {}",
        stored(base.id()),
        stored(own.id())
    );
    assert!(stored(base.id()) && !stored(own.id()), "fixture");
    let read = save.read_objects(&[own.id()]);
    println!("READ {tag}: {:?}", read.as_ref().map(|_| "bytes"));
    let read = read.expect("a read of the Save's own object");
    assert_eq!(read[0], own.canonical());
    match held {
        true => drop(
            save.finish_prepared()
                .unwrap()
                .publish_captured_overflow()
                .unwrap(),
        ),
        false => drop(save.finish().unwrap()),
    }
    // By the records themselves, not by the Save's counters or the lists.
    let depth = |object: &FinalizedObject| {
        let pack = row(&store, object.id()).location.pack_id;
        let mut chain = lists_of(&store, &[object.id()]);
        decode(pack, &chain.remove(&object.id()).unwrap().1).len()
    };
    let (base_depth, own_depth) = (depth(&base), depth(&own));
    println!("READ {tag}: base depth {base_depth}, own depth {own_depth}");
    assert_eq!(base_depth, theirs.unwrap_or(0));
    assert_eq!(
        own_depth,
        (base_depth + 1) % (cap() + 1),
        "whole at the cap"
    );
    let reader = Storage::new(store.open().storage.clone()).unwrap();
    for object in &objects {
        let read = reader
            .reader()
            .unwrap()
            .read_objects(&[object.id()])
            .unwrap();
        assert!(read[0] == object.canonical(), "other bytes");
    }
    // What `layerfs store verify` reads: every record, list and place.
    let mut found = Vec::new();
    let seen = &mut |seen| found.push(format!("{seen:?}"));
    store.handles.diagnose(Default::default(), seen).unwrap();
    found.retain(|seen| !seen.contains("outcome: Pass") && !seen.contains("outcome: Skipped"));
    assert!(found.is_empty(), "{found:?}");
}

#[test]
fn a_save_reads_its_own_file_whose_base_lost() {
    reads_its_own("own_read_lost", Some(cap()), false);
}

/// The same, kept on the winner, one level below the cap.
#[test]
fn a_save_reads_its_own_file_kept_on_the_winner() {
    reads_its_own("own_read_below", Some(cap() - 1), false);
}

/// The last publication is sent by the Save's caller.
#[test]
fn a_save_reads_its_own_file_before_a_held_tail() {
    reads_its_own("own_read_tail", Some(cap()), true);
    reads_its_own("own_read_tail_below", Some(cap() - 1), true);
}

#[test]
fn a_save_reads_its_own_file_with_one_writer() {
    reads_its_own("own_read_alone", None, false);
}

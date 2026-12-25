//! Where the base of a noted record can lose, from the choice of the record to
//! its send (`save/publish/unsettled.rs`), one fixed order each. At each point
//! the winner lies so deep that the record still fits on it, or at the cap.
//! What is stored is asked of the records: the depth of the chain below each,
//! and that each reads back on a handle of its own.
use crate::overlapped_waves::{payloads, Peered, Step};
use crate::own_records::{handled, sent_depths, stored_depth};
use crate::unsettled_bases::{
    all_read_back, cap, chain, chunk, empty, on, other_stores, unlike_chunks, version,
};
use crate::unsettled_pages::leaf;
use crate::unsettled_restore::medium;
use layerfs_content::{FinalizedConsumer, FinalizedObject};
use layerfs_storage::{port::PackPersistence, Storage};
use std::time::{Duration, Instant};

/// Where the noted file is when the Save learns that its base lost.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Point {
    /// Not chosen yet: the wave of its base ended, and the Save has not asked.
    BeforeTheChoice,
    /// In its open group: a chunk's send lands the wave.
    Open,
    /// In a sealed group that waits for its pack: the same.
    Queued,
    /// In a ready pack, behind a chunk of the same send, whose base lands it.
    BehindAnother,
    /// In a ready pack: its own send lands the wave.
    ItsOwnSend,
    /// In its open group: a leaf waits for its base in the same wave.
    ALeafWaits,
    /// In the last publication, which the Save's caller sends.
    HeldTail,
}

/// What the other writer has.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Theirs {
    /// The base, that many levels below the cap.
    Below(usize),
    /// The same, and the noted file itself before it is sent.
    TheFileToo(usize),
    /// Nothing: the base wins.
    Nothing,
}

fn at(point: Point, theirs: Theirs) {
    let store = empty();
    let (handle, script) = Peered::new(store.clone());
    script.steps.lock().unwrap().push_back(Step::Gate);
    let storage = Storage::new(handle).unwrap();
    let depth = match theirs {
        Theirs::Below(below) | Theirs::TheFileToo(below) => cap() - below,
        Theirs::Nothing => cap(),
    };
    let base = version(depth);
    let file = on(version(depth + 1), &base);
    if let Theirs::TheFileToo(_) = theirs {
        let theirs = vec![file.clone()];
        script.rivals.lock().unwrap().insert(file.id(), theirs);
    }
    let edit = on(chunk(21), &chunk(20));

    let mut files = payloads(400, 0).into_iter();
    let mut chunks = unlike_chunks(64, 1_500).into_iter();
    let mut objects = Vec::new();
    let save = storage.begin_save().unwrap();
    let mut wave = vec![base.clone(), chunk(20), leaf(0, 0)];
    // They seal the groups of the chunk and the leaf.
    wave.extend((1..=200).map(|nth| leaf(nth, 0)));
    wave.extend(unlike_chunks(0, 32));
    handled(&save, &mut objects, &mut files, wave).unwrap();
    if theirs != Theirs::Nothing {
        other_stores(&store, &chain(depth));
    }
    script.open();
    if point == Point::BeforeTheChoice {
        let (started, mut row) = (Instant::now(), Vec::new());
        while row.is_empty() {
            assert!(started.elapsed() < Duration::from_secs(10), "not stored");
            std::thread::sleep(Duration::from_millis(2));
            store.locate(&[chunk(20).id()], &mut row).unwrap();
        }
    }
    let mut wave = vec![file.clone()];
    match point {
        Point::BeforeTheChoice | Point::ItsOwnSend => {
            handled(&save, &mut objects, &mut files, wave).unwrap();
        }
        Point::BehindAnother => {
            wave.insert(0, edit.clone());
            wave.splice(1..1, chunks.by_ref().take(20));
            handled(&save, &mut objects, &mut files, wave).unwrap();
        }
        Point::Open | Point::Queued | Point::ALeafWaits => {
            if point == Point::Queued {
                // Both do not fit in one group.
                wave.extend(medium(0, 1));
            }
            wave.push(match point {
                Point::ALeafWaits => on(leaf(0, 1), &leaf(0, 0)),
                _ => edit.clone(),
            });
            handled(&save, &mut objects, &mut chunks, wave).unwrap();
        }
        Point::HeldTail => {
            objects.push(file.clone());
            assert!(save.captured_sink().accept(file.clone()).is_ok());
        }
    }
    let outcome = match point {
        Point::HeldTail => save.finish_prepared().unwrap().publish().unwrap(),
        _ => {
            for _ in 0..2 {
                handled(&save, &mut objects, &mut files, Vec::new()).unwrap();
            }
            save.finish().unwrap()
        }
    };
    assert!(!script.timed_out(), "the wave was released by an event");
    all_read_back(&store, &objects);

    let noted = storage.save_work().recent[0].selection.index.unsettled;
    // The publication of this Save that carried an object.
    let sent_in = |object: &FinalizedObject| {
        let state = store.state.lock().unwrap();
        let carries = |batch: &layerfs_storage::port::Publication| {
            batch.objects.iter().any(|row| row.object_id == object.id())
        };
        state.registrations.iter().rposition(carries)
    };
    // The place it named for its base when it was sent, and the base's row.
    let (named, row) = {
        let state = store.state.lock().unwrap();
        let mut named = None;
        for batch in &state.registrations {
            let at = batch
                .objects
                .iter()
                .position(|row| row.object_id == file.id());
            if let Some(at) = at {
                named = batch.bases[at];
            }
        }
        let row = &state.objects[&base.id()];
        (named, (row.pack_id, row.group_number, row.record_number))
    };
    let stored = stored_depth(&store, file.id());
    let sent = sent_depths(&store, file.id());
    println!(
        "POINT {point:?} {theirs:?}: noted {noted:?}, depth {stored}, sent {sent:?} in {:?}, the edit in {:?}",
        sent_in(&file),
        sent_in(&edit),
    );
    match point {
        Point::Open | Point::Queued => {
            assert!(sent_in(&file) > sent_in(&edit), "fixture: sent before it");
        }
        Point::BehindAnother => assert_eq!(sent_in(&file), sent_in(&edit), "fixture"),
        _ => {}
    }
    let (as_sent, again, lost) = match theirs {
        Theirs::Nothing => (1, 0, 0),
        Theirs::Below(0) => (0, 1, 1),
        Theirs::Below(_) => (depth + 1, 0, 1),
        Theirs::TheFileToo(0) => (0, 1, 2),
        Theirs::TheFileToo(_) => (depth + 1, 0, 2),
    };
    assert!(noted[0] >= 1, "fixture: the file was not noted");
    assert_eq!(noted[2], again, "stored again: {noted:?}");
    assert_eq!(script.lost.lock().unwrap().len(), lost, "lost");
    assert_eq!(outcome.reused, lost as u64, "found stored, not lost");
    assert_eq!(sent.last(), Some(&as_sent), "the depth sent");
    assert_eq!(named, (as_sent > 0).then_some(row), "the place of its base");
    match theirs {
        Theirs::TheFileToo(_) => assert!(stored <= cap(), "past the cap"),
        _ => assert_eq!(stored, as_sent, "stored at another depth than sent"),
    }
}

macro_rules! points {
    ($($name:ident: $point:ident;)*) => { $(mod $name {
        use super::*;
        #[test]
        fn a_winner_below_the_cap() { at(Point::$point, Theirs::Below(1)); }
        #[test]
        fn a_winner_at_the_cap() { at(Point::$point, Theirs::Below(0)); }
        #[test]
        fn the_base_wins() { at(Point::$point, Theirs::Nothing); }
    })* };
}
points! {
    before_the_choice: BeforeTheChoice;
    in_an_open_group: Open;
    in_a_queued_group: Queued;
    behind_another_record: BehindAnother;
    at_its_own_send: ItsOwnSend;
    while_a_leaf_waits: ALeafWaits;
    in_a_held_tail: HeldTail;
}

/// The other writer has the noted file too: this Save's row is not stored, and
/// its base's place refuses nothing.
#[test]
fn the_noted_file_loses_too() {
    at(Point::ItsOwnSend, Theirs::TheFileToo(1));
    at(Point::ItsOwnSend, Theirs::TheFileToo(0));
}

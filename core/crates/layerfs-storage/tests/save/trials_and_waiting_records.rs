//! Chunk trials prepared ahead (#433) while records of the same Save wait to
//! be sent (#432). Such a record is checked, and stored again whole where a
//! reader would refuse it, only at an admission, and no landing tells of that.
//! What is stored must not depend on whether trials were made: each case ends
//! as it does without encode workers, which one CPU shows.
//!
//! The Save makes a root and has not sent it. Another writer stores the root
//! whole and a chain on it to the cap; the last chunk is declared on the top of
//! that chain, so its base is the root. A leaf waits for its base before that,
//! which lands the wave in flight, and what was prepared is dropped; the last
//! chunk is the first to be looked at then, before the next admission.
use crate::overlapped_waves::{payloads, Peered, Step};
use crate::own_records::handled;
use crate::trials_ahead::{chunk as declared, chunk_bytes};
use crate::unsettled_bases::{
    all_read_back, chunk, chunk_cap, empty, on, other_stores, unlike_chunks,
};
use crate::unsettled_pages::leaf;
use layerfs_content::FinalizedObject;
use layerfs_storage::Storage;

/// As many trials as are held at once, so that the chunk after them is looked
/// at only when they are gone.
const HELD: u64 = 16;

/// What the other writer has of the root's own base, which this Save sent.
#[derive(Clone, Copy, Debug)]
enum Base {
    /// Nothing: it wins.
    Wins,
    /// It loses to a record on the root itself.
    OnTheRoot,
    /// It loses to a chain at the cap: the root on it is one past it.
    AtTheCap,
}

/// Where the root is stored in the end, and the last chunk: on what.
fn ends(base_ends: Base, seal: usize, between: usize) -> Result<String, String> {
    let cap = chunk_cap();
    let store = empty();
    let (root, base) = (chunk(1), chunk(20 + cap));
    let mut theirs = vec![root.clone()];
    for at in 2..=cap + 1 {
        theirs.push(on(chunk(at), theirs.last().unwrap()));
    }
    let late = on(chunk(cap + 2), theirs.last().unwrap());
    let guards: Vec<_> = (0..HELD)
        .map(|n| declared(&chunk_bytes(n, 0), None))
        .collect();
    other_stores(&store, &guards);

    let (handle, script) = Peered::new(store.clone());
    script.steps.lock().unwrap().push_back(Step::Gate);
    let storage = Storage::new(handle).unwrap();
    let mut files = payloads(400, 0).into_iter();
    let mut objects = Vec::new();
    let save = storage.begin_save().unwrap();
    let ended = (|| {
        let mut wave = vec![base.clone(), leaf(0, 0)];
        wave.extend((1..=200).map(|nth| leaf(nth, 0)));
        wave.extend(unlike_chunks(0, 32));
        handled(&save, &mut objects, &mut files, wave)?;
        handled(
            &save,
            &mut objects,
            &mut files,
            vec![on(root.clone(), &base)],
        )?;
        match base_ends {
            Base::Wins => {}
            Base::OnTheRoot => {
                other_stores(&store, &[root.clone(), on(base.clone(), &root)]);
            }
            Base::AtTheCap => {
                let mut deep = vec![chunk(20)];
                for at in 21..=20 + cap {
                    deep.push(on(chunk(at), deep.last().unwrap()));
                }
                other_stores(&store, &deep);
            }
        }
        other_stores(&store, &theirs);
        script.open();
        let mut wave = unlike_chunks(32, seal);
        wave.push(on(leaf(0, 1), &leaf(0, 0)));
        for (n, guard) in (0..).zip(&guards) {
            wave.push(declared(&chunk_bytes(n, 1), Some(guard.id())));
        }
        wave.extend(unlike_chunks(200, between));
        wave.push(late.clone());
        wave.extend(unlike_chunks(300, 20));
        handled(&save, &mut objects, &mut files, wave)
    })();
    script.open();
    ended?;
    save.finish().map_err(|error| format!("{error:?}"))?;
    assert!(!script.timed_out(), "the wave was released by an event");
    let lost = script.lost.lock().unwrap().contains(&base.id());
    assert_eq!(lost, !matches!(base_ends, Base::Wins), "fixture");
    all_read_back(&store, &objects);
    let state = store.state.lock().unwrap();
    let based = |object: &FinalizedObject| match state.objects[&object.id()].base {
        Some(id) if id == root.id() => "on the root",
        Some(_) => "on another",
        None => "whole",
    };
    let index = storage.save_work().recent[0].selection.index;
    println!(
        "WAITING {base_ends:?} seal {seal} between {between}: unsettled {:?}, trials {} by workers, {} by the Save, {} unused",
        index.unsettled, index.trials_by_workers, index.trials_by_save, index.trials_unused
    );
    // Without encode workers (one CPU) none is prepared.
    if std::thread::available_parallelism().map_or(1, usize::from) > 3 {
        let made = index.trials_by_workers + index.trials_by_save + index.trials_unused;
        assert!(made >= HELD, "fixture: {made} trials prepared");
        let dropped = index.trials_unused > 0;
        assert!(dropped || !lost, "fixture: no trial was dropped");
    }
    Ok(format!("root {}, late {}", based(&root), based(&late)))
}

/// Chunks that seal the root's group before the leaf, and chunks between it and
/// the last one, which may seal it then.
const CASES: [(usize, usize); 6] = [(0, 0), (0, 30), (20, 0), (20, 30), (40, 0), (70, 20)];

fn all(base: Base) {
    let ends = CASES.map(|(seal, between)| {
        let ended = ends(base, seal, between);
        println!("CASE {base:?} seal {seal} between {between}: {ended:?}");
        (seal + between, ended)
    });
    for (chunks, ended) in ends {
        // With none, the root still waits in its open group when the last
        // chunk is admitted: it is no base then.
        let expected = match chunks {
            0 => "root whole, late whole",
            _ => "root whole, late on the root",
        };
        assert_eq!(ended.as_deref(), Ok(expected));
    }
}

/// The root's own base won, and the root waits in its open group, where it is
/// no base; it may be sealed before the last chunk is admitted.
#[test]
fn a_chunk_is_judged_on_a_root_as_it_waits_at_its_own_admission() {
    all(Base::Wins);
}

/// The root's record is on itself until it is stored again. Two parts keep a
/// trial from that: it is not kept, and storing a record again drops all.
#[test]
fn a_chunk_is_not_refused_for_a_root_that_a_leafs_wait_shows_to_be_lost() {
    all(Base::OnTheRoot);
}

/// The root's record is one past the cap until it is stored again: what the
/// walk of a trial counted for it before is forgotten.
#[test]
fn a_chunk_is_rebased_to_a_root_past_the_cap_that_was_stored_again() {
    all(Base::AtTheCap);
}

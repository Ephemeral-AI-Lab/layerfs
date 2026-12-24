//! An object is chosen as a delta on one whose wave is in flight, and that wave
//! loses it to another writer. The Save chooses on the winner, or carries the
//! winner's place: it is never refused for a place it could have seen.
//!
//! In each race the other writer stores the base, at the depth given, just
//! before the Save's first wave reaches the server. With `late`, all this Save
//! made lands once more between each choice and its check.
//!
//! `to_a_short_chain…` are controls: they pass without the fix of #1439 too.
use super::*;
use crate::unsettled_bases::{checks, kept, Race, Raced};

/// Where the other writer's pack ids begin.
const THEIRS: usize = 5_000;

#[derive(Clone, Copy, PartialEq)]
enum Checks {
    On,
    /// Selection's are off: it builds on the record in flight, and only the
    /// check at the push and the statement are left.
    LastAlone,
}
fn a_base_loses(kind: usize, size: Size, theirs: usize, on: Checks, late: bool) {
    let Some(url) = url() else { return };
    KIND.set(kind);
    sized(size, || {
        let last = on == Checks::LastAlone;
        let tag = format!("sl_lost_{kind}_{size:?}_{theirs}_{last}_{late}").to_lowercase();
        let deep = with_base(&url, &format!("{tag}_deep"), THEIRS, theirs);
        let store = Store::with_policy(&url, &tag, StoragePolicy::default());
        if size == Size::Full {
            assert_too_heavy(&deep);
        }
        let race = Arc::new(Race::default());
        let mut other = store.admin();
        *race.before.lock().unwrap() = Some(Box::new(move || {
            let copy = |table| format!("INSERT INTO {table} SELECT * FROM {}.{table};", deep.name);
            let tables = ["pack", "inode_value_block", "object_location"].map(copy);
            let sql = format!("BEGIN;{}COMMIT", tables.concat());
            other.batch_execute(&sql).unwrap();
        }));
        let mine = Storage::new(Arc::new(Raced {
            inner: store.handles.storage.clone(),
            race: race.clone(),
        }))
        .unwrap();
        let run = || {
            checks(&mine, on == Checks::On);
            let save = mine.begin_save().unwrap();
            // Enough of the kind to fill its packs, so that the base is sent.
            let mut objects = vec![version(BASE)];
            objects.extend((0..150).map(|nth| page(kind, 5_000 + nth, 0)));
            let noise =
                |seed: u64| crate::chains::whole(&crate::chains::noise(seed + 31, 128 * 1024 - 1));
            objects.extend((0..400).map(noise));
            // It comes when the first wave is in flight.
            objects.insert(310, on_the_last(CHILD));
            let mut sink = save.captured_sink();
            for object in objects {
                if sink.accept(object).is_err() {
                    return Err(save.take_failure().unwrap());
                }
            }
            save.finish()
        };
        let ended = std::cell::RefCell::new(None);
        match late {
            true => kept(|| drop(ended.replace(Some(run())))),
            false => drop(ended.replace(Some(run()))),
        }
        let ended = ended.take().unwrap();
        if theirs == LONGEST {
            // The winner of an object is read, and nobody can read this one.
            // No build stores one now. The same Save made again finds it stored.
            let refused = ended.expect_err("the winner was not read").to_string();
            assert!(refused.contains("chain depth"), "{refused}");
            run().unwrap_or_else(|error| panic!("refused again: {error}"));
        } else {
            ended.unwrap_or_else(|error| panic!("refused: {error}"));
        }
        let base = row(&store, version(BASE).id()).location;
        assert!(base.pack_id > THEIRS as i64, "the base was not lost");
        assert_eq!(lengths(&store, BASE).1, theirs);
        let (_, depth) = lengths(&store, CHILD);
        println!("LOST {} on {theirs}: {depth}", name_of(kind));
        assert!(depth <= cap());
        if theirs == LONGEST {
            assert!(depth <= 1, "whole, or on the root");
        }
        read_back(&store, CHILD, CHILD);
        if theirs == LONGEST {
            // The Commit made again took the winner as it is, unread. Without
            // the lists nobody reads it, as on every build.
            let fresh = Storage::new(store.open().storage.clone()).unwrap();
            let read = fresh.reader().unwrap().read_objects(&[version(BASE).id()]);
            let refused = read.expect_err("the winner reads").to_string();
            assert!(refused.contains("chain depth"), "{refused}");
        }
    });
}
macro_rules! lost { ($($name:ident: $kind:expr;)*) => { $(mod $name {
    use super::*;
    #[test] fn to_a_short_chain() { a_base_loses($kind, Size::Cut, 2, Checks::On, false); }
    #[test] fn to_a_short_chain_landing_late() { a_base_loses($kind, Size::Cut, 2, Checks::On, true); }
    #[test] fn to_a_chain_at_the_cap() { a_base_loses($kind, Size::Cut, cap_of($kind), Checks::On, true); }
    #[test] fn to_a_chain_past_the_longest() { a_base_loses($kind, Size::Small, LONGEST, Checks::On, true); }
})* } }
lost! { file: 0; chunk: 2; directory_leaf: 5; directory_branch: 6; extent_leaf: 7; extent_branch: 8; inode_branch: 9; inode_leaf: 10; }
// Not a chunk or an extent page: no chain of them within the cap is that heavy.
macro_rules! heavy { ($($name:ident: $kind:expr;)*) => { $(
    #[test] fn $name() { a_base_loses($kind, Size::Full, heavy_below($kind), Checks::On, true); }
)* } }
heavy! { a_file_to_a_chain_full_of_bytes: 1; a_directory_leaf_to_a_chain_full_of_bytes: 5; a_directory_branch_to_a_chain_full_of_bytes: 6; an_inode_branch_to_a_chain_full_of_bytes: 9; an_inode_leaf_to_a_chain_full_of_bytes: 11; }

/// What seed 52 of the random races met: the choice was made on the record in
/// flight and kept across its landing. The winner's chain is short, so the
/// child is as good on it, and must not be refused for the place of the lost one.
#[test]
fn a_choice_kept_across_the_landing_of_a_file() {
    a_base_loses(0, Size::Cut, 2, Checks::LastAlone, true);
}
#[test]
fn a_choice_kept_across_the_landing_of_a_chunk() {
    a_base_loses(2, Size::Cut, 2, Checks::LastAlone, true);
}
#[test]
fn a_choice_kept_across_the_landing_of_a_page() {
    a_base_loses(5, Size::Cut, 2, Checks::LastAlone, true);
}

/// The child's list is short, its rows are at the cap. In the middle of a Save
/// that has lost an object, a reader of the same handle takes the base's place
/// from the list. The Save chooses and checks its next records on the rows all
/// the same: on that place it would count a chain of one.
#[test]
fn a_reader_in_the_middle_of_a_save_leaves_it_the_rows() {
    let Some(url) = url() else { return };
    KIND.set(0);
    let store = a_list_of_another_chain(&url, "sl_between", 0, cap() - 1);
    let race = Arc::new(Race::default());
    let other = store.open();
    // Made here: the kind belongs to this thread.
    let lost = page(5, 900, 0);
    let theirs_too = lost.clone();
    *race.before.lock().unwrap() = Some(Box::new(move || {
        let theirs = Storage::new(other.storage.clone()).unwrap();
        crate::chains::save(&theirs, vec![theirs_too]);
    }));
    let mine = Storage::new(Arc::new(Raced {
        inner: store.handles.storage.clone(),
        race: race.clone(),
    }))
    .unwrap();
    let save = mine.begin_save().unwrap();
    // Enough of the page's kind to fill a pack, so that it is sent.
    let mut objects = vec![lost];
    objects.extend((0..150).map(|nth| page(5, 5_000 + nth, 0)));
    let noise = |seed: u64| crate::chains::whole(&crate::chains::noise(seed + 31, 128 * 1024 - 1));
    objects.extend((0..400).map(noise));
    let mut sink = save.captured_sink();
    for object in objects {
        assert!(sink.accept(object).is_ok(), "{:?}", save.take_failure());
    }
    let child = version(CHILD);
    let before = mine.diagnostics();
    let read = mine.reader().unwrap().read_objects(&[child.id()]).unwrap();
    assert!(read[0] == child.canonical());
    let after = mine.diagnostics();
    let bound = after.chain_hinted_bases - before.chain_hinted_bases;
    println!("BETWEEN {bound} places bound");
    assert!(bound > 0, "the reader took no place from the list");
    assert_eq!(after.chain_hint_stale, 0);
    // Both on the child, in two waves.
    let mut objects = vec![on_the_last(CHILD + 1)];
    objects.extend((400..530).map(noise));
    objects.push(hinted(version(CHILD + 2), &version(CHILD)));
    for object in objects {
        assert!(sink.accept(object).is_ok(), "{:?}", save.take_failure());
    }
    let ended = save.finish();
    let ended = ended.unwrap_or_else(|error| panic!("refused: {error}"));
    assert_eq!(ended.reused, 1, "the page was not lost");
    for at in [CHILD + 1, CHILD + 2] {
        let (_, depth) = lengths(&store, at);
        println!("BETWEEN version {at} at depth {depth}");
        assert!(depth <= cap(), "version {at} is {depth} deep");
    }
    read_back(&store, CHILD, CHILD + 2);
}

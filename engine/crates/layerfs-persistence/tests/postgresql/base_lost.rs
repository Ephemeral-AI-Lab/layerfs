//! An object is chosen as a delta on one whose wave is in flight, and that wave
//! loses it to another writer. The Save chooses on the winner, or carries the
//! winner's place: it is never refused for a place it could have seen.
//!
//! In each race the other writer stores the base, at the depth given, just
//! before the Save's first wave reaches the server. With `late`, all this Save
//! made lands once more between each choice and its check.
//!
//! The first way `to_a_short_chain` is a control: it passes without the fix of
//! #1439 too.
use super::*;

/// Where the other writer's pack ids begin.
const THEIRS: usize = 5_000;

/// What the Save under test does of its own.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Checks {
    On,
    /// Selection's are off: it builds on the record in flight, and only the
    /// check at the push and the statement are left.
    LastAlone,
}
/// The races of each of `kinds` in turn, for each way, on one Store that is
/// empty before each. The other writer has the base `theirs()` deltas deep.
fn a_base_loses(
    tag: &str,
    kinds: &[usize],
    size: Size,
    theirs: impl Fn() -> usize,
    ways: &[(Checks, bool)],
) {
    let Some(url) = url() else { return };
    sized(size, || {
        let deep = with_base(&url, &format!("{tag}_deep"), THEIRS, kinds, &theirs);
        let store = Store::with_policy(&url, tag, StoragePolicy::default());
        for &(on, late) in ways {
            each(kinds, |_| {
                empty(&mut store.observe());
                a_race(&deep, &store, theirs(), on, late);
            });
        }
    });
}
fn a_race(deep: &Store, store: &Store, theirs: usize, on: Checks, late: bool) {
    let kind = KIND.get();
    println!("CASE {} on {theirs}, {on:?}, late {late}", name_of(kind));
    if SIZE.get() == Size::Full {
        assert_too_heavy(deep);
    }
    let race = Arc::new(Race::default());
    let (mut other, from) = (store.admin(), deep.name.clone());
    *race.before.lock().unwrap() = Some(Box::new(move || {
        other.batch_execute("BEGIN").unwrap();
        add_rows(&mut other, &from);
        other.batch_execute("COMMIT").unwrap();
    }));
    let mine = Storage::new(Arc::new(Raced {
        inner: store.open().storage.clone(),
        race: race.clone(),
    }))
    .unwrap();
    let held_for = std::cell::Cell::new(0);
    let run = || {
        checks(&mine, on == Checks::On);
        let save = mine.begin_save().unwrap();
        // Enough of the kind to fill its packs, so that the base is sent. Of
        // large files a few do, and more would fill waves of their own.
        let fillers = if kind == 1 { 8 } else { FILLERS };
        let mut objects = vec![version(BASE)];
        objects.extend((0..fillers).map(|nth| page(kind, 5_000 + nth, 0)));
        // The child comes when the first wave is in flight.
        let later = objects.len() + LATER;
        objects.extend(unlike());
        objects.insert(later, on_the_last(CHILD));
        race.until(later);
        held_for.set(later);
        let mut sink = save.captured_sink();
        for object in objects {
            race.gives();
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
    // The base was in flight when the child came.
    race.assert_reached(held_for.get());
    if theirs == LONGEST {
        // The winner of an object is read, and nobody can read this one.
        // No build stores one now. The same Save made again finds it stored.
        let refused = ended.expect_err("the winner was not read").to_string();
        assert!(refused.contains("chain depth"), "{refused}");
        run().unwrap_or_else(|error| panic!("refused again: {error}"));
    } else {
        ended.unwrap_or_else(|error| panic!("refused: {error}"));
    }
    let base = row(store, version(BASE).id()).location;
    assert!(base.pack_id > THEIRS as i64, "the base was not lost");
    assert_eq!(lengths(store, BASE).1, theirs);
    let (_, depth) = lengths(store, CHILD);
    println!("LOST {} on {theirs}: {depth}", name_of(kind));
    assert!(depth <= cap());
    if theirs == LONGEST {
        assert!(depth <= 1, "whole, or on the root");
    }
    read_back(store, &[kind], CHILD, CHILD);
    if theirs == LONGEST {
        // The Commit made again took the winner as it is, unread. Without
        // the lists nobody reads it, as on every build.
        let refused = read(store, version(BASE).id());
        let refused = refused.expect_err("the winner reads").to_string();
        assert!(refused.contains("chain depth"), "{refused}");
    }
}
const LATE: [(Checks, bool); 1] = [(Checks::On, true)];
#[test]
fn to_a_short_chain() {
    let ways = [(Checks::On, false), (Checks::On, true)];
    a_base_loses("sl_lost_short", &WITH_LEAF, Size::Cut, || 2, &ways);
}
#[test]
fn to_a_chain_at_the_cap() {
    a_base_loses("sl_lost_cap", &WITH_LEAF, Size::Cut, cap, &LATE);
}
#[test]
fn to_a_chain_past_the_longest() {
    let longest = || LONGEST;
    a_base_loses("sl_lost_long", &WITH_LEAF, Size::Small, longest, &LATE);
}
/// Not a chunk or an extent page: no chain of them within the cap is that heavy.
#[test]
fn to_a_chain_full_of_bytes() {
    let heavy = || heavy_below(KIND.get());
    a_base_loses("sl_lost_heavy", &HEAVY, Size::Full, heavy, &LATE);
}
/// What seed 52 of the random races met: the choice was made on the record in
/// flight and kept across its landing. The winner's chain is short, so the
/// child is as good on it, and must not be refused for the place of the lost one.
#[test]
fn a_choice_kept_across_the_landing() {
    let ways = [(Checks::LastAlone, true)];
    a_base_loses("sl_lost_kept", &[0, 2, 5], Size::Cut, || 2, &ways);
}

/// The child's list is short, its rows are at the cap. In the middle of a Save
/// that has lost an object, a reader of the same handle takes the base's place
/// from the list. The Save chooses and checks its next records on the rows all
/// the same: on that place it would count a chain of one.
#[test]
fn a_reader_in_the_middle_of_a_save_leaves_it_the_rows() {
    let Some(url) = url() else { return };
    KIND.set(0);
    let store = a_list_of_another_chain(&url, "sl_between", &[0], || [0, cap() - 1]);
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
    objects.extend((0..FILLERS).map(|nth| page(5, 5_000 + nth, 0)));
    objects.extend(unlike());
    let mut sink = save.captured_sink();
    for object in objects {
        race.gives();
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
    objects.extend(unlike_files(100..100 + LATER as u64));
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
    read_back(&store, &[0], CHILD, CHILD + 2);
}

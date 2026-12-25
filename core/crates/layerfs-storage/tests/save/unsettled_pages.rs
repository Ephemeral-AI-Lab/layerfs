//! A metadata page's or inode leaf's program is made on a stored chain only
//! (#1439): the declared base, and every object below it, may be this Save's
//! own, unsent or in flight, while another writer stores it on another chain.
//! The tests of a base in flight fail without the wait where a program would
//! win (`save/select/pooled.rs`) or the check before the page is sent
//! (`save/publish/unsettled.rs`); the last ones pin what one writer alone
//! stores.
use crate::unsettled_bases::{
    a_later_wave_loses_too, all_read_back, empty, first_wave_loses, noted_as_first_wave_loses, on,
    other_stores,
};
use crate::{metadata::MemoryMetadata, overlapped_waves::payloads, support};
use layerfs_content::{
    inode_leaf::{encode_inode_value, InodeKind, InodeLeaf, InodeLeafRow, InodeValue},
    object::{
        encode_bytes_object,
        inode_leaf::{InodeMetadata, LEAF_ROW_BYTES},
    },
    FinalizedObject, ObjectId, ObjectRole,
};
use layerfs_storage::Storage;
use std::sync::Arc;

/// The default policy's metadata chain depth cap.
const CAP: u64 = 8;

/// Version `at` of page or leaf `nth`, each a small edit of the one before.
type Page = fn(nth: u64, at: u64) -> FinalizedObject;

/// 2,000 bytes unlike any other page's: a program's size depends on bytes
/// alone.
fn noise_page(role: ObjectRole, nth: u64, at: u64) -> FinalizedObject {
    let nth = nth as usize;
    let mut bytes = support::noise(2_000 * (nth + 1)).split_off(2_000 * nth);
    for edit in 0..at as usize {
        bytes[100 + edit * 90..][..8].copy_from_slice(&(edit as u64 + 1).to_le_bytes());
    }
    FinalizedObject::new(role, encode_bytes_object(&bytes).unwrap()).unwrap()
}

pub(crate) fn directory(nth: u64, at: u64) -> FinalizedObject {
    noise_page(ObjectRole::DirectoryLeaf, nth, at)
}

fn extent(nth: u64, at: u64) -> FinalizedObject {
    noise_page(ObjectRole::ExtentLeaf, nth, at)
}

/// The `nth` leaf of 64 rows; its first `rewritten` values are new.
pub(crate) fn leaf(nth: u64, rewritten: u64) -> FinalizedObject {
    let rows: Vec<_> = (1..=64_u64)
        .map(|row| (row, nth * 64 + row))
        .map(|(row, serial)| InodeLeafRow {
            serial,
            value: encode_inode_value(InodeValue {
                kind: InodeKind::RegularFile,
                namespace_ref_count: 1,
                content_root: ObjectId::for_bytes(
                    format!("{serial} {}", row <= rewritten).as_bytes(),
                ),
                metadata_root: InodeMetadata::Root(ObjectId::for_bytes(b"metadata")),
            }),
        })
        .collect();
    let subtree_bytes = rows.len() as u64 * LEAF_ROW_BYTES as u64;
    let canonical = InodeLeaf {
        subtree_bytes,
        rows,
    }
    .encode()
    .unwrap();
    FinalizedObject::new(ObjectRole::InodeLeaf, canonical).unwrap()
}

/// Versions `from..=to` of page 0, each declared on the one before it; the
/// first declares nothing.
fn chain(page: Page, from: u64, to: u64) -> Vec<FinalizedObject> {
    let mut objects = vec![page(0, from)];
    for at in from + 1..=to {
        objects.push(on(page(0, at), objects.last().unwrap()));
    }
    objects
}

/// `base` in flight in this Save's first wave while another writer stores
/// `theirs`; then this Save makes `late`. Every object reads back, its bytes
/// compared. Answers what the Save noted, found lost and stored again.
fn races(
    page: Page,
    stored: Vec<FinalizedObject>,
    base: FinalizedObject,
    theirs: Vec<FinalizedObject>,
    late: Vec<FinalizedObject>,
) -> [u64; 3] {
    let store = empty();
    other_stores(&store, &stored);
    // Enough pages to fill a pack, which the first wave carries.
    let mut first = vec![base];
    first.extend((1..=200).map(|nth| page(nth, 0)));
    first.extend(payloads(40, 0));
    let (outcome, noted) = noted_as_first_wave_loses(&store, theirs, &first, &late);
    assert_eq!(outcome.reused, 1, "the base lost, and nothing else");
    all_read_back(&store, &first);
    all_read_back(&store, &late);
    noted
}

/// A page in flight and the next version, located and not stored, made on it
/// or, a leaf, waiting for it. Another writer stores that version, and the page
/// on it, before the page's wave commits: the declared base is then one on the
/// version itself, and is dropped. Both writers start from one stored page, so
/// that the leaves share ordinals and a program on the winner would be the
/// shorter record.
fn a_base_on_the_page_itself(page: Page) {
    let store = empty();
    other_stores(&store, &[page(0, 4)]);
    let mut objects = vec![on(page(0, 5), &page(0, 4))];
    objects.extend((1..=200).map(|nth| page(nth, 0)));
    objects.extend(payloads(40, 0));
    objects.push(on(page(0, 6), &page(0, 5)));
    objects.extend(payloads(120, 40));
    let theirs = vec![on(page(0, 6), &page(0, 4)), on(page(0, 5), &page(0, 6))];
    let outcome = a_later_wave_loses_too(&store, theirs, &objects);
    let stored = store.state.lock().unwrap().objects[&page(0, 5).id()];
    assert_eq!(stored.base, Some(page(0, 6).id()), "not built on it");
    assert_eq!(outcome.reused, 2, "both lost");
    all_read_back(&store, &objects);
}

#[test]
fn a_directory_page_is_not_built_on_one_built_on_it() {
    a_base_on_the_page_itself(directory);
}

#[test]
fn an_extent_page_is_not_built_on_one_built_on_it() {
    a_base_on_the_page_itself(extent);
}

#[test]
fn an_inode_leaf_is_not_built_on_one_built_on_it() {
    a_base_on_the_page_itself(leaf);
}

/// The `nth` leaf of 64 rows, each value named by `named`.
fn leaf_of(nth: u64, named: impl Fn(u64) -> String) -> FinalizedObject {
    let rows: Vec<_> = (1..=64_u64)
        .map(|row| InodeLeafRow {
            serial: nth * 64 + row,
            value: encode_inode_value(InodeValue {
                kind: InodeKind::RegularFile,
                namespace_ref_count: 1,
                content_root: ObjectId::for_bytes(named(row).as_bytes()),
                metadata_root: InodeMetadata::Root(ObjectId::for_bytes(b"metadata")),
            }),
        })
        .collect();
    let subtree_bytes = rows.len() as u64 * LEAF_ROW_BYTES as u64;
    let canonical = InodeLeaf {
        subtree_bytes,
        rows,
    }
    .encode()
    .unwrap();
    FinalizedObject::new(ObjectRole::InodeLeaf, canonical).unwrap()
}

/// A leaf's program copies runs of bytes of its base's body, parts of an
/// ordinal too: where a new value's ordinal begins or ends as the one it
/// replaces, only the bytes between are its own. The other writer's body of
/// the base, stored whole here and so far below the cap, has ordinals of
/// another range, and the program makes others of them.
#[test]
pub(crate) fn an_inode_leaf_keeps_its_values_on_a_base_with_other_ordinals() {
    let base = || leaf_of(0, |row| format!("value {row}"));
    // One value for all rows of all of them: this Save gives the base's
    // values, and then the late leaves' new ones, neighbouring ordinals.
    let mut first = vec![base()];
    first.extend((1..=200).map(|nth| leaf_of(nth, |_| "one".to_owned())));
    first.extend(payloads(40, 0));
    // The other writer's first ordinals go to 320 values of its own.
    let mut theirs: Vec<_> = (900..905).map(|nth| leaf(nth, 0)).collect();
    theirs.push(base());
    let late: Vec<_> = (1..=12)
        .map(|new| {
            let named = |row| match row == 5 * new {
                true => format!("new value {new}"),
                false => format!("value {row}"),
            };
            on(leaf_of(0, named), &base())
        })
        .collect();
    let store = empty();
    let outcome = first_wave_loses(&store, theirs, &first, &late);
    assert_eq!(outcome.reused, 1, "the base lost, and nothing else");
    all_read_back(&store, &first);
    all_read_back(&store, &late);
}

/// A leaf and twelve edits of it, each with one new value: `ours` declares
/// nothing, so each is stored whole; `theirs` has ordinals of another range,
/// and each edit is a program on the leaf.
fn leaf_and_edits() -> (Vec<FinalizedObject>, Vec<FinalizedObject>) {
    let edited = |new: u64| {
        leaf_of(0, move |row| match row == 5 * new {
            true => format!("new value {new}"),
            false => format!("value {row}"),
        })
    };
    let ours: Vec<_> = (0..=12).map(edited).collect();
    let mut theirs: Vec<_> = (900..905).map(|nth| leaf(nth, 0)).collect();
    theirs.push(ours[0].clone());
    theirs.extend(ours[1..].iter().map(|edit| on(edit.clone(), &ours[0])));
    (ours, theirs)
}

/// One wave loses a leaf and the edits another writer built on it. The Save
/// compares its own records with the winners: read once the wave was let go,
/// an edit was the winner's program on this Save's body of the leaf, whose
/// ordinals are others (#1439).
#[test]
fn leaves_lost_together_are_read_as_this_save_made_them() {
    let (ours, theirs) = leaf_and_edits();
    // Its base is looked up while the wave is in flight; the edits are not.
    let late = [on(leaf_of(0, |row| format!("late {row}")), &ours[0])];
    let mut first = ours;
    first.extend((1..=200).map(|nth| leaf_of(nth, |_| "one".to_owned())));
    first.extend(payloads(40, 0));
    let store = empty();
    let outcome = first_wave_loses(&store, theirs, &first, &late);
    assert_eq!(outcome.reused, 13, "the leaf and its edits");
    all_read_back(&store, &first);
    all_read_back(&store, &late);
}

/// The same of the last wave, held for its caller's own transaction, and the
/// leaf read from it before it is published.
#[test]
fn leaves_a_prepared_tail_loses_together_are_read_as_this_save_made_them() {
    let (ours, theirs) = leaf_and_edits();
    let store = empty();
    let storage = Storage::new(store.clone()).unwrap();
    let save = storage.begin_save().unwrap();
    for leaf in &ours {
        save.accept(leaf.clone()).unwrap();
    }
    let tail = save.finish_prepared().unwrap();
    // No other Save can choose a base the tail holds (`State::store_first`).
    let second = storage.begin_save().err().expect("one Save at a time");
    assert!(second.to_string().contains("one save per storage handle"));
    let reader = storage.reader_after_save().unwrap();
    assert_eq!(
        reader.read_objects(&[ours[0].id()]).unwrap(),
        [ours[0].canonical()]
    );
    drop(reader);
    other_stores(&store, &theirs);
    assert_eq!(tail.publish().unwrap().reused, 13, "the leaf and its edits");
    all_read_back(&store, &ours);
}

/// Pages of nearly 8 KiB: eight of them are all the bytes one chain may
/// rebuild, and the cap would allow nine.
fn large_page(nth: u64, at: u64) -> FinalizedObject {
    let nth = nth as usize;
    let mut bytes = support::noise(7_900 * (nth + 1)).split_off(7_900 * nth);
    for edit in 0..at as usize {
        bytes[100 + edit * 90..][..8].copy_from_slice(&(edit as u64 + 1).to_le_bytes());
    }
    let canonical = encode_bytes_object(&bytes).unwrap();
    FinalizedObject::new(ObjectRole::DirectoryLeaf, canonical).unwrap()
}

#[test]
pub(crate) fn a_large_page_is_not_built_on_one_in_flight_that_loses_to_a_chain_full_of_bytes() {
    let late = on(large_page(0, CAP), &large_page(0, CAP - 1));
    let theirs = chain(large_page, 0, CAP - 1);
    races(
        large_page,
        vec![],
        large_page(0, CAP - 1),
        theirs,
        vec![late],
    );
}

/// The declared base, whole in flight, loses to a chain at the cap.
fn a_declared_base_loses(page: Page) {
    let late = on(page(0, CAP + 1), &page(0, CAP));
    let noted = races(page, vec![], page(0, CAP), chain(page, 0, CAP), vec![late]);
    match page(0, 0).role() {
        ObjectRole::InodeLeaf => assert_eq!(noted, [0; 3], "a leaf waits instead"),
        _ => assert_eq!(noted, [1, 1, 1], "stored again whole"),
    }
}

/// The declared base is the other writer's, at the cap; its chain passes
/// through this Save's object in flight, whole there.
fn a_chain_passes_through_a_base_that_loses(page: Page) {
    let late = on(page(0, CAP + 1), &page(0, CAP));
    races(
        page,
        vec![],
        page(0, CAP - 1),
        chain(page, 0, CAP),
        vec![late],
    );
}

/// The mirror: this Save's object in flight is deep, and the other writer
/// stored it whole with two versions on it. The last one's chain is past the
/// cap only as this Save sees it, so its Save must not fail.
fn a_chain_is_too_deep_only_through_a_base_that_loses(page: Page) {
    let stored = chain(page, 0, CAP - 1);
    let base = on(page(0, CAP), stored.last().unwrap());
    let theirs = chain(page, CAP, CAP + 2);
    let late = on(page(0, CAP + 3), theirs.last().unwrap());
    races(page, stored, base, theirs, vec![late]);
}

/// Two late leaves with stored bases have those bases rebuilt ahead, together
/// (`PoolReader::prepare_leaves`), the one in flight among them. The other
/// writer stored that one at depth `depth`, with ordinals of its own for the
/// values of its rows.
fn a_leaf_rebuilt_ahead_loses(depth: u64) {
    let other = leaf(500, 0);
    let late = vec![
        on(leaf(0, depth + 1), &leaf(0, depth)),
        on(leaf(500, 1), &other),
    ];
    let theirs = chain(leaf, 0, depth);
    races(leaf, vec![other], leaf(0, depth), theirs, late);
}

#[test]
pub(crate) fn an_inode_leaf_is_not_built_on_a_leaf_rebuilt_ahead_that_loses() {
    a_leaf_rebuilt_ahead_loses(CAP);
}

#[test]
pub(crate) fn an_inode_leaf_rebuilt_ahead_that_loses_below_the_cap_reads_back() {
    a_leaf_rebuilt_ahead_loses(CAP / 2);
}

/// As above, both bases in flight and lost: the first one's wave settles
/// both while the second one is still kept as this Save rebuilt it.
#[test]
pub(crate) fn two_inode_leaves_rebuilt_ahead_that_lose_read_back() {
    for depth in [CAP / 2, CAP] {
        let shifted = |at: u64| leaf(500, at);
        let mut theirs = chain(leaf, 0, depth);
        let mut last = shifted(0);
        theirs.push(last.clone());
        for at in 1..=depth {
            last = on(shifted(at), &last);
            theirs.push(last.clone());
        }
        let late = vec![
            on(leaf(0, depth + 1), &leaf(0, depth)),
            on(shifted(depth + 1), &shifted(depth)),
        ];
        let store = empty();
        let mut first = vec![leaf(0, depth), shifted(depth)];
        first.extend((1..=200).map(|nth| leaf(nth, 0)));
        first.extend(payloads(40, 0));
        let outcome = first_wave_loses(&store, theirs, &first, &late);
        assert_eq!(outcome.reused, 2, "both bases lost, and nothing else");
        all_read_back(&store, &first);
        all_read_back(&store, &late);
    }
}

/// The chain rebuilt ahead is legal in the Store and too deep only as this
/// Save sees it; so is the one selection walks then.
#[test]
pub(crate) fn a_leaf_chain_too_deep_only_for_this_save_is_rebuilt_ahead() {
    let mut stored = chain(leaf, 0, CAP - 1);
    let base = on(leaf(0, CAP), stored.last().unwrap());
    let other = leaf(500, 0);
    stored.push(other.clone());
    let theirs = chain(leaf, CAP, CAP + 2);
    let late = vec![
        on(leaf(0, CAP + 3), theirs.last().unwrap()),
        on(leaf(500, 1), &other),
    ];
    races(leaf, stored, base, theirs, late);
}

#[test]
pub(crate) fn a_directory_page_is_not_built_on_a_page_in_flight_that_loses() {
    a_declared_base_loses(directory);
}

#[test]
pub(crate) fn an_extent_page_is_not_built_on_a_page_in_flight_that_loses() {
    a_declared_base_loses(extent);
}

#[test]
pub(crate) fn an_inode_leaf_is_not_built_on_a_leaf_in_flight_that_loses() {
    a_declared_base_loses(leaf);
}

#[test]
pub(crate) fn a_directory_page_is_not_built_on_a_chain_through_a_page_in_flight() {
    a_chain_passes_through_a_base_that_loses(directory);
}

#[test]
pub(crate) fn an_extent_page_is_not_built_on_a_chain_through_a_page_in_flight() {
    a_chain_passes_through_a_base_that_loses(extent);
}

#[test]
pub(crate) fn an_inode_leaf_is_not_built_on_a_chain_through_a_leaf_in_flight() {
    a_chain_passes_through_a_base_that_loses(leaf);
}

#[test]
pub(crate) fn a_directory_page_does_not_fail_on_a_chain_only_this_save_sees() {
    a_chain_is_too_deep_only_through_a_base_that_loses(directory);
}

#[test]
pub(crate) fn an_inode_leaf_does_not_fail_on_a_chain_only_this_save_sees() {
    a_chain_is_too_deep_only_through_a_base_that_loses(leaf);
}

/// One writer, nothing in flight: a page whose declared base waits in the
/// open group is stored whole beside it, in one pack, and nothing is sent
/// for it (a Commit that removes hidden names declares such bases).
fn a_base_in_the_open_group_is_no_base(page: Page) {
    let store: Arc<MemoryMetadata> = empty();
    other_stores(&store, &[page(0, 0)]);
    let before = store.state.lock().unwrap().objects.len();
    let mut objects = vec![on(page(0, 1), &page(0, 0))];
    for at in 2..=5 {
        objects.push(on(page(0, at), objects.last().unwrap()));
    }
    let storage = Storage::new(store.clone()).unwrap();
    let save = storage.begin_save().unwrap();
    for object in &objects {
        save.accept(object.clone()).unwrap();
        let sent = store.state.lock().unwrap().objects.len() - before;
        assert_eq!(sent, 0, "nothing is published before the end");
    }
    let outcome = save.finish().unwrap();
    assert_eq!((outcome.inserted, outcome.packs), (5, 1));
    let bases: Vec<bool> = {
        let state = store.state.lock().unwrap();
        let base = |object: &FinalizedObject| state.objects[&object.id()].base.is_some();
        objects.iter().map(base).collect()
    };
    assert_eq!(bases, [true, false, false, false, false]);
    all_read_back(&store, &objects);
}

#[test]
fn one_writers_directory_page_in_the_open_group_is_no_base() {
    a_base_in_the_open_group_is_no_base(directory);
}

#[test]
fn one_writers_inode_leaf_in_the_open_group_is_no_base() {
    a_base_in_the_open_group_is_no_base(leaf);
}

/// One writer, the base in flight: the page is a program on it all the same.
#[test]
fn one_writers_page_in_flight_is_a_base() {
    let store = empty();
    let mut first = vec![directory(0, 0)];
    first.extend((1..=200).map(|nth| directory(nth, 0)));
    first.extend(payloads(40, 0));
    let late = [on(directory(0, 1), &first[0])];
    let outcome = first_wave_loses(&store, vec![], &first, &late);
    assert_eq!(outcome.reused, 0);
    assert_eq!(outcome.delta.directory.delta_branches, 1);
    all_read_back(&store, &late);
}

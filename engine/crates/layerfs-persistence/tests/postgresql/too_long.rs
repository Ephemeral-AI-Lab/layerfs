//! Chains that are too long or too heavy for any reader. An earlier build can
//! have left one. A Save that meets it as a base takes it as none: the next
//! version is stored, whole or on the root of the chain, and never refused.
//! Damage in the same places: `damage.rs`.
use super::*;
use crate::unsettled_bases::kept;

/// Three versions on a child one delta past the longest chain, whose base
/// another writer had stored there.
fn past_the_longest(kind: usize, handle: Handle, shown: Shown) {
    sized(Size::Small, || {
        let captured = handle == Handle::One;
        versions_shown(kind, [0, LONGEST], Knows::TheList, captured, handle, shown);
    });
}
/// Three versions on a child whose chain is as long as the cap allows, and
/// heavier than the budgets allow.
fn too_heavy(kind: usize, handle: Handle, shown: Shown) {
    sized(Size::Full, || {
        let captured = handle == Handle::One;
        let theirs = heavy_below(kind);
        versions_shown(kind, [0, theirs], Knows::TheList, captured, handle, shown);
    });
}
/// Which chain the first of two leaves has.
#[derive(Clone, Copy, Debug)]
enum First {
    PastTheCap,
    PastTheLongest,
    TooHeavy,
}
/// Two leaves of one Save, each on a stored one, so that both bases are rebuilt
/// ahead: one of them nobody can read, the other is sound.
fn two_leaves(first: First, turned: bool, captured: bool) {
    let Some(url) = url() else { return };
    let (kind, size) = match first {
        First::PastTheCap => (10, Size::Cut),
        First::PastTheLongest => (10, Size::Small),
        First::TooHeavy => (11, Size::Full),
    };
    KIND.set(kind);
    sized(size, || {
        let tag = format!("sl_two_{first:?}_{turned}").to_lowercase();
        let store = match first {
            First::PastTheCap => past_the_cap(&url, &tag, true),
            First::PastTheLongest => a_list_of_another_chain(&url, &tag, 0, LONGEST),
            First::TooHeavy => a_list_of_another_chain(&url, &tag, 0, cap() - 1),
        };
        let sound = page(kind, 900 + BASE as u64, 1);
        let mut objects = vec![on_the_last(CHILD + 1), hinted(sound.clone(), &beside(BASE))];
        if turned {
            objects.reverse();
        }
        let storage = Storage::new(store.open().storage.clone()).unwrap();
        let save = storage.begin_save().unwrap();
        for object in objects {
            match captured {
                true => assert!(save.captured_sink().accept(object).is_ok()),
                false => save.accept(object).unwrap(),
            }
        }
        save.finish().unwrap();
        assert_eq!(lengths(&store, CHILD + 1).1, 0, "it is stored whole");
        let depth = lists(&store).remove(&sound.id()).unwrap().1;
        assert_eq!(decode(0, &depth).len(), 1, "the sound base is used");
        let fresh = Storage::new(store.open().storage.clone()).unwrap();
        let ids = [version(CHILD + 1).id(), sound.id()];
        let read = fresh.reader().unwrap().read_objects(&ids).unwrap();
        assert!(read[0] == version(CHILD + 1).canonical() && read[1] == sound.canonical());
    });
}
/// A damaged row can look like too much: its length says that no chain with it
/// fits. The next version goes past it, which is safe, and the damage is still
/// found by a read of what stands on it and by an inspection of the Store.
#[test]
fn a_wrong_length_of_a_files_base() {
    let store = a_wrong_length(0);
    let Some(store) = store else { return };
    let fresh = || Storage::new(store.open().storage.clone()).unwrap();
    save(&fresh(), Knows::TheList, CHILD + 1, false).unwrap();
    let read = |at: usize| fresh().reader().unwrap().read_objects(&[version(at).id()]);
    assert!(read(CHILD + 1).unwrap()[0] == version(CHILD + 1).canonical());
    // Not by its list, which names the record that lost.
    let sql = "UPDATE object_location SET ancestors = NULL";
    store.admin().batch_execute(sql).unwrap();
    let refused = read(CHILD).expect_err("the child reads").to_string();
    println!("LENGTH {refused}");
    let mut failed = 0;
    let audit = store.handles.diagnose(Default::default(), &mut |seen| {
        failed += usize::from(format!("{:?}", seen.outcome) != "Pass");
    });
    println!("LENGTH {failed} findings, {audit:?}");
    assert!(failed > 0 || audit.is_err());
}
/// A page is never that long: its record is refused as damaged when the walk
/// reads it ("inode leaf length").
#[test]
fn a_wrong_length_of_a_pages_base() {
    let Some(store) = a_wrong_length(4) else {
        return;
    };
    let fresh = Storage::new(store.open().storage.clone()).unwrap();
    let refused = save(&fresh, Knows::TheList, CHILD + 1, false).map(drop);
    println!("LENGTH {refused:?}");
    let error = refused
        .expect_err("a wrong length was passed over")
        .to_string();
    assert!(error.contains("inode leaf length"), "{error}");
}
fn a_wrong_length(kind: usize) -> Option<Store> {
    let url = url()?;
    KIND.set(kind);
    let store = a_list_of_another_chain(&url, &format!("sl_length_{kind}"), 0, 2);
    let mut admin = store.admin();
    let unguarded = "SET session_replication_role = replica";
    admin.batch_execute(unguarded).unwrap();
    // More than the budget of a file's chain, and as much as a row may say.
    let sql = "UPDATE object_location SET canonical_length = 16777216 WHERE object_id = $1";
    let base = version(BASE).id();
    let changed = admin.execute(sql, &[&base.as_bytes().as_slice()]);
    assert_eq!(changed.unwrap(), 1);
    Some(store)
}
/// Many objects that would each have been a small delta on one base, which is
/// none now: all are stored whole, over several waves and packs.
fn many_at_once(captured: bool) {
    let Some(url) = url() else { return };
    KIND.set(2);
    let store = std::cell::RefCell::new(None);
    sized(Size::Small, || {
        let tag = format!("sl_many_{captured}");
        store.replace(Some(a_list_of_another_chain(&url, &tag, 0, LONGEST)));
        store.replace_with(|store| {
            let store = store.take().unwrap();
            let base = version(CHILD);
            let objects: Vec<_> = (0..700)
                .map(|nth| hinted(version(5_000 + nth), &base))
                .collect();
            kept(|| {
                let storage = Storage::new(store.open().storage.clone()).unwrap();
                let save = storage.begin_save().unwrap();
                for object in objects.iter().cloned() {
                    match captured {
                        true => assert!(save.captured_sink().accept(object).is_ok()),
                        false => save.accept(object).unwrap(),
                    }
                }
                save.finish().unwrap();
            });
            let stored = lists(&store);
            let fresh = Storage::new(store.open().storage.clone()).unwrap();
            for page in objects.chunks(100) {
                let ids: Vec<_> = page.iter().map(|object| object.id()).collect();
                assert!(ids.iter().all(|id| stored[id].1.is_empty()), "not whole");
                let read = fresh.reader().unwrap().read_objects(&ids).unwrap();
                let same = |(object, bytes): (&FinalizedObject, &Vec<u8>)| {
                    object.canonical() == bytes.as_slice()
                };
                assert!(page.iter().zip(&read).all(same));
            }
            Some(store)
        });
    });
}

macro_rules! longest { ($($name:ident: $kind:expr;)*) => { $(mod $name {
    use super::*;
    #[test] fn past_the_longest_with_a_short_list() { past_the_longest($kind, Handle::Each, Shown::AsLeft); }
    #[test] fn past_the_longest_with_no_list_on_one_handle() { past_the_longest($kind, Handle::One, Shown::Null); }
})* } }
// No Store has a chunk or an extent page that is too heavy within the cap: a
// chunk is at most 32 KiB, so eight bases are 256 of 512 KiB, and a mapping page
// has at most 128 entries, so that nine of them are within 64 KiB.
macro_rules! heavy { ($($name:ident: $kind:expr;)*) => { $(mod $name {
    use super::*;
    #[test] fn too_heavy_with_a_short_list() { too_heavy($kind, Handle::Each, Shown::AsLeft); }
    #[test] fn too_heavy_with_no_list_on_one_handle() { too_heavy($kind, Handle::One, Shown::Null); }
})* } }
longest! { file: 0; chunk: 2; directory_leaf: 4; directory_branch: 6; extent_leaf: 7; extent_branch: 8; inode_branch: 9; inode_leaf: 10; }
heavy! { heavy_file: 1; heavy_directory_leaf: 5; heavy_directory_branch: 6; heavy_inode_branch: 9; heavy_inode_leaf: 11; }

#[test]
fn two_leaves_one_past_the_cap() {
    two_leaves(First::PastTheCap, false, false);
}
#[test]
fn two_leaves_one_past_the_cap_second() {
    two_leaves(First::PastTheCap, true, true);
}
#[test]
fn two_leaves_one_past_the_longest() {
    two_leaves(First::PastTheLongest, false, true);
}
#[test]
fn two_leaves_one_past_the_longest_second() {
    two_leaves(First::PastTheLongest, true, false);
}
#[test]
fn two_leaves_one_too_heavy() {
    two_leaves(First::TooHeavy, false, false);
}
#[test]
fn two_leaves_one_too_heavy_second() {
    two_leaves(First::TooHeavy, true, true);
}
#[test]
fn many_objects_on_one_such_base() {
    many_at_once(false);
}
#[test]
fn many_objects_on_one_such_base_captured() {
    many_at_once(true);
}

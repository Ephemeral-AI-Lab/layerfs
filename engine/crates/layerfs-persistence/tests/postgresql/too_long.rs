//! Chains that are too long or too heavy for any reader. An earlier build can
//! have left one. A Save that meets it as a base takes it as none: the next
//! version is stored, whole or on the root of the chain, and never refused.
//! Damage in the same places: `damage.rs`.
use super::*;

/// Each version after the child on a handle of its own, by the short list; and
/// all by captured Saves on one handle, with no list.
const WAYS: [Way; 2] = [
    PLAIN,
    Way {
        captured: true,
        handle: Handle::One,
        shown: Shown::Null,
        ..PLAIN
    },
];
/// Three versions on a child one delta past the longest chain, whose base
/// another writer had stored there.
#[test]
fn past_the_longest() {
    let Some(url) = url() else { return };
    sized(Size::Small, || {
        let made = a_list_of_another_chain(&url, "sl_longest", &WITH_LEAF, || [0, LONGEST]);
        let made = Made::new(made);
        WAYS.map(|way| versions_on(made.again(), &WITH_LEAF, way));
    });
}
/// Three versions on a child whose chain is as long as the cap allows, and
/// heavier than the budgets allow.
#[test]
fn too_heavy() {
    let Some(url) = url() else { return };
    sized(Size::Full, || {
        let theirs = || [0, heavy_below(KIND.get())];
        let made = Made::new(a_list_of_another_chain(&url, "sl_heaviest", &HEAVY, theirs));
        WAYS.map(|way| versions_on(made.again(), &HEAVY, way));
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
/// ahead: one of them nobody can read, the other is sound. In either order, by
/// a plain Save and a captured one.
fn two_leaves(first: First, turned_captured: bool) {
    let Some(url) = url() else { return };
    let (kind, size) = match first {
        First::PastTheCap => (10, Size::Cut),
        First::PastTheLongest => (10, Size::Small),
        First::TooHeavy => (11, Size::Full),
    };
    KIND.set(kind);
    sized(size, || {
        let tag = format!("sl_two_{first:?}").to_lowercase();
        let theirs = || match first {
            First::PastTheLongest => [0, LONGEST],
            _ => [0, cap() - 1],
        };
        let made = Made::new(match first {
            First::PastTheCap => past_the_cap(&url, &tag, &[kind]),
            _ => a_list_of_another_chain(&url, &tag, &[kind], theirs),
        });
        for turned in [false, true] {
            let captured = turned == turned_captured;
            let store = made.again();
            let sound = page(kind, 900 + BASE as u64, 1);
            let mut objects = vec![on_the_last(CHILD + 1), hinted(sound.clone(), &beside(BASE))];
            if turned {
                objects.reverse();
            }
            let storage = fresh(store);
            let save = storage.begin_save().unwrap();
            for object in objects {
                match captured {
                    true => assert!(save.captured_sink().accept(object).is_ok()),
                    false => save.accept(object).unwrap(),
                }
            }
            save.finish().unwrap();
            println!("TWO {first:?} turned {turned} captured {captured}");
            assert_eq!(lengths(store, CHILD + 1).1, 0, "it is stored whole");
            assert_eq!(lengths_of(store, sound.id()).1, 1, "the sound base is used");
            let ids = [version(CHILD + 1).id(), sound.id()];
            let read = fresh(store).reader().unwrap().read_objects(&ids).unwrap();
            assert!(read[0] == version(CHILD + 1).canonical() && read[1] == sound.canonical());
        }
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
    store.observe().batch_execute(sql).unwrap();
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
    let store = a_list_of_another_chain(&url, &format!("sl_length_{kind}"), &[kind], || [0, 2]);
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
/// none now: all are stored whole, over several waves and packs. By a plain Save
/// and a captured one.
#[test]
fn many_objects_on_one_such_base() {
    let Some(url) = url() else { return };
    KIND.set(2);
    sized(Size::Small, || {
        let made = a_list_of_another_chain(&url, "sl_many", &[2], || [0, LONGEST]);
        let made = Made::new(made);
        let base = version(CHILD);
        let objects: Vec<_> = (0..700)
            .map(|nth| hinted(version(5_000 + nth), &base))
            .collect();
        for captured in [false, true] {
            let store = made.again();
            kept(|| {
                let storage = fresh(store);
                let save = storage.begin_save().unwrap();
                for object in objects.iter().cloned() {
                    match captured {
                        true => assert!(save.captured_sink().accept(object).is_ok()),
                        false => save.accept(object).unwrap(),
                    }
                }
                save.finish().unwrap();
            });
            let all: Vec<_> = objects.iter().map(|object| object.id()).collect();
            let stored = lists_of(store, &all);
            assert_eq!(stored.len(), all.len());
            let fresh = fresh(store);
            for page in objects.chunks(100) {
                let ids: Vec<_> = page.iter().map(|object| object.id()).collect();
                assert!(ids.iter().all(|id| stored[id].1.is_empty()), "not whole");
                let read = fresh.reader().unwrap().read_objects(&ids).unwrap();
                let same = |(object, bytes): (&FinalizedObject, &Vec<u8>)| {
                    object.canonical() == bytes.as_slice()
                };
                assert!(page.iter().zip(&read).all(same));
            }
        }
    });
}
#[test]
fn two_leaves_one_past_the_cap() {
    two_leaves(First::PastTheCap, true);
}
#[test]
fn two_leaves_one_past_the_longest() {
    two_leaves(First::PastTheLongest, false);
}
#[test]
fn two_leaves_one_too_heavy() {
    two_leaves(First::TooHeavy, true);
}

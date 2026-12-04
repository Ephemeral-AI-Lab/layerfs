//! #818 M3 review: a call's per-object reads ([`Cached`]'s
//! `read_canonical_each`) read each object once however often a demand
//! names it, give each object its own result, and keep their failure record
//! bounded: a demand that could overfill it is not made; and (#272) held
//! roots answer their lengths and keep a budgeted read's budget. SQLite (the
//! per-object demand is the storage reader's on both backends).
use crate::rt;

use layerfs_content::{AuthenticatedObjects, ContentError, ObjectId};
use layerfs_history::HistoryName;
use layerfs_store_service::filesystem::{
    cache::{Cached, FULL, MEMO},
    root,
};
use layerfs_telemetry::timer::Timing;
use rt::Store;

/// An object no Store holds.
fn absent(n: u32) -> ObjectId {
    ObjectId::for_bytes(format!("absent object {n}").as_bytes())
}

#[test]
fn each_object_is_read_once_with_its_own_result_and_the_record_is_bounded() {
    let mut store = Store::sqlite("cached-each-rh");
    let source = store.dir.join("source");
    rt::build_tree(&source);
    store.init(&source, &mut |_, _| {});
    let opened = store.open("each");
    let service = &opened.service;
    let stack = service
        .store
        .published(|history| history.layer_stack_named(&HistoryName::new(rt::PROJECT).unwrap()))
        .unwrap()
        .expect("the project");
    let (reader, snap) = root::open(&service.store, &stack, "main").unwrap();
    let cached = Cached::new(&reader).unwrap();
    let root = cached.read_canonical(snap.root).unwrap();

    // A named twice, then B: A's failure is A's, both times, and B is B.
    let a = absent(0);
    let each = cached.read_canonical_each(&[a, a, snap.root]).unwrap();
    assert_eq!(each.len(), 3);
    assert!(
        each[0].is_err() && each[1].is_err(),
        "A fails as A: {each:?}"
    );
    assert_eq!(each[0], each[1], "A's one failure, twice");
    assert_eq!(each[2].as_ref().ok(), Some(&root), "B is B");
    // A recorded failure is served to a later demand as a point read would
    // refuse, without reading A again.
    let point = cached.read_canonical_batch(&[a]).unwrap_err();
    assert_eq!(Err::<(), _>(point), each[0].clone().map(|_| ()));

    // The record holds at most MEMO objects: a per-object demand that could
    // overfill it is not made, and a point read still refuses as before.
    assert!(cached.room(MEMO - 1) && !cached.room(MEMO));
    let many: Vec<ObjectId> = (1..MEMO as u32).map(absent).collect();
    let each = cached.read_canonical_each(&many).unwrap();
    assert!(each.iter().all(Result::is_err), "every absent object fails");
    assert!(!cached.room(1), "the record is full");
    let past = absent(MEMO as u32 + 1);
    assert_eq!(cached.read_canonical_each(&[past]), Err(FULL));
    assert!(matches!(
        cached.read_canonical_batch(&[past]),
        Err(ContentError::MissingObject)
    ));
    // Recorded objects are still served from the record.
    assert_eq!(cached.read_canonical_each(&[a]).unwrap().len(), 1);
    opened.stop();
}

/// #272: held roots answer their lengths from their bytes, in request
/// order; an absent object is no answer; a budgeted read of held roots alone
/// is refused past its budget, as one that goes to the Store is.
#[test]
fn held_roots_answer_lengths_and_a_held_read_keeps_its_budget() {
    let mut store = Store::sqlite("cached-lengths-rh");
    let source = store.dir.join("source");
    rt::build_tree(&source);
    store.init(&source, &mut |_, _| {});
    let opened = store.open("lengths");
    let service = &opened.service;
    let stack = service
        .store
        .published(|history| history.layer_stack_named(&HistoryName::new(rt::PROJECT).unwrap()))
        .unwrap()
        .expect("the project");
    let (reader, snap) = root::open(&service.store, &stack, "main").unwrap();
    let cached = Cached::new(&reader).unwrap();
    let root = cached.read_canonical(snap.root).unwrap();
    cached.hold_each(&[snap.root]).unwrap();
    let len = root.len();
    assert_eq!(
        cached.canonical_lengths(&[snap.root, snap.root]).unwrap(),
        Some(vec![len, len])
    );
    assert_eq!(
        cached.canonical_lengths(&[snap.root, absent(0)]).unwrap(),
        None
    );
    let within = |bytes| {
        Timing::disabled("test.read", |scope| {
            cached.read_canonical_batch_within(&[snap.root], bytes, scope.child("read"))
        })
        .0
    };
    assert!(matches!(
        within(len - 1),
        Err(ContentError::ObjectLimitExceeded { limit, actual }) if limit == len - 1 && actual == len
    ));
    assert_eq!(within(len).unwrap(), vec![root]);
    opened.stop();
}

/// The Store work of one call so far: SQL statements of every session, and
/// the locates, locator misses (ids located) and locator hits of every
/// Workspace reader's storage.
fn store_work(opened: &rt::Opened) -> (u64, u64, u64, u64) {
    let statements = rt::total(&opened.work()).statements;
    let readers: Vec<_> = (0..64)
        .filter_map(|index| opened.service.store.reader_storage_diagnostics(index))
        .collect();
    let locates = readers.iter().map(|d| d.locate).sum();
    let misses = readers.iter().map(|d| d.locator_misses).sum();
    let hits = readers.iter().map(|d| d.locator_hits).sum();
    (statements, locates, misses, hits)
}

/// #278 §1 and §2: a lookup that names held roots and Store objects asks
/// the Store once, for the objects not held, each once; one that names held
/// roots alone, or an object a per-object read recorded failed, does no
/// Store work.
#[test]
fn a_lookup_asks_the_store_only_for_what_is_not_held() {
    let mut store = Store::sqlite("cached-lookup-rh");
    let source = store.dir.join("source");
    rt::build_tree(&source);
    store.init(&source, &mut |_, _| {});
    let opened = store.open("lookup");
    let service = &opened.service;
    let stack = service
        .store
        .published(|history| history.layer_stack_named(&HistoryName::new(rt::PROJECT).unwrap()))
        .unwrap()
        .expect("the project");
    let (reader, snap) = root::open(&service.store, &stack, "main").unwrap();
    let cached = Cached::new(&reader).unwrap();
    let files: Vec<ObjectId> = (0..8)
        .map(|f| {
            let path = format!("/src/d00/f{f:03}.txt");
            cached
                .entry(snap.root, &path)
                .unwrap()
                .expect("a file")
                .value
                .content_root
        })
        .collect();
    let lookup = |ids: &[ObjectId]| {
        let before = store_work(&opened);
        let lengths = cached.canonical_lengths(ids).unwrap();
        let after = store_work(&opened);
        let work = (
            after.0 - before.0,
            after.1 - before.1,
            after.2 - before.2,
            after.3 - before.3,
        );
        (lengths, work)
    };
    // Each arm names objects never read before, so their locators are not
    // cached: what is located is what was asked. A held root `a` and two
    // Store objects cost what the two cost alone; the same shape with `a`
    // not held locates `a` too.
    let [a, b, c] = [files[0], files[1], files[2]];
    cached.hold_each(&[a]).unwrap();
    let held = cached.read_canonical(a).unwrap().len();
    let (lengths, mixed) = lookup(&[a, b, c, a, b]);
    let (_, alone) = lookup(&[files[3], files[4], files[3]]);
    let (_, unheld) = lookup(&[files[5], files[6], files[7], files[5], files[6]]);
    println!(
        "CACHED_LOOKUP [statements, locates, located, locator hits] held+2 {mixed:?} 2 alone {alone:?} unheld+2 {unheld:?}"
    );
    assert_eq!(mixed, alone, "the held root is not asked");
    assert_eq!(mixed, (1, 1, 2, 2));
    assert_eq!(unheld, (1, 1, 3, 3));
    let stored = [b, c].map(|id| cached.read_canonical(id).unwrap().len());
    assert_eq!(
        lengths,
        Some(vec![held, stored[0], stored[1], held, stored[0]])
    );

    let before = store_work(&opened);
    assert_eq!(
        cached.canonical_lengths(&[a, a]).unwrap(),
        Some(vec![held, held])
    );
    assert_eq!(store_work(&opened), before, "held alone: no Store work");

    let failed = absent(0);
    assert!(cached.read_canonical_each(&[failed]).unwrap()[0].is_err());
    let before = store_work(&opened);
    assert_eq!(cached.canonical_lengths(&[b, failed]).unwrap(), None);
    assert_eq!(
        store_work(&opened),
        before,
        "a recorded failure: no answer, no Store work"
    );
    opened.stop();
}

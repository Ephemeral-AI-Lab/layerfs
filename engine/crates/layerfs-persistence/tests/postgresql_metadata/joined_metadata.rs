//! Captured Commit's bounded PostgreSQL locate-and-pack read.
use crate::chains;

use chains::{noise, save, storage, url, whole, Store, BINDING, CURSOR};
use layerfs_content::{
    filesystem::{
        name::path::PathName,
        tree::directory::{encode_directory_page, DirectoryPage},
    },
    FinalizedObject, ObjectId, ObjectRole,
};
use layerfs_history::{ContextTarget, HistoryName};
use layerfs_persistence::{FirstRead, PostgresHandles};
use layerfs_storage::{
    location::LocatedChains,
    policy::{LOCATED_GROUP_OBJECTS, PACK_LIMIT},
    port::{GroupTaker, PackPersistence},
};

fn directory(name: &str, serial: u64) -> FinalizedObject {
    let page = DirectoryPage::Leaf {
        entries: vec![(PathName::new(name).unwrap(), serial)],
    };
    FinalizedObject::new(
        ObjectRole::DirectoryLeaf,
        encode_directory_page(&page).unwrap(),
    )
    .unwrap()
}

#[test]
fn joined_save_demand_reuses_one_verified_pack_and_leaves_payload_acquisition_separate() {
    let Some(url) = url() else { return };
    let store = Store::new(&url, "join_metadata");
    let objects = [
        directory("alpha", 2),
        directory("beta", 3),
        whole(&noise(71, 6_000)),
        whole(&noise(72, 6_000)),
    ];
    let existing = storage(&store.handles);
    save(&existing, objects.to_vec());

    let ids: Vec<_> = objects.iter().map(FinalizedObject::id).collect();
    let expected: Vec<_> = objects.iter().map(FinalizedObject::canonical).collect();
    let handles = store.open();
    let probe = storage(&handles);
    let save = probe.begin_save().unwrap().joining_metadata_reads();

    // The joined statement runs on this mixed demand but includes the shared
    // metadata pack once. The payload records use the usual acquisition.
    assert_eq!(save.read_objects(&ids).unwrap(), expected);
    let measured = probe.diagnostics();
    assert_eq!(
        (measured.joined_pack_locates, measured.joined_packs),
        (1, 1)
    );
    assert!((1..=PACK_LIMIT as u64).contains(&measured.joined_pack_bytes));
    assert!(measured.payload_read_bytes > 0 || measured.group_read_bytes > 0);

    let before = handles.diagnostics().unwrap();
    assert_eq!(save.read_objects(&ids).unwrap(), expected);
    let after = handles.diagnostics().unwrap();
    assert_eq!(after.round_trips, before.round_trips);
    assert_eq!(probe.diagnostics().joined_pack_locates, 1);
    assert_eq!(probe.diagnostics().joined_packs, 1);
}

#[test]
fn ineligible_pack_formats_keep_the_original_body_read() {
    let Some(url) = url() else { return };
    let store = Store::new(&url, "join_payload");
    let eraser = storage(&store.handles);
    let payload = [whole(&noise(73, 6_000)), whole(&noise(74, 6_000))];
    save(&eraser, payload.to_vec());
    let handles = store.open();
    let probe = storage(&handles);
    let pending = probe.begin_save().unwrap().joining_metadata_reads();
    assert_eq!(
        pending
            .read_objects(&payload.each_ref().map(FinalizedObject::id))
            .unwrap(),
        payload.each_ref().map(FinalizedObject::canonical)
    );
    let work = probe.diagnostics();
    assert_eq!((work.joined_pack_locates, work.joined_packs), (1, 0));
    assert_eq!(work.joined_pack_bytes, 0);
}

/// Only a locate that may bring groups sends the longer statement: neither a
/// read that takes none nor one of more objects than groups come for. A
/// mount's reader has both statements from its opening, a call's own session
/// the shorter one.
#[test]
fn only_a_locate_that_may_bring_groups_sends_the_statement_that_lends_them() {
    let Some(url) = url() else { return };
    let store = Store::new(&url, "join_groups");
    let file = whole(&noise(73, 6_000));
    save(&storage(&store.handles), vec![file.clone()]);
    let project = HistoryName::new("project").unwrap();
    let call = FirstRead::Context(project, ContextTarget::Main);
    let reader = |first: Option<&FirstRead>| {
        PostgresHandles::open_reader(&store.selection, BINDING, CURSOR, first).unwrap()
    };
    let absent = (0..LOCATED_GROUP_OBJECTS).map(|at| ObjectId::for_bytes(&at.to_le_bytes()));
    let ids: Vec<_> = absent.chain([file.id()]).collect();
    let (one, many) = (&ids[LOCATED_GROUP_OBJECTS..], &ids[..]);
    // One text each: the locate alone and with packs, ranges, values and
    // directories; a mount's locate with groups, and a call's first read;
    // plus the 4 object-read statements pre-prepared on mount/control readers (extra_call_texts, #549).
    for (session, handles, opened, expected) in [
        ("a writer", store.open(), 0, [1, 0, 1, 0, 0]),
        ("a mount's reader", reader(None), 10, [0; 5]),
        ("a call's session", reader(Some(&call)), 6, [0, 0, 1, 0, 0]),
    ] {
        let count = || handles.diagnostics().unwrap().prepares;
        assert_eq!(count(), opened, "{session}");
        let mut prepared = Vec::new();
        for (takes, ids) in [
            (false, one),
            (true, many),
            (true, one),
            (false, many),
            (true, many),
        ] {
            let (mut rows, mut chains, mut packs) = <(Vec<_>, LocatedChains, Vec<_>)>::default();
            let groups = &mut Vec::new();
            let groups = takes.then_some(GroupTaker { held: &[], groups });
            let before = count();
            handles
                .storage
                .locate_chains_with_all_packs(ids, &[], &mut rows, &mut chains, &mut packs, groups)
                .unwrap();
            assert_eq!(rows.len(), 1);
            prepared.push(count() - before);
        }
        assert_eq!(prepared, expected, "{session}");
    }
}

/// Preparing more than `STATEMENT_CACHE` (256) distinct statements evicts the
/// least-recently-used entry instead of clearing the entire cache.
#[test]
fn statement_cache_evicts_least_recently_used_entry() {
    let Some(url) = url() else { return };
    let store = Store::new(&url, "stmt_lru");
    let handles = store.open();
    let probe = |tag: usize| {
        let sql = format!("SELECT {tag}::bigint");
        layerfs_persistence::internals::postgresql_unit(&handles, |turn| turn.prepare(&[&sql]))
            .unwrap();
    };
    let prepares = || handles.diagnostics().unwrap().prepares;
    // Fill cache to 256 (0 is oldest, 1..=255 follow).
    for i in 0..256 {
        probe(i);
    }
    let after_fill = prepares();
    // Touch 0 so 1 becomes least recently used.
    probe(0);
    assert_eq!(prepares(), after_fill, "hot entry 0 stays cached");
    // Insert 256 -> must evict 1 only, keeping 0 and 2..=255.
    probe(256);
    assert_eq!(prepares(), after_fill + 1);
    let before_hot = prepares();
    probe(0);
    probe(255);
    assert_eq!(
        prepares(),
        before_hot,
        "hot entries survive single eviction"
    );
    // Cold entry 1 was evicted and must prepare again.
    probe(1);
    assert_eq!(prepares(), before_hot + 1, "cold entry 1 was evicted");
}

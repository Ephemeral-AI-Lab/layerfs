//! A cold read of a large file on PostgreSQL: the locate's reply carries the
//! chunk groups the read needs, so a step of the file is one statement, up to
//! 32 chunks. With the groups of more it would be open for longer than before.
//! Needs `LAYERFS_TEST_POSTGRES_URL`; NOT_RUN without it.
use crate::chains;

use crate::fault_proxy::{Fault, FaultProxy};
use chains::{cold_read, mounted_read, noise, rows, save, storage, url, whole, Files, Store};
use layerfs_content::{FinalizedObject, ObjectId, ObjectRole};
use layerfs_persistence::{PostgresHandles, PostgresSelection};
use layerfs_storage::{
    location::{LocatedChains, ObjectLocation},
    pack::layout,
    policy::{located_group_bytes, LOCATED_GROUP_OBJECTS},
    port::{GroupTaker, PackPersistence},
    KeptReads, Storage, StorageError,
};
use std::collections::{BTreeMap, BTreeSet};

/// The stored chunk rows in the order of their packs, groups and records.
fn chunks(store: &Store) -> Vec<chains::Row> {
    let mut all = rows(store);
    all.retain(|row| row.location.role == ObjectRole::Chunk);
    all.sort_by_key(|row| {
        let at = row.location;
        (at.pack_id, at.group_number, at.record_number)
    });
    all
}
fn ids<'a>(rows: impl IntoIterator<Item = &'a chains::Row>) -> Vec<ObjectId> {
    rows.into_iter().map(|row| row.location.object_id).collect()
}
fn authentic(ids: &[ObjectId], bytes: &[Vec<u8>]) {
    assert_eq!(ids.len(), bytes.len());
    for (id, bytes) in ids.iter().zip(bytes) {
        assert_eq!(ObjectId::for_bytes(bytes), *id);
    }
}

#[test]
fn a_step_of_a_large_file_is_one_statement() {
    let Some(url) = url() else { return };
    let store = Store::new(&url, "carried_step");
    let writer = storage(&store.handles);
    let mut files = Files::new(1, 520_000, 31);
    files.step(&writer, false);
    let step = ids(&chunks(&store));
    let handles = store.open();
    // The first read also prepares the statement.
    authentic(&step, &mounted_read(&handles, &step).0.unwrap());
    let (read, cost) = mounted_read(&handles, &step);
    authentic(&step, &read.unwrap());
    assert_eq!((cost.statements, cost.round_trips), (1, 1), "{cost:?}");
    assert_eq!((cost.prepares, cost.group_reads), (0, 0), "{cost:?}");
    // Any other read, a Save's among them, asks for no groups.
    let (read, cost) = cold_read(&handles, &step, true);
    authentic(&step, &read.unwrap());
    assert_eq!((cost.statements, cost.group_reads), (2, 1), "{cost:?}");

    // An edit stores some chunks as deltas: their packs are read as before,
    // the others still come with the locate.
    files.step(&writer, false);
    let all = chunks(&store);
    let delta = |row: &&chains::Row| {
        row.ancestors
            .as_deref()
            .is_some_and(|list| !list.is_empty())
    };
    assert!(all.iter().any(|row| delta(&row)));
    let step = ids(&all);
    let (read, cost) = mounted_read(&handles, &step);
    authentic(&step, &read.unwrap());
    assert_eq!(cost.group_reads, 1, "{cost:?}");
}

/// What a locate of `objects` must send for `wanted`: of every chunk pack no row of
/// which is a delta, when its rows name each group between the first and the
/// last, exactly those groups, while the packs in order stay in the budget;
/// a row of a group the read holds counts as not asked for.
fn expected(
    store: &Store,
    objects: usize,
    wanted: &[&chains::Row],
    resident: &[i64],
    held: &[(i64, usize)],
) -> Vec<(i64, usize, Vec<u8>)> {
    let mut packs: BTreeMap<i64, (BTreeSet<usize>, bool)> = BTreeMap::new();
    for row in wanted {
        if held.contains(&(row.location.pack_id, row.location.group_number)) {
            continue;
        }
        let pack = packs.entry(row.location.pack_id);
        let (groups, full) = pack.or_insert((BTreeSet::new(), true));
        groups.insert(row.location.group_number);
        *full &= row.ancestors.as_deref() == Some(&[]);
    }
    let (mut admin, mut total, mut out) = (store.admin(), 0, Vec::new());
    for (id, (groups, full)) in packs {
        let sql = "SELECT body FROM pack WHERE pack_id=$1";
        let body: Vec<u8> = admin.query_one(sql, &[&id]).unwrap().get(0);
        let header = layout::parse_header(&body).unwrap();
        let (low, high) = (*groups.first().unwrap(), *groups.last().unwrap());
        if header.lane != layout::PackLane::Chunk
            || !full
            || resident.contains(&id)
            || groups.len() != high - low + 1
        {
            continue;
        }
        let views = layout::directory_group_views(&body, header).unwrap();
        let (start, end) = (views[low].start, views[high].end);
        total += end - start;
        if total <= located_group_bytes(objects) {
            out.push((id, start, body[start..end].to_vec()));
        }
    }
    out
}

#[test]
fn the_locate_lends_exactly_the_runs_of_groups_the_rows_name() {
    let Some(url) = url() else { return };
    let store = Store::new(&url, "carried_runs");
    let writer = storage(&store.handles);
    let mut files = Files::new(1, 520_000, 37);
    files.step(&writer, false);
    files.step(&writer, false);
    let small = whole(&noise(41, 6_000));
    save(&writer, vec![small.clone()]);
    let all = chunks(&store);
    let first = all[0].location.pack_id;
    let last_group = |id: i64| {
        let of = all.iter().filter(|row| row.location.pack_id == id);
        of.map(|row| row.location.group_number).max().unwrap()
    };
    assert!(last_group(first) >= 3, "a pack of several groups");
    type Pick<'a> = Box<dyn Fn(ObjectLocation) -> bool + 'a>;
    type Held = Vec<(i64, usize)>;
    let demands: Vec<(&str, Vec<i64>, Held, Pick<'_>)> = vec![
        ("everything", vec![], vec![], Box::new(|_| true)),
        ("a resident pack", vec![first], vec![], Box::new(|_| true)),
        ("a held group", vec![], vec![(first, 0)], Box::new(|_| true)),
        (
            "a held group between two others",
            vec![],
            vec![(first, 1), (first + 1, 0)],
            Box::new(|_| true),
        ),
        (
            "nothing but a held group",
            vec![],
            vec![(first, 1)],
            Box::new(|at| at.pack_id == first && at.group_number == 1),
        ),
        (
            "one group",
            vec![],
            vec![],
            Box::new(|at| at.pack_id == first && at.group_number == 1),
        ),
        (
            "the tail",
            vec![],
            vec![],
            Box::new(|at| at.pack_id == first && at.group_number > 1),
        ),
        (
            "every second group",
            vec![],
            vec![],
            Box::new(|at| at.group_number % 2 == 0),
        ),
        (
            "the ends of packs",
            vec![],
            vec![],
            Box::new(|at| at.group_number == 0 || at.group_number == last_group(at.pack_id)),
        ),
    ];
    let handles = store.open();
    let mut lent_any = 0;
    for (name, resident, held, pick) in &demands {
        let wanted: Vec<_> = all.iter().filter(|row| pick(row.location)).collect();
        let mut demand = ids(wanted.iter().copied());
        demand.push(small.id());
        let (mut located, mut chains, mut bodies) = <(Vec<_>, LocatedChains, Vec<_>)>::default();
        let mut lent = Vec::new();
        handles
            .storage
            .locate_chains_with_all_packs(
                &demand,
                resident,
                &mut located,
                &mut chains,
                &mut bodies,
                Some(GroupTaker {
                    held,
                    groups: &mut lent,
                }),
            )
            .unwrap();
        let lent: Vec<_> = (lent.into_iter())
            .map(|groups| (groups.pack.pack_id, groups.offset, groups.bytes))
            .collect();
        assert_eq!(located.len(), demand.len(), "{name}");
        let expected = expected(&store, demand.len(), &wanted, resident, held);
        assert_eq!(lent, expected, "{name}");
        lent_any += lent.len();
    }
    assert!(lent_any > 0);
}

#[test]
fn small_reads_of_one_group_get_its_bytes_once() {
    let Some(url) = url() else { return };
    let store = Store::new(&url, "carried_held");
    Files::new(1, 1_500_000, 59).step(&storage(&store.handles), false);
    let all = chunks(&store);
    let at = |row: &chains::Row| (row.location.pack_id, row.location.group_number);
    let group = ids(all.iter().filter(|row| at(row) == at(&all[0])));
    assert!(group.len() > 1);
    let handles = store.open();
    let reader = Storage::new(handles.storage.clone()).unwrap();
    let mut kept = KeptReads::new();
    let mut read = |id: ObjectId| {
        let before = handles.diagnostics().unwrap();
        let got = reader.read_kept(&mut kept, &[id], usize::MAX);
        authentic(&[id], &got.unwrap());
        let after = handles.diagnostics().unwrap();
        (
            after.statements - before.statements,
            after.returned_bytes - before.returned_bytes,
        )
    };
    let (_, first) = read(group[0]);
    assert!(
        first > 4_096,
        "the first read gets the group: {first} bytes"
    );
    for id in &group[1..] {
        let (statements, bytes) = read(*id);
        assert!(
            statements == 1 && bytes < 1_024,
            "{statements}, {bytes} bytes"
        );
    }
}

#[test]
fn a_longer_step_is_read_with_the_statements_it_took_before() {
    let Some(url) = url() else { return };
    let store = Store::new(&url, "carried_long");
    Files::new(1, 8 << 20, 47).step(&storage(&store.handles), false);
    let all = ids(&chunks(&store));
    // The most chunks whose groups come with the locate, and one more.
    for (count, group_reads) in [(LOCATED_GROUP_OBJECTS, 0), (LOCATED_GROUP_OBJECTS + 1, 1)] {
        let (read, cost) = mounted_read(&store.open(), &all[..count]);
        authentic(&all[..count], &read.unwrap());
        let calls = (cost.statements, cost.group_reads);
        assert_eq!(calls, (1 + group_reads, group_reads), "{count}: {cost:?}");
    }
    let (read, cost) = mounted_read(&store.open(), &all);
    authentic(&all, &read.unwrap());
    let (plain, before) = cold_read(&store.open(), &all, true);
    authentic(&all, &plain.unwrap());
    let calls = (cost.statements, cost.group_reads);
    assert_eq!(calls, (before.statements, before.group_reads), "{cost:?}");
    assert!(cost.group_reads >= 4, "{cost:?}");
}

#[test]
fn a_damaged_and_a_missing_pack_fail_the_read_and_the_session_goes_on() {
    let Some(url) = url() else { return };
    let store = Store::new(&url, "carried_damaged");
    Files::new(1, 520_000, 61).step(&storage(&store.handles), false);
    let all = chunks(&store);
    let pack = all[0].location.pack_id;
    let (step, rest) = (
        ids(&all),
        ids(all.iter().filter(|row| row.location.pack_id != pack)),
    );
    let handles = store.open();
    mounted_read(&handles, &step).0.unwrap();
    let connects = handles.diagnostics().unwrap().connects;
    let mut admin = store.admin();
    admin
        .batch_execute("ALTER TABLE pack DISABLE TRIGGER ALL")
        .unwrap();
    for change in [
        "UPDATE pack SET body=set_byte(body, octet_length(body)-1, 255-get_byte(body, octet_length(body)-1)) WHERE pack_id=$1",
        "DELETE FROM pack WHERE pack_id=$1",
    ] {
        assert_eq!(admin.execute(change, &[&pack]).unwrap(), 1);
        // The error of a read that takes no groups with its locate.
        let read = mounted_read(&handles, &step).0.unwrap_err();
        let other = cold_read(&handles, &step, true).0.unwrap_err();
        assert_eq!(format!("{read:?}"), format!("{other:?}"), "{change}");
        authentic(&rest, &mounted_read(&handles, &rest).0.unwrap());
    }
    assert_eq!(handles.diagnostics().unwrap().connects, connects);
}

/// Files of 1 KiB, saved, that fill a pack and begin another; where each
/// lies, and the first pack's last group.
fn small_files(store: &Store) -> (Vec<FinalizedObject>, Vec<ObjectLocation>, usize) {
    let files: Vec<_> = (0..400).map(|n| whole(&noise(900 + n, 1_024))).collect();
    save(&storage(&store.handles), files.clone());
    let places: BTreeMap<_, _> = (rows(store).into_iter())
        .map(|row| (row.location.object_id, row.location))
        .collect();
    let places: Vec<_> = files.iter().map(|file| places[&file.id()]).collect();
    let own = places.iter().filter(|at| at.pack_id == places[0].pack_id);
    let last = own.map(|at| at.group_number).max().unwrap();
    assert!(last > 1 && places[399].group_number > 1, "{places:?}");
    (files, places, last)
}
/// A mount's reader that knows where the files lie and holds the first group
/// of each pack, and the files of each pack's second group.
fn at_the_second_groups(
    handles: &PostgresHandles,
    files: &[FinalizedObject],
    places: &[ObjectLocation],
) -> (Storage, KeptReads, Vec<ObjectId>) {
    let storage = Storage::new(handles.storage.clone()).unwrap();
    let mut kept = KeptReads::new();
    let ids = |group: usize| {
        let own = files.iter().zip(places);
        let own = own.filter(|(_, at)| at.group_number == group);
        own.map(|(file, _)| file.id()).collect::<Vec<_>>()
    };
    let all: Vec<_> = files.iter().map(FinalizedObject::id).collect();
    storage.lengths_kept(&mut kept, &all).unwrap();
    storage.read_kept(&mut kept, &ids(0), usize::MAX).unwrap();
    (storage, kept, ids(1))
}
/// What `read` sent: statements, round trips and connections.
fn sent<T>(handles: &PostgresHandles, read: impl FnOnce() -> T) -> (T, [u64; 3]) {
    let before = handles.diagnostics().unwrap();
    let read = read();
    let after = handles.diagnostics().unwrap();
    let work = [
        after.statements - before.statements,
        after.round_trips - before.round_trips,
        after.connects - before.connects,
    ];
    (read, work)
}

#[test]
fn a_pack_cut_short_fails_only_the_files_of_its_last_group() {
    let Some(url) = url() else { return };
    let store = Store::new(&url, "carried_cut");
    let (files, places, last) = small_files(&store);
    let first = places[0].pack_id;
    // The table's CHECK forbids such a body; a damaged disk does not ask it.
    let cut = "ALTER TABLE pack DROP CONSTRAINT pack_check; ALTER TABLE pack DISABLE TRIGGER ALL; \
               UPDATE pack SET body=substring(body FOR octet_length(body)-1) WHERE pack_id=";
    let mut admin = store.admin();
    admin.batch_execute(&format!("{cut}{first}")).unwrap();
    let handles = store.open();
    let reader = Storage::new(handles.storage.clone()).unwrap();
    // In a read with one result an object the server is asked for the stored
    // length too, and a cut pack fails all its files, whatever else is read.
    for each in [false, true] {
        let (mut kept, mut failed) = (KeptReads::new(), BTreeSet::new());
        for (file, at) in files.iter().zip(&places) {
            let read = match each {
                false => reader.read_kept(&mut kept, &[file.id()], usize::MAX),
                true => (reader.read_each_kept(&mut kept, &[file.id()]))
                    .and_then(|read| read.into_iter().collect()),
            };
            match read {
                Ok(read) => assert_eq!(read[0], file.canonical()),
                Err(_) => {
                    failed.insert((at.pack_id, at.group_number));
                }
            }
        }
        let expected: BTreeSet<_> = match each {
            false => [(first, last)].into(),
            true => (0..=last).map(|group| (first, group)).collect(),
        };
        assert_eq!(failed, expected, "each {each}");
    }
    // Both packs in one demand: the one statement that reads on.
    let (storage, mut kept, ids) = at_the_second_groups(&handles, &files, &places);
    let (read, work) = sent(&handles, || storage.read_kept(&mut kept, &ids, usize::MAX));
    authentic(&ids, &read.unwrap());
    assert_eq!(work, [1, 1, 0]);
}

/// A read that reads on is one statement, whatever becomes of it: one that the
/// server refused, for any reason, or whose reply was lost is the demand's
/// failure.
#[test]
fn a_read_that_reads_on_repeats_no_refused_statement() {
    let Some(url) = url() else { return };
    let store = Store::new(&url, "carried_once");
    let (files, places, _) = small_files(&store);
    // Cancelled or timed out, out of memory, disk full, a lock not had in
    // time, shut down, a damaged page of the server.
    let mut codes = vec!["57014", "53200", "53100", "55P03", "57P01", "XX001"];
    // Not allowed, no such table, raised by a function, a statement too
    // complex, and wrong values: the driver's error for these is the one for a
    // body that is not as named.
    codes.extend(["42501", "42P01", "P0001", "54001"]);
    codes.extend(["21000", "22012", "2202E", "23514"]);
    let opened: Vec<_> = (codes.into_iter())
        .map(|code| (code, store.open()))
        .collect();
    let (proxy, proxied) = FaultProxy::start(&url);
    let selection = PostgresSelection::new(&proxied, &store.name);
    let proxied =
        PostgresHandles::open_writable(&selection, chains::BINDING, chains::CURSOR).unwrap();
    let mut admin = store.admin();
    let refuse = "CREATE TABLE refusal (code text); ALTER TABLE pack RENAME TO stored; \
        CREATE FUNCTION given(body bytea) RETURNS bytea LANGUAGE plpgsql AS $$ \
        DECLARE code text := (SELECT r.code FROM SCHEMA.refusal r); BEGIN \
        IF code IS NOT NULL THEN RAISE EXCEPTION 'refused' USING ERRCODE = code; END IF; \
        RETURN body; END $$; CREATE VIEW pack AS \
        SELECT pack_id, domain, digest, length, SCHEMA.given(body) AS body, directory FROM stored";
    (admin.batch_execute(&refuse.replace("SCHEMA", &store.name))).unwrap();
    let mut refused = |handles: &PostgresHandles, code: Option<&str>, before: &dyn Fn()| {
        admin.batch_execute("DELETE FROM refusal").unwrap();
        let (storage, mut kept, ids) = at_the_second_groups(handles, &files, &places);
        let insert = "INSERT INTO refusal SELECT $1::text WHERE $1 IS NOT NULL";
        admin.execute(insert, &[&code]).unwrap();
        before();
        let (read, work) = sent(handles, || storage.read_kept(&mut kept, &ids, usize::MAX));
        (read.map(|read| authentic(&ids, &read)), work)
    };
    let read = refused(&store.handles, None, &|| {});
    assert!(matches!(read, (Ok(()), [1, 1, 0])), "{read:?}");
    for (code, handles) in &opened {
        let read = refused(handles, Some(code), &|| {});
        assert!(matches!(read, (Err(_), [1, 1, 0])), "{code}: {read:?}");
    }
    // The connection ends before the reply.
    let dialled = proxy.pids().len();
    let (read, work) = refused(&proxied, None, &|| proxy.arm(Some((0, Fault::Drop))));
    assert!(proxy.disarm().fired.is_some());
    assert!(
        matches!(read, Err(StorageError::UnknownOutcome { .. })),
        "{read:?}"
    );
    assert_eq!((work, proxy.pids().len()), ([1, 1, 0], dialled));
}

#[test]
fn a_connection_that_ends_inside_the_groups_fails_the_read_as_any_lost_reply() {
    let Some(url) = url() else { return };
    let store = Store::new(&url, "carried_lost");
    Files::new(1, 520_000, 53).step(&storage(&store.handles), false);
    let step = ids(&chunks(&store));
    let (proxy, proxied) = FaultProxy::start(&url);
    let selection = PostgresSelection::new(&proxied, &store.name);
    let handles =
        PostgresHandles::open_writable(&selection, chains::BINDING, chains::CURSOR).unwrap();
    handles.storage.enable_reopen();
    mounted_read(&handles, &step).0.unwrap();
    proxy.arm(None);
    mounted_read(&handles, &step).0.unwrap();
    let sent = proxy.disarm().log;
    let data: Vec<_> = (0..sent.len()).filter(|at| sent[*at].1 == 'D').collect();
    // The reply's first message, and its last pack's groups.
    let lost = [0, *data.last().unwrap()].map(|at| {
        proxy.arm(Some((at as u64, Fault::Drop)));
        let read = mounted_read(&handles, &step).0;
        assert!(proxy.disarm().fired.is_some());
        // The next read is served, on a new connection.
        authentic(&step, &mounted_read(&handles, &step).0.unwrap());
        read.unwrap_err()
    });
    assert_eq!(format!("{:?}", lost[1]), format!("{:?}", lost[0]));
    assert!(
        matches!(lost[1], StorageError::UnknownOutcome { .. }),
        "{lost:?}"
    );
}

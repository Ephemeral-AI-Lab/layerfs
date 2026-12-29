//! What a new session's open sends in one message with its check
//! (`backend/postgresql/session/first.rs`): the prepares of what its owner
//! sends next, and the call's first read.
//!
//! * One round trip after the login, for a reader with or without a first
//!   read; that read's answer waits for the call, equals the separate
//!   read's, and serves it once.
//! * What the message prepared is not prepared again by the reads and by
//!   the change of files it is meant for.
//! * A Store the check refuses is refused as before, whatever came along.
//! * A statement the server does not prepare is no refusal of the open: it
//!   is refused where it is used, and the others are prepared again there.
//! * A connection cut at every message of the open answers an error or a
//!   whole open, never a session that answers from a broken one.
//!
//! Needs `LAYERFS_TEST_POSTGRES_URL`; NOT_RUN without it.
use crate::support::pg::fault_proxy::{assert_reached, steps, Fault, FaultProxy};
use crate::support::{self, pg};
use layerfs_history::*;
use layerfs_persistence::{FirstRead, PostgresCheck, PostgresHandles, PostgresSelection, SqlWork};
use layerfs_storage::port::{PackPersistence, PersistenceError};

const BINDING: &[u8] = b"postgresql-opening";
const CURSOR: [u8; 32] = [77; 32];

fn work(handles: &PostgresHandles) -> SqlWork {
    handles.diagnostics().unwrap()
}

/// [round trips, prepares] between two counts.
fn since(before: &SqlWork, after: &SqlWork) -> [u64; 2] {
    [
        after.round_trips - before.round_trips,
        after.prepares - before.prepares,
    ]
}

/// A Store with one project, and the project's name.
fn store(tag: &str) -> Option<(pg::Schema, HistoryName)> {
    let schema = pg::Schema::new(pg::url()?, tag);
    let handles = schema.create(BINDING, CURSOR);
    pg::project(&handles.history, 1);
    Some((schema, support::name("project-1")))
}

/// The history context of `target` as a first read.
fn context(project: &HistoryName, target: &ContextTarget) -> FirstRead {
    FirstRead::Context(project.clone(), target.clone())
}

/// What a reader sends for objects, packs and values, none of them stored.
fn reads(handles: &PostgresHandles) -> Result<(), PersistenceError> {
    let id = support::root(9);
    let (mut rows, mut chains) = (Vec::new(), Default::default());
    let storage = &handles.storage;
    storage.locate_chains(&[id], &mut rows, &mut chains)?;
    let packs = &mut Vec::new();
    storage.locate_chains_with_all_packs(&[id], &[], &mut rows, &mut chains, packs, None)?;
    match storage.inode_values(&[7], &mut Vec::new()) {
        Err(PersistenceError::Missing) | Ok(()) => Ok(()),
        Err(error) => Err(error),
    }
}

#[test]
fn a_reader_opens_prepared_and_with_its_first_read_in_one_round_trip() {
    let Some((schema, project)) = store("opening_reader") else {
        return;
    };
    let selection = schema.selection();
    let plain = PostgresHandles::open_read_only(&selection, BINDING, CURSOR).unwrap();
    let work_branch = ContextTarget::Branch(support::name("work"));
    let absent = ContextTarget::Branch(support::name("absent"));
    for target in [&ContextTarget::Main, &work_branch, &absent] {
        let first = context(&project, target);
        let reader =
            PostgresHandles::open_reader(&selection, BINDING, CURSOR, Some(&first)).unwrap();
        let opened = work(&reader);
        assert_eq!((opened.connects, opened.round_trips), (1, 1), "one message");
        assert!(opened.prepares > 1, "{} statements", opened.prepares);
        let expected = plain.history.read_context(&project, target).unwrap();
        let found = reader.history.read_context(&project, target).unwrap();
        assert_eq!(found, expected, "{target:?}");
        let read = work(&reader);
        assert_eq!(since(&opened, &read), [0, 0], "it came with the check");
        // It serves one read; the next is sent, and prepared already.
        let found = reader.history.read_context(&project, target).unwrap();
        assert_eq!(found, expected);
        let again = work(&reader);
        assert_eq!(since(&read, &again), [1, 0]);
        reads(&reader).unwrap();
        assert_eq!(since(&again, &work(&reader))[1], 0, "nothing prepared");
    }
    // Another read than the one that came along is sent as it always was.
    let first = context(&project, &ContextTarget::Main);
    let reader = PostgresHandles::open_reader(&selection, BINDING, CURSOR, Some(&first)).unwrap();
    let opened = work(&reader);
    let found = reader.history.read_context(&project, &work_branch).unwrap();
    assert_eq!(
        found,
        plain.history.read_context(&project, &work_branch).unwrap()
    );
    assert_eq!(since(&opened, &work(&reader)), [1, 0]);
    let reader = PostgresHandles::open_reader(&selection, BINDING, CURSOR, None).unwrap();
    assert_eq!(work(&reader).round_trips, 1, "without a first read too");
    // A project's name as the first read prepares its own statement only.
    let first = FirstRead::Project(project.clone());
    let reader = PostgresHandles::open_reader(&selection, BINDING, CURSOR, Some(&first)).unwrap();
    let opened = work(&reader);
    assert_eq!((opened.round_trips, opened.prepares), (1, 1));
    let found = reader.history.layer_stack_named(&project).unwrap();
    assert_eq!(found, plain.history.layer_stack_named(&project).unwrap());
    assert!(found.is_some());
    assert_eq!(since(&opened, &work(&reader)), [0, 0]);
}

#[test]
fn a_first_read_sees_what_was_committed_before_the_open() {
    let Some((schema, project)) = store("opening_fresh") else {
        return;
    };
    let writer = schema.open(BINDING, CURSOR).unwrap();
    let work_branch = ContextTarget::Branch(support::name("work"));
    let selection = schema.selection();
    for tag in 2..5 {
        let commit = pg::commit(&writer.history, pg::branch_id(1), tag);
        let first = context(&project, &work_branch);
        let reader =
            PostgresHandles::open_reader(&selection, BINDING, CURSOR, Some(&first)).unwrap();
        let found = reader.history.read_context(&project, &work_branch).unwrap();
        assert_eq!(
            found.branch.and_then(|branch| branch.head_commit),
            Some(commit.id)
        );
    }
}

#[test]
fn a_store_the_check_refuses_is_refused_whatever_came_along() {
    let Some((schema, project)) = store("opening_refused") else {
        return;
    };
    let open = |check, binding: &[u8]| {
        let selection = schema.selection().with_check(check);
        let first = context(&project, &ContextTarget::Main);
        let plain = PostgresHandles::open_read_only(&selection, binding, CURSOR);
        let reader = PostgresHandles::open_reader(&selection, binding, CURSOR, Some(&first));
        assert_eq!(reader.as_ref().err(), plain.as_ref().err());
        reader.is_ok()
    };
    for check in [PostgresCheck::Full, PostgresCheck::Light] {
        assert!(open(check, BINDING));
        assert!(!open(check, b"another-binding"));
    }
    let version = |v| format!("UPDATE store_policy SET schema_version={v}");
    let mut admin = schema.admin();
    let drop = "ALTER TABLE store_policy DROP CONSTRAINT store_policy_schema_version_check";
    admin.batch_execute(drop).unwrap();
    admin.batch_execute(&version(9)).unwrap();
    for check in [PostgresCheck::Full, PostgresCheck::Light] {
        assert!(!open(check, BINDING), "{check:?}");
    }
}

#[test]
fn a_statement_the_server_does_not_prepare_is_no_refusal_of_the_open() {
    let Some((schema, project)) = store("opening_unprepared") else {
        return;
    };
    // Only the Full check reads the tables' definition.
    let selection = schema.selection().with_check(PostgresCheck::Light);
    let mut admin = schema.admin();
    let rename = "ALTER TABLE inode_value_block RENAME TO away";
    admin.batch_execute(rename).unwrap();
    let first = context(&project, &ContextTarget::Main);
    let reader = PostgresHandles::open_reader(&selection, BINDING, CURSOR, Some(&first)).unwrap();
    let opened = work(&reader);
    let context = reader.history.read_context(&project, &ContextTarget::Main);
    assert!(context.unwrap().stack.is_some());
    // The refused prepare undid the others: the read's text is prepared
    // where it is asked for, and its answer had come.
    assert_eq!(since(&opened, &work(&reader)), [1, 1]);
    let (mut rows, mut chains) = (Vec::new(), Default::default());
    let ids = [support::root(9)];
    for _ in 0..2 {
        let read = reader.storage.locate_chains(&ids, &mut rows, &mut chains);
        assert_eq!(read, Ok(()), "a read of the other tables");
        let values = reader.storage.inode_values(&[7], &mut Vec::new());
        assert!(values.is_err(), "refused where it is used");
    }
    admin
        .batch_execute("ALTER TABLE away RENAME TO inode_value_block")
        .unwrap();
    reads(&reader).unwrap();
}

#[test]
fn an_open_cut_at_reply_boundaries_is_whole_or_an_error() {
    opening_cuts(false);
}

#[test]
#[ignore = "load: tools/run_tests.py load"]
fn an_open_cut_at_any_message_is_whole_or_an_error() {
    opening_cuts(true);
}

fn opening_cuts(exhaustive: bool) {
    let Some((schema, project)) = store("opening_cut") else {
        return;
    };
    let (proxy, proxied) = FaultProxy::start(&schema.url);
    let selection = PostgresSelection::new(&proxied, &schema.name);
    let first = context(&project, &ContextTarget::Main);
    let open = || PostgresHandles::open_reader(&selection, BINDING, CURSOR, Some(&first));
    proxy.arm(None);
    let whole = open().unwrap();
    let clean = proxy.disarm();
    let seen = clean.seen;
    let expected = whole.history.read_context(&project, &ContextTarget::Main);
    let expected = expected.unwrap();
    let mut opened = 0;
    // The check, prepares and first read share a flight. Keep both
    // ends of the data, command and description sequences inside it.
    let mut cuts = steps(&clean.log, Fault::Drop);
    for kind in ['D', 'C', 'T', 'n', 'K'] {
        let mut matches = clean.log.iter().enumerate().filter(|(_, m)| m.1 == kind);
        if let Some((first, _)) = matches.next() {
            cuts.push(first as u64);
        }
        if let Some((last, _)) = matches.next_back() {
            cuts.push(last as u64);
        }
    }
    for at in 0..seen {
        if !exhaustive && !cuts.contains(&at) {
            continue;
        }
        let connections = proxy.pids().len();
        proxy.arm(Some((at, Fault::Drop)));
        let reader = open();
        let window = proxy.disarm();
        assert_eq!(
            proxy.pids().len(),
            connections + 1,
            "message {at}: one login"
        );
        assert!(window.fired.is_some(), "message {at}");
        if !exhaustive {
            assert_reached(&clean.log, &window.log, at, "opening");
        }
        let Ok(reader) = reader else { continue };
        // The check's own answer was whole; what was lost is an error of
        // the read that asks for it, never another answer.
        opened += 1;
        match reader.history.read_context(&project, &ContextTarget::Main) {
            Ok(found) => assert_eq!(found, expected, "message {at}"),
            Err(error) => assert!(error.unknown(), "message {at}: {error:?}"),
        }
    }
    eprintln!("opening_cut: {seen} messages, {opened} opens stood");
}

#[test]
fn a_writer_prepares_what_a_change_of_files_and_a_mount_send() {
    let Some((schema, project)) = store("opening_writer") else {
        return;
    };
    let handles = schema.open(BINDING, CURSOR).unwrap();
    let opened = work(&handles);
    handles.storage.prepare_sdk_writes().unwrap();
    let prepared = work(&handles);
    assert_eq!(since(&opened, &prepared)[0], 1, "one flight");
    let storage = pg_storage(&handles);
    let save = storage.begin_save().unwrap();
    save.accept(object(b"a file")).unwrap();
    let id = object(b"a file").id();
    save.finish().unwrap();
    assert_eq!(
        storage.reader().unwrap().read_objects(&[id]).unwrap(),
        [object(b"a file").canonical()]
    );
    let branch = pg::branch_id(1);
    let snapshot = handles.history.branch_snapshot(branch).unwrap().unwrap();
    let head = snapshot.branch.head_commit;
    assert_eq!(head, None, "{project:?} starts at its Layer");
    let layer = snapshot.branch.base_layer;
    let node = work(&handles);
    handles.history.layer(layer).unwrap();
    let read = work(&handles);
    assert_eq!(read.prepares, node.prepares, "the node a change follows");
}

fn pg_storage(handles: &PostgresHandles) -> layerfs_storage::Storage {
    layerfs_storage::Storage::new(handles.storage.clone()).unwrap()
}

fn object(bytes: &[u8]) -> layerfs_content::FinalizedObject {
    let canonical = layerfs_content::object::codec::encode_bytes_object(bytes).unwrap();
    layerfs_content::FinalizedObject::new(layerfs_content::ObjectRole::FileState, canonical)
        .unwrap()
}

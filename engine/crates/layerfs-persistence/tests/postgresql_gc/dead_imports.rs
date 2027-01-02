//! #1685: a compaction drops what dead imports left, their
//! labels and their working rows, whatever host the import ran on, and the
//! label of a compaction that died in its mark.
//!
//! An import holds the Store key shared from before its label until it ends,
//! on one connection that never reopens (pinned in `layerfs-project`,
//! `tests/init/postgresql.rs`), so a compaction that holds the key alone knows
//! that every import label is dead.
//!
//! Needs `LAYERFS_TEST_POSTGRES_URL`; NOT_RUN without it.
use crate::compact::store_advisory_key;
use crate::{old_import, support};
use layerfs_history::records::{GcIntent, GcIntentKind, GcScopeKind, StackInitialization};
use layerfs_history::{CatalogId, HistoryCatalog, HistoryError};
use layerfs_persistence::{CompactPath, CompactRequest, PostgresHandles};
use std::time::{Duration, Instant};
use support::pg::{project, url, Schema};
use support::{branch_id, name, root, stack};

const CURSOR: [u8; 32] = [54; 32];

/// The project whose import left rows.
const APP: u8 = 3;

fn op(tag: u8) -> [u8; 16] {
    [tag; 16]
}

/// `label` as another host's process writes it: a boot this one cannot judge.
fn elsewhere(label: GcIntent) -> GcIntent {
    let boot = format!("boot:{:032x}:test:{}", u128::MAX, label.op_id[0]);
    label.owned(Some("pid:1@1@ns:1"), Some(&boot))
}

/// The label an import of project `tag` on another host registers.
fn import(tag: u8) -> GcIntent {
    let (kind, scope) = (GcIntentKind::Init, GcScopeKind::Project);
    let label = GcIntent::shared(op(tag), kind, scope, stack(tag).as_slice());
    elsewhere(label.named(Some("app"), None).with_phase(Some("init")))
}

fn compact(handles: &PostgresHandles, tag: u8) -> Result<CompactPath, HistoryError> {
    let request = CompactRequest {
        op_id: op(tag),
        ..CompactRequest::default()
    };
    handles.compact(&request).map(|receipt| receipt.path)
}

struct Store(Schema);

impl Store {
    fn new(url: String, tag: &str) -> (Self, PostgresHandles) {
        let store = Self(Schema::new(url, tag));
        let handles = store.0.create(store.0.name.as_bytes(), CURSOR);
        (store, handles)
    }

    fn open(&self) -> PostgresHandles {
        self.0.open(self.0.name.as_bytes(), CURSOR).unwrap()
    }

    /// Ends the one connection that holds the Store key, and waits for it.
    fn kill(&self) {
        let key = store_advisory_key(self.0.name.as_bytes());
        let ended = (self.0.admin())
            .query(
                "SELECT pg_terminate_backend(pid, 30000) FROM pg_locks \
                  WHERE locktype='advisory' AND granted AND objsubid=1 \
                    AND database=(SELECT oid FROM pg_database WHERE datname=current_database()) \
                    AND (classid::bigint << 32) | objid::bigint = $1",
                &[&key],
            )
            .unwrap();
        assert_eq!(ended.len(), 1, "the import holds the Store key");
        assert!(ended[0].get::<_, bool>(0));
    }

    /// The rows an import of an older version has written of 4 files; the
    /// number its operation took.
    fn import_rows(&self) -> i64 {
        let mut admin = self.0.admin();
        admin
            .batch_execute(&old_import::rows(true, [APP; 16], 4))
            .unwrap();
        let sql = "SELECT max(operation_id) FROM init_operation";
        admin.query_one(sql, &[]).unwrap().get(0)
    }

    /// Waits until a statement of the Store waits for a lock on `table`.
    fn wait_for_waiter(&self, table: &str) {
        let mut admin = self.0.admin();
        let sql = "SELECT EXISTS (SELECT 1 FROM pg_locks \
                    WHERE NOT granted AND relation = $1::text::regclass)";
        let deadline = Instant::now() + Duration::from_secs(15);
        while !admin.query_one(sql, &[&table]).unwrap().get::<_, bool>(0) {
            assert!(Instant::now() < deadline, "nothing waits for {table}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn rows(&self) -> [i64; 3] {
        old_import::TABLES.map(|table| {
            let sql = format!("SELECT count(*) FROM {table}");
            self.0.admin().query_one(&sql, &[]).unwrap().get(0)
        })
    }

    /// The labels left, as `kind state`, in op order.
    fn labels(&self) -> Vec<String> {
        let sql = "SELECT kind || ' ' || state FROM gc_intent ORDER BY op_id";
        let rows = self.0.admin().query(sql, &[]).unwrap();
        rows.iter().map(|row| row.get(0)).collect()
    }
}

/// The refusal names the import `tag`.
fn assert_busy_with_import(refused: Result<CompactPath, HistoryError>, tag: u8) {
    let Err(HistoryError::BusyOp(state)) = &refused else {
        panic!("a held import refuses the compaction: {refused:?}");
    };
    assert_eq!(state.kind, GcIntentKind::Init, "{state:?}");
    assert_eq!(state.op, format!("{tag:02x}").repeat(16), "{state:?}");
}

#[test]
fn a_label_an_import_on_another_host_left_blocks_no_compaction() {
    let Some(url) = url() else { return };
    let (store, handles) = Store::new(url, "dead_label");
    let killed = store.open();
    killed.history.gc_register(&import(1)).unwrap();
    store.kill();
    assert_eq!(store.labels(), ["init live"]);

    assert_eq!(compact(&handles, 10), Ok(CompactPath::None));
    assert_eq!(store.labels(), [""; 0]);
}

/// The label a compaction on another host registers.
fn compaction(store: &Store, tag: u8) -> GcIntent {
    let catalog = CatalogId::derive(store.0.name.as_bytes()).unwrap();
    let (kind, scope) = (GcIntentKind::Compaction, GcScopeKind::Store);
    let label = GcIntent::operation(op(tag), kind, scope, catalog.as_slice());
    elsewhere(label.with_phase(Some("mark")))
}

/// A compaction that ends in its mark leaves only its label: its op record
/// comes with the mark's result.
#[test]
fn a_compaction_that_died_in_its_mark_refuses_only_while_it_lives() {
    let Some(url) = url() else { return };
    let (store, handles) = Store::new(url, "dead_mark");
    let other = store.open();
    for uncertain in [false, true] {
        let killed = store.open();
        killed.history.gc_register(&compaction(&store, 1)).unwrap();
        if uncertain {
            assert!(killed.history.gc_mark_uncertain(&op(1)).unwrap());
        }
        let refused = compact(&handles, 10);
        let expected = match uncertain {
            false => matches!(&refused, Err(HistoryError::BusyOp(_))),
            true => matches!(&refused, Err(HistoryError::Unresolved(_))),
        };
        assert!(expected, "a live compaction refuses: {refused:?}");
        assert_eq!(store.labels().len(), 1);

        store.kill();
        assert!(other.history.gc_register(&import(2)).is_err());
        assert_eq!(compact(&handles, 11), Ok(CompactPath::None));
        assert_eq!(store.labels(), [""; 0]);
        other.history.gc_register(&import(2)).unwrap();
        other.history.gc_release(&op(2)).unwrap();
    }
}

/// A guard that also passes before this rule: a dead import that left rows was
/// found there already, one that left only its label was not.
#[test]
fn a_dead_imports_rows_go_with_its_label() {
    let Some(url) = url() else { return };
    let (store, handles) = Store::new(url, "dead_rows");
    let killed = store.open();
    killed.history.gc_register(&import(APP)).unwrap();
    let first = store.import_rows();
    assert_eq!(store.rows(), [1, 5, 4]);
    store.kill();

    assert_eq!(compact(&handles, 10), Ok(CompactPath::None));
    assert_eq!(store.labels(), [""; 0]);
    assert_eq!(store.rows(), [0; 3]);
    // The numbers of operations go on: none is ever given twice.
    assert!(store.import_rows() > first);
}

#[test]
fn a_live_import_refuses_until_its_connection_ends_and_then_publishes_nothing() {
    let Some(url) = url() else { return };
    let (store, handles) = Store::new(url, "live_import");
    let importing = store.open();
    importing.history.gc_register(&import(APP)).unwrap();
    store.import_rows();

    assert_busy_with_import(compact(&handles, 10), APP);
    assert_eq!(store.labels(), ["init live"]);
    assert_eq!(store.rows(), [1, 5, 4]);

    store.kill();
    assert_eq!(compact(&handles, 11), Ok(CompactPath::None));
    let project = StackInitialization {
        logical: 10,
        stack: stack(APP),
        name: name("app"),
        scope: root(200),
        profile: root(201),
        genesis_root: root(1),
    };
    let published = (importing.history.held_by(Some(op(APP)))).initialize_project(
        &project,
        branch_id(APP),
        name("main"),
    );
    assert!(published.is_err(), "{published:?}");
    assert_eq!(handles.history.layer_stack(stack(APP)), Ok(None));
}

/// Marking a label uncertain ends no import: only its connection tells.
#[test]
fn an_import_marked_uncertain_refuses_until_its_connection_ends() {
    let Some(url) = url() else { return };
    let (store, handles) = Store::new(url, "uncertain");
    let importing = store.open();
    importing.history.gc_register(&import(APP)).unwrap();
    assert!(importing.history.gc_mark_uncertain(&op(APP)).unwrap());

    let refused = compact(&handles, 10);
    assert!(
        matches!(refused, Err(HistoryError::Unresolved(_))),
        "{refused:?}"
    );
    assert_eq!(store.labels(), ["init uncertain"]);

    store.kill();
    assert_eq!(compact(&handles, 11), Ok(CompactPath::None));
    assert_eq!(store.labels(), [""; 0]);
}

/// A mount and a merge take their keys again after a lost connection, so
/// without a key their labels still say that they may be alive.
#[test]
fn labels_of_mounts_and_merges_and_settled_imports_stay() {
    let Some(url) = url() else { return };
    let (store, handles) = Store::new(url, "other_labels");
    let (stack_id, branch, _) = project(&handles.history, 1);
    let killed = store.open();
    let mount = GcIntent::shared(
        op(1),
        GcIntentKind::Mount,
        GcScopeKind::Branch,
        branch.as_slice(),
    );
    let merge = GcIntent::shared(
        op(2),
        GcIntentKind::Merge,
        GcScopeKind::Project,
        stack_id.as_slice(),
    );
    // The mount registers on a connection of its own; each is ended in turn.
    let mount = elsewhere(mount.in_project(stack_id.as_slice()));
    killed.history.gc_register(&mount).unwrap();
    store.kill();
    let killed = store.open();
    killed.history.gc_register(&elsewhere(merge)).unwrap();
    killed.history.gc_register(&import(3)).unwrap();
    assert!(killed.history.gc_mark_uncertain(&op(3)).unwrap());
    assert!(killed.history.gc_release_done(&op(3), "operator").unwrap());
    killed.history.gc_register(&import(4)).unwrap();
    store.kill();

    let refused = compact(&handles, 10);
    assert!(
        matches!(refused, Err(HistoryError::MountsActive(_))),
        "{refused:?}"
    );
    assert_eq!(store.labels(), ["mount live", "merge live", "init done"]);

    handles.history.gc_release(&op(1)).unwrap();
    let refused = compact(&handles, 11);
    assert!(
        matches!(&refused, Err(HistoryError::BusyOp(state)) if state.kind == GcIntentKind::Merge),
        "{refused:?}"
    );
    assert_eq!(store.labels(), ["merge live", "init done"]);
}

/// A session's own shared key does not refuse its exclusive claim.
#[test]
fn an_import_of_the_compactions_own_session_refuses() {
    let Some(url) = url() else { return };
    let (store, handles) = Store::new(url, "own_import");
    handles.history.gc_register(&import(APP)).unwrap();
    store.import_rows();

    assert_busy_with_import(compact(&handles, 10), APP);
    assert_eq!(store.labels(), ["init live"]);
    assert_eq!(store.rows(), [1, 5, 4]);

    // An operator settled the label; the import still runs and needs its rows.
    let operator = store.open();
    assert!((operator.history)
        .gc_release_done(&op(APP), "operator")
        .unwrap());
    assert_eq!(compact(&handles, 11), Ok(CompactPath::None));
    assert_eq!(store.rows(), [1, 5, 4]);
}

/// The same, for an import that another thread registers while the compaction
/// is on its way. The session runs its callers' turns in order, so a held
/// table puts the turns in the one order that matters: the compaction claims
/// the Store key, then the import takes its key and writes its label, then the
/// compaction drops dead labels. A guard: it also passes before this rule.
#[test]
fn an_import_registered_during_its_own_sessions_compaction_keeps_its_label() {
    let Some(url) = url() else { return };
    let (store, handles) = Store::new(url, "own_race");
    let queued = || std::thread::sleep(Duration::from_millis(200));
    let mut admin = store.0.admin();
    let mut gate = admin.transaction().unwrap();
    gate.batch_execute(
        "LOCK TABLE branch IN ACCESS EXCLUSIVE MODE; \
         SAVEPOINT claim; LOCK TABLE gc_op IN ACCESS EXCLUSIVE MODE",
    )
    .unwrap();
    std::thread::scope(|threads| {
        let compacting = threads.spawn(|| compact(&handles, 10));
        store.wait_for_waiter("gc_op");
        // Next in line, so that the claim stays queued behind it.
        threads.spawn(|| handles.history.branch(branch_id(1)));
        queued();
        gate.batch_execute("ROLLBACK TO claim").unwrap();
        store.wait_for_waiter("branch");
        queued();
        let importing = threads.spawn(|| handles.history.gc_register(&import(APP)));
        queued();
        gate.rollback().unwrap();

        // On a busy machine a caller may queue late: then the compaction ends
        // first or refuses the import. In every order one of them succeeds.
        let imported = importing.join().unwrap();
        let compacted = compacting.join().unwrap();
        let ended = format!("import {imported:?}, compaction {compacted:?}");
        assert!(imported.is_ok() || compacted.is_ok(), "{ended}");
        if imported.is_ok() {
            assert_eq!(store.labels(), ["init live"], "{ended}");
        }
    });
}

#[test]
fn a_reader_of_the_working_tables_refuses_within_the_lock_timeout() {
    let Some(url) = url() else { return };
    let (store, handles) = Store::new(url, "reader");
    drop(handles);
    let killed = store.open();
    killed.history.gc_register(&import(APP)).unwrap();
    store.import_rows();
    store.kill();

    let mut selection = store.0.selection();
    selection.lock_timeout_ms = 1_000;
    let binding = store.0.name.as_bytes();
    let handles = PostgresHandles::open_writable(&selection, binding, CURSOR).unwrap();
    let mut reader = store.0.admin();
    let mut reading = reader.transaction().unwrap();
    reading.query("SELECT name FROM init_entry", &[]).unwrap();
    let started = Instant::now();
    assert_eq!(compact(&handles, 10), Err(HistoryError::Busy));
    let waited = started.elapsed();
    assert!(waited >= Duration::from_secs(1), "{waited:?}");
    assert!(waited < Duration::from_secs(15), "{waited:?}");
    assert_eq!(store.labels(), ["init live"], "both go or neither");
    assert_eq!(store.rows(), [1, 5, 4]);

    reading.rollback().unwrap();
    assert_eq!(compact(&handles, 11), Ok(CompactPath::None));
    assert_eq!(store.rows(), [0; 3]);
}

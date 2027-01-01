//! layerfs-project#471: the calls that register a label publish under it. Once
//! it is gone they refuse `Conflict`, and the project is as it was.
//!
//! The cases are those of PR 1848 (nanami-0713), for the calls that publish.
use crate::{adversary, gc_races, mount_tester};
use adversary::{commit, commit_forced, tree_of, verdict, write, Node, TestStore, Verdict};
use layerfs_history::records::GcScopeKind;
use layerfs_history::{HistoryError, HistoryName, LayerStackId};
use layerfs_persistence::Handles;
use layerfs_protocol::sdk::SdkValue;
use layerfs_storage::Storage;
use layerfs_store_service::store::{CommitError, CommitPhase};
use std::time::{Duration, Instant};

const SEED: &[(&str, &[u8])] = &[("/seed", b"seed\n")];
const GONE: HistoryError = HistoryError::Conflict("holder label is gone");

/// A Workspace whose label is released, uncertain or `done` refuses its plain
/// and its forced Commit and stays readable; a sibling's Commit lands.
#[test]
fn a_workspace_whose_label_is_gone_commits_nothing_and_a_sibling_does() {
    for store in TestStore::both("holder-bound", SEED) {
        let service = store.open();
        let history = service.service.opened.store.history();
        for state in ["released", "uncertain", "done"] {
            let branch = store.fork(state);
            let workspace = service.bind(branch);
            let scope = GcScopeKind::Branch;
            let labels = history.gc_intents(scope, branch.as_slice()).unwrap();
            let op = labels[0].op_id;
            match state {
                "released" => history.gc_release(&op).unwrap(),
                _ => store.legacy_holder(&op, state),
            }
            // Rebinding the same Branch must never give the old Workspace
            // permission to publish under its replacement's label.
            let replacement = (state == "released").then(|| service.bind(branch));
            if replacement.is_some() {
                let current = history.gc_intents(scope, branch.as_slice()).unwrap();
                assert_eq!(current.len(), 1);
                assert_ne!(current[0].op_id, op);
                // PostgreSQL can refuse on the replacement's key before
                // looking up the old ID. Neither outcome deletes a label.
                assert!(matches!(
                    history.gc_drop_holder(&labels[0], true),
                    Ok(false) | Err(HistoryError::Busy)
                ));
            }
            let before = store.tree(branch);
            for how in [commit, commit_forced] {
                write(&workspace, "/dirty", state.as_bytes());
                let failed = how(&workspace).expect_err(state);
                assert_eq!(failed.phase, CommitPhase::Publish, "{state}: {failed}");
                let gone = matches!(&failed.error, CommitError::History(error) if *error == GONE);
                assert!(gone && failed.unpublished(), "{state}: {failed}");
            }
            assert_eq!(store.tree(branch), before, "{state}");
            let dirty = Some(Node::File(state.as_bytes().to_vec()));
            assert_eq!(tree_of(&workspace).get("/dirty").cloned(), dirty);
            if let Some(new) = replacement {
                write(&new, "/replacement", b"fresh");
                assert!(matches!(verdict(&commit(&new)), Verdict::Committed(_)));
            }
        }
        let workspace = service.bind(store.fork("sibling"));
        write(&workspace, "/b", b"b\n");
        assert!(matches!(
            verdict(&commit(&workspace)),
            Verdict::Committed(_)
        ));
        service.stop();
    }
}

/// A label that goes between the check and the end of a save does not refuse
/// that save. On PostgreSQL a Workspace's plain and its forced Commit is
/// stopped there, the connection that proves its mount alive is ended, and its
/// label is deleted. A removal of the Branch or a compaction that starts then
/// answers only once the save has ended: the Commit lands whole, no file and
/// no object is lost, and the Workspace's next Commit is refused: for its
/// label, its removed Branch or the compacted Store, whichever it meets first.
/// This is about the cleanups, which wait; the tests beside it show that the
/// label is read.
///
/// On SQLite a save is the one writer, so nothing can delete its label.
#[test]
fn a_label_that_goes_in_the_middle_of_a_save_loses_nothing() {
    for (case, forced, compacts) in [
        ("plain-remove", false, false),
        ("forced-remove", true, false),
        ("plain-compact", false, true),
        ("forced-compact", true, true),
    ] {
        let Some(store) = TestStore::postgres(&format!("holder-{case}"), SEED) else {
            return;
        };
        let how = if forced { commit_forced } else { commit };
        let (branch, other) = (store.fork("work"), store.fork("other"));
        let (service, cleaner) = (store.open(), store.open());
        // Bytes for a compaction to collect, of a Branch that is gone.
        let trash = service.bind(store.fork("trash"));
        write(&trash, "/dead", &adversary::random_bytes(41, 4 << 20));
        assert!(matches!(verdict(&commit(&trash)), Verdict::Committed(_)));
        service.unmount(trash);
        let remove = |name| cleaner.call("branch.remove", vec![("branch", SdkValue::text(name))]);
        remove("trash").unwrap();

        let workspace = service.bind(branch);
        write(&workspace, "/first", b"first\n");
        assert!(matches!(
            verdict(&commit(&workspace)),
            Verdict::Committed(_)
        ));
        let middle = adversary::random_bytes(42, 300_000);
        write(&workspace, "/middle", &middle);

        // Each save now stops at its Commit row, which it writes after it has
        // read its label.
        let (mut admin, mut gate) = (store.admin(), store.admin());
        admin
            .batch_execute(
                "CREATE FUNCTION holder_stop() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN \
                 PERFORM pg_advisory_xact_lock(471, 1); RETURN NEW; END $$; \
                 CREATE TRIGGER holder_stop BEFORE INSERT ON \"commit\" FOR EACH ROW \
                 EXECUTE FUNCTION holder_stop()",
            )
            .unwrap();
        gate.batch_execute("SELECT pg_advisory_lock(471, 1)")
            .unwrap();
        // Who waits for a lock: the save for the test, and a session that
        // begins a write of this Store.
        let schema = store.postgres.clone().unwrap().1;
        let waits = |admin: &mut postgres::Client| -> (bool, bool) {
            let sql = "SELECT coalesce(bool_or(s.stopped), false), \
                       coalesce(bool_or(NOT s.stopped AND a.wait_event_type = 'Lock' \
                       AND position($1 IN a.query) > 0), false) FROM pg_stat_activity a, \
                       LATERAL (SELECT EXISTS (SELECT 1 FROM pg_locks l WHERE l.pid = a.pid \
                       AND l.locktype = 'advisory' AND l.classid = 471 AND NOT l.granted) \
                       AS stopped) s WHERE a.datname = current_database()";
            let row = admin.query_one(sql, &[&schema]).unwrap();
            (row.get(0), row.get(1))
        };
        let rows = store.commit_rows();
        let (saved, cleaned) = std::thread::scope(|scope| {
            let saving = scope.spawn(|| verdict(&how(&workspace)));
            let limit = Duration::from_secs(20);
            let until = |admin: &mut postgres::Client, all: (bool, bool)| {
                adversary::wait_until(limit, || waits(admin) == all)
            };
            assert!(until(&mut admin, (true, false)), "{case}: the save stops");

            let key = mount_tester::mount_keys(&store, branch)[2];
            let mounts = mount_tester::holders(&mut admin, key, &[]);
            assert!(!mounts.is_empty(), "{case}: the mount holds its Branch");
            for (pid, _) in mounts {
                assert!(mount_tester::terminate(&mut admin, pid), "{case}");
            }
            let handles = store.handles();
            let history = adversary::history(&handles);
            let labels = || history.gc_intents(GcScopeKind::Branch, branch.as_slice());
            for label in labels().unwrap() {
                history.gc_release(&label.op_id).unwrap();
            }
            assert_eq!(labels().unwrap(), [], "{case}: the label is gone");
            handles.close();

            let (answered, answer) = std::sync::mpsc::channel();
            let (store, remove) = (&store, &remove);
            scope.spawn(move || {
                let clean = || match compacts {
                    true => gc_races::compact(store, 9),
                    false => remove("work").map_or_else(|error| error.code, |_| "Ok".into()),
                };
                answered.send(clean()).unwrap();
            });
            let blocked = until(&mut admin, (true, true));
            let early = answer.try_recv();
            assert!(blocked && early.is_err(), "{case}: {early:?} in the save");
            assert_eq!(store.commit_rows(), rows, "{case}: it has not landed yet");
            gate.batch_execute("SELECT pg_advisory_unlock(471, 1)")
                .unwrap();
            (saving.join().unwrap(), answer.recv_timeout(limit).unwrap())
        });
        println!("HOLDER_MIDDLE {case}: the save {saved:?}, the cleanup {cleaned}");
        let Verdict::Committed(saved) = saved else {
            panic!("{case}: {saved:?}")
        };
        admin
            .batch_execute("DROP TRIGGER holder_stop ON \"commit\"")
            .unwrap();
        write(&workspace, "/late", b"late\n");
        let late = verdict(&how(&workspace));
        assert!(matches!(late, Verdict::Refused(_)), "{case}: {late:?}");
        drop(workspace);
        service.abandon();
        cleaner.abandon();

        let seed = adversary::seed_tree(SEED);
        assert_eq!(store.tree(other), seed, "{case}: the other Branch");
        if compacts {
            assert_eq!(cleaned, "Ok(rebuild)", "{case}");
            assert_eq!(store.chain(branch)[0].id, saved, "{case}");
            let files: [(&str, &[u8]); 2] = [("/first", b"first\n"), ("/middle", &middle)];
            assert_eq!(store.tree(branch), adversary::with(seed, &files), "{case}");
        } else {
            assert_eq!(cleaned, "Ok", "{case}");
            assert_eq!(store.commit_rows(), rows + 1, "{case}");
        }
        assert_eq!(store.integrity_failures(), [""; 0], "{case}");
    }
}

/// On PostgreSQL a trigger deletes each label as it is registered: the file
/// calls, both merges, a publication and an Init then refuse. What needs no
/// label answers as before, and so does every call once the trigger is gone.
#[test]
fn the_calls_that_publish_refuse_once_their_label_is_gone() {
    let Some(store) = TestStore::postgres("holder-calls", SEED) else {
        eprintln!("NOT_RUN: LAYERFS_TEST_POSTGRES_URL is unset");
        return;
    };
    let (work, side, left) = (store.fork("work"), store.fork("side"), store.fork("left"));
    let service = store.open();
    let history = service.service.opened.store.history();
    let text = |value: &str| SdkValue::text(value);
    let file = |branch: &str, path: &str| {
        let fields = [("branch", branch), ("path", path), ("content", "new\n")];
        service.call(
            "file.write",
            fields.map(|(key, value)| (key, text(value))).to_vec(),
        )
    };
    file("work", "/work").unwrap();
    file("side", "/side").unwrap();
    let publish = |branch: &str| {
        let fields = vec![("branch", text(branch)), ("force", SdkValue::Bool(true))];
        service.call("branch.publish", fields)
    };
    publish("work").unwrap();
    let state = || {
        let heads = [work, side, left].map(|branch| history.branch(branch).unwrap());
        (history.layer_stack(store.stack).unwrap(), heads)
    };
    let before = state();
    store
        .admin()
        .batch_execute(
            "CREATE FUNCTION holder_drop() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN \
             DELETE FROM gc_intent WHERE op_id = NEW.op_id; RETURN NEW; END $$; \
             CREATE TRIGGER holder_drop AFTER INSERT ON gc_intent FOR EACH ROW \
             EXECUTE FUNCTION holder_drop()",
        )
        .unwrap();
    let merge = |fields: &[(&'static str, &str)]| {
        let fields = fields.iter().map(|(key, value)| (*key, text(value)));
        service.call("branch.merge", fields.collect())
    };
    let calls = [
        ("a file call", file("work", "/new")),
        (
            "a merge into a new Branch",
            merge(&[("branch", "work"), ("with", "side"), ("name", "merged")]),
        ),
        (
            "a merge into its Branch",
            merge(&[("branch", "work"), ("with", "side")]),
        ),
        (
            "a fast-forward",
            merge(&[("branch", "left"), ("with", "work")]),
        ),
        ("a publication", publish("side")),
    ];
    for (what, answer) in calls {
        assert_eq!(answer.expect_err(what).code, "Conflict", "{what}");
    }
    let created = LayerStackId::from_authority([0x47; 16]);
    let source = store.dir.join("source");
    std::fs::create_dir_all(&source).unwrap();
    let Handles::Postgres(handles) = store.handles() else {
        panic!("a PostgreSQL Store")
    };
    let storage = Storage::new(handles.storage.clone()).unwrap();
    let request = layerfs_project::InitRequest {
        source: &source,
        acquisition: &handles.acquisition,
        stack: created,
        name: HistoryName::new("created").unwrap(),
        scope_seed: [0x47; 32],
        deadline: Instant::now() + Duration::from_secs(60),
    };
    let created = layerfs_telemetry::timer::Timing::disabled("init", |timing| {
        layerfs_project::init(&storage, &handles.history, request, timing)
    })
    .0;
    let gone =
        matches!(&created, Err(layerfs_project::ProjectError::History(error)) if *error == GONE);
    assert!(gone, "{created:?}");
    let request = layerfs_project::store::AddRequest {
        source,
        store: store.selection.clone(),
        binding: store.binding.clone(),
        cursor_key: adversary::CURSOR,
        stack: LayerStackId::from_authority([0x48; 16]),
        stack_name: HistoryName::new("added").unwrap(),
        branch: layerfs_history::BranchId::from_authority([0x48; 16]),
        branch_name: HistoryName::new("main").unwrap(),
        scope_seed: [0x48; 32],
        commands: layerfs_project::CommandUser::default(),
        deadline: Instant::now() + Duration::from_secs(60),
    };
    let added = layerfs_telemetry::timer::Timing::disabled("add", |timing| {
        let api = layerfs_project::store::ProjectApi::new();
        api.add_project(request, timing, Default::default())
    })
    .0;
    let error = added.expect_err("an Init of a live Store").error;
    assert!(
        format!("{error:?}").contains("holder label is gone"),
        "{error:?}"
    );
    let page = layerfs_history::Page {
        cursor: None,
        limit: 10,
    };
    assert_eq!(history.layer_stacks(&page).unwrap().records.len(), 1);
    assert_eq!(publish("work").unwrap().get_text("kind"), Some("UpToDate"));
    assert_eq!(state(), before);
    store
        .admin()
        .batch_execute("DROP TRIGGER holder_drop ON gc_intent")
        .unwrap();
    file("work", "/new").unwrap();
    service.stop();
}

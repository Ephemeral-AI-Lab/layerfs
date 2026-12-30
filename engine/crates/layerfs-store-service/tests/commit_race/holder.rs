//! layerfs-project#471: a writer whose label is gone refuses before it
//! publishes — `Conflict("holder label is gone")`, nothing in history changed
//! — on SQLite and on PostgreSQL.
//!
//! * A bound Workspace whose label is released, marked uncertain or retained
//!   `done` refuses its fused and its forced Commit at `Publish`; its
//!   committed files stay readable and a sibling Branch publishes.
//! * On PostgreSQL, where a fixture trigger may be added to an open Store
//!   (a SQLite Store's schema is checked at every open): while the trigger
//!   deletes every label as its registration inserts it, the six file routes
//!   each refuse with the previous bytes intact, a later caller publishes
//!   once it is gone, and merge, publish, Init and a registered removal
//!   refuse too. A bare fork and the repeated exact publication need no label.
//!
//! The PostgreSQL halves need `LAYERFS_TEST_POSTGRES_URL` and report NOT_RUN
//! without it.
use crate::adversary;
use adversary::{commit, commit_forced, tree_of, verdict, write, Node, TestStore, Verdict};
use layerfs_history::records::{GcIntent, GcIntentKind, GcScopeKind};
use layerfs_history::{HistoryCatalog, HistoryError, HistoryName, LayerStackId};
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use layerfs_storage::Storage;
use layerfs_store_service::history::project_delete::delete_stack_with;
use layerfs_store_service::store::{CommitError, CommitPhase};
use std::time::{Duration, Instant};

const SEED: &[(&str, &[u8])] = &[("/seed", b"seed\n"), ("/keep", b"keep\n")];
const GONE: HistoryError = HistoryError::Conflict("holder label is gone");

/// A label the registration cannot keep: while armed, the Store deletes
/// every label as its registration inserts it, so the registration answers
/// and the publication that follows reads no label.
fn armed(store: &TestStore, on: bool) {
    store
        .admin()
        .batch_execute(if on {
            "CREATE OR REPLACE FUNCTION holder_drop() RETURNS trigger LANGUAGE plpgsql AS \
             $$ BEGIN DELETE FROM gc_intent WHERE op_id = NEW.op_id; RETURN NEW; END $$; \
             CREATE TRIGGER holder_drop AFTER INSERT ON gc_intent FOR EACH ROW \
             EXECUTE FUNCTION holder_drop();"
        } else {
            "DROP TRIGGER IF EXISTS holder_drop ON gc_intent;"
        })
        .unwrap();
}

fn refused(answer: Result<SdkValue, SdkRefusal>, what: &str) {
    let refusal = answer.expect_err(what);
    assert_eq!(refusal.code, "Conflict", "{what}: {refusal:?}");
    // The refusal carries no detail, as every service `Conflict` does.
    assert!(
        matches!(refusal.detail, SdkValue::Null | SdkValue::Map(_)),
        "{what}: {refusal:?}"
    );
    if let SdkValue::Map(fields) = &refusal.detail {
        assert!(fields.is_empty(), "{what}: {refusal:?}");
    }
}

fn files(seed: &[(&str, &[u8])]) -> adversary::Tree {
    adversary::seed_tree(seed)
}

/// The six file routes on a private Workspace whose label its registration
/// could not keep: each refuses and the Branch is as it was.
#[test]
fn file_routes_refuse_once_the_private_mount_label_is_gone() {
    let Some(store) = TestStore::postgres("holder-files", SEED) else {
        eprintln!("NOT_RUN: LAYERFS_TEST_POSTGRES_URL is unset");
        return;
    };
    {
        let work = store.fork("work");
        let before = store.tree(work);
        let service = store.open();
        let text = SdkValue::text;
        let changes = SdkValue::List(vec![SdkValue::map([
            ("op", text("write")),
            ("path", text("/listed")),
            ("content", text("listed\n")),
        ])]);
        let routes: [(&str, Vec<(&str, SdkValue)>); 6] = [
            (
                "file.write",
                vec![
                    ("branch", text("work")),
                    ("path", text("/new")),
                    ("content", text("new\n")),
                ],
            ),
            (
                "file.edit",
                vec![
                    ("branch", text("work")),
                    ("path", text("/seed")),
                    ("oldText", text("seed")),
                    ("newText", text("changed")),
                ],
            ),
            (
                "file.apply",
                vec![("branch", text("work")), ("changes", changes)],
            ),
            (
                "file.rm",
                vec![("branch", text("work")), ("path", text("/seed"))],
            ),
            (
                "file.cp",
                vec![
                    ("branch", text("work")),
                    ("from", text("/seed")),
                    ("to", text("/copy")),
                ],
            ),
            (
                "file.mv",
                vec![
                    ("branch", text("work")),
                    ("from", text("/seed")),
                    ("to", text("/moved")),
                ],
            ),
        ];
        armed(&store, true);
        for (route, fields) in routes {
            refused(service.call(route, fields), route);
            assert_eq!(store.tree(work), before, "{route} changed nothing");
        }
        armed(&store, false);
        service
            .call(
                "file.write",
                vec![
                    ("branch", text("work")),
                    ("path", text("/after")),
                    ("content", text("after\n")),
                ],
            )
            .unwrap();
        let mut after = before.clone();
        after.insert("/after".to_owned(), Node::File(b"after\n".to_vec()));
        assert_eq!(store.tree(work), after, "a later caller publishes");
        service.stop();
    }
}

/// A bound Workspace whose label is released, marked uncertain or retained
/// `done` refuses its fused and its forced Commit; nothing is published, its
/// committed files stay readable, and a sibling Branch publishes.
#[test]
fn a_bound_workspace_whose_label_is_revoked_refuses_and_a_sibling_publishes() {
    for store in TestStore::both("holder-bound", SEED) {
        let service = store.open();
        let opened = &service.service.opened.store;
        let history = opened.history();
        let mut bound = Vec::new();
        for (name, state) in [("released", 0), ("uncertain", 1), ("done", 2)] {
            let branch = store.fork(&format!("bound-{name}"));
            let workspace = service.bind(branch);
            write(&workspace, "/dirty", format!("{name}\n").as_bytes());
            let labels = history
                .gc_intents(GcScopeKind::Branch, branch.as_slice())
                .unwrap();
            assert_eq!(labels.len(), 1, "the bind registered one mount label");
            let op = labels[0].op_id;
            match state {
                0 => history.gc_release(&op).unwrap(),
                1 => assert!(history.gc_mark_uncertain(&op).unwrap()),
                _ => assert!(history.gc_release_done(&op, "operator test").unwrap()),
            }
            bound.push((workspace, branch, name));
        }
        for (workspace, branch, name) in &bound {
            let landed: Vec<_> = store
                .chain(*branch)
                .iter()
                .map(|record| record.id)
                .collect();
            for forced in [false, true] {
                write(workspace, "/again", format!("{name} {forced}\n").as_bytes());
                let failed = if forced {
                    commit_forced(workspace)
                } else {
                    commit(workspace)
                }
                .expect_err("the label is gone");
                assert_eq!(failed.phase, CommitPhase::Publish, "{name}: {failed}");
                assert!(
                    matches!(&failed.error, CommitError::History(error) if *error == GONE),
                    "{name}: {failed}"
                );
                assert!(failed.unpublished(), "{name}: {failed}");
                assert_eq!(
                    store
                        .chain(*branch)
                        .iter()
                        .map(|record| record.id)
                        .collect::<Vec<_>>(),
                    landed,
                    "{name}: nothing was published"
                );
            }
            assert_eq!(
                tree_of(workspace).get("/seed"),
                Some(&Node::File(b"seed\n".to_vec())),
                "{name}: its committed files stay readable"
            );
        }
        let sibling = store.fork("sibling");
        let workspace = service.bind(sibling);
        write(&workspace, "/b", b"b\n");
        assert!(matches!(
            verdict(&commit(&workspace)),
            Verdict::Committed(_)
        ));
        assert_eq!(
            store.tree(sibling),
            adversary::with(files(SEED), &[("/b", b"b\n")]),
            "the sibling published"
        );
        service.stop();
    }
}

/// Merge, publish, Init and a registered removal refuse once their label is
/// gone and write nothing; a bare fork and the repeated exact publication,
/// which need none, answer as before.
#[test]
fn graph_writers_refuse_once_their_label_is_gone() {
    let Some(store) = TestStore::postgres("holder-graph", SEED) else {
        eprintln!("NOT_RUN: LAYERFS_TEST_POSTGRES_URL is unset");
        return;
    };
    {
        let (work, side, left, gone) = (
            store.fork("work"),
            store.fork("side"),
            store.fork("left"),
            store.fork("gone"),
        );
        let service = store.open();
        let opened = &service.service.opened.store;
        let history = opened.history();
        let text = |value: &str| SdkValue::text(value);
        let write_to = |branch: &str, path: &str, content: &str| {
            service
                .call(
                    "file.write",
                    vec![
                        ("branch", text(branch)),
                        ("path", text(path)),
                        ("content", text(content)),
                    ],
                )
                .unwrap();
        };
        write_to("work", "/work", "work\n");
        write_to("side", "/side", "side\n");
        service
            .call("branch.publish", vec![("branch", text("work"))])
            .unwrap();
        let stack = store.stack;
        let head = || {
            (
                history.layer_stack(stack).unwrap().unwrap().head_layer,
                [work, side, left, gone].map(|branch| {
                    history
                        .branch(branch)
                        .unwrap()
                        .map(|record| record.head_commit)
                }),
            )
        };
        let before = head();
        let source = store.dir.join("held-init-source");
        std::fs::create_dir_all(&source).unwrap();
        std::fs::write(source.join("one"), b"one\n").unwrap();
        let created = LayerStackId::from_authority([0x47; 16]);
        let op = [0x47; 16];

        armed(&store, true);
        for (what, route, fields) in [
            (
                "a merge into a new Branch",
                "branch.merge",
                vec![
                    ("branch", text("work")),
                    ("with", text("side")),
                    ("name", text("merged")),
                ],
            ),
            (
                "a merge into an existing Branch",
                "branch.merge",
                vec![("branch", text("work")), ("with", text("side"))],
            ),
            (
                "a fast-forward",
                "branch.merge",
                vec![("branch", text("left")), ("with", text("work"))],
            ),
            (
                "a publication",
                "branch.publish",
                // Over the base check: the publication itself is what the
                // label holds.
                vec![("branch", text("side")), ("force", SdkValue::Bool(true))],
            ),
            ("a removal", "branch.remove", vec![("branch", text("gone"))]),
        ] {
            refused(service.call(route, fields), what);
        }
        let removal = GcIntent::shared(
            op,
            GcIntentKind::Removal,
            GcScopeKind::Project,
            stack.as_slice(),
        )
        .named(Some("adv"), None);
        history.gc_register(&removal).unwrap();
        let deletion = delete_stack_with(opened, stack, 1_000, &removal, true);
        // The call released its intent; the keys it took go with that.
        history.gc_release(&removal.op_id).unwrap();
        assert_eq!(
            deletion.unwrap_err().code,
            "Conflict",
            "a registered project.delete"
        );
        // An Init of a new project: its label is registered, then read by
        // the transaction that would create the project.
        let initialized = {
            let init = |storage: Storage, history: &dyn HistoryCatalog, acquisition| {
                layerfs_telemetry::timer::Timing::disabled("init", |timing| {
                    layerfs_project::init(
                        &storage,
                        history,
                        layerfs_project::InitRequest {
                            source: &source,
                            acquisition,
                            stack: created,
                            name: HistoryName::new("held-init").unwrap(),
                            scope_seed: [0x47; 32],
                            deadline: Instant::now() + Duration::from_secs(60),
                        },
                        timing,
                    )
                })
                .0
            };
            match store.handles() {
                layerfs_persistence::Handles::Sqlite(handles) => init(
                    Storage::new(handles.storage.clone()).unwrap(),
                    &handles.history,
                    &handles.acquisition,
                ),
                layerfs_persistence::Handles::Postgres(handles) => init(
                    Storage::new(handles.storage.clone()).unwrap(),
                    &handles.history,
                    &handles.acquisition,
                ),
            }
        };
        assert!(
            matches!(
                &initialized,
                Err(layerfs_project::ProjectError::History(error)) if *error == GONE
            ),
            "{initialized:?}"
        );
        assert!(history.layer_stack(created).unwrap().is_none());
        assert_eq!(
            history
                .branch_named(stack, &HistoryName::new("merged").unwrap())
                .unwrap(),
            None
        );

        // What needs no label answers as before.
        service
            .call("branch.fork", vec![("name", text("free"))])
            .unwrap();
        let again = service
            .call("branch.publish", vec![("branch", text("work"))])
            .unwrap();
        assert_eq!(again.get_text("kind"), Some("UpToDate"));
        assert_eq!(before, head(), "nothing of the project moved");
        armed(&store, false);
        service
            .call(
                "file.write",
                vec![
                    ("branch", text("work")),
                    ("path", text("/after")),
                    ("content", text("after\n")),
                ],
            )
            .unwrap();
        service.stop();
    }
}

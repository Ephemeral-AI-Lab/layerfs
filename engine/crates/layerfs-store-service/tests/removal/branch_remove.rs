//! #41 T3: `branch.remove` through the Store service and the typed
//! `NameTaken`/`NoSuchBranch` fork syntax on an installed Store.
use crate::support;

use layerfs_protocol::sdk::hex;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use layerfs_store_service::{
    history::{branch_remove, gc_admission},
    lookup,
};
use std::fs;
use support::Fixture;

fn text(value: &str) -> SdkValue {
    SdkValue::text(value)
}

fn refusal(fixture: &Fixture, method: &str, fields: Vec<(&str, SdkValue)>) -> SdkRefusal {
    fixture
        .try_call(method, fields)
        .expect_err("the call is refused")
}

fn project(fixture: &Fixture) -> layerfs_history::LayerStackRecord {
    lookup::project(&fixture.service.store, "installed").expect("installed project")
}

#[test]
fn a_valid_absent_fork_source_is_no_such_branch() {
    let fixture = Fixture::new("branch-remove-fork", |source| {
        fs::write(source.join("a.txt"), b"a\n").unwrap();
        1
    });
    let refused = refusal(
        &fixture,
        "branch.fork",
        vec![("name", text("work")), ("from", text("ghost"))],
    );
    assert_eq!(refused.code, "NoSuchBranch");
    assert_eq!(refused.message, "Branch ghost does not exist");
}

#[test]
fn a_live_name_is_a_typed_name_taken() {
    let fixture = Fixture::new("branch-remove-live", |source| {
        fs::write(source.join("a.txt"), b"a\n").unwrap();
        1
    });
    fixture.fork("feat");
    let refused = refusal(&fixture, "branch.fork", vec![("name", text("feat"))]);
    assert_eq!(refused.code, "NameTaken", "{refused:?}");
    assert_eq!(refused.detail.get_text("source"), Some("store"));
    let holder = refused.detail.get("holder").expect("holder detail");
    assert_eq!(holder.get_text("kind"), Some("branch"));
    assert_eq!(holder.get_text("name"), Some("feat"));
    assert_eq!(holder.get_text("state"), Some("live"));
}

#[test]
fn a_removed_branch_is_hidden_and_holds_its_name() {
    let fixture = Fixture::new("branch-remove-service", |source| {
        fs::write(source.join("a.txt"), b"a\n").unwrap();
        1
    });
    fixture.fork("gone");
    let stack = project(&fixture);
    let branch = lookup::branch(&fixture.service.store, &stack, "gone").expect("Branch gone");
    assert_eq!(branch.name.as_str(), "gone");

    let removed = branch_remove::remove(&fixture.service.store, &stack, "gone").expect("remove");
    assert_eq!(removed.get_text("kind"), Some("Removed"));
    assert_eq!(removed.get_text("project"), Some("installed"));
    assert_eq!(removed.get_text("branch"), Some("gone"));
    assert!(removed.get_int("removed_ms").is_some_and(|ms| ms >= 0));

    // A second removal and every name resolution see no Branch.
    let refused = branch_remove::remove(&fixture.service.store, &stack, "gone")
        .expect_err("a repeat is NoSuchBranch");
    assert_eq!(refused.code, "NoSuchBranch", "{refused:?}");
    let refused = refusal(&fixture, "commit.list", vec![("branch", text("gone"))]);
    assert_eq!(refused.code, "NoSuchBranch");
    let refused = refusal(
        &fixture,
        "file.read",
        vec![("branch", text("gone")), ("path", text("/a.txt"))],
    );
    assert_eq!(refused.code, "NoSuchBranch");

    // The Branch is gone from the listing.
    let listed = fixture.call("branch.list", Vec::new());
    let SdkValue::List(items) = listed.get("items").expect("items") else {
        panic!("{listed:?}");
    };
    assert!(
        !items
            .iter()
            .any(|item| item.get_text("name") == Some("gone")),
        "{listed:?}"
    );

    // A removed Branch still owns its name; the detail names the holder.
    let refused = refusal(&fixture, "branch.fork", vec![("name", text("gone"))]);
    assert_eq!(refused.code, "NameTaken", "{refused:?}");
    let holder = refused.detail.get("holder").expect("holder detail");
    assert_eq!(holder.get_text("kind"), Some("branch"));
    assert_eq!(holder.get_text("name"), Some("gone"));
    assert_eq!(holder.get_text("state"), Some("retired"));

    // Forking from its old name resolves no Branch.
    let refused = refusal(
        &fixture,
        "branch.fork",
        vec![("name", text("from-gone")), ("from", text("gone"))],
    );
    assert_eq!(refused.code, "NoSuchBranch", "{refused:?}");

    // `main` is reserved.
    let refused = branch_remove::remove(&fixture.service.store, &stack, "main")
        .expect_err("main is reserved");
    assert_eq!(refused.code, "ReservedName");
    // Spec gaps G1: a code with no spec'd detail carries an empty detail.
    assert!(
        matches!(&refused.detail, SdkValue::Map(fields) if fields.is_empty()),
        "{refused:?}"
    );
    // The other `ReservedName` sites use the same empty detail.
    fixture.fork("other");
    for (method, fields) in [
        ("branch.fork", vec![("name", text("main"))]),
        (
            "branch.merge",
            vec![
                ("branch", text("main")),
                ("with", text("other")),
                ("name", text("main")),
            ],
        ),
    ] {
        let refused = fixture
            .try_call(method, fields)
            .expect_err("main is reserved");
        assert_eq!(refused.code, "ReservedName", "{method}: {refused:?}");
        assert!(
            matches!(&refused.detail, SdkValue::Map(fields) if fields.is_empty()),
            "{method}: {refused:?}"
        );
    }
}

#[test]
fn a_retire_row_from_an_older_client_still_reports_busy() {
    let fixture = Fixture::new("branch-remove-busy", |source| {
        fs::write(source.join("a.txt"), b"a\n").unwrap();
        1
    });
    fixture.fork("gone");
    let stack = project(&fixture);
    let branch = lookup::branch(&fixture.service.store, &stack, "gone").expect("Branch gone");
    let (runtime, boot) = gc_admission::owner_tokens("legacy-retire");
    let holder = gc_admission::branch_removal(&stack, &branch)
        .owned(Some(&runtime), Some(&boot))
        .with_phase(Some("retire"));
    let catalog = fixture.service.store.history();
    catalog
        .gc_register(&holder)
        .expect("register the concurrent removal");
    let refused = branch_remove::remove(&fixture.service.store, &stack, "gone")
        .expect_err("the concurrent removal holds the Branch");
    assert_eq!(refused.code, "Busy", "{refused:?}");
    let entity = refused.detail.get("entity").expect("entity detail");
    assert_eq!(entity.get_text("kind"), Some("branch"), "{entity:?}");
    assert_eq!(entity.get_text("name"), Some("gone"), "{entity:?}");
    assert_eq!(refused.detail.get_text("phase"), Some("retire"));
    assert_eq!(
        refused.detail.get_text("op"),
        Some(hex(&holder.op_id).as_str())
    );
    // The refused call registered nothing of its own: the concurrent row is
    // the only intent, still certain and live.
    let listed = catalog
        .gc_intents(
            layerfs_history::records::GcScopeKind::Branch,
            branch.id.as_slice(),
        )
        .expect("intents");
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].op_id, holder.op_id);
    assert!(!listed[0].uncertain);

    catalog.gc_release(&holder.op_id).expect("release");
    branch_remove::remove(&fixture.service.store, &stack, "gone").expect("remove after release");
    assert!(catalog
        .gc_intents(
            layerfs_history::records::GcScopeKind::Branch,
            branch.id.as_slice(),
        )
        .expect("intents")
        .is_empty());
    fixture.cleanup();
}

#[test]
fn a_remove_never_inserts_a_retire_intent() {
    let fixture = Fixture::new("branch-remove-register", |source| {
        fs::write(source.join("a.txt"), b"a\n").unwrap();
        1
    });
    fixture.fork("gone");
    let stack = project(&fixture);
    let branch = lookup::branch(&fixture.service.store, &stack, "gone").expect("Branch gone");
    let catalog = fixture.service.store.history();

    let connection = rusqlite::Connection::open(&fixture.host.config.path).unwrap();
    connection
        .execute_batch(
            "CREATE TRIGGER reject_retire BEFORE INSERT ON gc_intent
             WHEN NEW.kind = 'removal' AND NEW.scope_kind = 'branch'
             BEGIN
                 SELECT RAISE(ABORT, 'unexpected retire intent');
             END;",
        )
        .unwrap();
    drop(connection);

    branch_remove::remove(&fixture.service.store, &stack, "gone").expect("remove");
    assert!(catalog
        .gc_intents(
            layerfs_history::records::GcScopeKind::Branch,
            branch.id.as_slice(),
        )
        .expect("intents")
        .is_empty());
    fixture.cleanup();
}

#[test]
fn a_detached_branch_cannot_be_removed_even_if_its_epoch_survives() {
    let fixture = Fixture::new("branch-remove-detached", |source| {
        fs::write(source.join("a.txt"), b"a\n").unwrap();
        1
    });
    fixture.fork("work");
    let stack = project(&fixture);
    let db = rusqlite::Connection::open(&fixture.host.config.path).unwrap();
    db.execute_batch("PRAGMA foreign_keys=OFF; DELETE FROM layer_stack;")
        .unwrap();
    let error = branch_remove::remove(&fixture.service.store, &stack, "work").unwrap_err();
    assert_eq!(error.code, "NotFound", "{error:?}");
    let markers: i64 = db
        .query_row("SELECT count(*) FROM branch_retired", [], |row| row.get(0))
        .unwrap();
    assert_eq!(markers, 0);
    drop(db);
    fixture.cleanup();
}

//! Real kernel mount: `backend.daemon.workspace.list_changed` answers the
//! Workspace's changes and its activity (word, phase, start), which ride
//! there rather than in the Status record so that record keeps the bytes
//! other builds read (RF re-check N-A). A path no Workspace is mounted at
//! is refused. Normal profile.
#![cfg(target_os = "linux")]
use crate::installed;
use crate::mounted;
use layerfs_protocol::daemon::{Reply, Request};
use layerfs_protocol::sdk::{SdkCall, SdkValue};
use layerfs_store_service::store::open::open_store_observed;
use mounted::Harness;
use std::path::Path;

fn call(harness: &Harness, directory: &str) -> Reply {
    harness
        .service
        .execute_control(&Request::Sdk(SdkCall {
            method: "backend.daemon.workspace.list_changed".into(),
            args: SdkValue::map([("path", SdkValue::text(directory))]),
        }))
        .unwrap()
        .reply
}

#[test]
fn list_changed_names_the_changes_and_the_activity() {
    let fixture = installed::Fixture::new(8, "changed-activity");
    let opened = open_store_observed(
        fixture.config.clone(),
        installed::BINDING,
        installed::CURSOR,
        64,
        8 * 1024 * 1024,
        layerfs_storage::ReservationBlocks::default(),
    )
    .unwrap();
    let harness = Harness::new(opened.store.clone(), &fixture.directory, fixture.branch);
    let ready = harness.mount(1);
    std::fs::write(Path::new(&ready.directory).join("added.txt"), b"new\n").unwrap();

    let Reply::Sdk(answer) = call(&harness, &ready.directory) else {
        panic!("list_changed was not answered");
    };
    let Some(SdkValue::List(entries)) = answer.get("entries") else {
        panic!("{answer:?}");
    };
    let listed: Vec<_> = (entries.iter())
        .map(|entry| (entry.get_text("path"), entry.get_text("change")))
        .collect();
    assert_eq!(listed, [(Some("/added.txt"), Some("added"))], "{answer:?}");
    assert_eq!(answer.get("partial"), Some(&SdkValue::Bool(false)));
    // an idle Workspace: no operation phase, and the time it became idle
    assert_eq!(answer.get_text("activity"), Some("Idle"), "{answer:?}");
    assert_eq!(answer.get("activityPhase"), Some(&SdkValue::Null));
    assert!(
        matches!(answer.get("activitySinceMs"), Some(SdkValue::Int(ms)) if *ms > 0),
        "{answer:?}"
    );
    // no Workspace there: refused, not answered empty
    assert!(matches!(call(&harness, "/nowhere"), Reply::SdkRefused(_)));

    harness.unmount(&ready);
    harness.stop();
    drop(opened);
    fixture.cleanup();
}

fn filtered(harness: &Harness, mount: &str, path: &str, paged: bool) -> Vec<(String, String)> {
    let mut all = Vec::new();
    let mut after = None;
    for _ in 0..64 {
        let args = SdkValue::map([
            ("path", SdkValue::text(mount)),
            ("under", SdkValue::text(path)),
            (
                "limit",
                if paged {
                    SdkValue::Int(1)
                } else {
                    SdkValue::Null
                },
            ),
            ("after", SdkValue::opt_text(after.take())),
        ]);
        let Reply::Sdk(answer) = harness
            .service
            .execute_control(&Request::Sdk(SdkCall {
                method: "backend.daemon.workspace.list_changed".into(),
                args,
            }))
            .unwrap()
            .reply
        else {
            panic!("list_changed refused")
        };
        assert_eq!(
            answer.get("partial"),
            Some(&SdkValue::Bool(false)),
            "{answer:?}"
        );
        let Some(SdkValue::List(entries)) = answer.get("entries") else {
            panic!("{answer:?}")
        };
        all.extend(entries.iter().map(|e| {
            (
                e.get_text("path").unwrap().to_owned(),
                e.get_text("change").unwrap().to_owned(),
            )
        }));
        after = answer.get_text("next").map(str::to_owned);
        if after.is_none() {
            all.sort();
            return all;
        }
    }
    panic!("list_changed did not finish");
}

#[test]
fn filtered_changes_name_a_surviving_hard_link_in_the_selected_subtree() {
    use std::fs;
    let fixture = installed::Fixture::new(0, "changed-aliases");
    let opened = open_store_observed(
        fixture.config.clone(),
        installed::BINDING,
        installed::CURSOR,
        64,
        8 * 1024 * 1024,
        layerfs_storage::ReservationBlocks::default(),
    )
    .unwrap();
    let harness = Harness::new(opened.store.clone(), &fixture.directory, fixture.branch);
    let ready = harness.mount(1);
    let root = Path::new(&ready.directory);
    fs::create_dir(root.join("docs")).unwrap();
    fs::create_dir(root.join("unrelated")).unwrap();
    fs::create_dir(root.join("gone")).unwrap();
    fs::write(root.join("gone/child"), b"old").unwrap();
    fs::write(root.join("outside"), b"initial").unwrap();
    for name in ["docs/a", "docs/b"] {
        fs::hard_link(root.join("outside"), root.join(name)).unwrap();
    }
    harness.try_commit(ready.token).unwrap();
    fs::write(root.join("outside"), b"edited").unwrap();
    let entry = |path: &str, change: &str| (path.to_owned(), change.to_owned());
    for paged in [false, true] {
        assert_eq!(
            filtered(&harness, &ready.directory, "/docs", paged),
            [entry("/docs/a", "modified")]
        );
        assert!(filtered(&harness, &ready.directory, "/unrelated", paged).is_empty());
    }
    let Reply::Dirty(report) = harness.try_unmount_kept(ready.token).unwrap().reply else {
        panic!("changed Workspace accepted normal unmount");
    };
    assert_eq!(report.paths, ["/outside"]);
    assert!(!report.truncated);
    // A new name outside the scope must not swallow the in-scope inode row;
    // a removed in-scope alias is reported separately from the surviving one.
    fs::hard_link(root.join("outside"), root.join("another")).unwrap();
    fs::remove_file(root.join("docs/a")).unwrap();
    for paged in [false, true] {
        assert_eq!(
            filtered(&harness, &ready.directory, "/docs", paged),
            [entry("/docs/a", "removed"), entry("/docs/b", "modified")]
        );
    }
    fs::rename(root.join("docs"), root.join("moved")).unwrap();
    fs::hard_link(root.join("outside"), root.join("moved/new")).unwrap();
    for paged in [false, true] {
        assert_eq!(
            filtered(&harness, &ready.directory, "/moved", paged),
            [
                entry("/moved", "added"),
                entry("/moved/a", "removed"),
                entry("/moved/new", "added")
            ]
        );
        assert_eq!(
            filtered(&harness, &ready.directory, "/docs", paged),
            [entry("/docs", "removed")]
        );
        assert!(filtered(&harness, &ready.directory, "/docs/a", paged).is_empty());
    }
    fs::remove_file(root.join("gone/child")).unwrap();
    fs::remove_dir(root.join("gone")).unwrap();
    for paged in [false, true] {
        assert_eq!(
            filtered(&harness, &ready.directory, "/gone/child", paged),
            [entry("/gone/child", "removed")]
        );
        assert_eq!(
            filtered(&harness, &ready.directory, "/gone", paged),
            [entry("/gone", "removed"), entry("/gone/child", "removed")]
        );
    }
    harness.unmount(&ready);
    harness.stop();
    drop(opened);
    fixture.cleanup();
}

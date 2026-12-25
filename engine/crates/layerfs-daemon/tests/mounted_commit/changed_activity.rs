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

#[path = "../support/gate/store.rs"]
mod store_gate;

fn query(directory: &str, paged: bool, scoped: bool) -> SdkValue {
    SdkValue::map([
        ("path", SdkValue::text(directory)),
        (
            "limit",
            if paged {
                SdkValue::Int(10)
            } else {
                SdkValue::Null
            },
        ),
        (
            "under",
            if scoped {
                SdkValue::text("/src")
            } else {
                SdkValue::Null
            },
        ),
    ])
}

/// A capture can hold all the changes, even after a refusal while they
/// fold back. Later active changes must still be listed.
fn held_changes(label: &str, folding: bool) {
    let rig = crate::rig::Rig::built(label, |root| {
        std::fs::create_dir(root.join("src")).unwrap();
    });
    let ready = rig.mount(1);
    let src = Path::new(&ready.directory).join("src");
    std::fs::write(src.join("sealed"), b"x").unwrap();
    let operation = rig.harness.service.operation(ready.token).unwrap();
    let route = operation.workspace().route();
    let overlay = operation.overlay();
    let hold = rig.harness.owner.client().hold_maintenance(route).unwrap();
    let capture = overlay.capture(route).unwrap();
    if folding {
        overlay.resolve_failed(route, capture).unwrap();
    }
    let check = |partial, expected: &[&str]| {
        for paged in [false, true] {
            for scoped in [false, true] {
                let args = query(&ready.directory, paged, scoped);
                let answer = answered(&rig.harness, args);
                assert_eq!(
                    answer.get("partial"),
                    Some(&SdkValue::Bool(partial)),
                    "{answer:?}"
                );
                assert_eq!(paths(&answer), expected);
            }
        }
    };
    check(true, &[]);
    std::fs::write(src.join("live"), b"y").unwrap();
    check(true, &["/src/live"]);
    if !folding {
        overlay.resolve_failed(route, capture).unwrap();
    }
    drop(hold);
    mounted::until("the failed capture folded back", || {
        overlay
            .observe_state(route)
            .unwrap()
            .consolidating
            .is_none()
    });
    check(false, &["/src/live", "/src/sealed"]);
    drop(operation);
    rig.unmount(&ready);
    rig.finish();
}

#[test]
fn sealed_changes_make_the_list_partial() {
    held_changes("changed-sealed", false);
}

#[test]
fn folding_changes_make_the_list_partial() {
    held_changes("changed-folding", true);
}

/// Stop the list in its Store read, after it has read the active rows.
/// A whole capture and fold can pass before the last observation.
#[test]
fn a_capture_during_the_read_makes_the_list_partial() {
    use layerfs_daemon::store::{ReaderFactory, Store, StoreReader};
    use layerfs_persistence::SqliteHandles;
    use layerfs_storage::{ReservationBlocks, Storage};
    use std::sync::Arc;

    let fixture = installed::Fixture::new(0, "changed-during");
    let config = fixture.config.clone();
    let writer =
        SqliteHandles::open_writable(config.clone(), installed::BINDING, installed::CURSOR)
            .unwrap();
    let gate = store_gate::Gate::new();
    let reader_gate = gate.clone();
    let factory: ReaderFactory = Arc::new(move |_| {
        let read =
            SqliteHandles::open_read_only(config.clone(), installed::BINDING, installed::CURSOR)
                .unwrap();
        let storage = Storage::new(Arc::new(store_gate::Gated {
            inner: read.storage,
            gate: reader_gate.clone(),
        }))?;
        Ok(StoreReader::new(storage, Arc::new(read.history)))
    });
    let store = Store::new(
        writer.storage,
        Arc::new(writer.history),
        factory(0).unwrap(),
        factory,
        0,
        ReservationBlocks::default(),
        4,
    )
    .unwrap();
    let harness = Harness::new(Arc::new(store), &fixture.directory, fixture.branch);
    let ready = harness.mount(1);
    std::fs::write(Path::new(&ready.directory).join("added"), b"x").unwrap();
    let operation = harness.service.operation(ready.token).unwrap();
    let route = operation.workspace().route();
    for paged in [false, true] {
        let overlay = operation.overlay();
        gate.arm();
        let answer = std::thread::scope(|scope| {
            scope.spawn(|| {
                mounted::until("list inside Store read", || gate.observe().holding > 0);
                let capture = overlay.capture(route).unwrap();
                overlay.resolve_failed(route, capture).unwrap();
                mounted::until("capture folded", || {
                    overlay
                        .observe_state(route)
                        .unwrap()
                        .consolidating
                        .is_none()
                });
                gate.release();
            });
            answered(&harness, query(&ready.directory, paged, false))
        });
        assert_eq!(gate.observe().expired, 0);
        assert_eq!(
            answer.get("partial"),
            Some(&SdkValue::Bool(true)),
            "{answer:?}"
        );
    }
    drop(operation);
    harness.unmount(&ready);
    harness.stop();
    fixture.cleanup();
}

/// One `list_changed` answer for `args`; a refusal or a lost answer panics.
fn answered(harness: &Harness, args: SdkValue) -> SdkValue {
    match harness
        .service
        .execute_control(&Request::Sdk(SdkCall {
            method: "backend.daemon.workspace.list_changed".into(),
            args,
        }))
        .unwrap()
        .reply
    {
        Reply::Sdk(answer) => answer,
        other => panic!("list_changed was not answered: {other:?}"),
    }
}

/// The paths of `answer`'s entries.
fn paths(answer: &SdkValue) -> Vec<String> {
    let Some(SdkValue::List(entries)) = answer.get("entries") else {
        panic!("{answer:?}")
    };
    (entries.iter())
        .map(|entry| entry.get_text("path").unwrap().to_owned())
        .collect()
}

/// #1145: an answer never passes one control record. With paths of about
/// 600 bytes, a page asked for 1000 rows holds fewer and its `next` reads
/// on to every change exactly once; the bounded read (no page) keeps the
/// entries that fit and says `partial`. Before the fix both were lost.
#[test]
fn a_page_of_long_paths_fits_one_control_record() {
    let fixture = installed::Fixture::new(0, "changed-long");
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
    let folder = format!("{}/{}", "a".repeat(200), "b".repeat(200));
    std::fs::create_dir_all(Path::new(&ready.directory).join(&folder)).unwrap();
    let files = 300;
    for at in 0..files {
        let name = format!("{folder}/{}_{at}", "c".repeat(200));
        std::fs::write(Path::new(&ready.directory).join(name), b"x").unwrap();
    }
    let mount = SdkValue::text(&ready.directory);

    let mut all = Vec::new();
    let mut after: Option<String> = None;
    let mut pages = 0;
    loop {
        let answer = answered(
            &harness,
            SdkValue::map([
                ("path", mount.clone()),
                ("limit", SdkValue::Int(1000)),
                ("after", SdkValue::opt_text(after.take())),
            ]),
        );
        let page = paths(&answer);
        assert!(page.len() < files, "one page held {} entries", page.len());
        all.extend(page);
        pages += 1;
        assert!(pages <= 64, "list_changed did not finish");
        match answer.get_text("next") {
            Some(next) => after = Some(next.to_owned()),
            None => break,
        }
    }
    let unique: std::collections::BTreeSet<_> = all.iter().cloned().collect();
    assert_eq!(unique.len(), all.len(), "a change was listed twice");
    let leaves = all.iter().filter(|path| path.contains("ccc")).count();
    assert_eq!(leaves, files, "pages: {pages}");

    let bounded = answered(&harness, SdkValue::map([("path", mount.clone())]));
    assert!(!paths(&bounded).is_empty());
    assert_eq!(bounded.get("partial"), Some(&SdkValue::Bool(true)));

    harness.unmount(&ready);
    harness.stop();
    drop(opened);
    fixture.cleanup();
}

/// #1146: under `under`, a page that holds nothing reads on, so a short
/// run of changes outside the folder never answers an empty page that a
/// `next` follows; the change under it is still found, and only once.
#[test]
fn an_empty_page_under_a_folder_reads_on() {
    let fixture = installed::Fixture::new(0, "changed-empty");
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
    std::fs::create_dir(root.join("gen")).unwrap();
    // few enough rows that even a folder with no change reads every page
    // in one call (14 rows, under the 16 pages one call reads on)
    for at in 0..3 {
        std::fs::write(root.join(format!("gen/f{at}")), b"x").unwrap();
    }
    std::fs::create_dir(root.join("src")).unwrap();
    std::fs::write(root.join("src/main.rs"), b"fn main() {}\n").unwrap();

    for under in ["/src", "/none"] {
        let mut found = Vec::new();
        let mut after: Option<String> = None;
        for _ in 0..64 {
            let answer = answered(
                &harness,
                SdkValue::map([
                    ("path", SdkValue::text(&ready.directory)),
                    ("under", SdkValue::text(under)),
                    ("limit", SdkValue::Int(1)),
                    ("after", SdkValue::opt_text(after.take())),
                ]),
            );
            let page = paths(&answer);
            let next = answer.get_text("next").map(str::to_owned);
            assert!(
                !page.is_empty() || next.is_none(),
                "an empty page under {under} with a next: {answer:?}"
            );
            found.extend(page);
            match next {
                Some(next) => after = Some(next),
                None => break,
            }
        }
        let expected: Vec<String> = match under {
            "/src" => vec!["/src".into(), "/src/main.rs".into()],
            _ => Vec::new(),
        };
        found.sort();
        assert_eq!(found, expected, "under {under}");
    }

    harness.unmount(&ready);
    harness.stop();
    drop(opened);
    fixture.cleanup();
}

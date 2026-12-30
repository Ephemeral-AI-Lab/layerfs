//! The single-path guards of a file write: `create` refuses a write to a
//! path the head holds; `unchangedSince` refuses a call when a path it
//! changes (everything under a folder it removes or moves) differs at the
//! head from that Commit, and ignores every other path. Both answer
//! `Conflict` listing the paths as `conflicts`; nothing is committed.
use crate::support::{self, Fixture};
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use std::fs;

fn t(text: &str) -> SdkValue {
    SdkValue::text(text)
}

fn write(fixture: &Fixture, path: &str, text: &str, extra: &[(&str, SdkValue)]) -> SdkValue {
    let mut fields = vec![
        ("branch", t("feat")),
        ("path", t(path)),
        ("content", t(text)),
    ];
    fields.extend(extra.iter().cloned());
    fixture.call("file.write", fields)
}

fn refused(fixture: &Fixture, method: &str, fields: Vec<(&str, SdkValue)>) -> SdkRefusal {
    let mut fields = fields;
    fields.push(("branch", t("feat")));
    fixture
        .try_call(method, fields)
        .expect_err("the call is refused")
}

fn head(answer: &SdkValue) -> String {
    answer.get_text("head").expect("a head").to_owned()
}

fn conflicts(refusal: &SdkRefusal) -> Vec<&str> {
    match refusal.detail.get("conflicts") {
        Some(SdkValue::List(paths)) => (paths.iter())
            .map(|path| match path {
                SdkValue::Text(path) => path.as_str(),
                other => panic!("not a path: {other:?}"),
            })
            .collect(),
        other => panic!("no conflicts: {other:?} in {refusal:?}"),
    }
}

fn read(fixture: &Fixture, path: &str) -> String {
    let read = fixture.call("file.read", vec![("branch", t("feat")), ("path", t(path))]);
    read.get_text("text").expect("text").to_owned()
}

#[test]
fn host_attempt_tracks_only_the_original_file_publication() {
    let fixture = Fixture::new("host-attempt", |source| {
        fs::write(source.join("a"), b"base").unwrap();
        1
    });
    fixture.fork("feat");
    let lookup = || {
        fixture.call(
            "commit.get",
            vec![("attempt", t("abababababababababababababababab"))],
        )
    };
    let field = ("_host_attempt", SdkValue::Bytes(vec![0xab; 16]));
    let first = write(&fixture, "/a", "first", std::slice::from_ref(&field));
    let second = write(&fixture, "/a", "second", &[]);
    assert_ne!(head(&first), head(&second));
    let found = lookup();
    assert_eq!(found.get_text("commit"), first.get_text("head"));
    assert_eq!(found.get_text("via"), Some("file"));
    for attempt in [SdkValue::Bytes(vec![0; 15]), t("bad")] {
        let error = refused(
            &fixture,
            "file.write",
            vec![
                ("path", t("/a")),
                ("content", t("bad")),
                ("_host_attempt", attempt),
            ],
        );
        assert_eq!(error.code, "InvalidInput");
    }
    refused(
        &fixture,
        "file.write",
        vec![("path", t("/a")), ("content", t("duplicate")), field],
    );
    assert_eq!(lookup().get_text("commit"), first.get_text("head"));
    assert_eq!(read(&fixture, "/a"), "second");
}

#[test]
fn create_refuses_a_path_the_head_holds() {
    let fixture = Fixture::new("guard-create", |source| {
        fs::write(source.join("a.txt"), b"a\n").unwrap();
        1
    });
    fixture.fork("feat");
    let create = [("create", SdkValue::Bool(true))];
    let made = write(&fixture, "/new.txt", "new\n", &create);
    let refusal = refused(
        &fixture,
        "file.write",
        vec![
            ("path", t("/new.txt")),
            ("content", t("again\n")),
            create[0].clone(),
        ],
    );
    assert_eq!(refusal.code, "Conflict", "{refusal:?}");
    assert_eq!(
        refusal.message,
        "/new.txt already exists at the head of Branch feat; nothing was committed"
    );
    assert_eq!(refusal.detail.get_text("reason"), Some("exists"));
    assert_eq!(refusal.detail.get_text("head"), Some(head(&made).as_str()));
    assert_eq!(conflicts(&refusal), ["/new.txt"]);
    assert_eq!(read(&fixture, "/new.txt"), "new\n");
    // a path the fork inherited is held too
    let inherited = refused(
        &fixture,
        "file.write",
        vec![
            ("path", t("/a.txt")),
            ("content", t("b\n")),
            create[0].clone(),
        ],
    );
    assert_eq!(inherited.detail.get_text("reason"), Some("exists"));
    fixture.cleanup();
}

#[test]
fn unchanged_since_refuses_only_the_paths_the_call_changes() {
    let fixture = Fixture::new("guard-since", |source| {
        fs::write(source.join("a.txt"), b"a\n").unwrap();
        fs::create_dir_all(source.join("dir/deep")).unwrap();
        fs::write(source.join("dir/deep/f.txt"), b"f\n").unwrap();
        4
    });
    fixture.fork("feat");
    let read_at = write(&fixture, "/b.txt", "b\n", &[]);
    let since = head(&read_at);
    let guard = || ("unchangedSince", t(&since[..12]));
    // an unrelated Commit lands: a write of another path still goes through
    write(&fixture, "/other.txt", "o\n", &[]);
    write(&fixture, "/a.txt", "mine\n", &[guard()]);
    // another writer changes /b.txt: a write of /b.txt is refused
    let theirs = write(&fixture, "/b.txt", "theirs\n", &[]);
    let refusal = refused(
        &fixture,
        "file.write",
        vec![("path", t("/b.txt")), ("content", t("mine\n")), guard()],
    );
    assert_eq!(refusal.code, "Conflict", "{refusal:?}");
    assert_eq!(refusal.detail.get_text("reason"), Some("changed"));
    assert_eq!(
        refusal.detail.get_text("head"),
        Some(head(&theirs).as_str())
    );
    assert_eq!(refusal.detail.get_text("since"), Some(since.as_str()));
    assert_eq!(conflicts(&refusal), ["/b.txt"]);
    assert_eq!(
        refusal.message,
        format!("1 path changed on Branch feat since {since}: /b.txt; nothing was committed")
    );
    assert_eq!(read(&fixture, "/b.txt"), "theirs\n");
    // an edit and an apply name every changed path they touch, once
    let edit = refused(
        &fixture,
        "file.edit",
        vec![
            ("path", t("/b.txt")),
            ("oldText", t("theirs")),
            ("newText", t("x")),
            guard(),
        ],
    );
    assert_eq!(conflicts(&edit), ["/b.txt"]);
    let changes = SdkValue::List(vec![
        support::write("/b.txt", "1\n"),
        support::write("/c.txt", "2\n"),
        support::write("/b.txt", "3\n"),
    ]);
    let apply = refused(&fixture, "file.apply", vec![("changes", changes), guard()]);
    assert_eq!(conflicts(&apply), ["/b.txt"]);
    // a path absent at both is unchanged; so is a path it only reads (cp from)
    write(&fixture, "/fresh.txt", "f\n", &[guard()]);
    let copy = [("from", t("/b.txt")), ("to", t("/copy.txt"))];
    let copied = fixture.call(
        "file.cp",
        vec![
            ("branch", t("feat")),
            copy[0].clone(),
            copy[1].clone(),
            guard(),
        ],
    );
    // the Commit must be in the Branch's history
    fixture.fork("elsewhere");
    let away = fixture.call(
        "file.write",
        vec![
            ("branch", t("elsewhere")),
            ("path", t("/z")),
            ("content", t("z")),
        ],
    );
    let foreign = refused(
        &fixture,
        "file.write",
        vec![
            ("path", t("/a.txt")),
            ("content", t("z\n")),
            ("unchangedSince", t(&head(&away))),
        ],
    );
    assert_eq!(foreign.code, "NotInHistory", "{foreign:?}");
    assert!(foreign
        .message
        .contains("not in the history of Branch feat"));
    // with `expected` both guards hold: a stale head is refused, the head
    // lets it through
    let stale = refused(
        &fixture,
        "file.write",
        vec![
            ("path", t("/both.txt")),
            ("content", t("both\n")),
            guard(),
            ("expected", t(&since)),
        ],
    );
    assert_eq!(stale.code, "HeadMoved", "{stale:?}");
    let now = head(&copied);
    write(
        &fixture,
        "/both.txt",
        "both\n",
        &[guard(), ("expected", t(&now))],
    );
    fixture.cleanup();
}

#[test]
fn unchanged_since_finds_one_moved_name_across_link_windows() {
    let fixture = Fixture::new("guard-wide-links", |source| {
        fs::write(source.join("a"), "initial").unwrap();
        // More than a window of names, with the moved one last in walk order.
        for i in 0..300 {
            fs::hard_link(source.join("a"), source.join(format!("link-{i}"))).unwrap();
        }
        301
    });
    fixture.fork("feat");
    let since = head(&write(&fixture, "/base", "base", &[]));
    let moved = fixture.apply(
        "feat",
        vec![SdkValue::map([
            ("op", t("mv")),
            ("from", t("/link-9")),
            ("to", t("/z")),
        ])],
    );
    let refusal = refused(
        &fixture,
        "file.write",
        vec![
            ("path", t("/a")),
            ("content", t("next")),
            ("unchangedSince", t(&since)),
        ],
    );
    assert_eq!(refusal.code, "Conflict");
    assert_eq!(conflicts(&refusal), ["/z"]);
    assert_eq!(refusal.detail.get_text("head"), moved.get_text("head"));
    assert_eq!(read(&fixture, "/a"), "initial");
    assert_eq!(read(&fixture, "/z"), "initial");
    fixture.cleanup();
}

#[test]
fn unchanged_since_checks_a_rebound_hard_link_before_committing() {
    let fixture = Fixture::new("guard-rebound-link", |source| {
        fs::create_dir(source.join("src")).unwrap();
        fs::write(source.join("src/a"), "initial").unwrap();
        fs::hard_link(source.join("src/a"), source.join("src/b")).unwrap();
        fs::write(source.join("other"), "one").unwrap();
        4
    });
    fixture.fork("feat");
    let since = head(&write(&fixture, "/base", "base", &[]));
    // The named file keeps its identity, bytes, metadata and link count.
    // Only its other name changes.
    let moved = fixture.apply(
        "feat",
        vec![
            support::operation("rm", "/other"),
            SdkValue::map([("op", t("mv")), ("from", t("/src/b")), ("to", t("/other"))]),
        ],
    );
    let refusal = refused(
        &fixture,
        "file.write",
        vec![
            ("path", t("/src/a")),
            ("content", t("updated")),
            ("unchangedSince", t(&since)),
        ],
    );
    assert_eq!(refusal.code, "Conflict");
    assert_eq!(conflicts(&refusal), ["/other"]);
    assert_eq!(refusal.detail.get_text("reason"), Some("changed"));
    assert_eq!(refusal.detail.get_text("head"), moved.get_text("head"));
    let unchanged = write(
        &fixture,
        "/src/a",
        "initial",
        &[("unchangedSince", t(&since))],
    );
    assert_eq!(unchanged.get_text("kind"), Some("UpToDate"));
    assert_eq!(unchanged.get_text("head"), moved.get_text("head"));
    assert_eq!(read(&fixture, "/src/a"), "initial");
    assert_eq!(read(&fixture, "/other"), "initial");

    // An unrelated commit still permits an in-place write through both names.
    write(&fixture, "/elsewhere", "other", &[]);
    write(
        &fixture,
        "/src/a",
        "ok",
        &[("unchangedSince", t(&head(&moved)))],
    );
    assert_eq!(read(&fixture, "/other"), "ok");
    // The names now match, but the shared bytes differ at both paths.
    let changed = refused(
        &fixture,
        "file.write",
        vec![
            ("path", t("/src/a")),
            ("content", t("next")),
            ("unchangedSince", t(&head(&moved))),
        ],
    );
    assert_eq!(conflicts(&changed), ["/other", "/src/a"]);
    fixture.cleanup();
}

#[test]
fn unchanged_since_follows_in_place_changes_but_not_a_recreated_file() {
    let fixture = Fixture::new("guard-linked-changes", |source| {
        fs::create_dir(source.join("old")).unwrap();
        fs::write(source.join("a"), "initial").unwrap();
        fs::hard_link(source.join("a"), source.join("old/b")).unwrap();
        fs::hard_link(source.join("a"), source.join("old/c")).unwrap();
        4
    });
    fixture.fork("feat");
    let since = head(&write(&fixture, "/base", "base", &[]));
    let guard = || ("unchangedSince", t(&since));
    fixture.call(
        "file.mv",
        vec![
            ("branch", t("feat")),
            ("from", t("/old")),
            ("to", t("/new")),
        ],
    );
    let chmod = SdkValue::map([
        ("op", t("chmod")),
        ("path", t("/a")),
        ("mode", SdkValue::Int(0o701)),
    ]);
    for (method, mut fields) in [
        ("file.write", vec![("path", t("/a")), ("content", t(""))]),
        (
            "file.edit",
            vec![
                ("path", t("/a")),
                ("oldText", t("initial")),
                ("newText", t("edited")),
            ],
        ),
        ("file.apply", vec![("changes", SdkValue::List(vec![chmod]))]),
        (
            "file.cp",
            vec![
                ("from", t("/base")),
                ("to", t("/a")),
                ("overwrite", SdkValue::Bool(true)),
            ],
        ),
    ] {
        fields.push(guard());
        let refusal = refused(&fixture, method, fields);
        assert_eq!(refusal.code, "Conflict", "{method}: {refusal:?}");
        assert_eq!(conflicts(&refusal), ["/new/b", "/new/c"], "{method}");
    }
    let changes = SdkValue::List(vec![
        support::operation("rm", "/a"),
        support::write("/a", "independent"),
    ]);
    fixture.call(
        "file.apply",
        vec![("branch", t("feat")), ("changes", changes), guard()],
    );
    assert_eq!(read(&fixture, "/a"), "independent");
    assert_eq!(read(&fixture, "/new/b"), "initial");
    fixture.cleanup();
}

#[test]
fn unchanged_since_checks_shared_patch_writes_before_committing_any_file() {
    use layerfs_store_service::filesystem::change::patch;

    let fixture = Fixture::new("guard-patch-link", |source| {
        fs::write(source.join("a"), "old\n").unwrap();
        fs::hard_link(source.join("a"), source.join("b")).unwrap();
        2
    });
    fixture.fork("feat");
    let since = head(&write(&fixture, "/first", "one\n", &[]));
    let moved = fixture.call(
        "file.mv",
        vec![
            ("branch", t("feat")),
            ("from", t("/b")),
            ("to", t("/other")),
        ],
    );
    let guard = || ("unchangedSince", t(&since));
    let changes = patch::changes(concat!(
        "--- a/first\n+++ b/first\n@@ -1 +1 @@\n-one\n+two\n",
        "--- a/a\n+++ b/a\n@@ -1 +1 @@\n-old\n+new\n",
    ))
    .unwrap();
    let refusal = refused(&fixture, "file.apply", vec![("changes", changes), guard()]);
    assert_eq!(refusal.code, "Conflict");
    assert_eq!(conflicts(&refusal), ["/other"]);
    assert_eq!(refusal.detail.get_text("head"), moved.get_text("head"));
    assert_eq!(read(&fixture, "/first"), "one\n");
    assert_eq!(read(&fixture, "/a"), "old\n");
    assert_eq!(read(&fixture, "/other"), "old\n");

    // A no-op writes no shared bytes. Replacing the name creates a separate file.
    let apply = |diff| {
        let changes = patch::changes(diff).unwrap();
        fixture.call(
            "file.apply",
            vec![("branch", t("feat")), ("changes", changes), guard()],
        )
    };
    let same = apply("--- a/a\n+++ b/a\n@@ -1 +1 @@\n-old\n+old\n");
    assert_eq!(same.get_text("kind"), Some("UpToDate"));
    assert_eq!(same.get_text("head"), moved.get_text("head"));
    apply(concat!(
        "--- a/a\n+++ /dev/null\n@@ -1 +0,0 @@\n-old\n",
        "--- /dev/null\n+++ b/a\n@@ -0,0 +1 @@\n+separate\n",
    ));
    assert_eq!(read(&fixture, "/a"), "separate\n");
    assert_eq!(read(&fixture, "/other"), "old\n");
    fixture.cleanup();
}

#[test]
fn unchanged_since_compares_everything_under_a_folder_it_removes_or_moves() {
    let fixture = Fixture::new("guard-since-deep", |source| {
        fs::create_dir_all(source.join("dir/deep")).unwrap();
        fs::write(source.join("dir/deep/f.txt"), b"f\n").unwrap();
        fs::create_dir_all(source.join("keep")).unwrap();
        fs::write(source.join("keep/k.txt"), b"k\n").unwrap();
        5
    });
    fixture.fork("feat");
    let since = head(&write(&fixture, "/start.txt", "s\n", &[]));
    let guard = || ("unchangedSince", t(&since));
    write(&fixture, "/dir/deep/f.txt", "changed\n", &[]);
    for (method, fields) in [
        (
            "file.rm",
            vec![("path", t("/dir")), ("recursive", SdkValue::Bool(true))],
        ),
        ("file.mv", vec![("from", t("/dir")), ("to", t("/moved"))]),
    ] {
        let mut fields = fields;
        fields.push(guard());
        let refusal = refused(&fixture, method, fields);
        assert_eq!(conflicts(&refusal), ["/dir"], "{method}");
    }
    // Duplicate guard paths must keep the deep check even when a shallow
    // change of the same name comes first.
    let changes = SdkValue::List(vec![
        SdkValue::map([
            ("op", t("chmod")),
            ("path", t("/dir")),
            ("mode", SdkValue::Int(0o750)),
        ]),
        SdkValue::map([("op", t("mv")), ("from", t("/dir")), ("to", t("/moved"))]),
    ]);
    let refusal = refused(&fixture, "file.apply", vec![("changes", changes), guard()]);
    assert_eq!(conflicts(&refusal), ["/dir"]);
    // a folder whose children are unchanged moves
    fixture.call(
        "file.mv",
        vec![
            ("branch", t("feat")),
            ("from", t("/keep")),
            ("to", t("/kept")),
            guard(),
        ],
    );
    // a mode set on a folder compares the folder only
    fixture.call(
        "file.apply",
        vec![
            ("branch", t("feat")),
            (
                "changes",
                SdkValue::List(vec![SdkValue::map([
                    ("op", t("chmod")),
                    ("path", t("/dir")),
                    ("mode", SdkValue::Int(0o750)),
                ])]),
            ),
            guard(),
        ],
    );
    fixture.cleanup();
}

#[test]
fn a_refused_change_is_named_by_its_index_op_and_path() {
    let fixture = Fixture::new("guard-index", |source| {
        fs::write(source.join("a.txt"), b"a\n").unwrap();
        1
    });
    fixture.fork("feat");
    let edit = |old: &str| {
        SdkValue::map([
            ("op", t("edit")),
            ("path", t("/a.txt")),
            ("oldText", t(old)),
            ("newText", t("x")),
        ])
    };
    let changes = SdkValue::List(vec![edit("a"), edit("missing")]);
    let refusal = refused(&fixture, "file.apply", vec![("changes", changes)]);
    assert_eq!(refusal.code, "NoMatch");
    assert_eq!(refusal.detail.get_int("index"), Some(1));
    assert_eq!(refusal.detail.get_text("op"), Some("edit"));
    assert_eq!(refusal.detail.get_text("path"), Some("/a.txt"));
    let moved = SdkValue::List(vec![SdkValue::map([
        ("op", t("mv")),
        ("from", t("/nope")),
        ("to", t("/b")),
    ])]);
    let refusal = refused(&fixture, "file.apply", vec![("changes", moved)]);
    assert_eq!(refusal.detail.get_text("op"), Some("mv"));
    assert_eq!(refusal.detail.get_text("path"), Some("/nope"));
    assert_eq!(refusal.detail.get_text("to"), Some("/b"));
    fixture.cleanup();
}

#[test]
fn guarded_siblings_keep_sorted_conflicts_and_distinct_parents() {
    let fixture = Fixture::new("guard-siblings", |source| {
        for dir in ["a", "ab"] {
            fs::create_dir(source.join(dir)).unwrap();
            for name in ["first", "last"] {
                fs::write(source.join(dir).join(name), b"original").unwrap();
            }
        }
        6
    });
    fixture.fork("feat");
    let since = head(&write(&fixture, "/base", "base", &[]));
    write(&fixture, "/a/last", "changed", &[]);
    write(&fixture, "/ab/first", "changed", &[]);
    let changes = ["/ab/last", "/a/last", "/a/first", "/ab/first", "/a/new"]
        .map(|path| support::write(path, "mine"));
    let refusal = refused(
        &fixture,
        "file.apply",
        vec![
            ("changes", SdkValue::List(changes.into())),
            ("unchangedSince", t(&since)),
        ],
    );
    assert_eq!(conflicts(&refusal), ["/a/last", "/ab/first"]);
    assert_eq!(read(&fixture, "/a/first"), "original");
    fixture.cleanup();
}

#[test]
fn guarded_siblings_resolve_absent_parents_and_leaves_per_snapshot() {
    let fixture = Fixture::new("guard-absent-siblings", |source| {
        fs::write(source.join("keep"), b"same").unwrap();
        1
    });
    fixture.fork("feat");
    let since = head(&write(&fixture, "/base", "base", &[]));
    write(&fixture, "/added/z", "new child", &[]);
    write(&fixture, "/z", "new root file", &[]);
    // Several first names are absent at both snapshots. Only the
    // head has /added, so its listing must never serve the earlier tree.
    let changes = ["/z", "/added/z", "/added/a", "/y", "/keep", "/missing"]
        .map(|path| support::write(path, "mine"));
    let refusal = refused(
        &fixture,
        "file.apply",
        vec![
            ("changes", SdkValue::List(changes.into())),
            ("unchangedSince", t(&since)),
        ],
    );
    assert_eq!(conflicts(&refusal), ["/added/z", "/z"]);
    assert_eq!(read(&fixture, "/added/z"), "new child");
    assert_eq!(read(&fixture, "/keep"), "same");
    fixture.cleanup();
}

#[test]
fn a_recreated_path_is_visible_only_above_its_frontier() {
    let fixture = Fixture::new("guard-frontier", |source| {
        fs::write(source.join("a"), "original").unwrap();
        1
    });
    fixture.fork("feat");
    let since = head(&write(&fixture, "/base", "base", &[]));
    fixture.call("project.hide_path", vec![("path", t("/a"))]);
    write(&fixture, "/a", "original", &[]);
    let refusal = refused(
        &fixture,
        "file.write",
        vec![
            ("path", t("/a")),
            ("content", t("mine")),
            ("unchangedSince", t(&since)),
        ],
    );
    assert_eq!(conflicts(&refusal), ["/a"]);
    assert_eq!(read(&fixture, "/a"), "original");
    fixture.cleanup();
}

#[test]
fn unchanged_since_tracks_distinct_files_across_index_pages() {
    // One resident set, a full spill page and a partial page. The guard
    // asserts its resident serial and count bounds during this call.
    let fixture = Fixture::new("guard-many-files", |source| {
        for i in 0..130 {
            let file = source.join(format!("a{i}"));
            fs::write(&file, "old").unwrap();
            fs::hard_link(file, source.join(format!("b{i}"))).unwrap();
        }
        260
    });
    fixture.fork("feat");
    let since = head(&write(&fixture, "/base", "base", &[]));
    let moved = fixture.apply(
        "feat",
        [0, 80, 129]
            .into_iter()
            .map(|i| {
                SdkValue::map([
                    ("op", t("mv")),
                    ("from", t(&format!("/b{i}"))),
                    ("to", t(&format!("/z{i}"))),
                ])
            })
            .collect(),
    );
    let changes = || {
        let mut changes: Vec<_> = (0..130)
            .map(|i| support::write(&format!("/a{i}"), "new"))
            .collect();
        changes.push(support::write("/a129", "last"));
        SdkValue::List(changes)
    };
    let refusal = refused(
        &fixture,
        "file.apply",
        vec![("changes", changes()), ("unchangedSince", t(&since))],
    );
    assert_eq!(refusal.code, "Conflict");
    assert_eq!(conflicts(&refusal), ["/z0", "/z129", "/z80"]);
    assert_eq!(refusal.detail.get_text("head"), moved.get_text("head"));
    assert_eq!(read(&fixture, "/a129"), "old");
    write(&fixture, "/unrelated", "extra", &[]);
    fixture.call(
        "file.apply",
        vec![
            ("branch", t("feat")),
            ("changes", changes()),
            ("unchangedSince", t(&head(&moved))),
        ],
    );
    assert_eq!(read(&fixture, "/z0"), "new");
    assert_eq!(read(&fixture, "/z80"), "new");
    assert_eq!(read(&fixture, "/z129"), "last");
    fixture.cleanup();
}

#[test]
fn unchanged_since_refuses_an_incomplete_reference_walk() {
    use layerfs_store_service::filesystem::{change::guard, root, tree::visibility::Visibility};
    let fixture = Fixture::new("guard-link-count", |source| {
        fs::create_dir(source.join("dir")).unwrap();
        fs::write(source.join("dir/a"), "old").unwrap();
        fs::hard_link(source.join("dir/a"), source.join("b")).unwrap();
        3
    });
    fixture.fork("feat");
    write(&fixture, "/marker", "before", &[]);
    let since = {
        let (reader, snap) = root::open(
            &fixture.service.store,
            &layerfs_store_service::lookup::project(&fixture.service.store, "installed").unwrap(),
            "feat",
        )
        .unwrap();
        drop(reader);
        guard::Since {
            node: snap.node,
            root: snap.root,
        }
    };
    write(&fixture, "/marker", "after", &[]);
    let host = fixture.close();
    let copy =
        crate::installed::Fixture::cloned("guard-count-no-hints", &host.config.path, host.count);
    host.cleanup();
    {
        let db = rusqlite::Connection::open(&copy.config.path).unwrap();
        assert!(db.execute("DELETE FROM binding_hint_block", []).unwrap() > 0);
    }
    let fixture = Fixture::open(copy);
    {
        let store = &fixture.service.store;
        let stack = layerfs_store_service::lookup::project(store, "installed").unwrap();
        let (reader, snap) = root::open(store, &stack, "feat").unwrap();
        let serial = root::existing(reader.as_ref(), &snap, "/dir/a")
            .unwrap()
            .serial;
        let mut tree = snap.tree;
        // Give the walker only the subtree, leaving the saved inode's count
        // at two. It will find /a but never the second binding /b.
        tree.table.root_serial = root::existing(reader.as_ref(), &snap, "/dir")
            .unwrap()
            .serial;
        let probe = |id| {
            let sides = guard::Sides {
                reader: &reader,
                head: &tree,
                visibility: &Visibility::for_snap(store, &snap).unwrap(),
                head_root: snap.root,
                linked: &std::collections::BTreeSet::from([id]),
                overflow: None,
            };
            guard::unchanged(
                store,
                &sides,
                &since,
                "feat",
                snap.node,
                vec![("/absent".into(), false)],
            )
        };
        let err = probe(serial).unwrap_err();
        assert_eq!(err.code, "Failed");
        assert!(err.message.contains("inode reference count"), "{err:?}");
        // An inode introduced by this call has no entry at the bound head.
        probe(u64::MAX - 1).unwrap();
    }
    fixture.cleanup();
}

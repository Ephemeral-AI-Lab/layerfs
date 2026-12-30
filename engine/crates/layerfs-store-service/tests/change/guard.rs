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

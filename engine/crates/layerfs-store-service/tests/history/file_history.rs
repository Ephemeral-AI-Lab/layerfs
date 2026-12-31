//! Saved file queries over a real Normal Store, without a daemon or UI model.
use crate::support;

use layerfs_protocol::sdk::SdkValue;
use std::fs;
use support::{items, operation, write, Fixture};

fn t(value: &str) -> SdkValue {
    SdkValue::text(value)
}
fn integer(value: i64) -> SdkValue {
    SdkValue::Int(value)
}
fn id(value: &SdkValue) -> &str {
    value.get("commit").unwrap().get_text("id").unwrap()
}
fn revision(
    f: &Fixture,
    branch: &str,
    path: &str,
    anchor: Option<&str>,
    page: i64,
    size: i64,
    traversal: &str,
) -> SdkValue {
    let mut args = vec![
        ("branch", t(branch)),
        ("path", t(path)),
        ("page", integer(page)),
        ("pageSize", integer(size)),
        ("traversal", t(traversal)),
    ];
    if let Some(anchor) = anchor {
        args.push(("commit", t(anchor)));
    }
    f.call("file.history", args)
}

#[test]
fn branch_revisions_compare_first_commit_to_base_and_pin_matching_pages() {
    let f = Fixture::new("file-revision-pages", |source| {
        fs::write(source.join("target"), "base\n").unwrap();
        1
    });
    f.fork("work");
    f.apply("work", vec![write("/other", "unrelated\n")]);
    assert!(items(&revision(&f, "work", "/target", None, 1, 2, "branch")).is_empty());
    let edited = f.apply("work", vec![write("/target", "changed\n")]);
    let edited_id = id(&edited).to_owned();
    f.chmod("work", "/target", 0o600);
    f.apply(
        "work",
        vec![operation("rm", "/target"), write("/target", "changed\n")],
    );
    f.apply("work", vec![operation("rm", "/target")]);
    let first = revision(&f, "work", "/target", None, 1, 2, "branch");
    let anchor = first.get("at").unwrap().get_text("id").unwrap().to_owned();
    assert_eq!(items(&first).len(), 2);
    assert_eq!(items(&first)[0].get_text("kind"), Some("Removed"));
    let identity = items(&first)[1].get("changes").unwrap();
    assert!(identity.get_bool("identity"));
    assert!(!identity.get_bool("content"));
    assert!(first.get_bool("hasMore"));
    f.apply("work", vec![write("/target", "new head\n")]);
    let second = revision(&f, "work", "/target", Some(&anchor), 2, 2, "branch");
    assert_eq!(items(&second).len(), 2);
    assert!(items(&second)[0]
        .get("changes")
        .unwrap()
        .get_bool("metadata"));
    let original = &items(&second)[1];
    assert_eq!(
        original.get("ref").unwrap().get_text("id"),
        Some(edited_id.as_str())
    );
    assert_eq!(original.get_text("kind"), Some("Modified"));
    assert_eq!(
        original.get("comparedTo").unwrap().get_text("kind"),
        Some("Commit")
    );
    assert!(!second.get_bool("hasMore"));
    assert_eq!(
        second,
        revision(&f, "work", "/target", Some(&anchor), 2, 2, "branch")
    );
    assert!(items(&revision(
        &f,
        "work",
        "/never",
        Some(&anchor),
        1,
        2,
        "provenance"
    ))
    .is_empty());
    f.cleanup();
}

#[test]
fn first_changed_inherited_file_is_modified_and_provenance_includes_init() {
    let f = Fixture::new("file-revision-base", |source| {
        fs::write(source.join("target"), "old\n").unwrap();
        1
    });
    f.fork("work");
    f.apply("work", vec![write("/target", "new\n")]);
    let own = revision(&f, "work", "/target", None, 1, 10, "branch");
    assert_eq!(items(&own).len(), 1);
    assert_eq!(items(&own)[0].get_text("kind"), Some("Modified"));
    assert_eq!(
        items(&own)[0].get("comparedTo").unwrap().get_text("kind"),
        Some("Layer")
    );
    let inherited = revision(&f, "work", "/target", None, 1, 10, "provenance");
    assert_eq!(items(&inherited).len(), 2);
    assert_eq!(items(&inherited)[1].get_text("kind"), Some("Added"));
    assert_eq!(
        items(&inherited)[1].get("recordedAt"),
        Some(&SdkValue::Null)
    );
    assert_eq!(
        items(&inherited)[1].get_text("timeStatus"),
        Some("unavailable")
    );
    f.cleanup();
}

#[test]
fn supporting_reads_return_pins_and_cursor_queries_do_not_skip_matches() {
    let f = Fixture::new("file-cursor-reads", |source| {
        for name in ["a", "b", "c"] {
            fs::write(source.join(name), format!("needle {name}\n")).unwrap();
        }
        3
    });
    let list = f.call(
        "file.list",
        vec![
            ("branch", t("main")),
            ("path", t("/")),
            ("pageSize", integer(1)),
        ],
    );
    let pin = list.get("at").unwrap().get_text("id").unwrap().to_owned();
    assert_eq!(items(&list)[0].get_text("name"), Some("a"));
    let second = f.call(
        "file.list",
        vec![
            ("branch", t("main")),
            ("commit", t(&pin)),
            ("path", t("/")),
            ("afterName", t(list.get_text("nextAfterName").unwrap())),
            ("pageSize", integer(1)),
        ],
    );
    assert_eq!(items(&second)[0].get_text("name"), Some("b"));
    let glob_first = f.call(
        "file.glob",
        vec![
            ("branch", t("main")),
            ("commit", t(&pin)),
            ("path", t("/")),
            ("pattern", t("*")),
            ("pageSize", integer(1)),
        ],
    );
    let glob_second = f.call(
        "file.glob",
        vec![
            ("branch", t("main")),
            ("commit", t(&pin)),
            ("path", t("/")),
            ("pattern", t("*")),
            (
                "afterPath",
                t(glob_first.get_text("nextAfterPath").unwrap()),
            ),
            ("pageSize", integer(1)),
        ],
    );
    assert_eq!(
        glob_second.get("at").unwrap().get_text("id"),
        Some(pin.as_str())
    );
    assert_eq!(items(&glob_second).len(), 1);
    assert_eq!(items(&glob_second)[0].get_text("path"), Some("/b"));
    assert!(glob_second.get_bool("hasMore"));

    let grep_first = f.call(
        "file.grep",
        vec![
            ("branch", t("main")),
            ("commit", t(&pin)),
            ("path", t("/")),
            ("pattern", t("needle")),
            ("pageSize", integer(1)),
        ],
    );
    let resume = grep_first.get("nextResume").unwrap();
    let grep_second = f.call(
        "file.grep",
        vec![
            ("branch", t("main")),
            ("commit", t(&pin)),
            ("path", t("/")),
            ("pattern", t("needle")),
            ("afterPath", t(resume.get_text("path").unwrap())),
            ("afterDone", SdkValue::Bool(resume.get_bool("done"))),
            ("pageSize", integer(1)),
        ],
    );
    assert_eq!(
        grep_second.get("at").unwrap().get_text("id"),
        Some(pin.as_str())
    );
    assert_eq!(items(&grep_second).len(), 1);
    assert_eq!(items(&grep_second)[0].get_text("path"), Some("/b"));
    assert!(grep_second.get_bool("hasMore"));

    for method in ["file.read", "file.stat"] {
        let result = f.call(
            method,
            vec![
                ("branch", t("main")),
                ("commit", t(&pin)),
                ("path", t("/a")),
            ],
        );
        assert_eq!(result.get("at").unwrap().get_text("id"), Some(pin.as_str()));
    }
    let bad = f
        .try_call(
            "file.list",
            vec![
                ("branch", t("main")),
                ("path", t("/")),
                ("page", integer(1)),
                ("pagePos", integer(0)),
            ],
        )
        .unwrap_err();
    assert_eq!(bad.code, "InvalidInput");
    f.cleanup();
}

#[test]
fn a_bounded_blame_window_does_not_refuse_a_large_total_file() {
    let f = Fixture::new("file-blame-large-window", |source| {
        use std::io::Write;
        let mut file = fs::File::create(source.join("large")).unwrap();
        file.write_all(b"first\n").unwrap();
        let block = vec![b'x'; 1024 * 1024];
        for _ in 0..20 {
            file.write_all(&block).unwrap();
        }
        1
    });
    let result = f.call(
        "file.blame",
        vec![
            ("branch", t("main")),
            ("path", t("/large")),
            ("lineCount", integer(1)),
        ],
    );
    let Some(SdkValue::List(lines)) = result.get("lines") else {
        panic!("{result:?}")
    };
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0].get_text("text"), Some("first"));
    assert_eq!(result.get_int("nextLine"), Some(2));
    assert_eq!(
        result.get("coverage").unwrap().get_text("status"),
        Some("complete")
    );
    assert_eq!(
        lines[0]
            .get("owner")
            .unwrap()
            .get("ref")
            .unwrap()
            .get_text("kind"),
        Some("Layer")
    );
    f.cleanup();
}

#[test]
fn blame_reply_admits_duplicated_owner_messages_and_json_escaping() {
    let f = Fixture::new("file-blame-owner-budget", |source| {
        fs::write(source.join("target"), "old\n").unwrap();
        1
    });
    f.fork("work");
    f.call(
        "file.write",
        vec![
            ("branch", t("work")),
            ("path", t("/target")),
            ("content", t(&"changed\n".repeat(80))),
            ("message", t(&"\"".repeat(4096))),
        ],
    );
    let page = f.call(
        "file.blame",
        vec![("branch", t("work")), ("path", t("/target"))],
    );
    assert!(layerfs_store_service::filesystem::facts::value_bytes(&page) <= 48 * 1024);
    let Some(SdkValue::List(lines)) = page.get("lines") else {
        panic!("{page:?}")
    };
    assert!(!lines.is_empty());
    let next = page.get_int("nextLine").unwrap();
    assert_eq!(next, lines.len() as i64 + 1);
    let Some(SdkValue::List(origins)) = page.get("origins") else {
        panic!("{page:?}")
    };
    assert_eq!(origins.len(), 1);
    f.cleanup();
}

#[test]
fn operator_commit_storage_and_revisions_keyset_resume_in_constant_work() {
    use layerfs_protocol::sdk::SdkCall;
    use layerfs_store_service::families::operator;

    let f = Fixture::new("operator-keyset-resume", |source| {
        fs::write(source.join("f.txt"), "v0\n").unwrap();
        1
    });
    f.fork("work");
    for i in 1..=60 {
        f.call(
            "file.write",
            vec![
                ("branch", t("work")),
                ("path", t("/f.txt")),
                ("content", t(&format!("v{i}\n"))),
                ("message", t(&format!("rev {i}"))),
            ],
        );
    }

    let op_call = |method: &str, mut fields: Vec<(&str, SdkValue)>| -> SdkValue {
        fields.push(("project", t("installed")));
        let call = SdkCall {
            method: method.into(),
            args: SdkValue::Map(fields.into_iter().map(|(k, v)| (k.to_owned(), v)).collect()),
        };
        operator::dispatch(&f.service, &call).unwrap()
    };

    // 1. list_commit_storage: keyset pagination via after/nextAfter matches legacy pagePos
    let mut full_commits = Vec::new();
    let mut pos = Some(0i64);
    while let Some(p) = pos {
        let page = op_call(
            "backend.store.branch.list_commit_storage",
            vec![
                ("branch", t("work")),
                ("pageSize", SdkValue::Int(25)),
                ("pagePos", SdkValue::Int(p)),
            ],
        );
        if let Some(SdkValue::List(items)) = page.get("items") {
            full_commits.extend(items.iter().cloned());
        }
        pos = page.get_int("nextPagePos");
    }
    assert_eq!(full_commits.len(), 60);

    let mut after: Option<String> = None;
    let mut paged_commits = Vec::new();
    let mut first_work = None;
    let mut last_work = None;
    for _ in 0..16 {
        let mut fields = vec![("branch", t("work")), ("pageSize", SdkValue::Int(10))];
        if let Some(a) = &after {
            fields.push(("after", t(a)));
        }
        let before = f.work();
        let page = op_call("backend.store.branch.list_commit_storage", fields);
        let work = f.since(before);
        if first_work.is_none() {
            first_work = Some(work);
        }
        last_work = Some(work);
        if let Some(SdkValue::List(items)) = page.get("items") {
            paged_commits.extend(items.iter().cloned());
        }
        match page.get_text("nextAfter") {
            Some(next) => after = Some(next.to_owned()),
            None => break,
        }
    }
    assert_eq!(paged_commits, full_commits);
    let (fw, lw) = (first_work.unwrap(), last_work.unwrap());
    assert!(
        lw.statements <= fw.statements * 2 + 4,
        "list_commit_storage last page must stay O(page): first={fw:?}, last={lw:?}"
    );

    // 2. list_revisions: keyset pagination via after/nextAfter matches legacy pagePos
    let mut full_revs = Vec::new();
    let mut pos = Some(0i64);
    while let Some(p) = pos {
        let page = op_call(
            "backend.store.fs.list_revisions",
            vec![
                ("branch", t("work")),
                ("path", t("/f.txt")),
                ("pageSize", SdkValue::Int(25)),
                ("pagePos", SdkValue::Int(p)),
            ],
        );
        if let Some(SdkValue::List(items)) = page.get("items") {
            full_revs.extend(items.iter().cloned());
        }
        pos = page.get_int("nextPagePos");
    }
    assert_eq!(full_revs.len(), 61);

    let mut after: Option<String> = None;
    let mut paged_revs = Vec::new();
    let mut first_rev_work = None;
    let mut last_rev_work = None;
    for _ in 0..16 {
        let mut fields = vec![
            ("branch", t("work")),
            ("path", t("/f.txt")),
            ("pageSize", SdkValue::Int(10)),
        ];
        if let Some(a) = &after {
            fields.push(("after", t(a)));
        }
        let before = f.work();
        let page = op_call("backend.store.fs.list_revisions", fields);
        let work = f.since(before);
        if first_rev_work.is_none() {
            first_rev_work = Some(work);
        }
        last_rev_work = Some(work);
        if let Some(SdkValue::List(items)) = page.get("items") {
            paged_revs.extend(items.iter().cloned());
        }
        match page.get_text("nextAfter") {
            Some(next) => after = Some(next.to_owned()),
            None => break,
        }
    }
    assert_eq!(paged_revs, full_revs);
    let (fw, lw) = (first_rev_work.unwrap(), last_rev_work.unwrap());
    assert!(
        lw.statements <= fw.statements * 2 + 4,
        "list_revisions last page must stay O(page): first={fw:?}, last={lw:?}"
    );

    f.cleanup();
}

#[test]
fn operator_history_cursors_reject_raw_ids_and_foreign_lineages() {
    use layerfs_protocol::sdk::SdkCall;
    use layerfs_store_service::families::operator;

    let f = Fixture::new("operator-keyset-auth", |source| {
        fs::write(source.join("f.txt"), "base\n").unwrap();
        1
    });
    f.fork("left");
    f.fork("right");
    let write = |branch: &str, content: &str| {
        f.call(
            "file.write",
            vec![
                ("branch", t(branch)),
                ("path", t("/f.txt")),
                ("content", t(content)),
            ],
        )
    };
    write("left", "left first\n");
    write("left", "left second\n");
    write("right", "right first\n");
    let sibling = write("right", "right second\n");
    for method in [
        "backend.store.branch.list_commit_storage",
        "backend.store.fs.list_revisions",
    ] {
        let call = |branch: &str, path: &str, after: Option<&str>| {
            let mut fields = vec![
                ("project", t("installed")),
                ("branch", t(branch)),
                ("path", t(path)),
                ("pageSize", integer(1)),
            ];
            if let Some(after) = after {
                fields.push(("after", t(after)));
            }
            operator::dispatch(
                &f.service,
                &SdkCall {
                    method: method.into(),
                    args: SdkValue::Map(
                        fields.into_iter().map(|(k, v)| (k.to_owned(), v)).collect(),
                    ),
                },
            )
        };
        assert_eq!(
            call("left", "/f.txt", Some(id(&sibling))).unwrap_err().code,
            "InvalidInput"
        );
        let page = call("left", "/f.txt", None).unwrap();
        let cursor = page.get_text("nextAfter").unwrap();
        let keyed = call("left", "/f.txt", Some(cursor)).unwrap();
        // A keyed page continues by `nextAfter` alone, never by a count.
        assert_eq!(keyed.get("nextPagePos"), Some(&SdkValue::Null));
        assert_eq!(
            keyed.get_bool("hasMore"),
            keyed.get_text("nextAfter").is_some()
        );
        let mixed = operator::dispatch(
            &f.service,
            &SdkCall {
                method: method.into(),
                args: SdkValue::map([
                    ("project", t("installed")),
                    ("branch", t("left")),
                    ("path", t("/f.txt")),
                    ("pageSize", integer(1)),
                    ("pagePos", integer(1)),
                    ("after", t(cursor)),
                ]),
            },
        );
        assert_eq!(mixed.unwrap_err().code, "InvalidInput");
        assert_eq!(
            call("right", "/f.txt", Some(cursor)).unwrap_err().code,
            "InvalidInput"
        );
        if method.ends_with("list_revisions") {
            assert_eq!(
                call("left", "/other.txt", Some(cursor)).unwrap_err().code,
                "InvalidInput"
            );
        }
        write("left", &format!("new head for {method}\n"));
        assert_eq!(
            call("left", "/f.txt", Some(cursor)).unwrap_err().code,
            "InvalidInput"
        );
    }
    f.cleanup();
}

#[test]
fn changing_cursor_size_does_not_shift_numbered_history_pages() {
    let f = Fixture::new("history-cursor-size", |source| {
        fs::write(source.join("target"), "base\n").unwrap();
        1
    });
    f.fork("work");
    for text in ["one", "two", "three", "four"] {
        f.apply("work", vec![write("/target", text)]);
    }
    let first = revision(&f, "work", "/target", None, 1, 2, "branch");
    let resumed = f.call(
        "file.history",
        vec![
            ("branch", t("work")),
            ("path", t("/target")),
            ("traversal", t("branch")),
            ("pageSize", integer(1)),
            ("continuation", first.get("continuation").unwrap().clone()),
        ],
    );
    // Both requests should return the third revision. Saving the resumed
    // boundary at two rows instead of three would skip it on page three.
    let third = revision(&f, "work", "/target", None, 3, 1, "branch");
    assert_eq!(items(&resumed).len(), 1);
    assert_eq!(items(&third), items(&resumed));
    f.cleanup();
}

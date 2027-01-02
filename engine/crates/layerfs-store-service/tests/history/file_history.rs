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
    continuation: Option<&SdkValue>,
    size: i64,
    traversal: &str,
) -> SdkValue {
    let mut args = vec![
        ("branch", t(branch)),
        ("path", t(path)),
        ("pageSize", integer(size)),
        ("traversal", t(traversal)),
    ];
    if let Some(anchor) = anchor {
        args.push(("commit", t(anchor)));
    }
    if let Some(continuation) = continuation {
        args.push(("continuation", continuation.clone()));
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
    assert!(items(&revision(&f, "work", "/target", None, None, 2, "branch")).is_empty());
    let edited = f.apply("work", vec![write("/target", "changed\n")]);
    let edited_id = id(&edited).to_owned();
    f.chmod("work", "/target", 0o600);
    f.apply(
        "work",
        vec![operation("rm", "/target"), write("/target", "changed\n")],
    );
    f.apply("work", vec![operation("rm", "/target")]);
    let first = revision(&f, "work", "/target", None, None, 2, "branch");
    let anchor = first.get("at").unwrap().get_text("id").unwrap().to_owned();
    assert_eq!(items(&first).len(), 2);
    assert_eq!(items(&first)[0].get_text("kind"), Some("Removed"));
    let identity = items(&first)[1].get("changes").unwrap();
    assert!(identity.get_bool("identity"));
    assert!(!identity.get_bool("content"));
    assert!(first.get_bool("hasMore"));
    f.apply("work", vec![write("/target", "new head\n")]);
    let next = first.get("continuation");
    let second = revision(&f, "work", "/target", Some(&anchor), next, 2, "branch");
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
        revision(&f, "work", "/target", Some(&anchor), next, 2, "branch")
    );
    assert!(items(&revision(
        &f,
        "work",
        "/never",
        Some(&anchor),
        None,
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
    let own = revision(&f, "work", "/target", None, None, 10, "branch");
    assert_eq!(items(&own).len(), 1);
    assert_eq!(items(&own)[0].get_text("kind"), Some("Modified"));
    assert_eq!(
        items(&own)[0].get("comparedTo").unwrap().get_text("kind"),
        Some("Layer")
    );
    let inherited = revision(&f, "work", "/target", None, None, 10, "provenance");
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
fn published_history_distinguishes_the_layer_from_its_source_commit() {
    use layerfs_store_service::{history::saved, lookup};

    let f = Fixture::new("file-history-publish", |_| 0);
    f.fork("work");
    let changed = f.call(
        "file.write",
        vec![
            ("branch", t("work")),
            ("path", t("/target")),
            ("content", t("one")),
            ("message", t("first version")),
        ],
    );
    let node = lookup::node(id(&changed)).unwrap();
    let detail = saved::record(&f.service.store, node).unwrap();
    f.apply("work", vec![write("/unrelated", "two")]);
    f.call("branch.publish", vec![("branch", t("work"))]);

    let branch = revision(&f, "main", "/target", None, None, 10, "branch");
    let history = revision(&f, "main", "/target", None, None, 10, "provenance");
    assert_eq!(branch.get("at"), history.get("at"));
    assert_eq!(items(&branch).len(), 1);
    let layer = &items(&branch)[0];
    assert_eq!(layer.get("ref"), branch.get("at"));
    assert_eq!(layer.get("message"), Some(&SdkValue::Null));
    assert_eq!(layer.get("recordedAt"), Some(&SdkValue::Null));
    assert_eq!(layer.get_text("timeStatus"), Some("unavailable"));

    // Publication can change the file's metadata relative to main. Its
    // source history must contain exactly one change by a Commit.
    let changes: Vec<_> = items(&history)
        .iter()
        .filter(|row| row.get("ref").unwrap().get_text("kind") == Some("Commit"))
        .collect();
    assert_eq!(changes.len(), 1);
    let commit = changes[0];
    assert_eq!(commit.get("ref"), detail.get("ref"));
    assert_eq!(commit.get("comparedTo"), layer.get("comparedTo"));
    assert_eq!(commit.get_text("message"), Some("first version"));
    assert_eq!(commit.get_int("candidateIndex"), Some(2));
    assert_eq!(commit.get("recordedAt"), detail.get("time"));
    assert_eq!(commit.get_text("timeStatus"), Some("recorded"));
    f.cleanup();
}

#[test]
fn a_known_missing_origin_does_not_trigger_another_lookup() {
    use layerfs_store_service::{history::saved, lookup};

    let f = Fixture::new("saved-reference-origin", |_| 0);
    f.fork("work");
    let reply = f.apply("work", vec![write("/f", "one")]);
    let store = &f.service.store;
    let node = lookup::node(id(&reply)).unwrap();
    let record = lookup::node_record(store, node).unwrap();
    let before = f.work();
    let missing = saved::reference_of(store, node, &record, Some(&None)).unwrap();
    assert_eq!(f.since(before).statements, 0);
    assert_eq!(missing.get("branch"), Some(&SdkValue::Null));
    let found = saved::reference_of(store, node, &record, None).unwrap();
    assert_eq!(found.get_text("branch"), Some("work"));
    f.cleanup();
}

#[test]
fn supporting_reads_return_pins_and_numbered_queries_do_not_skip_matches() {
    let f = Fixture::new("file-numbered-reads", |source| {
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
            ("page", integer(1)),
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
            ("page", integer(2)),
            ("pageSize", integer(1)),
        ],
    );
    assert_eq!(items(&second)[0].get_text("name"), Some("b"));
    for method in ["file.glob", "file.grep"] {
        let pattern = if method == "file.glob" { "*" } else { "needle" };
        let result = f.call(
            method,
            vec![
                ("branch", t("main")),
                ("commit", t(&pin)),
                ("path", t("/")),
                ("pattern", t(pattern)),
                ("page", integer(2)),
                ("pageSize", integer(1)),
            ],
        );
        assert_eq!(result.get("at").unwrap().get_text("id"), Some(pin.as_str()));
        assert_eq!(items(&result).len(), 1);
        assert!(result.get_bool("hasMore"));
    }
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
fn blame_keeps_interleaved_owners_after_their_rows_are_evicted() {
    use layerfs_store_service::{history::saved, lookup};

    let f = Fixture::new("blame-owner-order", |source| {
        fs::write(source.join("target"), "base\n").unwrap();
        1
    });
    let fork = f.call("branch.fork", vec![("name", t("work"))]);
    let base = fork.get_text("base").unwrap();
    let edit = |content: &str, message: &str| {
        let reply = f.call(
            "file.write",
            vec![
                ("branch", t("work")),
                ("path", t("/target")),
                ("content", t(content)),
                ("message", t(message)),
            ],
        );
        id(&reply).to_owned()
    };
    let first = edit("left\nbase\nright\n", "first");
    for n in 0..10 {
        f.apply("work", vec![write("/other", n.to_string())]);
    }
    let last = edit("top\nleft\nbase\nright\nend\n", "last");

    let page = f.call(
        "file.blame",
        vec![("branch", t("work")), ("path", t("/target"))],
    );
    let Some(SdkValue::List(lines)) = page.get("lines") else {
        panic!("{page:?}");
    };
    let mut expected = std::collections::BTreeMap::new();
    for origin in [base, &first, &last] {
        let record = saved::record(&f.service.store, lookup::node(origin).unwrap()).unwrap();
        let owner = SdkValue::map([
            ("ref", record.get("ref").unwrap().clone()),
            ("message", record.get("message").unwrap().clone()),
            ("time", record.get("time").unwrap().clone()),
        ]);
        expected.insert(origin, owner);
    }
    let ids = [last.as_str(), &first, base, &first, &last];
    assert_eq!(lines.len(), ids.len());
    for (line, origin) in lines.iter().zip(ids) {
        assert_eq!(line.get_text("commit"), Some(origin));
        assert_eq!(line.get("owner"), Some(&expected[origin]));
        assert_eq!(line.get("message"), expected[origin].get("message"));
    }
    assert_eq!(
        page.get("origins"),
        Some(&SdkValue::List(expected.into_values().collect()))
    );

    // The scan tracks every line, but the long escaped message fills the
    // reply before it reaches any of the older owners.
    let front = edit(
        "a\nb\nc\nd\ntop\nleft\nbase\nright\nend\n",
        &"\"".repeat(4096),
    );
    let short = f.call(
        "file.blame",
        vec![("branch", t("work")), ("path", t("/target"))],
    );
    let Some(SdkValue::List(origins)) = short.get("origins") else {
        panic!("{short:?}");
    };
    assert_eq!(origins.len(), 1);
    assert_eq!(
        origins[0].get("ref").unwrap().get_text("id"),
        Some(front.as_str())
    );
    assert!((2..=5).contains(&short.get_int("nextLine").unwrap()));
    f.cleanup();
}

#[test]
fn blame_leaves_unresolved_lines_unowned_at_the_history_limit() {
    use layerfs_store_service::filesystem::{
        cache::Cached, root, text::blame, tree::visibility::Visibility, versions::Batching,
    };
    use layerfs_store_service::{history::rows::Rows, lookup};

    let f = Fixture::new("blame-unknown-owner", |source| {
        fs::write(source.join("target"), "old\n").unwrap();
        1
    });
    f.fork("work");
    let head = f.apply("work", vec![write("/target", "new\nold\n")]);
    let store = &f.service.store;
    let stack = lookup::project(store, "installed").unwrap();
    let (reader, snap) = root::open(store, &stack, "work").unwrap();
    let page = blame::blame(
        &mut Rows::new(store),
        &Cached::new(&reader).unwrap(),
        &snap,
        "/target",
        &Visibility::for_snap(store, &snap).unwrap(),
        blame::Window {
            from: Ok(1),
            count: Ok(2),
        },
        &mut blame::Limits {
            versions: 1,
            bytes: 64 * 1024 * 1024,
        },
        Batching::Provider,
    )
    .unwrap();
    assert_eq!(
        page.get("coverage").unwrap().get_text("status"),
        Some("partial")
    );
    let Some(SdkValue::List(lines)) = page.get("lines") else {
        panic!("{page:?}");
    };
    assert_eq!(lines.len(), 2);
    assert_eq!(lines[0].get_text("commit"), Some(id(&head)));
    for field in ["owner", "commit", "message"] {
        assert_eq!(lines[1].get(field), Some(&SdkValue::Null));
    }
    let known = lines[0].get("owner").unwrap().clone();
    assert_eq!(page.get("origins"), Some(&SdkValue::List(vec![known])));
    drop(reader);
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
fn history_and_commit_list_cursors_resume_in_constant_work() {
    let f = Fixture::new("history-keyset-resume", |source| {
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

    // The walk outlives the recent rows. Every page must still name the
    // exact snapshot a direct read pinned before the walk.
    let stat = f.call(
        "file.stat",
        vec![("branch", t("work")), ("path", t("/f.txt"))],
    );
    let anchor = stat.get("at").unwrap();
    assert_eq!(anchor.get_text("branch"), Some("work"));

    // Every page of ten, from the cursor of the page before, against one page
    // of all the rows: `next` gives the arguments a page's cursor adds.
    type Next = fn(&SdkValue) -> Option<Vec<(&'static str, SdkValue)>>;
    type Case = (
        &'static str,
        &'static str,
        Vec<(&'static str, SdkValue)>,
        usize,
        Next,
    );
    let calls: [Case; 2] = [
        (
            "commit.list",
            "limit",
            vec![("branch", t("work"))],
            60,
            |page| {
                let after = page.get_text("next")?;
                Some(vec![
                    ("at", page.get("at").unwrap().clone()),
                    ("after", t(after)),
                ])
            },
        ),
        (
            "file.history",
            "pageSize",
            vec![("branch", t("work")), ("path", t("/f.txt"))],
            61,
            |page| Some(vec![("continuation", t(page.get_text("continuation")?))]),
        ),
    ];
    for (method, size, fields, rows, next) in calls {
        let mut paged = Vec::new();
        let mut works = Vec::new();
        let mut cursor = Some(Vec::new());
        for _ in 0..16 {
            let Some(more) = cursor.take() else { break };
            let args = [fields.clone(), vec![(size, integer(10))], more].concat();
            let before = f.work();
            let page = f.call(method, args);
            works.push(f.since(before));
            if method == "file.history" {
                assert_eq!(page.get("at"), Some(anchor));
            }
            paged.extend(items(&page).iter().cloned());
            cursor = next(&page);
        }
        assert_eq!(cursor, None, "{method} did not finish");
        assert_eq!(works.len(), rows.div_ceil(10), "{method}");
        let mut full = Vec::new();
        let mut cursor = Some(Vec::new());
        while let Some(more) = cursor.take() {
            let page = f.call(
                method,
                [fields.clone(), vec![(size, integer(1000))], more].concat(),
            );
            full.extend(items(&page).iter().cloned());
            cursor = next(&page);
        }
        assert_eq!(full.len(), rows, "{method}");
        assert_eq!(paged, full, "{method}");
        let (first, last) = (works[0], works[works.len() - 1]);
        assert!(
            last.statements <= first.statements * 2 + 4,
            "{method}: the last page must stay O(page): first={first:?}, last={last:?}"
        );
    }
    f.cleanup();
}

#[test]
fn history_continuations_reject_raw_ids_and_foreign_queries() {
    let f = Fixture::new("history-keyset-auth", |source| {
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
    let call = |branch: &str, path: &str, extra: Vec<(&'static str, SdkValue)>| {
        let mut fields = vec![
            ("branch", t(branch)),
            ("path", t(path)),
            ("pageSize", integer(1)),
        ];
        fields.extend(extra);
        f.try_call("file.history", fields)
    };
    let refused = |branch: &str, path: &str, extra: Vec<(&'static str, SdkValue)>| {
        assert_eq!(
            call(branch, path, extra.clone()).unwrap_err().code,
            "InvalidInput",
            "{branch} {path} {extra:?}"
        );
    };
    let after = |token: &str| ("continuation", t(token));
    refused("left", "/f.txt", vec![after(id(&sibling))]);
    let first = call("left", "/f.txt", vec![]).unwrap();
    let token = first.get_text("continuation").unwrap();
    let pin = first.get("at").unwrap().get("id").unwrap().clone();
    let resumed = call("left", "/f.txt", vec![after(token)]).unwrap();
    assert_eq!(
        resumed.get_bool("hasMore"),
        resumed.get_text("continuation").is_some()
    );
    refused(
        "left",
        "/f.txt",
        vec![("pagePos", integer(1)), after(token)],
    );
    refused("right", "/f.txt", vec![after(token)]);
    refused("left", "/other.txt", vec![after(token)]);
    // A moved head is another query; the first page's own pin is not.
    write("left", "new head\n");
    refused("left", "/f.txt", vec![after(token)]);
    let pinned = call("left", "/f.txt", vec![("commit", pin), after(token)]).unwrap();
    assert_eq!(pinned, resumed);
    f.cleanup();
}

#[test]
fn a_page_of_another_size_starts_where_the_cursor_says() {
    let f = Fixture::new("history-cursor-size", |source| {
        fs::write(source.join("target"), "base\n").unwrap();
        1
    });
    f.fork("work");
    for text in ["one", "two", "three", "four"] {
        f.apply("work", vec![write("/target", text)]);
    }
    let whole = revision(&f, "work", "/target", None, None, 4, "branch");
    assert_eq!(items(&whole).len(), 4);
    let first = revision(&f, "work", "/target", None, None, 2, "branch");
    assert_eq!(items(&first), &items(&whole)[..2]);
    // One row a page from the third on, though the first page held two.
    let next = first.get("continuation");
    let third = revision(&f, "work", "/target", None, next, 1, "branch");
    assert_eq!(items(&third), &items(&whole)[2..3]);
    let next = third.get("continuation");
    let fourth = revision(&f, "work", "/target", None, next, 1, "branch");
    assert_eq!(items(&fourth), &items(&whole)[3..]);
    assert!(!fourth.get_bool("hasMore"));
    f.cleanup();
}

/// A page has no number: `page` is refused, never read as the first page. A
/// continuation of a build that counted its pages holds the same place, so it
/// goes on from there.
#[test]
fn a_page_number_is_refused_and_an_older_continuation_goes_on() {
    use layerfs_protocol::daemon::{Answer, Reply};
    use layerfs_store_service::lookup::hex;

    let f = Fixture::new("history-page-number", |source| {
        fs::write(source.join("target"), "base\n").unwrap();
        1
    });
    f.fork("work");
    for text in ["one", "two", "three"] {
        f.apply("work", vec![write("/target", text)]);
    }
    let ask = |name: &'static str, value: SdkValue| {
        f.try_call(
            "file.history",
            vec![
                ("branch", t("work")),
                ("path", t("/target")),
                ("pageSize", integer(1)),
                (name, value),
            ],
        )
    };
    for number in [1, 2] {
        let refusal = ask("page", integer(number)).unwrap_err();
        assert_eq!(refusal.code, "InvalidInput", "{refusal:?}");
    }
    let first = ask("traversal", t("provenance")).unwrap();
    let head = first.get("at").unwrap().get_text("id").unwrap().to_owned();
    let second = ask("continuation", first.get("continuation").unwrap().clone()).unwrap();
    let next = items(&second)[0].get("ref").unwrap().get("id").unwrap();
    // The token of this page as this build and as an older one made it.
    let token = |numbered: bool| {
        let query = SdkValue::map([
            ("kind", t("revision")),
            ("start", t(&head)),
            ("path", t("/target")),
            ("branch", t("work")),
            ("traversal", t("provenance")),
            ("size", integer(1)),
        ]);
        let mut state = vec![
            ("next".to_owned(), next.clone()),
            ("candidate".to_owned(), integer(1)),
        ];
        state.extend(numbered.then(|| ("page".to_owned(), integer(2))));
        let reply = Reply::Sdk(SdkValue::map([
            ("query", query),
            ("state", SdkValue::Map(state)),
        ]));
        let payload = Answer { id: 1, reply }.encode().unwrap();
        let tag = (f.service.store.history())
            .query_authenticator(&payload)
            .unwrap();
        t(&format!("lfq1:{}:{}", hex(&payload), hex(&tag)))
    };
    assert_eq!(Some(&token(false)), first.get("continuation"));
    assert_eq!(ask("continuation", token(false)).unwrap(), second);
    assert_eq!(ask("continuation", token(true)).unwrap(), second);
    f.cleanup();
}

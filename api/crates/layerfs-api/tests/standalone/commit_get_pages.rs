//! `commit.list` pages a Branch's Commits to the end by its cursor, and
//! `commit.get` reads any of them by id or prefix without naming the
//! Branch; an absent Commit or Branch is refused `NotFound` (their `NoSuch*`
//! codes fold into it since the call surface 2.0). #533 review, group calls.
#[path = "../support/root.rs"]
mod root;
use layerfs_api::home;
use layerfs_protocol::sdk::SdkValue;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn tempdir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "layerfs-commit-get-{tag}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    dir
}

fn t(s: &str) -> SdkValue {
    SdkValue::text(s)
}

fn map(args: &[(&str, SdkValue)]) -> SdkValue {
    SdkValue::Map(
        args.iter()
            .map(|(n, v)| ((*n).to_owned(), v.clone()))
            .collect(),
    )
}

fn call(home: &Path, name: &str, args: &[(&str, SdkValue)]) -> Result<SdkValue, (String, String)> {
    layerfs_api::call(
        Some(crate::root::root_of(home)),
        name,
        map(args),
        &mut |_| {},
    )
    .map_err(|r| (r.code, r.message))
}

fn ok(home: &Path, name: &str, args: &[(&str, SdkValue)]) -> SdkValue {
    call(home, name, args).unwrap_or_else(|e| panic!("{name}: {e:?}"))
}

fn items(value: &SdkValue) -> Vec<SdkValue> {
    match value.get("items") {
        Some(SdkValue::List(items)) => items.clone(),
        other => panic!("no items: {other:?}"),
    }
}

/// A home with Store `shop` and project `shop/api` Inited from a folder.
fn project() -> (PathBuf, PathBuf) {
    let home = tempdir("home");
    home::open(&home).unwrap();
    let folder = tempdir("folder");
    std::fs::write(folder.join("README.md"), "hello\n").unwrap();
    ok(&home, "store.create", &[("name", t("shop"))]);
    ok(
        &home,
        "project.init",
        &[
            ("project", t("shop/api")),
            ("folder", t(&folder.display().to_string())),
        ],
    );
    (home, folder)
}

#[test]
fn commit_list_pages_to_the_end_and_an_absent_commit_or_branch_is_not_found() {
    let (home, folder) = project();
    let p = || ("project", t("shop/api"));
    let detail = || ("detail", SdkValue::Bool(true));
    ok(
        &home,
        "branch.fork",
        &[p(), ("name", t("fix")), ("from", t("main"))],
    );
    let mut oldest = String::new();
    for n in 0..12 {
        ok(
            &home,
            "file.write",
            &[
                p(),
                ("branch", t("fix")),
                ("path", t(&format!("/f{n}"))),
                ("content", t("x\n")),
                ("message", t(&format!("write {n}"))),
            ],
        );
        if n == 0 {
            let first = ok(&home, "commit.list", &[p(), ("branch", t("fix"))]);
            oldest = items(&first)[0].get_text("commit").unwrap().to_owned();
        }
    }
    assert_eq!(oldest.len(), 66, "a full id");
    // pages of 5 by the cursor: 5, 5, 2, newest first, the last with no
    // next; writes after the first page do not move what the later ones list
    let (mut pages, mut cursor) = (Vec::<Vec<String>>::new(), None::<String>);
    loop {
        let mut args = vec![p(), ("branch", t("fix")), ("limit", SdkValue::Int(5))];
        if let Some(cursor) = &cursor {
            args.push(("cursor", t(cursor)));
        }
        let page = ok(&home, "commit.list", &args);
        let rows = items(&page);
        pages.push(
            rows.iter()
                .map(|c| c.get_text("commit").unwrap().to_owned())
                .collect(),
        );
        if pages.len() == 1 {
            ok(
                &home,
                "file.write",
                &[
                    p(),
                    ("branch", t("fix")),
                    ("path", t("/late")),
                    ("content", t("y\n")),
                ],
            );
        }
        match page.get_text("next_cursor") {
            Some(next) => cursor = Some(next.to_owned()),
            None => break,
        }
        assert!(pages.len() < 10, "a list that never ends");
    }
    assert_eq!(pages.iter().map(Vec::len).collect::<Vec<_>>(), [5, 5, 2]);
    assert_eq!(pages[2].last(), Some(&oldest));
    // the cursor is this Branch's: another Branch with it is refused, and
    // so is another `--at`
    let cursor = cursor.expect("the second page's cursor");
    for other in [("branch", t("main")), ("at", t(&oldest))] {
        let mut args = vec![p(), ("branch", t("fix")), ("cursor", t(&cursor))];
        args.retain(|(name, _)| *name != other.0);
        args.push(other);
        let refused = call(&home, "commit.list", &args);
        assert_eq!(refused.unwrap_err().0, "InvalidInput");
    }
    check_attempt(&home, &folder, &oldest);
    // by id or a prefix, with no Branch named
    for given in [oldest.as_str(), &oldest[..8], &oldest[..12]] {
        let found = ok(&home, "commit.get", &[p(), ("commit", t(given)), detail()]);
        assert_eq!(found.get_text("commit"), Some(oldest.as_str()), "{given}");
        assert_eq!(found.get_text("branch"), Some("fix"));
        assert_eq!(found.get_text("message"), Some("write 0"));
    }
    let short = ok(&home, "commit.get", &[p(), ("commit", t(&oldest[..8]))]);
    assert_eq!(short.get_text("branch"), Some("fix"), "{short:?}");
    // `--branch` must hold it
    ok(
        &home,
        "commit.get",
        &[p(), ("commit", t(&oldest)), ("branch", t("fix"))],
    );
    let refused = call(
        &home,
        "commit.get",
        &[p(), ("commit", t(&oldest)), ("branch", t("main"))],
    );
    assert_eq!(refused.unwrap_err().0, "NotFound");
    let refused = call(&home, "commit.get", &[p(), ("commit", t(&oldest[..7]))]);
    assert_eq!(refused.unwrap_err().0, "InvalidInput");

    let nosuch = format!("{}{}", &oldest[..2], "f".repeat(64));
    let refused = call(&home, "commit.get", &[p(), ("commit", t(&nosuch))]);
    assert_eq!(refused.unwrap_err().0, "NotFound");
    let refused = call(&home, "branch.get", &[p(), ("branch", t("nosuch"))]);
    assert_eq!(refused.unwrap_err().0, "NotFound");
    std::fs::remove_dir_all(home).unwrap();
    std::fs::remove_dir_all(folder).unwrap();
}

fn check_attempt(home: &Path, folder: &Path, oldest: &str) {
    // Recover the key of the first write in this scratch Store after the head moved.
    let db = rusqlite::Connection::open_with_flags(
        home::paths::store_file(home, "shop"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    let key: String = db
        .query_row(
            r#"SELECT lower(hex(attempt)) FROM "commit" WHERE lower(hex(commit_id)) = ?1"#,
            [oldest],
            |row| row.get(0),
        )
        .unwrap();
    drop(db);
    let p = || ("project", t("shop/api"));
    let attempt = || ("attempt", t(&key));
    let detail = || ("detail", SdkValue::Bool(true));
    let get = |args: &[(&str, SdkValue)]| call(home, "commit.get", args);
    let expected = get(&[p(), ("commit", t(oldest)), detail()]).unwrap();
    assert_eq!(get(&[p(), attempt(), detail()]).unwrap(), expected);
    assert!(get(&[p(), attempt(), ("branch", t("fix"))]).is_ok());
    let wrong = get(&[p(), attempt(), ("branch", t("main"))]).unwrap_err();
    assert_eq!(wrong.0, "NotFound");
    ok(
        home,
        "project.init",
        &[
            ("project", t("shop/other")),
            ("folder", t(&folder.display().to_string())),
        ],
    );
    let other = get(&[("project", t("shop/other")), attempt()]).unwrap_err();
    let missing = get(&[p(), ("attempt", t(&"0".repeat(32)))]).unwrap_err();
    assert_eq!(missing.0, "NotFound");
    assert_eq!(other, missing);
    for args in [
        vec![p()],
        vec![p(), attempt(), ("commit", t(oldest))],
        // Malformed keys are rejected before choosing a route to a Store.
        vec![("project", t("missing/api")), ("attempt", t(""))],
        vec![p(), ("attempt", t(&key[..31]))],
        vec![p(), ("attempt", t(&"z".repeat(32)))],
        vec![p(), ("attempt", t(&"a".repeat(33)))],
    ] {
        assert_eq!(get(&args).unwrap_err().0, "InvalidInput");
    }
}

#[test]
fn commit_pages_stop_at_inherited_history_even_on_a_merged_side() {
    let (home, folder) = project();
    let p = || ("project", t("shop/api"));
    let fork = |name: &str, from: &str| {
        ok(
            &home,
            "branch.fork",
            &[p(), ("name", t(name)), ("from", t(from))],
        )
    };
    let write = |branch: &str, path: &str| {
        ok(
            &home,
            "file.write",
            &[
                p(),
                ("branch", t(branch)),
                ("path", t(path)),
                ("content", t("x")),
            ],
        )
        .get_text("commit")
        .unwrap()
        .to_owned()
    };
    // side left base before tip did. Walking from side never visits tip's fork.
    let init = fork("base", "main");
    write("base", "/old");
    fork("side", "base");
    let boundary = write("base", "/boundary");
    fork("tip", "base");
    write("tip", "/tip");
    let first = write("side", "/first");
    let last = write("side", "/last");
    ok(
        &home,
        "branch.merge",
        &[p(), ("branch", t("tip")), ("from", t("side"))],
    );
    let pages = |branch: &str, start: Option<&str>, newest: &str, oldest: &str| {
        let mut args = vec![p(), ("branch", t(branch)), ("limit", SdkValue::Int(1))];
        if let Some(id) = start {
            args.push(("at", t(id)));
        }
        let page = ok(&home, "commit.list", &args);
        assert_eq!(items(&page).len(), 1, "{page:?}");
        assert_eq!(items(&page)[0].get_text("commit"), Some(newest));
        let cursor = page.get_text("next_cursor").unwrap();
        let end = ok(
            &home,
            "commit.list",
            &[
                p(),
                ("branch", t(branch)),
                ("cursor", t(cursor)),
                ("limit", SdkValue::Int(1)),
            ],
        );
        assert_eq!(items(&end).len(), 1, "{end:?}");
        assert_eq!(items(&end)[0].get_text("commit"), Some(oldest));
        assert_eq!(end.get_text("next_cursor"), None, "{end:?}");
        end
    };
    let end = pages("tip", Some(&last), &last, &first);
    assert_eq!(end.get_text("forked_from"), Some(boundary.as_str()));

    let published = ok(&home, "branch.publish", &[p(), ("branch", t("tip"))]);
    let end = pages(
        "main",
        None,
        published.get_text("commit").unwrap(),
        init.get_text("commit").unwrap(),
    );
    assert_eq!(end.get("forked_from"), None);
    std::fs::remove_dir_all(folder).unwrap();
    std::fs::remove_dir_all(home).unwrap();
}

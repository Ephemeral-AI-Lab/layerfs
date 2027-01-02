//! The `file` family on the call surface 2.0 (package F-file): reads at a
//! Branch's head or at `--at` (an id or a prefix), a file that is not text
//! answered as `binary` and its `size`, octal modes, the head guard
//! `--expected`, the path guards `--create` and `--unchanged-since`,
//! `edit --replace-all`, `rm --recursive`, `apply` with the
//! single calls' field names, and cursor pages that carry their filters
//! and the Commit their first page read. Store calls: Linux only.
use layerfs_api::home;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn tempdir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "layerfs-file-family-{tag}-{}-{}",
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

fn call(home: &Path, name: &str, args: &[(&str, SdkValue)]) -> Result<SdkValue, SdkRefusal> {
    layerfs_api::call(
        Some(crate::root::root_of(home)),
        name,
        map(args),
        &mut |_| {},
    )
}

fn ok(home: &Path, name: &str, args: &[(&str, SdkValue)]) -> SdkValue {
    call(home, name, args).unwrap_or_else(|e| panic!("{name}: {e:?}"))
}

fn refused(home: &Path, name: &str, args: &[(&str, SdkValue)]) -> SdkRefusal {
    match call(home, name, args) {
        Ok(value) => panic!("{name} answered {value:?}"),
        Err(refusal) => refusal,
    }
}

fn items(value: &SdkValue) -> Vec<SdkValue> {
    match value.get("items") {
        Some(SdkValue::List(items)) => items.clone(),
        other => panic!("no items: {other:?}"),
    }
}

/// A field the refusal answers flat for the caller's next call.
fn next(refusal: &SdkRefusal, name: &str) -> SdkValue {
    (refusal.detail.get("next"))
        .and_then(|next| next.get(name).cloned())
        .unwrap_or_default()
}

fn fix(refusal: &SdkRefusal) -> String {
    refusal
        .detail
        .get_text("fix")
        .unwrap_or_else(|| panic!("no fix: {refusal:?}"))
        .to_owned()
}

fn p() -> (&'static str, SdkValue) {
    ("project", t("shop/api"))
}

fn dev() -> (&'static str, SdkValue) {
    ("branch", t("dev"))
}

fn detail() -> (&'static str, SdkValue) {
    ("detail", SdkValue::Bool(true))
}

/// A home with project `shop/api` Inited from a folder, and Branch `dev`.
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
    ok(
        &home,
        "branch.fork",
        &[p(), ("name", t("dev")), ("from", t("main"))],
    );
    (home, folder)
}

fn write(home: &Path, path: &str, content: SdkValue) -> SdkValue {
    ok(
        home,
        "file.write",
        &[p(), dev(), ("path", t(path)), ("content", content)],
    )
}

fn head(answer: &SdkValue) -> String {
    let commit = answer
        .get_text("commit")
        .unwrap_or_else(|| panic!("{answer:?}"));
    assert_eq!(commit.len(), 66, "a full id: {commit}");
    commit.to_owned()
}

#[test]
fn reads_answer_text_binary_windows_and_octal_modes_at_a_head_or_a_prefix() {
    let (home, folder) = project();
    let first = write(&home, "/a.txt", t("one\ntwo\nthree\n"));
    let first = head(&first);
    write(&home, "/a.txt", t("ONE\ntwo\nthree\n"));
    // a window: the second line, then the next one to read
    let window = ok(
        &home,
        "file.read",
        &[
            p(),
            dev(),
            ("path", t("/a.txt")),
            ("line", SdkValue::Int(2)),
            ("limit", SdkValue::Int(1)),
        ],
    );
    assert_eq!(window.get_text("text"), Some("two\n"), "{window:?}");
    assert_eq!(window.get_int("next_line"), Some(3));
    // `--at` by a prefix reads the first write
    let old = ok(
        &home,
        "file.read",
        &[
            p(),
            dev(),
            ("path", t("/a.txt")),
            ("at", t(&first[..10])),
            detail(),
        ],
    );
    assert_eq!(old.get_text("text"), Some("one\ntwo\nthree\n"));
    assert_eq!(old.get_text("commit"), Some(first.as_str()));
    assert_eq!(old.get("next_line"), Some(&SdkValue::Null));
    // a file that is not text: `binary` and `size`, no `text`
    write(&home, "/b.bin", SdkValue::Bytes(vec![0, 159, 146, 150]));
    let binary = ok(&home, "file.read", &[p(), dev(), ("path", t("/b.bin"))]);
    assert_eq!(binary.get("binary"), Some(&SdkValue::Bool(true)));
    assert_eq!(binary.get_int("size"), Some(4));
    assert!(binary.get("text").is_none(), "{binary:?}");
    // stat: octal mode text and a modification time
    let stat = ok(
        &home,
        "file.stat",
        &[p(), dev(), ("path", t("/a.txt")), detail()],
    );
    assert_eq!(stat.get_text("type"), Some("file"));
    assert_eq!(stat.get_text("mode"), Some("0644"));
    // to the nanosecond, as saved (layerfs-project#280): `…:SS.nnnnnnnnnZ`
    assert!(
        stat.get_text("modified_at").is_some_and(|at| at
            .strip_suffix('Z')
            .and_then(|at| at.rsplit_once('.'))
            .is_some_and(
                |(_, fraction)| fraction.len() == 9 && fraction.bytes().all(|b| b.is_ascii_digit())
            )),
        "{stat:?}"
    );
    // a window of more than 2000 lines is taken: the reply budget bounds
    // the answer, not a line count; a window of none is refused
    let wide = ok(
        &home,
        "file.read",
        &[
            p(),
            dev(),
            ("path", t("/a.txt")),
            ("limit", SdkValue::Int(50_000)),
        ],
    );
    assert_eq!(wide.get_text("text"), Some("ONE\ntwo\nthree\n"), "{wide:?}");
    let none = refused(
        &home,
        "file.read",
        &[
            p(),
            dev(),
            ("path", t("/a.txt")),
            ("limit", SdkValue::Int(0)),
        ],
    );
    assert_eq!(none.code, "InvalidInput");
    assert!(none.message.contains("`limit` is 1 or more"), "{none:?}");
    std::fs::remove_dir_all(home).unwrap();
    std::fs::remove_dir_all(folder).unwrap();
}

#[test]
fn writes_guard_the_head_and_edit_rm_mkdir_and_apply_take_their_new_options() {
    let (home, folder) = project();
    let made = write(&home, "/a.txt", t("x x x\n"));
    let at = head(&made);
    // nothing was overwritten: the short form is the Commit alone, and the
    // long form's count is null, set only beside a cut list (R2 F1)
    assert_eq!(made, SdkValue::map([("commit", t(&at))]), "{made:?}");
    let long = ok(
        &home,
        "file.write",
        &[
            p(),
            dev(),
            ("path", t("/d.txt")),
            ("content", t("d")),
            detail(),
        ],
    );
    assert_eq!(long.get("overwritten"), Some(&SdkValue::List(Vec::new())));
    assert_eq!(long.get("overwritten_count"), Some(&SdkValue::Null));
    // a stale `--expected` is refused `Conflict` naming the head
    write(&home, "/b.txt", t("b\n"));
    let stale = refused(
        &home,
        "file.write",
        &[
            p(),
            dev(),
            ("path", t("/c")),
            ("content", t("c")),
            ("expected", t(&at)),
        ],
    );
    assert_eq!(
        layerfs_home::reply::outcome::public_code(&stale.code),
        "Conflict"
    );
    let SdkValue::Text(current) = next(&stale, "commit") else {
        panic!("{stale:?}")
    };
    assert_eq!(current.len(), 66, "{stale:?}");
    assert_ne!(current, at);
    // the head it names, by a prefix, lets the write through
    ok(
        &home,
        "file.write",
        &[
            p(),
            dev(),
            ("path", t("/c")),
            ("content", t("c")),
            ("expected", t(&current[..12])),
        ],
    );
    // edit: more than one occurrence needs --replace-all, with a fix
    let edit = |extra: &[(&str, SdkValue)]| {
        let mut args = vec![
            p(),
            dev(),
            ("path", t("/a.txt")),
            ("old_string", t("x")),
            ("new_string", t("yy")),
        ];
        args.extend(extra.iter().cloned());
        call(&home, "file.edit", &args)
    };
    let ambiguous = edit(&[]).unwrap_err();
    assert_eq!(
        layerfs_home::reply::outcome::public_code(&ambiguous.code),
        "InvalidInput"
    );
    assert_eq!(next(&ambiguous, "matches"), SdkValue::Int(3));
    assert!(fix(&ambiguous).ends_with("--replace-all"), "{ambiguous:?}");
    let all = edit(&[("replace_all", SdkValue::Bool(true))]).unwrap();
    assert_eq!(all.get_int("replaced"), Some(3), "{all:?}");
    let read = ok(&home, "file.read", &[p(), dev(), ("path", t("/a.txt"))]);
    assert_eq!(read.get_text("text"), Some("yy yy yy\n"));
    let none = edit(&[]).unwrap_err();
    assert_eq!(
        layerfs_home::reply::outcome::public_code(&none.code),
        "NotFound"
    );
    // mkdir with an octal mode; rm of a folder that is not empty
    ok(
        &home,
        "file.mkdir",
        &[p(), dev(), ("path", t("/d/e")), ("mode", t("0750"))],
    );
    let stat = ok(&home, "file.stat", &[p(), dev(), ("path", t("/d/e"))]);
    assert_eq!(stat.get_text("mode"), Some("0750"));
    let full = refused(&home, "file.rm", &[p(), dev(), ("path", t("/d"))]);
    assert_eq!(
        layerfs_home::reply::outcome::public_code(&full.code),
        "InvalidInput"
    );
    assert!(fix(&full).ends_with("--recursive"), "{full:?}");
    // A removal still defaults to nonrecursive when op follows the path.
    let changes = SdkValue::List(vec![map(&[("path", t("/d")), ("op", t("rm"))])]);
    let denied = refused(&home, "file.apply", &[p(), dev(), ("changes", changes)]);
    assert!(
        denied.message.starts_with("changes[0] (rm /d):"),
        "{denied:?}"
    );
    ok(
        &home,
        "file.rm",
        &[
            p(),
            dev(),
            ("path", t("/d")),
            ("recursive", SdkValue::Bool(true)),
        ],
    );
    // apply: the single calls' field names, a mode in octal text
    let changes = SdkValue::List(vec![
        map(&[("op", t("mv")), ("from", t("/b.txt")), ("to", t("/m.txt"))]),
        map(&[
            ("op", t("edit")),
            ("path", t("/m.txt")),
            ("old_string", t("b")),
            ("new_string", t("B")),
        ]),
        map(&[
            ("op", t("chmod")),
            ("path", t("/m.txt")),
            ("mode", t("0600")),
        ]),
    ]);
    let applied = ok(&home, "file.apply", &[p(), dev(), ("changes", changes)]);
    head(&applied);
    let stat = ok(&home, "file.stat", &[p(), dev(), ("path", t("/m.txt"))]);
    assert_eq!(stat.get_text("mode"), Some("0600"));
    // nothing to change: unchanged, the head as `commit`
    let same = write(&home, "/c", t("c"));
    assert_eq!(
        same.get("unchanged"),
        Some(&SdkValue::Bool(true)),
        "{same:?}"
    );
    // main is written only through publish: a fix names a fork
    let main = refused(
        &home,
        "file.write",
        &[
            p(),
            ("branch", t("main")),
            ("path", t("/z")),
            ("content", t("z")),
        ],
    );
    assert!(
        fix(&main).starts_with("layerfs branch fork shop/api"),
        "{main:?}"
    );
    std::fs::remove_dir_all(home).unwrap();
    std::fs::remove_dir_all(folder).unwrap();
}

/// `create` and `unchanged_since` guard single paths: `Conflict` with the
/// head as `commit` and the paths as `conflicts`, flat for the next call,
/// and `reason` in the detail; a Commit of another path refuses neither.
/// A refused change of `apply` is named in its message by its index.
#[test]
fn path_guards_refuse_only_the_paths_a_write_changes() {
    let (home, folder) = project();
    let code = |refusal: &SdkRefusal| layerfs_home::reply::outcome::public_code(&refusal.code);
    let made = write(&home, "/a.txt", t("a\n"));
    let read = head(&made);
    let create = ("create", SdkValue::Bool(true));
    let taken = refused(
        &home,
        "file.write",
        &[
            p(),
            dev(),
            ("path", t("/a.txt")),
            ("content", t("b")),
            create.clone(),
        ],
    );
    assert_eq!(code(&taken), "Conflict");
    assert_eq!(taken.detail.get_text("reason"), Some("exists"));
    assert_eq!(next(&taken, "commit"), t(&read));
    assert_eq!(next(&taken, "conflicts"), SdkValue::List(vec![t("/a.txt")]));
    ok(
        &home,
        "file.write",
        &[
            p(),
            dev(),
            ("path", t("/n.txt")),
            ("content", t("n")),
            create,
        ],
    );
    // another path changed since `read`: a write of /a.txt still lands
    let since = ("unchanged_since", t(&read[..10]));
    ok(
        &home,
        "file.write",
        &[
            p(),
            dev(),
            ("path", t("/a.txt")),
            ("content", t("mine\n")),
            since.clone(),
        ],
    );
    // /a.txt changed since `read` (the write above): an edit is refused
    let changed = refused(
        &home,
        "file.edit",
        &[
            p(),
            dev(),
            ("path", t("/a.txt")),
            ("old_string", t("mine")),
            ("new_string", t("x")),
            since.clone(),
        ],
    );
    assert_eq!(code(&changed), "Conflict");
    assert_eq!(changed.detail.get_text("reason"), Some("changed"));
    assert_eq!(
        next(&changed, "conflicts"),
        SdkValue::List(vec![t("/a.txt")])
    );
    assert!(changed.message.contains("since"), "{changed:?}");
    // apply names the change it stopped at
    let changes = SdkValue::List(vec![
        map(&[("op", t("write")), ("path", t("/w")), ("content", t("w"))]),
        map(&[
            ("op", t("edit")),
            ("path", t("/n.txt")),
            ("old_string", t("missing")),
            ("new_string", t("x")),
        ]),
    ]);
    let stopped = refused(&home, "file.apply", &[p(), dev(), ("changes", changes)]);
    assert_eq!(
        stopped.message,
        "changes[1] (edit /n.txt): the old text is not in /n.txt"
    );
    assert_eq!(stopped.detail.get_int("index"), Some(1));
    std::fs::remove_dir_all(home).unwrap();
    std::fs::remove_dir_all(folder).unwrap();
}

#[test]
fn cursors_carry_their_filters_and_the_commit_their_first_page_read() {
    let (home, folder) = project();
    // a write makes no missing parent folders: `file.mkdir` does
    ok(&home, "file.mkdir", &[p(), dev(), ("path", t("/src"))]);
    ok(
        &home,
        "file.mkdir",
        &[p(), dev(), ("path", t("/node_modules/x"))],
    );
    for (path, body) in [
        ("/src/a.ts", "Login here\n"),
        ("/src/b.js", "login there\n"),
        ("/node_modules/x/c.ts", "login\n"),
    ] {
        write(&home, path, t(body));
    }
    let list = |extra: &[(&str, SdkValue)]| {
        let mut args = vec![p(), dev(), ("path", t("/src")), ("limit", SdkValue::Int(1))];
        args.extend(extra.iter().cloned());
        call(&home, "file.list", &args)
    };
    let first = list(&[]).unwrap();
    let cursor = first.get_text("next_cursor").unwrap().to_owned();
    // a write after the first page: the next page still reads its Commit
    write(&home, "/src/0.ts", t("new\n"));
    let second = list(&[("cursor", t(&cursor))]).unwrap();
    let names: Vec<_> = (items(&first).into_iter().chain(items(&second)))
        .map(|row| row.get_text("path").unwrap().to_owned())
        .collect();
    assert_eq!(names, ["/src/a.ts", "/src/b.js"]);
    // The worker's wire position changes, and already-issued numeric SDK cursors
    // still page the original pinned Commit after the Branch has moved.
    use layerfs_home::reply::cursor;
    let carried = cursor::resume("file.list", &cursor, &[]).unwrap();
    assert_eq!(carried.place(), &t("a.ts"));
    let legacy = cursor::make(
        "file.list",
        SdkValue::Int(1),
        &[
            ("branch", t("dev")),
            ("path", t("/src")),
            ("pin", carried.get("pin")),
        ],
    );
    assert_eq!(list(&[("cursor", t(&legacy))]).unwrap(), second);
    assert!(second.get("next_cursor").is_none(), "{second:?}");
    // another path, or another call's cursor, is refused
    let other = refused(
        &home,
        "file.list",
        &[p(), dev(), ("path", t("/")), ("cursor", t(&cursor))],
    );
    assert_eq!(other.code, "InvalidInput");
    let glob = refused(
        &home,
        "file.glob",
        &[p(), dev(), ("pattern", t("*.ts")), ("cursor", t(&cursor))],
    );
    assert_eq!(glob.code, "InvalidInput");
    // glob --exclude leaves a folder out
    let ts = ok(
        &home,
        "file.glob",
        &[
            p(),
            dev(),
            ("pattern", t("*.ts")),
            ("exclude", t("node_modules")),
        ],
    );
    let entry = |path: &str| SdkValue::map([("path", t(path)), ("type", t("file"))]);
    assert_eq!(items(&ts), vec![entry("/src/0.ts"), entry("/src/a.ts")]);
    // several globs: a path matches when any does; the long row adds inode
    let globs = ok(
        &home,
        "file.glob",
        &[
            p(),
            dev(),
            ("pattern", t("/src/a.ts")),
            (
                "patterns",
                SdkValue::List(vec![t("README.md"), t("src/0.*")]),
            ),
            detail(),
        ],
    );
    let found: Vec<_> = (items(&globs).iter())
        .map(|row| {
            (
                row.get_text("path").unwrap().to_owned(),
                row.get_int("inode").is_some(),
            )
        })
        .collect();
    assert_eq!(
        found,
        [
            ("/README.md".to_owned(), true),
            ("/src/0.ts".to_owned(), true),
            ("/src/a.ts".to_owned(), true)
        ]
    );
    // a page's cursor carries the extra globs
    let globbed = |extra: &[(&str, SdkValue)]| {
        let mut args = vec![
            p(),
            dev(),
            ("pattern", t("/src/a.ts")),
            ("limit", SdkValue::Int(1)),
        ];
        args.extend(extra.iter().cloned());
        ok(&home, "file.glob", &args)
    };
    let patterns = ("patterns", SdkValue::List(vec![t("README.md")]));
    let first = globbed(std::slice::from_ref(&patterns));
    assert_eq!(items(&first), vec![entry("/README.md")]);
    let cursor = first.get_text("next_cursor").unwrap().to_owned();
    let rest = globbed(&[("cursor", t(&cursor))]);
    assert_eq!(items(&rest), vec![entry("/src/a.ts")]);
    let other = refused(
        &home,
        "file.glob",
        &[
            p(),
            dev(),
            ("pattern", t("/src/a.ts")),
            ("patterns", SdkValue::List(vec![t("*.md")])),
            ("cursor", t(&cursor)),
        ],
    );
    assert_eq!(other.code, "InvalidInput", "{other:?}");
    let bad = refused(
        &home,
        "file.glob",
        &[p(), dev(), ("pattern", t("*")), ("patterns", t("*.md"))],
    );
    assert_eq!(bad.code, "InvalidInput", "{bad:?}");
    // grep: literal, --ignore-case, --include, --exclude
    let grep = |extra: &[(&str, SdkValue)]| {
        let mut args = vec![p(), dev(), ("pattern", t("login"))];
        args.extend(extra.iter().cloned());
        let found = ok(&home, "file.grep", &args);
        let mut paths: Vec<_> = (items(&found).iter())
            .map(|row| row.get_text("path").unwrap().to_owned())
            .collect();
        paths.sort();
        paths
    };
    assert_eq!(grep(&[]), ["/node_modules/x/c.ts", "/src/b.js"]);
    // a hit's text is its line without the line end (R2 N3)
    let found = ok(&home, "file.grep", &[p(), dev(), ("pattern", t("login"))]);
    for row in items(&found) {
        let text = row.get_text("text").unwrap_or_default();
        assert!(text.contains("login") && !text.ends_with('\n'), "{row:?}");
    }
    let folded = grep(&[
        ("ignore_case", SdkValue::Bool(true)),
        ("exclude", t("node_modules")),
    ]);
    assert_eq!(folded, ["/src/a.ts", "/src/b.js"]);
    assert_eq!(
        grep(&[
            ("ignore_case", SdkValue::Bool(true)),
            ("include", t("*.ts"))
        ]),
        ["/node_modules/x/c.ts", "/src/a.ts"]
    );
    // blame: runs of lines, each Commit once
    write(&home, "/l.txt", t("1\n2\n3\n"));
    let edited = ok(
        &home,
        "file.edit",
        &[
            p(),
            dev(),
            ("path", t("/l.txt")),
            ("old_string", t("3")),
            ("new_string", t("three")),
        ],
    );
    let blame = ok(&home, "file.blame", &[p(), dev(), ("path", t("/l.txt"))]);
    let ranges = match blame.get("ranges") {
        Some(SdkValue::List(ranges)) => ranges.clone(),
        other => panic!("{other:?}"),
    };
    assert_eq!(ranges.len(), 2, "{blame:?}");
    assert_eq!(ranges[1].get_int("start"), Some(3));
    assert_eq!(ranges[1].get_text("commit"), edited.get_text("commit"));
    assert!(matches!(blame.get("commits"), Some(SdkValue::List(c)) if c.len() == 2));
    // history: the Commits that changed a path, newest first, by cursor
    let history = ok(
        &home,
        "file.history",
        &[
            p(),
            dev(),
            ("path", t("/l.txt")),
            ("limit", SdkValue::Int(1)),
        ],
    );
    let rows = items(&history);
    assert_eq!(rows[0].get_text("change"), Some("modified"));
    assert_eq!(rows[0].get_text("commit"), edited.get_text("commit"));
    let rest = ok(
        &home,
        "file.history",
        &[
            p(),
            dev(),
            ("path", t("/l.txt")),
            ("cursor", t(history.get_text("next_cursor").unwrap())),
        ],
    );
    assert_eq!(items(&rest)[0].get_text("change"), Some("added"));
    std::fs::remove_dir_all(home).unwrap();
    std::fs::remove_dir_all(folder).unwrap();
}

/// A later `file.history` page takes the `--limit` this call gives, as a
/// `file.list` cursor page does: the cursor carries the position, and the
/// page size is the one the page is asked for.
#[test]
fn a_history_cursor_page_takes_the_limit_this_call_gives() {
    let (home, folder) = project();
    for text in ["1\n", "2\n", "3\n", "4\n"] {
        write(&home, "/l.txt", t(text));
    }
    let first = ok(
        &home,
        "file.history",
        &[
            p(),
            dev(),
            ("path", t("/l.txt")),
            ("limit", SdkValue::Int(2)),
        ],
    );
    assert_eq!(items(&first).len(), 2, "{first:?}");
    let cursor = ("cursor", t(first.get_text("next_cursor").unwrap()));
    let smaller = ok(
        &home,
        "file.history",
        &[
            p(),
            dev(),
            ("path", t("/l.txt")),
            ("limit", SdkValue::Int(1)),
            cursor.clone(),
        ],
    );
    assert_eq!(items(&smaller).len(), 1, "{smaller:?}");
    let same = ok(
        &home,
        "file.history",
        &[
            p(),
            dev(),
            ("path", t("/l.txt")),
            ("limit", SdkValue::Int(2)),
            cursor,
        ],
    );
    assert_eq!(items(&same).len(), 2, "{same:?}");
    std::fs::remove_dir_all(home).unwrap();
    std::fs::remove_dir_all(folder).unwrap();
}

/// A list's `_count` companion is set only when the list was cut at 20
/// (conformance R1 F2): a merge that overwrote nothing answers its Commit
/// alone, and its long form and `commit.get`'s carry null counts.
#[test]
fn a_merge_answers_counts_only_beside_cut_lists() {
    let (home, folder) = project();
    ok(
        &home,
        "branch.fork",
        &[p(), ("name", t("agent")), ("from", t("dev"))],
    );
    write(&home, "/x.txt", t("x\n"));
    ok(
        &home,
        "file.write",
        &[
            p(),
            ("branch", t("agent")),
            ("path", t("/y.txt")),
            ("content", t("y\n")),
        ],
    );
    let merged = ok(&home, "branch.merge", &[p(), dev(), ("from", t("agent"))]);
    let commit = head(&merged);
    assert_eq!(
        merged,
        SdkValue::map([("commit", t(&commit))]),
        "{merged:?}"
    );
    let again = ok(
        &home,
        "branch.merge",
        &[p(), dev(), ("from", t("agent")), detail()],
    );
    assert_eq!(again.get_text("outcome"), Some("unchanged"), "{again:?}");
    for key in ["overwritten_count", "units_count"] {
        assert_eq!(again.get(key), Some(&SdkValue::Null), "{key}: {again:?}");
    }
    let got = ok(
        &home,
        "commit.get",
        &[p(), ("commit", t(&commit)), detail()],
    );
    assert_eq!(
        got.get("overwritten_count"),
        Some(&SdkValue::Null),
        "{got:?}"
    );
    std::fs::remove_dir_all(home).unwrap();
    std::fs::remove_dir_all(folder).unwrap();
}

/// Writes `count` files `/c<i>.txt` holding `text` to Branch `branch` in
/// one Commit.
fn write_many(home: &Path, branch: &str, count: usize, text: &str) {
    let changes = (0..count)
        .map(|i| {
            map(&[
                ("op", t("write")),
                ("path", t(&format!("/c{i:02}.txt"))),
                ("content", t(text)),
            ])
        })
        .collect();
    ok(
        home,
        "file.apply",
        &[
            p(),
            ("branch", t(branch)),
            ("changes", SdkValue::List(changes)),
        ],
    );
}

/// A merge counts both sets of decisions before the Store bounds either
/// list by bytes. Only the remaining paths are resolved by `.lww`.
#[test]
fn merge_totals_survive_both_reply_windows() {
    for (paths, units) in [(20, 20), (21, 21), (170, 100)] {
        let (home, folder) = project();
        write(&home, "/.lww", t("*.txt\n"));
        write_many(&home, "dev", paths + units, "base\n");
        ok(
            &home,
            "branch.fork",
            &[p(), ("name", t("other")), ("from", t("dev"))],
        );
        write_many(&home, "dev", paths + units, "ours\n");
        write_many(&home, "other", paths + units, "theirs\n");
        // A configured unit with no changes has no decision to count.
        let patterns = (0..units)
            .map(|i| t(&format!("/c{i:02}.txt")))
            .chain([t("/untouched.txt")])
            .collect();
        let merged = ok(
            &home,
            "branch.merge",
            &[
                p(),
                dev(),
                ("from", t("other")),
                ("units", SdkValue::List(patterns)),
                detail(),
            ],
        );
        let got = ok(
            &home,
            "commit.get",
            &[p(), ("commit", t(&head(&merged))), detail()],
        );
        for (key, total) in [("overwritten", paths), ("units", units)] {
            let Some(SdkValue::List(rows)) = merged.get(key) else {
                panic!("missing {key}");
            };
            assert_eq!(rows.len(), 20);
            let count = if total > 20 {
                SdkValue::Int(total as i64)
            } else {
                SdkValue::Null
            };
            assert_eq!(merged.get(&format!("{key}_count")), Some(&count), "{key}");
        }
        for key in ["overwritten", "overwritten_count"] {
            assert_eq!(merged.get(key), got.get(key), "{key}");
        }
        std::fs::remove_dir_all(home).unwrap();
        std::fs::remove_dir_all(folder).unwrap();
    }
}

/// A merge's path `Conflict` (RC-A F1) answers as a Workspace Commit's
/// does: the head of the Branch merged into as `commit`, the first 20
/// conflicting paths as `conflicts` (text, no engine objects), and
/// `conflicts_count` only when that list was cut.
#[test]
fn a_merge_conflict_names_the_head_and_cuts_its_paths_at_20() {
    let (home, folder) = project();
    for (count, from) in [(25, "wide"), (3, "narrow")] {
        ok(
            &home,
            "branch.fork",
            &[p(), ("name", t(from)), ("from", t("dev"))],
        );
        write_many(&home, from, count, "theirs\n");
    }
    write_many(&home, "dev", 25, "ours\n");
    let dev_head = ok(&home, "branch.get", &[p(), dev()]);
    let dev_head = head(&dev_head);
    let wide = refused(&home, "branch.merge", &[p(), dev(), ("from", t("wide"))]);
    assert_eq!(wide.code, "Conflict", "{wide:?}");
    assert_eq!(next(&wide, "commit"), t(&dev_head), "{wide:?}");
    let SdkValue::List(paths) = next(&wide, "conflicts") else {
        panic!("{wide:?}")
    };
    assert_eq!(paths.len(), 20, "{wide:?}");
    assert_eq!(paths[0], t("/c00.txt"));
    assert_eq!(next(&wide, "conflicts_count"), SdkValue::Int(25));
    let narrow = refused(&home, "branch.merge", &[p(), dev(), ("from", t("narrow"))]);
    assert_eq!(
        next(&narrow, "conflicts"),
        SdkValue::List(vec![t("/c00.txt"), t("/c01.txt"), t("/c02.txt")]),
        "{narrow:?}"
    );
    assert_eq!(next(&narrow, "conflicts_count"), SdkValue::Null);
    assert_eq!(next(&narrow, "commit"), t(&dev_head));
    // `--at` with one of main's publications says what `--at` takes (RC-A N8)
    let main = ok(&home, "branch.get", &[p(), ("branch", t("main"))]);
    let at = [p(), dev(), ("at", t(&head(&main)))];
    let publication = refused(&home, "branch.publish", &at);
    assert_eq!(publication.code, "InvalidInput", "{publication:?}");
    assert!(
        publication.message.contains("--at takes a Commit of dev"),
        "{publication:?}"
    );
    std::fs::remove_dir_all(home).unwrap();
    std::fs::remove_dir_all(folder).unwrap();
}

/// A taken Branch name (conformance R1 N5) is refused `Exists` in a plain
/// sentence, with the call again under another name as its `fix`.
#[test]
fn a_taken_branch_name_says_so_and_offers_another() {
    let (home, folder) = project();
    let taken = refused(&home, "branch.fork", &[p(), ("name", t("dev"))]);
    assert_eq!(taken.code, "Exists", "{taken:?}");
    assert_eq!(
        taken.message, "the name dev is taken by a Branch; choose another name",
        "{taken:?}"
    );
    assert_eq!(fix(&taken), "layerfs branch fork shop/api dev-2");
    let into = [p(), dev(), ("from", t("main")), ("into", t("dev"))];
    let taken = refused(&home, "branch.merge", &into);
    assert_eq!(taken.code, "Exists", "{taken:?}");
    assert_eq!(
        fix(&taken),
        "layerfs branch merge shop/api dev main --into dev-2"
    );
    // main moves only by publish: a merge into it offers the publish
    let into_main = refused(
        &home,
        "branch.merge",
        &[p(), ("branch", t("main")), ("from", t("dev"))],
    );
    assert_eq!(into_main.code, "InvalidInput", "{into_main:?}");
    assert_eq!(fix(&into_main), "layerfs branch publish shop/api dev");
    std::fs::remove_dir_all(home).unwrap();
    std::fs::remove_dir_all(folder).unwrap();
}

/// `commit.diff --with patch` (conformance R1 F7): every hunk row keeps
/// `op` and `text` in the short form, a blank line's empty `text` too, and
/// an added text file answers its lines as `+` hunks.
#[test]
fn a_patch_keeps_blank_lines_and_covers_added_files() {
    let (home, folder) = project();
    write(&home, "/README.md", t("hello\n\nworld\n"));
    write(&home, "/n.txt", t("x\ny\n"));
    let diff = ok(
        &home,
        "commit.diff",
        &[p(), ("ref", t("dev")), ("with", t("patch"))],
    );
    let rows = items(&diff);
    let hunks = |path: &str| {
        let row = (rows.iter())
            .find(|row| row.get_text("path") == Some(path))
            .unwrap_or_else(|| panic!("{path}: {diff:?}"));
        row.get("hunks").cloned().unwrap_or_default()
    };
    let line = |op: &str, text: &str| SdkValue::map([("op", t(op)), ("text", t(text))]);
    assert_eq!(
        hunks("/README.md"),
        // the Store's lines: every `\n` ends one, the rest is the last
        SdkValue::List(vec![
            line(" ", "hello"),
            line(" ", ""),
            line("+", "world"),
            line("+", ""),
        ]),
        "{diff:?}"
    );
    assert_eq!(
        hunks("/n.txt"),
        SdkValue::List(vec![line("+", "x"), line("+", "y"), line("+", "")]),
        "{diff:?}"
    );
    std::fs::remove_dir_all(home).unwrap();
    std::fs::remove_dir_all(folder).unwrap();
}

fn reject_foreign_fields(invalid: impl Fn(&[&[(&str, SdkValue)]], &str)) {
    let path = ("path", t("/a"));
    let foreign: [(&[(&str, SdkValue)], &str); 7] = [
        (
            &[
                ("op", t("mkdir")),
                ("path", t("/m")),
                ("recursive", SdkValue::Bool(true)),
            ],
            "`recursive` is not a field of op `mkdir`",
        ),
        (
            &[
                ("op", t("chmod")),
                path.clone(),
                ("mode", t("0600")),
                ("content", t("x")),
            ],
            "`content` is not a field of op `chmod`",
        ),
        (
            &[
                ("op", t("edit")),
                path.clone(),
                ("old_string", t("old")),
                ("new_string", t("new")),
                ("mode", t("0600")),
            ],
            "`mode` is not a field of op `edit`",
        ),
        (
            &[
                ("op", t("rm")),
                path.clone(),
                ("overwrite", SdkValue::Bool(true)),
            ],
            "`overwrite` is not a field of op `rm`",
        ),
        (
            &[
                ("op", t("cp")),
                path.clone(),
                ("to", t("/c")),
                ("recursive", SdkValue::Bool(true)),
            ],
            "`recursive` is not a field of op `cp`",
        ),
        (
            &[
                ("op", t("mv")),
                ("from", t("/a")),
                ("to", t("/b")),
                path.clone(),
            ],
            "`path` is not a field of op `mv`",
        ),
        (
            &[
                ("op", t("patch")),
                path.clone(),
                ("action", t("modify")),
                ("patch", t("@@ -1 +1 @@\n-old\n+new\n")),
                ("content", t("x")),
            ],
            "`content` is not a field of op `patch`",
        ),
    ];
    for (change, says) in foreign {
        invalid(
            &[&[("op", t("mkdir")), ("path", t("/first"))], change],
            &format!("changes[1]: {says}"),
        );
    }
}

/// A change of `file.apply` takes its op's fields only, and a null field is
/// one not given (#1631): an `rm` with `recursive: null` is not recursive, a
/// field of another op is refused by name, a field given twice is refused
/// (no JSON reader passes one, a Rust caller can), and a refused list
/// commits nothing.
#[test]
fn an_apply_change_takes_its_ops_fields_and_a_null_one_is_not_given() {
    let (home, folder) = project();
    let null = SdkValue::Null;
    let apply = |changes: &[&[(&str, SdkValue)]]| {
        let changes = changes.iter().map(|change| map(change)).collect();
        let args = [p(), dev(), ("changes", SdkValue::List(changes))];
        call(&home, "file.apply", &args)
    };
    let at = head(
        &apply(&[
            &[
                ("op", t("write")),
                ("path", t("/build/keep.txt")),
                ("content", t("keep\n")),
            ],
            &[
                ("op", t("write")),
                ("path", t("/a")),
                ("content", t("old\n")),
            ],
        ])
        .unwrap(),
    );
    let invalid = |changes: &[&[(&str, SdkValue)]], says: &str| {
        let refusal = apply(changes).expect_err(says);
        let code = layerfs_home::reply::outcome::public_code(&refusal.code);
        assert_eq!(code, "InvalidInput", "{refusal:?}");
        assert!(refusal.message.contains(says), "{says}: {refusal:?}");
    };
    // `recursive: null` is `recursive` not given: a full folder stays
    let rm = |recursive: SdkValue| -> [(&str, SdkValue); 3] {
        [
            ("op", t("rm")),
            ("path", t("/build")),
            ("recursive", recursive),
        ]
    };
    invalid(&[&rm(null.clone())], "changes[0]");
    // a field of another op is refused by name, never ignored
    for overwrite in [SdkValue::Bool(false), t("bogus")] {
        let change = [
            ("op", t("write")),
            ("path", t("/a")),
            ("content", t("new\n")),
            ("overwrite", overwrite),
        ];
        invalid(
            &[&change],
            "changes[0]: `overwrite` is not a field of op `write`, which takes path, content, mode",
        );
    }
    let path = ("path", t("/a"));
    reject_foreign_fields(invalid);
    invalid(
        &[&[("op", t("rm")), path.clone(), ("typo", null.clone())]],
        "typo",
    );
    // a field given twice: an `op: null` first does not hide the op that follows
    let twice = [
        ("op", null.clone()),
        ("op", t("write")),
        ("path", t("/a")),
        ("content", t("new\n")),
        ("overwrite", SdkValue::Bool(false)),
    ];
    invalid(&[&twice], "changes[0]: `op` is given twice in one change");
    let now = ok(&home, "branch.get", &[p(), dev()]);
    assert_eq!(head(&now), at, "a refused list committed");
    let a = ok(&home, "file.read", &[p(), dev(), ("path", t("/a"))]);
    assert_eq!(a.get_text("text"), Some("old\n"));
    let kept = ok(
        &home,
        "file.read",
        &[p(), dev(), ("path", t("/build/keep.txt"))],
    );
    assert_eq!(kept.get_text("text"), Some("keep\n"));
    // each op's own fields pass, a null one (of any op) as not given
    let changes: [&[(&str, SdkValue)]; 8] = [
        &[
            ("op", t("write")),
            ("path", t("/n")),
            ("content", t("n\n")),
            ("mode", null.clone()),
            ("overwrite", null.clone()),
        ],
        &[
            ("op", t("edit")),
            path.clone(),
            ("old_string", t("old")),
            ("new_string", t("new")),
            ("replace_all", null.clone()),
        ],
        &[
            ("op", t("patch")),
            path.clone(),
            ("action", t("modify")),
            ("patch", t("@@ -1 +1 @@\n-new\n+newer\n")),
            ("mode", null.clone()),
        ],
        &[
            ("op", t("mkdir")),
            ("path", t("/m")),
            ("mode", null.clone()),
        ],
        &[("op", t("chmod")), ("path", t("/n")), ("mode", t("0600"))],
        &[
            ("op", t("cp")),
            ("path", t("/n")),
            ("to", t("/c")),
            ("from", null.clone()),
            ("overwrite", null.clone()),
        ],
        &[
            ("op", t("mv")),
            ("from", t("/c")),
            ("to", t("/m/c")),
            ("recursive", null.clone()),
        ],
        &[
            ("op", t("rm")),
            ("path", t("/n")),
            ("recursive", null.clone()),
        ],
    ];
    head(&apply(&changes).unwrap());
    let read = |path: &str| ok(&home, "file.read", &[p(), dev(), ("path", t(path))]);
    assert_eq!(read("/a").get_text("text"), Some("newer\n"));
    assert_eq!(read("/m/c").get_text("text"), Some("n\n"));
    let gone = refused(&home, "file.stat", &[p(), dev(), ("path", t("/n"))]);
    assert_eq!(
        layerfs_home::reply::outcome::public_code(&gone.code),
        "NotFound"
    );
    // `recursive: true` still removes a full folder
    head(&apply(&[&rm(SdkValue::Bool(true))]).unwrap());
    let gone = refused(
        &home,
        "file.stat",
        &[p(), dev(), ("path", t("/build/keep.txt"))],
    );
    assert_eq!(
        layerfs_home::reply::outcome::public_code(&gone.code),
        "NotFound"
    );
    std::fs::remove_dir_all(home).unwrap();
    std::fs::remove_dir_all(folder).unwrap();
}

/// `file.read`'s short form (conformance R2 F4, F6): `size`, the whole
/// file's bytes, always, so a window that is not the whole text shows it
/// (F3 showed it only for a file that is not text); `next_line` only while
/// a line is left, so a cut
/// last line has none; `file.edit`'s `replaced` always in the long form,
/// in the short form only past 1.
#[test]
fn reads_answer_size_and_next_line_only_when_they_are_news() {
    let (home, folder) = project();
    let read = |path: &str, extra: &[(&str, SdkValue)]| {
        let mut args = vec![p(), dev(), ("path", t(path))];
        args.extend(extra.iter().cloned());
        ok(&home, "file.read", &args)
    };
    write(&home, "/a.txt", t("one\ntwo\n"));
    let text = read("/a.txt", &[]);
    assert_eq!(text.get_int("size"), Some(8), "{text:?}");
    assert_eq!(read("/a.txt", &[detail()]).get_int("size"), Some(8));
    write(&home, "/bin", SdkValue::Bytes(vec![0, 255, 1]));
    let binary = read("/bin", &[]);
    assert_eq!(binary.get_int("size"), Some(3), "{binary:?}");
    // one line longer than a reply: cut, and no line after it
    let long = "x".repeat(70_000);
    write(&home, "/long.txt", t(&long));
    let cut = read("/long.txt", &[]);
    assert_eq!(
        cut.get("line_truncated"),
        Some(&SdkValue::Bool(true)),
        "{:?}",
        cut.get("next_line")
    );
    assert_eq!(cut.get("next_line"), None);
    // a cut first line with a second after it: the second is next
    write(&home, "/two.txt", t(&format!("{long}\nsecond\n")));
    let first = read("/two.txt", &[]);
    assert_eq!(
        first.get_int("next_line"),
        Some(2),
        "{:?}",
        first.get("next_line")
    );
    // file.edit: a plain edit replaced one, said only in the long form
    let edit = |path: &str, extra: &[(&str, SdkValue)]| {
        let mut args = vec![
            p(),
            dev(),
            ("path", t(path)),
            ("old_string", t("o")),
            ("new_string", t("0")),
        ];
        args.extend(extra.iter().cloned());
        ok(&home, "file.edit", &args)
    };
    write(&home, "/e.txt", t("one\n"));
    let plain = edit("/e.txt", &[detail()]);
    assert_eq!(plain.get_int("replaced"), Some(1), "{plain:?}");
    write(&home, "/f.txt", t("one\n"));
    let single = edit("/f.txt", &[("replace_all", SdkValue::Bool(true))]);
    assert_eq!(single.get("replaced"), None, "{single:?}");
    write(&home, "/g.txt", t("oo\n"));
    let both = edit("/g.txt", &[("replace_all", SdkValue::Bool(true))]);
    assert_eq!(both.get_int("replaced"), Some(2), "{both:?}");
    std::fs::remove_dir_all(home).unwrap();
    std::fs::remove_dir_all(folder).unwrap();
}

/// A write that changes nothing answers the Branch's head as `commit`, in
/// the short and the long form: on a fresh fork, which has no Commit of its
/// own, the Commit it was forked at, as `branch get` names it (#1628).
#[test]
fn an_unchanged_write_answers_the_head_also_on_a_fresh_fork() {
    let home = tempdir("home");
    home::open(&home).unwrap();
    let folder = tempdir("folder");
    std::fs::create_dir(folder.join("src")).unwrap();
    std::fs::write(folder.join("src/a.txt"), "hello\n").unwrap();
    std::fs::write(folder.join("src/b.txt"), "hello\n").unwrap();
    let source = ("folder", t(&folder.display().to_string()));
    ok(&home, "store.create", &[("name", t("shop"))]);
    ok(&home, "project.init", &[p(), source]);
    let fork = [p(), ("name", t("dev")), ("from", t("main"))];
    ok(&home, "branch.fork", &fork);
    let same = SdkValue::Bool(true);
    let unchanged: [(&str, Vec<(&str, SdkValue)>); 5] = [
        ("file.mkdir", vec![("path", t("/src"))]),
        (
            "file.write",
            vec![("path", t("/src/a.txt")), ("content", t("hello\n"))],
        ),
        (
            "file.edit",
            vec![
                ("path", t("/src/a.txt")),
                ("old_string", t("hello")),
                ("new_string", t("hello")),
            ],
        ),
        (
            "file.cp",
            vec![
                ("path", t("/src/a.txt")),
                ("to", t("/src/b.txt")),
                ("overwrite", same.clone()),
            ],
        ),
        ("file.apply", vec![("changes", SdkValue::List(Vec::new()))]),
    ];
    let answers_head = |at: &str| {
        for (name, extra) in &unchanged {
            for form in [None, Some(detail())] {
                let mut args = vec![p(), dev()];
                args.extend(extra.iter().cloned());
                args.extend(form);
                let answer = ok(&home, name, &args);
                assert_eq!(answer.get("unchanged"), Some(&same), "{name}: {answer:?}");
                assert_eq!(head(&answer), at, "{name}: {answer:?}");
            }
        }
    };
    let forked = ok(&home, "branch.get", &[p(), dev()]);
    answers_head(&head(&forked));
    // after the Branch's first Commit: that Commit
    let own = write(&home, "/src/c.txt", t("c\n"));
    answers_head(&head(&own));
    assert_eq!(head(&ok(&home, "branch.get", &[p(), dev()])), head(&own));
    std::fs::remove_dir_all(home).unwrap();
    std::fs::remove_dir_all(folder).unwrap();
}

/// `file.cp` with `from` copies a path as another Branch or Commit holds
/// it, `overwrite` replacing what the destination holds; a change list's
/// `cp` takes the same fields. An unknown reference or a path it does not
/// hold is `NotFound`.
#[test]
fn cp_from_copies_a_path_as_another_branch_or_commit_holds_it() {
    let (home, folder) = project();
    let code = |refusal: &SdkRefusal| layerfs_home::reply::outcome::public_code(&refusal.code);
    let read = |path: &str| {
        let read = ok(&home, "file.read", &[p(), dev(), ("path", t(path))]);
        read.get_text("text").unwrap_or_default().to_owned()
    };
    let mine = write(&home, "/README.md", t("mine\n"));
    let cp = |extra: &[(&str, SdkValue)]| {
        let mut args = vec![
            p(),
            dev(),
            ("path", t("/README.md")),
            ("to", t("/README.md")),
        ];
        args.extend(extra.iter().cloned());
        call(&home, "file.cp", &args)
    };
    let held = cp(&[("from", t("main"))]).unwrap_err();
    assert_eq!(code(&held), "Exists", "{held:?}");
    let over = ("overwrite", SdkValue::Bool(true));
    let since = ("unchanged_since", t(&head(&mine)));
    let taken = cp(&[("from", t("main")), over.clone(), since]).unwrap();
    assert_ne!(head(&taken), head(&mine));
    assert_eq!(read("/README.md"), "hello\n");
    // a Commit by a prefix: the one written above
    let at = head(&mine);
    cp(&[("from", t(&at[..12])), over.clone()]).unwrap();
    assert_eq!(read("/README.md"), "mine\n");
    let unknown = cp(&[("from", t("nosuch")), over.clone()]).unwrap_err();
    assert_eq!(code(&unknown), "NotFound", "{unknown:?}");
    assert_eq!(unknown.message, "Branch nosuch does not exist");
    // a change list's cp: `path`, `to`, `from`, `overwrite`
    let change = |fields: &[(&str, SdkValue)]| {
        let mut all = vec![("op", t("cp"))];
        all.extend(fields.iter().cloned());
        let changes = SdkValue::List(vec![map(&all)]);
        call(&home, "file.apply", &[p(), dev(), ("changes", changes)])
    };
    let listed = [
        ("path", t("/README.md")),
        ("to", t("/README.md")),
        ("from", t("main")),
        over,
    ];
    change(&listed).unwrap();
    assert_eq!(read("/README.md"), "hello\n");
    let gone = change(&[("path", t("/gone")), ("to", t("/x")), ("from", t("main"))]);
    let gone = gone.unwrap_err();
    assert_eq!(code(&gone), "NotFound", "{gone:?}");
    assert!(
        gone.message
            .starts_with("changes[0] (cp /gone): /gone does not exist at main@"),
        "{gone:?}"
    );
    // the path copied is `path`: `from` alone is no longer it
    let old = change(&[("from", t("/README.md")), ("to", t("/y"))]).unwrap_err();
    assert_eq!(code(&old), "InvalidInput", "{old:?}");
    assert!(
        old.message.contains("names the path copied as `path`"),
        "{old:?}"
    );
    std::fs::remove_dir_all(home).unwrap();
    std::fs::remove_dir_all(folder).unwrap();
}

/// `--at` names a Commit only (conformance R2 F5): a Branch name or a
/// prefix shorter than 8 is refused `InvalidInput`, on every read.
#[test]
fn at_names_a_commit_never_a_branch() {
    let (home, folder) = project();
    let made = write(&home, "/a.txt", t("a\n"));
    let at = head(&made);
    for name in ["file.read", "file.stat", "file.list", "file.blame"] {
        let path = if name == "file.list" { "/" } else { "/a.txt" };
        let args = |value: &str| vec![p(), dev(), ("path", t(path)), ("at", t(value))];
        for bad in ["main", "dev", &at[..7]] {
            let refusal = refused(&home, name, &args(bad));
            assert_eq!(
                layerfs_home::reply::outcome::public_code(&refusal.code),
                "InvalidInput",
                "{name} --at {bad}: {refusal:?}"
            );
        }
        ok(&home, name, &args(&at[..8]));
        ok(&home, name, &args(&at));
    }
    for name in ["file.glob", "file.grep"] {
        let pattern = if name == "file.glob" { "*.txt" } else { "a" };
        let refusal = refused(
            &home,
            name,
            &[p(), dev(), ("pattern", t(pattern)), ("at", t("main"))],
        );
        assert_eq!(
            layerfs_home::reply::outcome::public_code(&refusal.code),
            "InvalidInput",
            "{name}: {refusal:?}"
        );
    }
    std::fs::remove_dir_all(home).unwrap();
    std::fs::remove_dir_all(folder).unwrap();
}

/// Keyset cursor resume for `file.glob` and `file.grep` produces the exact
/// same items and `skipped_binary` count as a single unpaged scan across
/// directory boundaries, mid-file splits, context lines, and binary files.
#[test]
fn glob_and_grep_keyset_pagination_matches_full_scan() {
    let (home, folder) = project();
    write(&home, "/a/1.txt", t("intro\nhit a1\nmid\nhit a2\nhit a3\n"));
    write(&home, "/a/2.txt", t("hit a4\n"));
    write(
        &home,
        "/b/bin.dat",
        SdkValue::Bytes(vec![0, 1, 2, b'h', b'i', b't', 0]),
    );
    write(&home, "/b/3.txt", t("before\nhit b1\nafter\nhit b2\n"));
    write(&home, "/c/4.txt", t("hit c1\n"));

    let collect =
        |method: &str, base: &[(&str, SdkValue)], limit: i64| -> (Vec<SdkValue>, Option<i64>) {
            let mut all = Vec::new();
            let mut cursor: Option<String> = None;
            let mut last_skipped = None;
            for _ in 0..512 {
                let mut args = base.to_vec();
                args.push(("limit", SdkValue::Int(limit)));
                if let Some(c) = &cursor {
                    args.push(("cursor", t(c)));
                }
                let page = ok(&home, method, &args);
                last_skipped = page.get_int("skipped_binary");
                if let Some(SdkValue::List(items)) = page.get("items") {
                    all.extend(items.iter().cloned());
                }
                match page.get_text("next_cursor") {
                    Some(next) => cursor = Some(next.to_owned()),
                    None => break,
                }
            }
            (all, last_skipped)
        };

    // 1. file.glob across directory and file boundaries
    let glob_base = [p(), dev(), ("pattern", t("**/*"))];
    let (glob_full, _) = collect("file.glob", &glob_base, 100);
    assert!(glob_full.len() >= 8, "expected dirs + files: {glob_full:?}");
    for limit in [1, 2, 3] {
        let (paged, _) = collect("file.glob", &glob_base, limit);
        assert_eq!(paged, glob_full, "file.glob limit={limit}");
    }

    // 2. file.grep across mid-file splits, exact boundaries, and binary file
    let grep_base = [p(), dev(), ("pattern", t("hit")), detail()];
    let (grep_full, skipped_full) = collect("file.grep", &grep_base, 100);
    assert_eq!(grep_full.len(), 7, "{grep_full:?}");
    assert_eq!(skipped_full, Some(1));
    for limit in [1, 2, 3] {
        let (paged, skipped) = collect("file.grep", &grep_base, limit);
        assert_eq!(paged, grep_full, "file.grep limit={limit}");
        assert_eq!(
            skipped, skipped_full,
            "file.grep skipped_binary limit={limit}"
        );
    }

    // 3. file.grep with context lines and summary mode
    let ctx_base = [
        p(),
        dev(),
        ("pattern", t("hit")),
        ("before_context", SdkValue::Int(1)),
    ];
    let (ctx_full, _) = collect("file.grep", &ctx_base, 100);
    let (ctx_paged, _) = collect("file.grep", &ctx_base, 2);
    assert_eq!(ctx_paged, ctx_full, "file.grep context limit=2");

    let files_only_base = [
        p(),
        dev(),
        ("pattern", t("hit")),
        ("files_only", SdkValue::Bool(true)),
    ];
    let (fo_full, _) = collect("file.grep", &files_only_base, 100);
    let (fo_paged, _) = collect("file.grep", &files_only_base, 1);
    assert_eq!(fo_paged, fo_full, "file.grep files_only limit=1");

    // 4. E1 in-file offset/line/following resume and afterDone parity across
    // literal, regex, -A/-B/-C, --count, multi-root, and hybrid text+binary files.
    let mut big = String::new();
    for i in 1..=200 {
        if i % 11 == 0 {
            big.push_str(&format!("line {i:04} MATCH_ME payload\n"));
        } else {
            big.push_str(&format!("line {i:04} filler text abcdefghijklmnop\n"));
        }
    }
    write(&home, "/big.txt", t(&big));
    // Hybrid file: matching text in window 0, NUL in window 1 (> 16 KiB)
    let mut hybrid = format!("hit hybrid0\n{}", "a".repeat(17_000));
    hybrid.push('\0');
    write(&home, "/b/hybrid.bin", SdkValue::Bytes(hybrid.into_bytes()));

    for (label, extra) in [
        (
            "fixed",
            vec![
                ("path", t("/big.txt")),
                ("pattern", t("MATCH_ME")),
                ("fixed", SdkValue::Bool(true)),
            ],
        ),
        (
            "regex",
            vec![("path", t("/big.txt")), ("pattern", t("MATCH_[A-Z]+"))],
        ),
        (
            "after_ctx",
            vec![
                ("path", t("/big.txt")),
                ("pattern", t("MATCH_ME")),
                ("after_context", SdkValue::Int(2)),
            ],
        ),
        (
            "before_after_ctx",
            vec![
                ("path", t("/big.txt")),
                ("pattern", t("MATCH_ME")),
                ("before_context", SdkValue::Int(2)),
                ("after_context", SdkValue::Int(2)),
            ],
        ),
        (
            "count_all",
            vec![
                ("pattern", t("hit")),
                ("count", SdkValue::Bool(true)),
                detail(),
            ],
        ),
        (
            "multi_root",
            vec![
                ("path", t("/a")),
                ("paths", SdkValue::List(vec![t("/b"), t("/c")])),
                ("pattern", t("hit")),
                detail(),
            ],
        ),
    ] {
        let mut base = vec![p(), dev()];
        base.extend(extra);
        let (full, full_skip) = collect("file.grep", &base, 500);
        assert!(!full.is_empty(), "{label} expected matches");
        for limit in [1, 2, 3, 5] {
            let (paged, paged_skip) = collect("file.grep", &base, limit);
            assert_eq!(paged, full, "{label} limit={limit}");
            assert_eq!(paged_skip, full_skip, "{label} skipped limit={limit}");
        }
    }

    // 5. E2 file.list keyset pagination (afterName / nextAfterName) parity across limits
    let list_base = [p(), dev(), ("path", t("/")), detail()];
    let (list_full, _) = collect("file.list", &list_base, 100);
    assert!(list_full.len() >= 4, "{list_full:?}");
    for limit in [1, 2, 3] {
        let (paged, _) = collect("file.list", &list_base, limit);
        assert_eq!(paged, list_full, "file.list limit={limit}");
    }

    std::fs::remove_dir_all(home).unwrap();
    std::fs::remove_dir_all(folder).unwrap();
}

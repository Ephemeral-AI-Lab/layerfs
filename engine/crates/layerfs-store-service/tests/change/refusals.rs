//! A file write names what is in its way and what is wrong with its input as
//! the read calls do: a directory is `IsDirectory`, any other non-file
//! `NotFile`, and a name the name grammar refuses is `InvalidInput`, not an
//! engine failure. Nothing is committed.
use crate::support;

use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use std::fs;
use support::Fixture;

fn refused(fixture: &Fixture, method: &str, path: &str) -> SdkRefusal {
    let mut fields = vec![
        ("branch", SdkValue::text("feat")),
        ("path", SdkValue::text(path)),
    ];
    if method == "file.write" {
        fields.push(("content", SdkValue::text("x")));
    }
    fixture
        .try_call(method, fields)
        .expect_err("the call is refused")
}

#[test]
fn a_write_refusal_names_its_cause() {
    let fixture = Fixture::new("write-refusals", |source| {
        fs::create_dir(source.join("dir")).unwrap();
        fs::write(source.join("a.txt"), b"a\n").unwrap();
        std::os::unix::fs::symlink("a.txt", source.join("link")).unwrap();
        3
    });
    fixture.fork("feat");

    // The read calls already tell the two apart.
    assert_eq!(refused(&fixture, "file.read", "/link").code, "NotFile");

    assert_eq!(refused(&fixture, "file.write", "/dir").code, "IsDirectory");
    let link = refused(&fixture, "file.write", "/link");
    assert_eq!(
        (link.code.as_str(), link.message.as_str()),
        ("NotFile", "expected a regular file")
    );

    // A `\` or a name over 255 bytes passes the path check and is refused by
    // the name grammar, on the way to the entry and at the entry itself.
    let long = format!("/{}", "n".repeat(256));
    for (method, path) in [
        ("file.write", "/a\\b"),
        ("file.write", "/dir/a\\b"),
        ("file.write", long.as_str()),
        ("file.mkdir", "/a\\b"),
        ("file.rm", "/a\\b"),
    ] {
        let r = refused(&fixture, method, path);
        assert_eq!(
            (r.code.as_str(), r.message.as_str()),
            ("InvalidInput", format!("`{path}` is not valid").as_str()),
            "{method} {path}"
        );
    }
    // The read route answers the same input the same way.
    assert_eq!(refused(&fixture, "file.stat", "/a\\b").code, "InvalidInput");

    let commits = fixture.call("commit.list", vec![("branch", SdkValue::text("feat"))]);
    assert!(support::items(&commits).is_empty());
    fixture.cleanup();
}

/// A name below a file or a symlink (which is not followed) is refused
/// `NotDirectory` at that entry by every write call, as `file.mkdir` answers.
/// Such a call keeps no Store call Workspace: more of them than the Store
/// has call Workspaces leave a valid write working. `file.mkdir` never took
/// one, so only the other calls count toward that number.
#[test]
fn a_write_through_a_non_directory_is_not_directory() {
    let fixture = Fixture::new("write-through-non-directory", |source| {
        fs::create_dir(source.join("dir")).unwrap();
        fs::write(source.join("dir/inner.txt"), b"inner\n").unwrap();
        fs::write(source.join("a.txt"), b"a\n").unwrap();
        std::os::unix::fs::symlink("dir", source.join("dlink")).unwrap();
        4
    });
    fixture.fork("feat");
    let t = SdkValue::text;
    let cases = [
        (
            "file.write",
            vec![("path", t("/a.txt/x")), ("content", t("x"))],
            "/a.txt",
        ),
        (
            "file.write",
            vec![("path", t("/dlink/x")), ("content", t("x"))],
            "/dlink",
        ),
        ("file.rm", vec![("path", t("/a.txt/x"))], "/a.txt"),
        ("file.mkdir", vec![("path", t("/a.txt/x"))], "/a.txt"),
        (
            "file.edit",
            vec![
                ("path", t("/dlink/inner.txt")),
                ("oldText", t("inner")),
                ("newText", t("x")),
            ],
            "/dlink",
        ),
        (
            "file.cp",
            vec![("from", t("/a.txt")), ("to", t("/dlink/c.txt"))],
            "/dlink",
        ),
        (
            "file.mv",
            vec![("from", t("/dir/inner.txt")), ("to", t("/a.txt/y"))],
            "/a.txt",
        ),
    ];
    let calls = layerfs_store_service::OwnerConfig::default().namespaces + 1;
    let held_a_workspace = cases.iter().filter(|(method, ..)| *method != "file.mkdir");
    for (method, fields, at) in cases.iter().chain(held_a_workspace.cycle().take(calls)) {
        let mut fields = fields.clone();
        fields.push(("branch", t("feat")));
        let r = fixture
            .try_call(method, fields)
            .expect_err("the call is refused");
        assert_eq!(
            (r.code.as_str(), r.message.as_str()),
            ("NotDirectory", format!("{at} is not a folder").as_str()),
            "{method}"
        );
    }
    fixture.call(
        "file.write",
        vec![
            ("branch", t("feat")),
            ("path", t("/after.txt")),
            ("content", t("after")),
        ],
    );
    fixture.cleanup();
}

/// A refused write says what is wrong in a plain sentence that names the
/// path, never an engine error's debug text.
#[test]
fn a_write_refusal_is_a_plain_sentence() {
    let fixture = Fixture::new("write-refusal-sentences", |source| {
        fs::write(source.join("a.txt"), b"a\n").unwrap();
        fs::write(source.join("dup.txt"), b"x x x\n").unwrap();
        2
    });
    fixture.fork("feat");
    let t = SdkValue::text;
    let edit = |path: &'static str, old: &'static str| {
        vec![("path", t(path)), ("oldText", t(old)), ("newText", t("y"))]
    };
    let cases = [
        (
            "file.rm",
            vec![("path", t("/nope"))],
            "NoSuchPath",
            "/nope does not exist",
        ),
        (
            "file.cp",
            vec![("from", t("/nope")), ("to", t("/b"))],
            "NoSuchPath",
            "/nope does not exist",
        ),
        (
            "file.mv",
            vec![("from", t("/nope")), ("to", t("/b"))],
            "NoSuchPath",
            "/nope does not exist",
        ),
        (
            "file.mv",
            vec![("from", t("/a.txt")), ("to", t("/dup.txt"))],
            "Exists",
            "/dup.txt already exists",
        ),
        (
            "file.mkdir",
            vec![("path", t("/a.txt"))],
            "NotDirectory",
            "/a.txt is not a folder",
        ),
        (
            "file.edit",
            edit("/a.txt", "zz"),
            "NoMatch",
            "the old text is not in /a.txt",
        ),
        (
            "file.edit",
            edit("/dup.txt", "x"),
            "AmbiguousMatch",
            "the old text occurs 3 times in /dup.txt\nall on line 1; replace all of them or give more context",
        ),
    ];
    for (method, fields, code, message) in cases {
        let mut fields = fields.clone();
        fields.push(("branch", t("feat")));
        let r = fixture.try_call(method, fields).expect_err("refused");
        assert_eq!(
            (r.code.as_str(), r.message.as_str()),
            (code, message),
            "{method}"
        );
    }
    fixture.cleanup();
}

/// Changes the stored file contents of the closed Store at `path` out of
/// band: every pack that holds only whole-file or chunk objects has one byte
/// flipped. Metadata packs, which a Workspace bind reads, stay intact. The
/// immutability triggers are dropped for this and created again from their
/// recorded SQL.
fn damage_file_contents(path: &std::path::Path) {
    let db = rusqlite::Connection::open(path).unwrap();
    let triggers: Vec<(String, String)> = db
        .prepare(
            "SELECT name, sql FROM sqlite_master \
             WHERE type = 'trigger' AND tbl_name IN ('pack', 'pack_unit')",
        )
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert!(!triggers.is_empty(), "the pack tables are immutable");
    for (name, _) in &triggers {
        db.execute_batch(&format!("DROP TRIGGER {name}")).unwrap();
    }
    // Object roles 1 and 2 are whole files and chunks.
    let content = "SELECT pack_id FROM object_location GROUP BY pack_id \
                   HAVING min(role IN (1, 2)) = 1";
    let units: bool = db
        .query_row(
            "SELECT count(*) > 0 FROM sqlite_master WHERE name = 'pack_unit'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let (table, key) = if units {
        ("pack_unit", "unit_id")
    } else {
        ("pack", "pack_id")
    };
    let rows: Vec<(i64, Vec<u8>)> = db
        .prepare(&format!(
            "SELECT {key}, body FROM {table} WHERE pack_id IN ({content})"
        ))
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert!(!rows.is_empty(), "a pack holds the file contents");
    for (id, mut body) in rows {
        let middle = body.len() / 2;
        body[middle] ^= 0xff;
        db.execute(
            &format!("UPDATE {table} SET body = ?1 WHERE {key} = ?2"),
            rusqlite::params![body, id],
        )
        .unwrap();
    }
    for (_, sql) in &triggers {
        db.execute_batch(sql).unwrap();
    }
}

/// A write call that fails reading the Store, before it changes anything,
/// is a known `Failed` and closes its Store call Workspace, not the
/// uncertain `Unknown` that keeps one: more such calls than the Store has
/// call Workspaces are each refused for the read, never for capacity.
#[test]
fn a_failed_read_keeps_no_store_call_workspace() {
    let fixture = Fixture::new("write-failed-read", |source| {
        fs::create_dir(source.join("dir")).unwrap();
        fs::write(source.join("dir/inner.txt"), b"inner\n").unwrap();
        2
    });
    fixture.fork("feat");
    let host = fixture.close();
    damage_file_contents(&host.config.path);
    // The owner leaves its overlay template behind; the reopened owner makes its own.
    fs::remove_file(host.directory.join("overlay.sqlite")).unwrap();
    let fixture = Fixture::open(host);

    // `file.edit` resolves the file, then reads its damaged contents.
    let edit = || {
        fixture
            .try_call(
                "file.edit",
                vec![
                    ("branch", SdkValue::text("feat")),
                    ("path", SdkValue::text("/dir/inner.txt")),
                    ("oldText", SdkValue::text("inner")),
                    ("newText", SdkValue::text("x")),
                ],
            )
            .expect_err("the file contents cannot be read")
    };
    let first = edit();
    assert_eq!(first.code, "Failed", "{}", first.message);
    let calls = layerfs_store_service::OwnerConfig::default().namespaces + 1;
    for call in 1..calls {
        let r = edit();
        assert_eq!(
            (r.code.as_str(), r.message.as_str()),
            (first.code.as_str(), first.message.as_str()),
            "call {call}"
        );
    }
    fixture.cleanup();
}

/// Builds a valid absolute path of exact byte length `bytes` using components
/// well under the 255-byte name limit.
fn deep_path(prefix: &str, bytes: usize) -> String {
    let mut path = format!("/{prefix}");
    let mut index = 0usize;
    while bytes - path.len() > 201 {
        path.push('/');
        let tag = format!("d{index:03}");
        path.push_str(&tag);
        for _ in 0..(199 - tag.len()) {
            path.push('x');
        }
        index += 1;
    }
    let rem = bytes - path.len();
    assert!((2..=201).contains(&rem));
    path.push('/');
    for _ in 0..(rem - 1) {
        path.push('z');
    }
    assert_eq!(path.len(), bytes);
    path
}

/// Direct paths at 4,096 bytes succeed; paths over 4,096 bytes are refused
/// `InvalidInput` naming the length, while malformed syntax keeps its refusal.
#[test]
fn direct_paths_over_4096_bytes_name_the_length() {
    let fixture = Fixture::new("direct-path-length-limit", |source| {
        fs::write(source.join("a.txt"), b"a\n").unwrap();
        1
    });
    fixture.fork("feat");
    let t = SdkValue::text;

    let exact_file = deep_path("w", 4096);
    fixture.call(
        "file.write",
        vec![
            ("branch", t("feat")),
            ("path", t(&exact_file)),
            ("content", t("ok\n")),
        ],
    );
    let read = fixture.call(
        "file.read",
        vec![("branch", t("feat")), ("path", t(&exact_file))],
    );
    assert_eq!(read.get_text("text"), Some("ok\n"));

    let over_file = deep_path("w", 4097);
    for method in ["file.write", "file.read"] {
        let r = refused(&fixture, method, &over_file);
        assert_eq!(
            (r.code.as_str(), r.message.as_str()),
            (
                "InvalidInput",
                "path is 4097 bytes, over the 4096-byte path length limit",
            ),
            "{method}"
        );
    }

    for bad in ["foo", "/a//b", "/a/../b", "/a/.", "/a/"] {
        let r = refused(&fixture, "file.write", bad);
        assert_eq!(
            (r.code.as_str(), r.message.as_str()),
            (
                "InvalidInput",
                "expected an absolute path without empty, dot or parent components",
            ),
            "{bad}"
        );
    }

    // Multi-byte UTF-8 paths are checked by UTF-8 byte length, not char count.
    let utf8_dir = deep_path("u", 4086);
    let utf8_exact = format!("{utf8_dir}/中中中");
    assert_eq!(utf8_exact.len(), 4096);
    assert!(utf8_exact.chars().count() < 4096);
    fixture.call(
        "file.write",
        vec![
            ("branch", t("feat")),
            ("path", t(&utf8_exact)),
            ("content", t("utf8\n")),
        ],
    );
    let utf8_read = fixture.call(
        "file.read",
        vec![("branch", t("feat")), ("path", t(&utf8_exact))],
    );
    assert_eq!(utf8_read.get_text("text"), Some("utf8\n"));
    let utf8_over = format!("{utf8_dir}/中中中a");
    assert_eq!(utf8_over.len(), 4097);
    assert!(utf8_over.chars().count() < 4096);
    let r = refused(&fixture, "file.write", &utf8_over);
    assert_eq!(
        (r.code.as_str(), r.message.as_str()),
        (
            "InvalidInput",
            "path is 4097 bytes, over the 4096-byte path length limit",
        ),
    );

    // Store `file.*` calls enforce the 4,096-byte bound with no 256-component cap.
    let deep_257 = format!("/{}", vec!["a"; 257].join("/"));
    assert_eq!(deep_257.len(), 514);
    fixture.call(
        "file.write",
        vec![
            ("branch", t("feat")),
            ("path", t(&deep_257)),
            ("content", t("deep\n")),
        ],
    );
    let deep_read = fixture.call(
        "file.read",
        vec![("branch", t("feat")), ("path", t(&deep_257))],
    );
    assert_eq!(deep_read.get_text("text"), Some("deep\n"));

    // Guards the pre-existing VFS `outside()` 256-component cap on cross-parent
    // directory `file.mv` (`rename.rs:61`; passes on `main` too).
    let parent_257 = format!("/{}/p", vec!["a"; 256].join("/"));
    assert_eq!(parent_257.len(), 514);
    fixture.call(
        "file.mkdir",
        vec![("branch", t("feat")), ("path", t(&parent_257))],
    );
    fixture.call(
        "file.mkdir",
        vec![("branch", t("feat")), ("path", t("/mvdir"))],
    );
    let to_257 = format!("{parent_257}/d");
    assert_eq!(to_257.len(), 516);
    let r = fixture
        .try_call(
            "file.mv",
            vec![
                ("branch", t("feat")),
                ("from", t("/mvdir")),
                ("to", t(&to_257)),
            ],
        )
        .expect_err("cross-parent directory mv into 257-component parent is refused");
    assert_eq!(
        (r.code.as_str(), r.message.as_str()),
        ("InvalidInput", "the change is not valid here")
    );

    fixture.cleanup();
}

/// Moving or copying a folder that would push a file, hard-linked file, empty
/// directory or symlink over 4,096 bytes is refused `InvalidInput` naming the
/// length without mutating the Branch; exact 4,096-byte descendants and shorter moves succeed.
#[test]
fn folder_move_and_copy_refuse_paths_over_4096_bytes() {
    let fixture = Fixture::new("folder-path-length-limit", |source| {
        fs::create_dir_all(source.join("src/sub")).unwrap();
        fs::write(source.join("src/sub/f.txt"), b"hello\n").unwrap();
        fs::create_dir_all(source.join("onlydir/empty_sub")).unwrap();
        fs::create_dir_all(source.join("linkdir")).unwrap();
        std::os::unix::fs::symlink("target", source.join("linkdir/sym_name")).unwrap();
        fs::create_dir_all(source.join("hldir")).unwrap();
        fs::write(source.join("hldir/a"), b"shared\n").unwrap();
        fs::hard_link(source.join("hldir/a"), source.join("hldir/z_over_10")).unwrap();
        10
    });
    fixture.fork("feat");
    let t = SdkValue::text;

    // Create a 4,080-byte parent directory inside the Store.
    let parent = deep_path("p", 4080);
    fixture.call(
        "file.mkdir",
        vec![("branch", t("feat")), ("path", t(&parent))],
    );
    let commits_before =
        support::items(&fixture.call("commit.list", vec![("branch", t("feat"))])).len();

    // `/src/sub/f.txt` has suffix `/sub/f.txt` (10 bytes): 4,087 + 10 = 4,097.
    let to_over = format!("{parent}/over01");
    assert_eq!(to_over.len(), 4087);
    let expected_over =
        format!("a path below {to_over} would be 4097 bytes, over the 4096-byte path length limit");

    let r = fixture
        .try_call(
            "file.mv",
            vec![
                ("branch", t("feat")),
                ("from", t("/src")),
                ("to", t(&to_over)),
            ],
        )
        .expect_err("mv over 4096 bytes is refused");
    assert_eq!(
        (r.code.as_str(), r.message.as_str()),
        ("InvalidInput", expected_over.as_str())
    );

    // Empty subdirectory `/onlydir/empty_sub` (suffix 10 bytes): 4,087 + 10 = 4,097.
    let r = fixture
        .try_call(
            "file.mv",
            vec![
                ("branch", t("feat")),
                ("from", t("/onlydir")),
                ("to", t(&to_over)),
            ],
        )
        .expect_err("mv of empty subdir over 4096 bytes is refused");
    assert_eq!(
        (r.code.as_str(), r.message.as_str()),
        ("InvalidInput", expected_over.as_str())
    );

    // Symlink `/linkdir/sym_name` (suffix 9 bytes): 4,088 + 9 = 4,097.
    let to_sym_over = format!("{parent}/symover");
    assert_eq!(to_sym_over.len(), 4088);
    let expected_sym = format!(
        "a path below {to_sym_over} would be 4097 bytes, over the 4096-byte path length limit"
    );
    let r = fixture
        .try_call(
            "file.mv",
            vec![
                ("branch", t("feat")),
                ("from", t("/linkdir")),
                ("to", t(&to_sym_over)),
            ],
        )
        .expect_err("mv of symlink over 4096 bytes is refused");
    assert_eq!(
        (r.code.as_str(), r.message.as_str()),
        ("InvalidInput", expected_sym.as_str())
    );

    // `file.cp` (live Branch and `--at main`) shares the same bound, including
    // a hard-linked regular file whose first link fits (`4089` B) and enters
    // the per-call hardlink map while its second link overflows (`4097` B).
    for from in ["/src", "/hldir"] {
        for at in [None, Some("main")] {
            let mut fields = vec![
                ("branch", t("feat")),
                ("from", t(from)),
                ("to", t(&to_over)),
            ];
            if let Some(source) = at {
                fields.push(("at", t(source)));
            }
            let r = fixture
                .try_call("file.cp", fields)
                .expect_err("cp over 4096 bytes is refused");
            assert_eq!(
                (r.code.as_str(), r.message.as_str()),
                ("InvalidInput", expected_over.as_str()),
                "cp from={from} at={at:?}"
            );
        }
    }

    // `file.cp --at main` from `/` (`prefix == 0`): longest entry under `/` is
    // `/onlydir/empty_sub` (18 bytes), so 4,079 + 18 = 4,097 is refused.
    let grand = parent.rsplit_once('/').expect("parent").0;
    let to_root_over = format!("{grand}/{}", "r".repeat(4079 - grand.len() - 1));
    assert_eq!(to_root_over.len(), 4079);
    let expected_root_over = format!(
        "a path below {to_root_over} would be 4097 bytes, over the 4096-byte path length limit"
    );
    let r = fixture
        .try_call(
            "file.cp",
            vec![
                ("branch", t("feat")),
                ("from", t("/")),
                ("to", t(&to_root_over)),
                ("at", t("main")),
            ],
        )
        .expect_err("cp --at main from root over 4096 bytes is refused");
    assert_eq!(
        (r.code.as_str(), r.message.as_str()),
        ("InvalidInput", expected_root_over.as_str())
    );

    // An overlay-staged file in `file.apply` is also checked before `mv`.
    let r = fixture
        .try_call(
            "file.apply",
            vec![
                ("branch", t("feat")),
                (
                    "changes",
                    SdkValue::List(vec![
                        SdkValue::map([
                            ("op", t("write")),
                            ("path", t("/staged/sub/f.txt")),
                            ("content", t("x")),
                        ]),
                        SdkValue::map([
                            ("op", t("mv")),
                            ("from", t("/staged")),
                            ("to", t(&to_over)),
                        ]),
                    ]),
                ),
            ],
        )
        .expect_err("apply write+mv over 4096 bytes is refused");
    assert_eq!(
        (r.code.as_str(), r.message.as_str()),
        ("InvalidInput", expected_over.as_str())
    );

    // None of the refused calls mutated the Branch.
    let commits_after =
        support::items(&fixture.call("commit.list", vec![("branch", t("feat"))])).len();
    assert_eq!(commits_after, commits_before);
    assert_eq!(refused(&fixture, "file.stat", &to_over).code, "NoSuchPath");
    assert_eq!(refused(&fixture, "file.stat", "/staged").code, "NoSuchPath");
    let intact = fixture.call(
        "file.read",
        vec![("branch", t("feat")), ("path", t("/src/sub/f.txt"))],
    );
    assert_eq!(intact.get_text("text"), Some("hello\n"));

    // Exact 4,096-byte descendants succeed for both `file.cp` and `file.mv`,
    // and moving back to a shorter path succeeds.
    let to_cp_exact = format!("{parent}/cpexa");
    assert_eq!(to_cp_exact.len(), 4086);
    fixture.call(
        "file.cp",
        vec![
            ("branch", t("feat")),
            ("from", t("/src")),
            ("to", t(&to_cp_exact)),
        ],
    );
    let cp_file = format!("{to_cp_exact}/sub/f.txt");
    let copied = fixture.call(
        "file.read",
        vec![("branch", t("feat")), ("path", t(&cp_file))],
    );
    assert_eq!(copied.get_text("text"), Some("hello\n"));

    let to_mv_exact = format!("{parent}/exact");
    assert_eq!(to_mv_exact.len(), 4086);
    fixture.call(
        "file.mv",
        vec![
            ("branch", t("feat")),
            ("from", t("/src")),
            ("to", t(&to_mv_exact)),
        ],
    );
    let mv_file = format!("{to_mv_exact}/sub/f.txt");
    let moved = fixture.call(
        "file.read",
        vec![("branch", t("feat")), ("path", t(&mv_file))],
    );
    assert_eq!(moved.get_text("text"), Some("hello\n"));

    fixture.call(
        "file.mv",
        vec![
            ("branch", t("feat")),
            ("from", t(&to_mv_exact)),
            ("to", t("/back")),
        ],
    );
    let back = fixture.call(
        "file.read",
        vec![("branch", t("feat")), ("path", t("/back/sub/f.txt"))],
    );
    assert_eq!(back.get_text("text"), Some("hello\n"));

    // Exact 4,096-byte `file.cp --at main` from `/` succeeds (`4078 + 18 = 4096`).
    let to_root_exact = format!("{grand}/{}", "e".repeat(4078 - grand.len() - 1));
    assert_eq!(to_root_exact.len(), 4078);
    fixture.call(
        "file.cp",
        vec![
            ("branch", t("feat")),
            ("from", t("/")),
            ("to", t(&to_root_exact)),
            ("at", t("main")),
        ],
    );
    let root_copied = fixture.call(
        "file.read",
        vec![
            ("branch", t("feat")),
            ("path", t(&format!("{to_root_exact}/src/sub/f.txt"))),
        ],
    );
    assert_eq!(root_copied.get_text("text"), Some("hello\n"));

    fixture.cleanup();
}

/// `check_moved_paths` follows continuation pages past `PAGE_ROWS` (1,024) and
/// checks UTF-8 byte lengths on descendants.
#[test]
fn folder_move_checks_continuation_pages_and_utf8_byte_length() {
    let fixture = Fixture::new("folder-path-paging-and-utf8", |source| {
        let paged = source.join("paged");
        fs::create_dir_all(&paged).unwrap();
        // 1,024 short names fill page 1 (`PAGE_ROWS = 1024`); the last entry
        // sorts onto page 2 and is the only entry exceeding 4,096 bytes.
        for i in 0..1024u32 {
            fs::write(paged.join(format!("f{i:04}")), b"").unwrap();
        }
        fs::write(paged.join("z_over_limit_15"), b"last\n").unwrap();
        let utf8 = source.join("utf8");
        fs::create_dir_all(&utf8).unwrap();
        fs::write(utf8.join("中中中"), b"u\n").unwrap();
        1028
    });
    fixture.fork("feat");
    let t = SdkValue::text;

    let parent = deep_path("p", 4070);
    fixture.call(
        "file.mkdir",
        vec![("branch", t("feat")), ("path", t(&parent))],
    );

    // Page 1 names (`/f0000`..`/f1023`, 6 bytes) stay at 4,087 bytes, while
    // page 2's `/z_over_limit_15` (16 bytes) reaches 4,081 + 16 = 4,097 bytes.
    let to_paged_over = format!("{parent}/paged_0001");
    assert_eq!(to_paged_over.len(), 4081);
    let expected_paged = format!(
        "a path below {to_paged_over} would be 4097 bytes, over the 4096-byte path length limit"
    );
    let r = fixture
        .try_call(
            "file.mv",
            vec![
                ("branch", t("feat")),
                ("from", t("/paged")),
                ("to", t(&to_paged_over)),
            ],
        )
        .expect_err("mv with overflowing entry on page 2 is refused");
    assert_eq!(
        (r.code.as_str(), r.message.as_str()),
        ("InvalidInput", expected_paged.as_str())
    );

    // Multi-byte UTF-8 descendant `/utf8/中中中` (suffix 10 bytes, 4 chars):
    // 4,087 + 10 = 4,097 bytes (4,091 chars <= 4,096) is refused by byte length.
    let to_utf8_over = format!("{parent}/utf8_over_000001");
    assert_eq!(to_utf8_over.len(), 4087);
    assert!(to_utf8_over.chars().count() + 4 <= 4096);
    let expected_utf8 = format!(
        "a path below {to_utf8_over} would be 4097 bytes, over the 4096-byte path length limit"
    );
    let r = fixture
        .try_call(
            "file.mv",
            vec![
                ("branch", t("feat")),
                ("from", t("/utf8")),
                ("to", t(&to_utf8_over)),
            ],
        )
        .expect_err("mv with multi-byte UTF-8 descendant over 4096 bytes is refused");
    assert_eq!(
        (r.code.as_str(), r.message.as_str()),
        ("InvalidInput", expected_utf8.as_str())
    );

    // Exact 4,096-byte multi-page move (`4080 + 16 = 4096`) succeeds.
    let to_paged_exact = format!("{parent}/paged_000");
    assert_eq!(to_paged_exact.len(), 4080);
    fixture.call(
        "file.mv",
        vec![
            ("branch", t("feat")),
            ("from", t("/paged")),
            ("to", t(&to_paged_exact)),
        ],
    );
    let last_read = fixture.call(
        "file.read",
        vec![
            ("branch", t("feat")),
            ("path", t(&format!("{to_paged_exact}/z_over_limit_15"))),
        ],
    );
    assert_eq!(last_read.get_text("text"), Some("last\n"));

    fixture.cleanup();
}

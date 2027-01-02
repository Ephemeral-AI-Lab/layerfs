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

#[test]
fn patch_changes_prefix_resolution_controls() {
    use layerfs_store_service::filesystem::change::patch::changes;
    for (patch, want) in [
        ("diff --git a/my file.txt b/my file.txt\n--- a/my file.txt\t\n+++ /dev/null\n@@ -1 +0,0 @@\n-x\n", ("delete", "/my file.txt")),
        ("diff --git src/my file.txt src/my file.txt\n--- /dev/null\n+++ src/my file.txt\t\n@@ -0,0 +1 @@\n+x\n", ("add", "/src/my file.txt")),
        ("diff --git a/b/new.txt b/b/new.txt\n--- /dev/null\n+++ b/b/new.txt\n@@ -0,0 +1 @@\n+x\n", ("add", "/b/new.txt")),
        ("diff --git a/b/new.txt b/b/new.txt\n--- /dev/null\n+++ b/new.txt\n@@ -0,0 +1 @@\n+x\n", ("add", "/b/new.txt")),
        ("diff --git a/a/old.txt b/a/old.txt\n--- a/old.txt\n+++ /dev/null\n@@ -1 +0,0 @@\n-x\n", ("delete", "/a/old.txt")),
        ("diff --git a/new.txt a/new.txt\n--- /dev/null\n+++ a/new.txt\n@@ -0,0 +1 @@\n+x\n", ("add", "/a/new.txt")),
        ("diff --git b/old.txt b/old.txt\n--- b/old.txt\n+++ /dev/null\n@@ -1 +0,0 @@\n-x\n", ("delete", "/b/old.txt")),
        ("diff --git a/x b/x\n--- /dev/null\n+++ /x\n@@ -0,0 +1 @@\n+x\n", ("add", "/x")),
        ("diff --git /dev/null b/x\n--- /dev/null\n+++ b/x\n@@ -0,0 +1 @@\n+x\n", ("add", "/x")),
        ("diff --git a/x /dev/null\n--- a/x\n+++ /dev/null\n@@ -1 +0,0 @@\n-x\n", ("delete", "/x")),
        ("diff --git a/x b/x\n--- /dev/null\n+++ x\n@@ -0,0 +1 @@\n+x\n", ("add", "/x")),
    ] {
        let SdkValue::List(items) = changes(patch).expect(patch) else { panic!() };
        assert_eq!((items[0].get_text("action"), items[0].get_text("path")), (Some(want.0), Some(want.1)), "{patch}");
    }
    let bad = "a git patch must name its files a/<path> and b/<path>";
    for (patch, want) in [
        ("diff --git c/x i/x\n--- /dev/null\n+++ i/x\n@@ -0,0 +1 @@\n+x\n", bad),
        ("diff --git b/x a/x\n--- /dev/null\n+++ a/x\n@@ -0,0 +1 @@\n+x\n", bad),
        ("diff --git b/x a/x\n--- b/x\n+++ /dev/null\n@@ -1 +0,0 @@\n-x\n", bad),
        ("diff --git b/my file.txt b/my file.txt\n--- /dev/null\n+++ b/my file.txt\t\n@@ -0,0 +1 @@\n+x\n", bad),
        ("diff --git a/old.txt a/old.txt\n--- a/old.txt\n+++ /dev/null\n@@ -1 +0,0 @@\n-x\n", bad),
        ("diff --git a/b/new.txt b/new.txt\n--- /dev/null\n+++ b/new.txt\n@@ -0,0 +1 @@\n+x\n", bad),
        ("diff --git a/old.txt b/a/old.txt\n--- a/old.txt\n+++ /dev/null\n@@ -1 +0,0 @@\n-x\n", bad),
        ("diff --git a/ok.txt b/ok.txt\n--- /dev/null\n+++ b/ok.txt\n@@ -0,0 +1 @@\n+ok\ndiff --git c/bad.txt i/bad.txt\n--- /dev/null\n+++ i/bad.txt\n@@ -0,0 +1 @@\n+x\n", bad),
        ("diff --git b/x a/x\n--- b/x\n+++ a/x\n@@ -1 +1 @@\n-a\n+b\n", "patch paths differ: use a/ and b/ prefixes, or file mv to rename"),
    ] {
        let err = changes(patch).expect_err(patch);
        assert_eq!((err.code.as_str(), err.message.as_str()), ("InvalidInput", want), "{patch}");
    }
}

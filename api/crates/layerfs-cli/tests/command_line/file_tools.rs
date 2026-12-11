//! One Agent-style Branch session through the real CLI.
use crate::common::{bare_layerfs, run, run_with_stdin, tempdir, text};
use layerfs_home::json;
use std::path::Path;
use std::process::Output;

fn ok(out: Output) -> String {
    assert!(out.status.success(), "{}", text(&out.stderr));
    text(&out.stdout)
}

fn call(home: &Path, args: &[&str]) -> Output {
    run(&mut bare_layerfs(home, args))
}

fn file(home: &Path, op: &str, args: &[&str], input: &[u8]) -> Output {
    let words = [&["file", op, "s/p", "dev"][..], args].concat();
    run_with_stdin(&mut bare_layerfs(home, &words), input)
}

#[test]
fn an_agent_reads_searches_and_changes_a_branch_without_a_mount() {
    let source = tempdir("file-tools-src");
    let home = tempdir("file-tools-home");
    ok(call(&home, &["store", "create", "s"]));
    ok(call(
        &home,
        &["project", "init", "s/p", source.to_str().unwrap()],
    ));
    ok(call(&home, &["branch", "fork", "s/p", "dev"]));

    ok(file(&home, "write", &["/empty"], b""));
    assert_eq!(ok(file(&home, "read", &["/empty"], b"")), "");
    let empty = ok(file(&home, "read", &["/empty", "--json"], b""));
    assert_eq!(json::parse(&empty).unwrap().get_text("text"), Some(""));

    let many = "x\n".repeat(2100);
    ok(file(
        &home,
        "write",
        &["/deep/nested/many"],
        many.as_bytes(),
    ));
    let all = ok(file(&home, "read", &["/deep/nested/many"], b""));
    assert_eq!(all.lines().count(), 2100);
    assert_eq!(all.lines().last(), Some("  2100\tx"));
    let paged = file(
        &home,
        "read",
        &["--line", "2098", "/deep/nested/many", "--limit", "1"],
        b"",
    );
    assert_eq!(text(&paged.stdout), "  2098\tx\n");
    assert!(text(&paged.stderr).contains("--line 2099"));
    let wide = "a".repeat(1000) + "\n";
    ok(file(&home, "write", &["/wide"], wide.repeat(60).as_bytes()));
    let page = file(&home, "read", &["/wide", "--json"], b"");
    let page = json::parse(&ok(page)).unwrap();
    let start = page.get_int("next_line").expect("page must continue");
    let next_offset = page
        .get_int("next_offset")
        .expect("page must return next_offset");
    let shown = page.get_text("text").unwrap();
    assert_eq!(start, shown.lines().count() as i64 + 1);
    assert_eq!(next_offset, shown.len() as i64);
    assert!(shown.len() <= 48 * 1024 && start > 1);
    let rest = ok(file(
        &home,
        "read",
        &[
            "/wide",
            "--at",
            page.get_text("commit").unwrap(),
            "--line",
            &start.to_string(),
            "--offset",
            &next_offset.to_string(),
            "--offset-proof",
            page.get_text("next_offset_proof").unwrap(),
            "--json",
        ],
        b"",
    ));
    let rest = json::parse(&rest).unwrap();
    assert_eq!(rest.get("next_line"), None);
    assert_eq!(rest.get("next_offset"), None);
    assert_eq!(rest.get("next_offset_proof"), None);
    assert_eq!(
        shown.to_owned() + rest.get_text("text").unwrap(),
        wide.repeat(60)
    );

    ok(file(
        &home,
        "write",
        &["/docs/a"],
        b"before\nfoo\nbetween\nfoo\nlast\n",
    ));
    ok(file(&home, "write", &["/docs/b"], b"-bar\n"));
    assert_eq!(
        ok(file(&home, "grep", &["foo|bar", "/docs/a", "/docs/b"], b"")),
        "/docs/a:2:foo\n/docs/a:4:foo\n/docs/b:1:-bar\n"
    );
    assert_eq!(
        ok(file(&home, "grep", &["foo", "-C1", "/docs/a"], b"")),
        "/docs/a-1-before\n/docs/a:2:foo\n/docs/a-3-between\n/docs/a:4:foo\n/docs/a-5-last\n"
    );
    assert_eq!(
        ok(file(
            &home,
            "grep",
            &["--", "-bar", "/docs/b", "--fixed", "--files-only"],
            b""
        )),
        "/docs/b\n"
    );
    assert_eq!(
        ok(file(
            &home,
            "grep",
            &["foo|bar", "/docs", "/docs/a", "--count"],
            b""
        )),
        "/docs/a:2\n/docs/b:1\n"
    );
    assert_eq!(
        ok(file(&home, "grep", &["foo|bar", "/docs", "--fixed"], b"")),
        "0 matches\n"
    );
    ok(file(&home, "write", &["/crlf"], b"one\r\ntwo\n"));
    assert_eq!(
        ok(file(&home, "grep", &["\r", "/crlf", "--fixed"], b"")),
        "/crlf:1:one\n"
    );
    assert_eq!(
        ok(file(
            &home,
            "grep",
            &["\r", "/crlf", "--fixed", "--count"],
            b""
        )),
        "/crlf:1\n"
    );
    assert_eq!(
        ok(file(
            &home,
            "grep",
            &["one\r\n", "/crlf", "--fixed", "-A1"],
            b""
        )),
        "/crlf:1:one\n/crlf-2-two\n"
    );
    ok(file(&home, "write", &["/docs/blank"], b"\n"));
    let blank = ok(file(&home, "grep", &["^$", "/docs/blank", "--json"], b""));
    assert_eq!(
        blank.trim(),
        r#"{"items":[{"path":"/docs/blank","line":1,"text":""}]}"#
    );

    let page = ok(file(
        &home,
        "grep",
        &["foo|bar", "/docs/a", "/docs/b", "--limit", "2", "--json"],
        b"",
    ));
    let page = json::parse(&page).unwrap();
    let cursor = page.get_text("next_cursor").unwrap();
    assert_eq!(
        ok(file(
            &home,
            "grep",
            &["foo|bar", "/docs/a", "--cursor", cursor],
            b""
        )),
        "/docs/b:1:-bar\n"
    );

    let invalid = file(&home, "grep", &["[", "/docs"], b"");
    assert_eq!(invalid.status.code(), Some(125));
    assert!(text(&invalid.stderr).contains("invalid grep pattern"));
    let blame_offset = file(&home, "blame", &["/docs/a", "--offset", "2"], b"");
    assert_eq!(blame_offset.status.code(), Some(2));
    assert!(text(&blame_offset.stderr).contains("did you mean \x60--line\x60"));
    let unpinned_offset = file(&home, "read", &["/docs/a", "--offset", "2"], b"");
    assert_eq!(unpinned_offset.status.code(), Some(125));
    assert!(text(&unpinned_offset.stderr).contains("offset requires --at"));
    for (arguments, diagnostic) in [
        (&["--path", "/docs/a"][..], "positional argument"),
        (&["docs/a"], "paths are absolute"),
    ] {
        let invalid = file(&home, "read", arguments, b"");
        assert_eq!(invalid.status.code(), Some(2));
        assert!(text(&invalid.stderr).contains(diagnostic));
    }

    let original = ok(call(&home, &["branch", "get", "s/p", "dev", "--json"]));
    let head = json::parse(&original).unwrap();
    let head = head.get_text("commit").unwrap();
    let args = [
        "/docs/a",
        "--old-string",
        "before",
        "--new-string",
        "start",
        "--old-string",
        "start\nfoo",
        "--new-string",
        "new\nfoo",
        "--expected",
        head,
        "--detail",
        "--json",
    ];
    let answer = json::parse(&ok(file(&home, "edit", &args, b""))).unwrap();
    assert_eq!(answer.get_text("parent"), Some(head));
    assert_eq!(answer.get_int("replaced"), Some(2));
    let Some(layerfs_protocol::sdk::SdkValue::List(rows)) = answer.get("changed_lines") else {
        panic!("missing change lines: {answer:?}");
    };
    assert_eq!(rows.len(), 4);
    assert_eq!(rows[3].get_int("line"), Some(1));
    assert_eq!(rows[3].get_text("text"), Some("new"));
    let head = answer.get_text("commit").unwrap();
    let bad = file(
        &home,
        "edit",
        &[
            "/docs/a",
            "--old-string",
            "new",
            "--new-string",
            "bad",
            "--old-string",
            "missing",
            "--new-string",
            "no",
        ],
        b"",
    );
    assert_eq!(bad.status.code(), Some(125));

    let bad_patch = b"--- /dev/null\n+++ /deep/more/bad\n@@ -0,0 +1 @@\n+should not appear\n--- /docs/a\n+++ /docs/a\n@@ -1 +1 @@\n-bad\n+should not appear\n";
    assert_eq!(
        file(&home, "apply", &["--patch", "-"], bad_patch)
            .status
            .code(),
        Some(125)
    );
    assert_eq!(
        file(&home, "stat", &["/deep/more"], b"").status.code(),
        Some(125)
    );
    let nontext_patch = br#"[{"op":"patch","path":"/deep/more/bad","action":"add","patch":"@@ -0,0 +1 @@\n+\u0000\n"}]"#;
    assert_eq!(
        file(&home, "apply", &[], nontext_patch).status.code(),
        Some(125)
    );
    assert_eq!(
        file(&home, "stat", &["/deep/more"], b"").status.code(),
        Some(125)
    );

    let patch = b"diff --git a/docs/a b/docs/a\n--- a/docs/a\n+++ b/docs/a\n@@ -1 +1 @@\n-new\n+patched\n--- /dev/null\n+++ /deep/more/new\n@@ -0,0 +1 @@\n+tail\n\\ No newline at end of file\n";
    let answer = ok(file(
        &home,
        "apply",
        &["--patch", "-", "--expected", head],
        patch,
    ));
    assert!(answer.contains("/docs/a:1:+ patched"), "{answer}");
    let new_file =
        json::parse(&ok(file(&home, "read", &["/deep/more/new", "--json"], b""))).unwrap();
    assert_eq!(new_file.get_text("text"), Some("tail"));
    assert_eq!(
        ok(file(&home, "read", &["/docs/a", "--limit", "1"], b"")),
        "     1\tpatched\n"
    );
    let delete =
        b"--- /deep/more/new\n+++ /dev/null\n@@ -1 +0,0 @@\n-tail\n\\ No newline at end of file\n";
    ok(file(&home, "apply", &["--patch"], delete));
    assert_eq!(
        file(&home, "read", &["/deep/more/new"], b"").status.code(),
        Some(125)
    );

    ok(call(&home, &["branch", "fork", "s/p", "scoped.dev", "dev"]));
    let scoped = file(
        &home,
        "write",
        &[
            "/outside/inside/file",
            "--scope-project",
            "s/p",
            "--scope-branch",
            "scoped",
            "--scope",
            "/outside/inside",
        ],
        b"unsafe parent",
    );
    assert_eq!(scoped.status.code(), Some(125));
    let stat = call(&home, &["file", "stat", "s/p", "scoped.dev", "/outside"]);
    assert_eq!(stat.status.code(), Some(125));

    let out_of_scope = ok(call(
        &home,
        &[
            "file",
            "grep",
            "s/p",
            "scoped.dev",
            "foo",
            "/docs/a",
            "/deep/nested/many",
            "--limit",
            "1",
            "--json",
        ],
    ));
    let out_of_scope = json::parse(&out_of_scope).unwrap();
    let cursor = out_of_scope.get_text("next_cursor").unwrap();
    let denied = file(
        &home,
        "grep",
        &[
            "foo",
            "--cursor",
            cursor,
            "--scope-project",
            "s/p",
            "--scope-branch",
            "scoped",
            "--scope",
            "/docs",
        ],
        b"",
    );
    assert_eq!(denied.status.code(), Some(125));
    assert!(text(&denied.stderr).contains("out of scope: path"));

    let from = ok(call(&home, &["branch", "get", "s/p", "dev", "--json"]));
    let from = json::parse(&from).unwrap();
    let from = from.get_text("commit").unwrap();
    let unchanged_patch = call(
        &home,
        &[
            "commit", "diff", "s/p", "dev", "--from", from, "--with", "patch",
        ],
    );
    assert!(ok(unchanged_patch).is_empty());
    ok(file(
        &home,
        "write",
        &["/docs/a"],
        b"new trailing line without LF",
    ));
    let diff = ok(call(
        &home,
        &[
            "commit", "diff", "s/p", "dev", "--from", from, "--path", "/docs/a", "--with", "patch",
        ],
    ));
    assert!(
        diff.starts_with("--- a/docs/a\n+++ b/docs/a\n@@ "),
        "{diff}"
    );
    ok(call(
        &home,
        &["branch", "fork", "s/p", "replay", "dev", "--at", from],
    ));
    ok(run_with_stdin(
        &mut bare_layerfs(&home, &["file", "apply", "s/p", "replay", "--patch", "-"]),
        diff.as_bytes(),
    ));
    let read = ok(call(
        &home,
        &["file", "read", "s/p", "replay", "/docs/a", "--json"],
    ));
    assert_eq!(
        json::parse(&read).unwrap().get_text("text"),
        Some("new trailing line without LF")
    );

    // Two edits far apart are two small hunks, not one block from the
    // first change to the last, and the patch applies back.
    let long: String = (1..=60).map(|n| format!("line {n}\n")).collect();
    ok(file(&home, "write", &["/docs/long"], long.as_bytes()));
    let before = ok(call(&home, &["branch", "get", "s/p", "dev", "--json"]));
    let before = json::parse(&before).unwrap();
    let before = before.get_text("commit").unwrap();
    ok(file(
        &home,
        "edit",
        &[
            "/docs/long",
            "--old-string",
            "line 2\n",
            "--new-string",
            "line two\n",
            "--old-string",
            "line 50\n",
            "--new-string",
            "line fifty\nline fifty-one\n",
        ],
        b"",
    ));
    let diff = ok(call(
        &home,
        &[
            "commit",
            "diff",
            "s/p",
            "dev",
            "--from",
            before,
            "--path",
            "/docs/long",
            "--with",
            "patch",
        ],
    ));
    assert_eq!(
        diff,
        "--- a/docs/long\n+++ b/docs/long\n\
         @@ -1,5 +1,5 @@\n line 1\n-line 2\n+line two\n line 3\n line 4\n line 5\n\
         @@ -47,7 +47,8 @@\n line 47\n line 48\n line 49\n-line 50\n+line fifty\n+line fifty-one\n line 51\n line 52\n line 53\n"
    );
    ok(call(
        &home,
        &[
            "branch",
            "fork",
            "s/p",
            "replay-long",
            "dev",
            "--at",
            before,
        ],
    ));
    ok(run_with_stdin(
        &mut bare_layerfs(
            &home,
            &["file", "apply", "s/p", "replay-long", "--patch", "-"],
        ),
        diff.as_bytes(),
    ));
    let replayed = ok(call(
        &home,
        &["file", "read", "s/p", "replay-long", "/docs/long", "--json"],
    ));
    let edited = ok(call(
        &home,
        &["file", "read", "s/p", "dev", "/docs/long", "--json"],
    ));
    assert_eq!(
        json::parse(&replayed).unwrap().get_text("text"),
        json::parse(&edited).unwrap().get_text("text")
    );

    std::fs::remove_dir_all(source).unwrap();
    std::fs::remove_dir_all(home).unwrap();
}

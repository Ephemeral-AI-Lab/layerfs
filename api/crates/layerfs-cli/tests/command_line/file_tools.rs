//! One Agent-style Branch session through the real CLI.
use crate::common::{bare_layerfs, remove_home, run, run_with_stdin, tempdir, text};
use layerfs_home::json;
use std::fmt::Write as _;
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
    let long = (1..=60).fold(String::new(), |mut out, n| {
        let _ = writeln!(out, "line {n}");
        out
    });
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
    remove_home(&home);
}

fn head_of(home: &Path) -> String {
    let branch = ok(call(home, &["branch", "get", "s/p", "dev", "--json"]));
    let branch = json::parse(&branch).unwrap();
    branch.get_text("commit").unwrap().to_owned()
}

/// A refused call's `--json` answer, on stderr.
fn refused_json(out: Output) -> layerfs_protocol::sdk::SdkValue {
    assert_eq!(out.status.code(), Some(125), "{}", text(&out.stdout));
    json::parse(&text(&out.stderr)).unwrap()
}

/// Two agents write one path on a shared Branch: the second, with
/// `--create` or `--unchanged-since` the head it read, is refused `Conflict`
/// naming the path, while a Commit of another path refuses neither.
#[test]
fn two_writers_of_one_path_are_refused_by_the_path_guards() {
    let source = tempdir("file-guard-src");
    let home = tempdir("file-guard-home");
    ok(call(&home, &["store", "create", "s"]));
    ok(call(
        &home,
        &["project", "init", "s/p", source.to_str().unwrap()],
    ));
    ok(call(&home, &["branch", "fork", "s/p", "dev"]));

    // both create /shared.js: the second is refused, `exists`
    ok(file(
        &home,
        "write",
        &["/shared.js", "--create"],
        b"first\n",
    ));
    let args = ["/shared.js", "--create", "--json", "--detail"];
    let second = refused_json(file(&home, "write", &args, b"second\n"));
    assert_eq!(second.get_text("error"), Some("Conflict"), "{second:?}");
    assert_eq!(
        second.get_text("message"),
        Some("/shared.js already exists at the head of Branch dev; nothing was committed")
    );
    let detail = second.get("detail").unwrap();
    assert_eq!(detail.get_text("reason"), Some("exists"));
    assert_eq!(
        second.get("conflicts"),
        Some(&layerfs_protocol::sdk::SdkValue::List(vec![
            layerfs_protocol::sdk::SdkValue::text("/shared.js")
        ]))
    );
    assert_eq!(second.get_text("commit"), Some(head_of(&home).as_str()));

    // both read the head; an unrelated Commit lands, then both write
    // /shared.js: the first goes through, the second is refused `changed`
    ok(file(&home, "write", &["/keep.js"], b"keep\n"));
    let read = head_of(&home);
    ok(file(&home, "write", &["/other.js"], b"other\n"));
    let since = ["--unchanged-since", &read[..12]];
    ok(file(
        &home,
        "write",
        &[&["/shared.js"][..], &since].concat(),
        b"mine\n",
    ));
    let late = [&["/shared.js"][..], &since, &["--json", "--detail"]].concat();
    let late = refused_json(file(&home, "write", &late, b"theirs\n"));
    assert_eq!(late.get_text("error"), Some("Conflict"), "{late:?}");
    let message = late.get_text("message").unwrap();
    assert!(
        message.starts_with("1 path changed on Branch dev since ")
            && message.ends_with(": /shared.js; nothing was committed"),
        "{message}"
    );
    let detail = late.get("detail").unwrap();
    assert_eq!(detail.get_text("reason"), Some("changed"));
    assert_eq!(
        detail.get_text("since").map(|s| &s[..12]),
        Some(&read[..12])
    );
    let kept = ok(file(&home, "read", &["/shared.js", "--json"], b""));
    assert_eq!(json::parse(&kept).unwrap().get_text("text"), Some("mine\n"));
    // edit, rm and mv take it too; a path changed by nobody passes
    let edit = [
        &["/shared.js", "--old-string", "mine", "--new-string", "x"][..],
        &since,
    ]
    .concat();
    assert_eq!(file(&home, "edit", &edit, b"").status.code(), Some(125));
    ok(file(
        &home,
        "mv",
        &[&["/keep.js", "/moved.js"][..], &since].concat(),
        b"",
    ));
    let moved = [&["/other.js", "/elsewhere.js"][..], &since].concat();
    assert_eq!(file(&home, "mv", &moved, b"").status.code(), Some(125));
    assert_eq!(
        file(&home, "rm", &[&["/shared.js"][..], &since].concat(), b"")
            .status
            .code(),
        Some(125)
    );
    // a Commit of another Branch is refused, named
    ok(call(&home, &["branch", "fork", "s/p", "away", "dev"]));
    let away = ok(call(
        &home,
        &["file", "write", "s/p", "away", "/z", "--json"],
    ));
    let away = json::parse(&away).unwrap();
    let away = away.get_text("commit").unwrap();
    let args = ["/shared.js", "--unchanged-since", away, "--json"];
    let foreign = refused_json(file(&home, "write", &args, b"z\n"));
    assert_eq!(foreign.get_text("error"), Some("NotFound"));
    assert!(
        (foreign.get_text("message").unwrap()).contains("is not in the history of Branch dev"),
        "{foreign:?}"
    );

    // two writers race to create one path: one lands, the other is
    // refused `Conflict` (the guard, or the merge when it lost the race
    // after its check), and the file is the winner's
    let racers: Vec<_> = ["a\n", "b\n"]
        .into_iter()
        .map(|content| {
            let home = home.clone();
            std::thread::spawn(move || {
                let args = ["/race.js", "--create", "--json"];
                (content, file(&home, "write", &args, content.as_bytes()))
            })
        })
        .collect();
    let mut won = Vec::new();
    for racer in racers {
        let (content, out) = racer.join().unwrap();
        match out.status.code() {
            Some(0) => won.push(content),
            _ => {
                let lost = refused_json(out);
                assert_eq!(lost.get_text("error"), Some("Conflict"), "{lost:?}");
            }
        }
    }
    assert_eq!(won.len(), 1, "{won:?}");
    let race = ok(file(&home, "read", &["/race.js", "--json"], b""));
    assert_eq!(json::parse(&race).unwrap().get_text("text"), Some(won[0]));

    std::fs::remove_dir_all(source).unwrap();
    remove_home(&home);
}

/// A refused change of `file apply`, or a refused pair of `file edit`, is
/// named in the message; text output echoes the first 20 changed lines.
#[test]
fn a_refused_change_is_named_and_the_echo_is_cut() {
    let source = tempdir("file-named-src");
    let home = tempdir("file-named-home");
    ok(call(&home, &["store", "create", "s"]));
    ok(call(
        &home,
        &["project", "init", "s/p", source.to_str().unwrap()],
    ));
    ok(call(&home, &["branch", "fork", "s/p", "dev"]));
    ok(file(&home, "write", &["/app.js"], b"one\ntwo\n"));

    let changes = br#"[{"op":"edit","path":"/app.js","old_string":"one","new_string":"1"},{"op":"edit","path":"/app.js","old_string":"three","new_string":"3"}]"#;
    let missed = refused_json(file(&home, "apply", &["--json", "--detail"], changes));
    assert_eq!(missed.get_text("error"), Some("NotFound"));
    assert_eq!(
        missed.get_text("message"),
        Some("changes[1] (edit /app.js): the old text is not in /app.js")
    );
    let detail = missed.get("detail").unwrap();
    assert_eq!(detail.get_int("index"), Some(1));
    assert_eq!(detail.get_text("path"), Some("/app.js"));
    let unknown = br#"[{"op":"edit","path":"/app.js","old_string":"one","new_string":"1"},{"op":"edit","path":"/app.js","oops":1}]"#;
    let unknown = refused_json(file(&home, "apply", &["--json"], unknown));
    assert!(
        (unknown.get_text("message").unwrap())
            .starts_with("changes[1]: `oops` is not a change field"),
        "{unknown:?}"
    );
    let pairs = [
        "/app.js",
        "--old-string",
        "one",
        "--new-string",
        "1",
        "--old-string",
        "three",
        "--new-string",
        "3",
        "--json",
    ];
    let pair = refused_json(file(&home, "edit", &pairs, b""));
    assert_eq!(
        pair.get_text("message"),
        Some("--old-string 2 of 2: the old text is not in /app.js")
    );
    // a plain edit keeps its message
    let one = [
        "/app.js",
        "--old-string",
        "three",
        "--new-string",
        "3",
        "--json",
    ];
    let one = refused_json(file(&home, "edit", &one, b""));
    assert_eq!(
        one.get_text("message"),
        Some("the old text is not in /app.js")
    );

    // The second pair sees the first pair's new lines. Neither is committed.
    let edits = [
        "/app.js",
        "--old-string",
        "one",
        "--new-string",
        "one\nvalue=5000;\nvalue=5000;",
        "--old-string",
        "value=5000;",
        "--new-string",
        "none",
        "--json",
        "--detail",
    ];
    let ambiguous = refused_json(file(&home, "edit", &edits, b""));
    assert_eq!(ambiguous.get_text("error"), Some("InvalidInput"));
    assert_eq!(ambiguous.get_int("matches"), Some(2));
    assert_eq!(
        ambiguous.get_text("message"),
        Some("--old-string 2 of 2: the old text occurs 2 times in /app.js\nat lines 2, 3; replace all of them or give more context")
    );
    let change = br#"[{"op":"edit","path":"/app.js","old_string":"one","new_string":"one\nvalue=5000;"},{"op":"edit","path":"/app.js","old_string":"value=3000;","new_string":"none"}]"#;
    let near = refused_json(file(&home, "apply", &["--json"], change));
    assert_eq!(
        near.get_text("message"),
        Some("changes[1] (edit /app.js): the old text is not in /app.js\nclosest match\n1| one\n2| value=5000;\n3| two")
    );
    let original = ok(file(&home, "read", &["/app.js", "--json"], b""));
    assert_eq!(
        json::parse(&original).unwrap().get_text("text"),
        Some("one\ntwo\n")
    );

    // 30 lines replaced: 60 changed lines, 20 echoed, the rest counted
    let before = (1..=30).fold(String::new(), |mut out, n| {
        let _ = writeln!(out, "{n}");
        out
    });
    ok(file(&home, "write", &["/many"], before.as_bytes()));
    let mut patch = "--- a/many\n+++ b/many\n@@ -1,30 +1,30 @@\n".to_owned();
    patch.extend((1..=30).map(|n| format!("-{n}\n")));
    patch.extend((1..=30).map(|n| format!("+n{n}\n")));
    let echoed = ok(file(&home, "apply", &["--patch", "-"], patch.as_bytes()));
    let rows = echoed
        .lines()
        .filter(|line| line.starts_with("/many:"))
        .count();
    assert_eq!(rows, 20, "{echoed}");
    assert!(
        echoed.ends_with("... and 40 more changed lines (--json lists them)\n"),
        "{echoed}"
    );

    std::fs::remove_dir_all(source).unwrap();
    remove_home(&home);
}

/// The whole text of `path` on Branch dev at its head, page by page as the
/// skill's helper reads it: `--line <next_line> --at <commit>` until no
/// `next_line` is left.
fn whole(home: &Path, path: &str) -> String {
    let at = head_of(home);
    let (mut text, mut line) = (String::new(), "1".to_owned());
    loop {
        let args = [path, "--at", &at, "--line", &line, "--json"];
        let page = json::parse(&ok(file(home, "read", &args, b""))).unwrap();
        text.push_str(page.get_text("text").unwrap());
        match page.get_int("next_line") {
            Some(next) => line = next.to_string(),
            None => return text,
        }
    }
}

/// The diff row of `path` between Branch dev and main, if they differ.
fn against_main(home: &Path, path: &str) -> Option<layerfs_protocol::sdk::SdkValue> {
    let args = [
        "commit", "diff", "s/p", "dev", "--from", "main", "--path", path,
    ];
    let diff = ok(call(home, &[&args[..], &["--json", "--detail"]].concat()));
    match json::parse(&diff).unwrap().get("items") {
        Some(layerfs_protocol::sdk::SdkValue::List(items)) => items.first().cloned(),
        other => panic!("no items: {other:?}"),
    }
}

/// Taking main's version of a conflicting file: one `file read --json`
/// holds only its first window (`size` says how much is missing), and
/// `file cp --from main --overwrite` copies the whole file, text or binary,
/// byte for byte, guarded by `--unchanged-since`.
#[test]
fn cp_from_main_takes_a_whole_file_that_one_read_would_cut() {
    let source = tempdir("file-cp-from-src");
    let home = tempdir("file-cp-from-home");
    let big = (0..5000).fold(String::new(), |mut out, n| {
        let _ = writeln!(out, "line {n}: {}", "xyz ".repeat(n % 20));
        out
    });
    assert!(big.len() > 100_000);
    let binary: Vec<u8> = (0..150_000u32).map(|n| (n * 31 % 256) as u8).collect();
    std::fs::write(source.join("big.txt"), &big).unwrap();
    std::fs::write(source.join("data.bin"), &binary).unwrap();
    ok(call(&home, &["store", "create", "s"]));
    ok(call(
        &home,
        &["project", "init", "s/p", source.to_str().unwrap()],
    ));
    ok(call(&home, &["branch", "fork", "s/p", "dev"]));
    let mine = big.replace("line 7:", "LINE SEVEN:");
    ok(file(&home, "write", &["/big.txt"], mine.as_bytes()));
    ok(file(&home, "write", &["/data.bin"], b"\0mine"));

    // one read is one window: its size is the whole file's
    let read = ok(call(
        &home,
        &["file", "read", "s/p", "main", "/big.txt", "--json"],
    ));
    let read = json::parse(&read).unwrap();
    let window = read.get_text("text").unwrap().len();
    assert!(window < big.len() && read.get_int("next_line").is_some());
    assert_eq!(read.get_int("size"), Some(big.len() as i64));

    let since = head_of(&home);
    let take = |path: &str, extra: &[&str]| {
        let args = [&[path, path, "--from", "main"][..], extra].concat();
        file(&home, "cp", &args, b"")
    };
    // an existing path is refused without --overwrite
    let held = refused_json(take("/big.txt", &["--json"]));
    assert_eq!(held.get_text("error"), Some("Exists"), "{held:?}");
    ok(take(
        "/big.txt",
        &["--overwrite", "--unchanged-since", &since],
    ));
    assert_eq!(whole(&home, "/big.txt"), big);
    ok(take("/data.bin", &["--overwrite"]));
    let row = against_main(&home, "/data.bin");
    assert!(
        row.as_ref().is_none_or(
            |row| row.get("content") == Some(&layerfs_protocol::sdk::SdkValue::Bool(false))
        ),
        "{row:?}"
    );
    // to a new path
    ok(file(
        &home,
        "cp",
        &["/big.txt", "/copy.txt", "--from", "main"],
        b"",
    ));
    assert_eq!(whole(&home, "/copy.txt"), big);

    // the guard covers the destination: refused once another Commit changed it
    ok(file(&home, "write", &["/big.txt"], b"moved on\n"));
    let late = take(
        "/big.txt",
        &[
            "--overwrite",
            "--unchanged-since",
            &since,
            "--json",
            "--detail",
        ],
    );
    let late = refused_json(late);
    assert_eq!(late.get_text("error"), Some("Conflict"), "{late:?}");
    assert_eq!(
        late.get("detail").unwrap().get_text("reason"),
        Some("changed")
    );

    // an unknown reference; a path the reference does not hold
    let args = [
        "/big.txt", "/x.txt", "--from", "nosuch", "--json", "--detail",
    ];
    let unknown = refused_json(file(&home, "cp", &args, b""));
    assert_eq!(unknown.get_text("error"), Some("NotFound"), "{unknown:?}");
    assert_eq!(
        unknown.get_text("message"),
        Some("Branch nosuch does not exist")
    );
    let args = ["/gone.txt", "/x.txt", "--from", "main", "--json"];
    let missing = refused_json(file(&home, "cp", &args, b""));
    assert_eq!(missing.get_text("error"), Some("NotFound"), "{missing:?}");
    let message = missing.get_text("message").unwrap();
    assert!(
        message.starts_with("/gone.txt does not exist at main@"),
        "{message}"
    );
    std::fs::remove_dir_all(source).unwrap();
    remove_home(&home);
}

/// Commit diff describes each name of a shared inode. Replaying it on the
/// same base must produce the source bytes, even when two names are apart.
#[test]
fn replay_a_patch_with_two_names_of_one_file() {
    let source = tempdir("patch-links-src");
    let home = tempdir("patch-links-home");
    std::fs::write(source.join("a"), "old\n").unwrap();
    std::fs::hard_link(source.join("a"), source.join("z")).unwrap();
    std::fs::write(source.join("b"), "old\n").unwrap();
    ok(call(&home, &["store", "create", "s"]));
    ok(call(
        &home,
        &["project", "init", "s/p", source.to_str().unwrap()],
    ));
    for name in ["dev", "source"] {
        ok(call(&home, &["branch", "fork", "s/p", name]));
    }
    for name in ["/a", "/b"] {
        ok(run_with_stdin(
            &mut bare_layerfs(&home, &["file", "write", "s/p", "source", name]),
            b"old\nnew\n",
        ));
    }
    let diff = ok(call(
        &home,
        &[
            "commit", "diff", "s/p", "source", "--from", "main", "--with", "patch",
        ],
    ));
    assert_eq!(diff.matches("--- a/").count(), 3, "{diff}");
    let answer = ok(file(
        &home,
        "apply",
        &["--patch", "-", "--json"],
        diff.as_bytes(),
    ));
    for name in ["/a", "/b", "/z"] {
        let read = ok(file(&home, "read", &[name, "--json"], b""));
        assert_eq!(
            json::parse(&read).unwrap().get_text("text"),
            Some("old\nnew\n"),
            "{name}"
        );
    }
    let answer = json::parse(&answer).unwrap();
    let Some(layerfs_protocol::sdk::SdkValue::List(lines)) = answer.get("changed_lines") else {
        panic!("{answer:?}")
    };
    assert_eq!(lines.len(), 2);
    // Scope validation and deferred JSON input also split the diff.
    for name in ["scoped.dev", "deferred"] {
        ok(call(&home, &["branch", "fork", "s/p", name]));
    }
    let scoped = [
        "--scope-project",
        "s/p",
        "--scope-branch",
        "scoped",
        "--scope",
        "/",
        "--patch",
        "-",
    ];
    ok(file(&home, "apply", &scoped, diff.as_bytes()));
    let encoded = json::print(&layerfs_protocol::sdk::SdkValue::text(&diff));
    ok(run_with_stdin(
        &mut bare_layerfs(&home, &["file", "apply", "s/p", "deferred"]),
        encoded.as_bytes(),
    ));
    for name in ["scoped.dev", "deferred"] {
        let reply = ok(call(&home, &["file", "read", "s/p", name, "/z", "--json"]));
        assert_eq!(
            json::parse(&reply).unwrap().get_text("text"),
            Some("old\nnew\n"),
            "{name}"
        );
    }
    std::fs::remove_dir_all(source).unwrap();
    remove_home(&home);
}

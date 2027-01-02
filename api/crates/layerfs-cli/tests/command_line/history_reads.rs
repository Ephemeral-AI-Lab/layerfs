//! What `commit list` and `commit diff --with patch` say when they show
//! nothing (shop runs, 2026-12-11): a fresh fork's empty list names the node
//! it was forked at, and a modified file with no patch says why.
use crate::common::{bare_layerfs, remove_home, run, run_with_stdin, tempdir, text};
use layerfs_home::json;
use layerfs_protocol::sdk::SdkValue;
use std::path::Path;
use std::process::Output;

fn ok(out: Output) -> String {
    assert!(out.status.success(), "{}", text(&out.stderr));
    text(&out.stdout)
}

fn call(home: &Path, args: &[&str]) -> Output {
    run(&mut bare_layerfs(home, args))
}

fn write(home: &Path, branch: &str, path: &str, bytes: &[u8]) {
    let words = ["file", "write", "s/p", branch, path];
    ok(run_with_stdin(&mut bare_layerfs(home, &words), bytes));
}

/// A lockfile-like text of `entries` blocks, about 200 bytes each.
fn lock(entries: usize, changed: usize) -> String {
    let mut text = String::from("{\n  \"packages\": {\n");
    for i in 0..entries {
        let version = if i == changed { 2 } else { 1 };
        text.push_str(&format!(
            "    \"node_modules/pkg{i}\": {{\n      \"version\": \"{version}.0.{i}\",\n      \
             \"resolved\": \"https://registry.example/pkg{i}/-/pkg{i}-1.0.{i}.tgz\",\n      \
             \"integrity\": \"sha512-{}\"\n    }},\n",
            "A".repeat(40)
        ));
    }
    text.push_str("  }\n}\n");
    text
}

#[test]
fn an_empty_list_and_a_missing_patch_say_why() {
    let source = tempdir("history-reads-src");
    let home = tempdir("history-reads-home");
    std::fs::write(source.join("seed.txt"), "seed\n").unwrap();
    ok(call(&home, &["store", "create", "s"]));
    ok(call(
        &home,
        &["project", "init", "s/p", source.to_str().unwrap()],
    ));
    ok(call(&home, &["branch", "fork", "s/p", "dev"]));

    // a fresh fork: no Commit of its own; its head is the fork point
    let head = json::parse(&ok(call(&home, &["branch", "get", "s/p", "dev", "--json"]))).unwrap();
    let head = head.get_text("commit").unwrap().to_owned();
    let listed = json::parse(&ok(call(
        &home,
        &["commit", "list", "s/p", "dev", "--json"],
    )))
    .unwrap();
    assert_eq!(
        listed.get_text("forked_from"),
        Some(head.as_str()),
        "{listed:?}"
    );
    assert_eq!(
        ok(call(&home, &["commit", "list", "s/p", "dev"])),
        format!(
            "(none: no Commits since the Branch was forked at {head}. \
             `commit list <project> <source-branch>` lists the source history)\n"
        )
    );
    // main lists its publications and names no fork
    let main = json::parse(&ok(call(
        &home,
        &["commit", "list", "s/p", "main", "--json"],
    )))
    .unwrap();
    assert_eq!(main.get("forked_from"), None, "{main:?}");

    // A fast-forward to another publication leaves the list empty, but
    // the original fork is no longer the head.
    ok(call(&home, &["branch", "fork", "s/p", "other"]));
    ok(call(&home, &["file", "mkdir", "s/p", "other", "/empty"]));
    ok(call(&home, &["branch", "publish", "s/p", "other"]));
    let moved = json::parse(&ok(call(
        &home,
        &["branch", "merge", "s/p", "dev", "main", "--json"],
    )))
    .unwrap();
    assert!(moved.get_bool("fast_forward"), "{moved:?}");
    assert_ne!(moved.get_text("commit").unwrap(), head);
    let empty = ok(call(&home, &["commit", "list", "s/p", "dev"]));
    assert!(
        empty.contains(&head) && !empty.contains("its head"),
        "{empty}"
    );

    let old = lock(250, usize::MAX);
    write(&home, "dev", "/package-lock.json", old.as_bytes());
    write(&home, "dev", "/logo.bin", b"\0one");
    write(
        &home,
        "dev",
        "/big.txt",
        "line\n".repeat(220_000).as_bytes(),
    );
    ok(call(&home, &["branch", "publish", "s/p", "dev"]));
    ok(call(&home, &["branch", "fork", "s/p", "next"]));
    let new = lock(250, 9);
    assert!(
        new.len() > 48 * 1024 && new.len() < 64 * 1024,
        "{}",
        new.len()
    );
    write(&home, "next", "/package-lock.json", new.as_bytes());
    write(&home, "next", "/logo.bin", b"\0two");
    write(
        &home,
        "next",
        "/big.txt",
        "line\n".repeat(220_001).as_bytes(),
    );
    // its own Commits, then the fork point on the last page
    let listed = json::parse(&ok(call(
        &home,
        &["commit", "list", "s/p", "next", "--json"],
    )))
    .unwrap();
    assert!(listed.get_text("forked_from").is_some(), "{listed:?}");

    let diff = |extra: &[&str]| {
        let words = [
            &["commit", "diff", "s/p", "next", "--with", "patch"][..],
            extra,
        ]
        .concat();
        call(&home, &words)
    };
    let answer = json::parse(&ok(diff(&["--json"]))).unwrap();
    let Some(SdkValue::List(items)) = answer.get("items") else {
        panic!("{answer:?}")
    };
    let item = |path: &str| {
        items
            .iter()
            .find(|item| item.get_text("path") == Some(path))
            .unwrap()
    };
    assert_eq!(item("/big.txt").get_text("no_text"), Some("too_large"));
    assert_eq!(item("/logo.bin").get_text("no_text"), Some("binary"));
    assert!(item("/package-lock.json").get_bool("hunks_omitted"));
    assert_eq!(item("/package-lock.json").get("no_text"), None);

    let all = diff(&[]);
    assert!(all.status.success());
    let said = text(&all.stderr);
    assert!(
        said.contains(
            "layerfs: no text diff for /big.txt: a side is larger than 1 MiB, the most a line \
             diff compares"
        ),
        "{said}"
    );
    assert!(
        said.contains(
            "layerfs: no text diff for /logo.bin: a binary file (not UTF-8 text, or it holds a \
             NUL byte)"
        ),
        "{said}"
    );
    assert!(
        said.contains(
            "layerfs: no text diff for /package-lock.json: its lines did not fit this answer \
             beside the other files; read them alone with `--path /package-lock.json`"
        ),
        "{said}"
    );
    // alone, a ~55 KiB file's lines fit the larger budget of one path
    let alone = ok(diff(&["--path", "/package-lock.json"]));
    assert!(
        alone.starts_with("--- a/package-lock.json\n+++ b/package-lock.json\n@@ "),
        "{alone}"
    );
    assert!(
        alone.contains("\n-      \"version\": \"1.0.9\",\n+      \"version\": \"2.0.9\",\n"),
        "{alone}"
    );
    std::fs::remove_dir_all(source).unwrap();
    remove_home(&home);
}

/// A message `commit list` cuts short (Quarry v4, 2026-12-12) ends in `…`
/// under the table; `message_truncated` is no column of its own.
#[test]
fn a_cut_message_ends_in_an_ellipsis_and_takes_no_column() {
    let source = tempdir("history-cut-src");
    let home = tempdir("history-cut-home");
    std::fs::write(source.join("seed.txt"), "seed\n").unwrap();
    ok(call(&home, &["store", "create", "s"]));
    ok(call(
        &home,
        &["project", "init", "s/p", source.to_str().unwrap()],
    ));
    ok(call(&home, &["branch", "fork", "s/p", "dev"]));
    let long = format!("long {}", "x".repeat(300));
    let words = ["file", "write", "s/p", "dev", "/a.txt", "-m", long.as_str()];
    ok(run_with_stdin(&mut bare_layerfs(&home, &words), b"a\n"));
    write(&home, "dev", "/b.txt", b"b\n");
    let listed = ok(call(&home, &["commit", "list", "s/p", "dev"]));
    assert!(!listed.contains("TRUNCATED"), "{listed}");
    let cut = listed
        .lines()
        .find(|l| l.contains("long xxx"))
        .expect("the long message");
    assert!(cut.ends_with(" …"), "{cut}");
    let short = listed
        .lines()
        .filter(|l| l.contains(':') && !l.contains("long xxx"));
    assert!(short.clone().count() > 0, "{listed}");
    assert!(short.clone().all(|l| !l.ends_with('…')), "{listed}");
    let rows = json::parse(&ok(call(
        &home,
        &["commit", "list", "s/p", "dev", "--json"],
    )))
    .unwrap();
    let Some(SdkValue::List(items)) = rows.get("items") else {
        panic!("{rows:?}");
    };
    let flag = items[1].get("message_truncated");
    assert_eq!(flag, Some(&SdkValue::Bool(true)), "{rows:?}");
    std::fs::remove_dir_all(source).unwrap();
    remove_home(&home);
}

/// A fork of a task Branch lists none of that Branch's Commits (Quarry v4,
/// 2026-12-12): its list ends at the Commit it was forked at, and a Commit
/// on the fork lists alone.
#[test]
fn a_fork_of_a_task_branch_lists_only_its_own_commits() {
    let source = tempdir("history-fork-src");
    let home = tempdir("history-fork-home");
    std::fs::write(source.join("seed.txt"), "seed\n").unwrap();
    ok(call(&home, &["store", "create", "s"]));
    ok(call(
        &home,
        &["project", "init", "s/p", source.to_str().unwrap()],
    ));
    ok(call(&home, &["branch", "fork", "s/p", "dev"]));
    write(&home, "dev", "/a.txt", b"a\n");
    ok(call(&home, &["branch", "fork", "s/p", "sub", "dev"]));
    let fresh = ok(call(&home, &["commit", "list", "s/p", "sub"]));
    assert!(
        fresh.starts_with("(none: no Commits since the Branch was forked"),
        "{fresh}"
    );
    write(&home, "sub", "/b.txt", b"b\n");
    let rows = json::parse(&ok(call(
        &home,
        &["commit", "list", "s/p", "sub", "--json"],
    )))
    .unwrap();
    let Some(SdkValue::List(items)) = rows.get("items") else {
        panic!("{rows:?}");
    };
    assert_eq!(items.len(), 1, "{rows:?}");
    let dev = json::parse(&ok(call(&home, &["branch", "get", "s/p", "dev", "--json"]))).unwrap();
    assert_eq!(rows.get("forked_from"), dev.get("commit"), "{rows:?}");

    let fork = dev.get_text("commit").unwrap();
    let tip = items[0].get_text("commit").unwrap();
    let cursor = layerfs_home::reply::cursor::make(
        "commit.list",
        SdkValue::text(tip),
        &[
            ("branch", SdkValue::text("sub")),
            ("pin", SdkValue::text(tip)),
        ],
    );
    for (flag, position) in [("--at", fork), ("--cursor", cursor.as_str())] {
        let empty = ok(call(
            &home,
            &["commit", "list", "s/p", "sub", flag, position],
        ));
        assert!(
            empty.starts_with("(none)") && !empty.contains("its head"),
            "{empty}"
        );
    }
    std::fs::remove_dir_all(source).unwrap();
    remove_home(&home);
}

/// Added and removed empty files emit a zero-line hunk so `commit diff --with patch`
/// round-trips through `file apply --patch`, while 1-byte `"\n"` files keep a normal
/// hunk and `--with patch --detail` on an added folder stays on the metadata message
/// (issue #1577).
#[test]
fn empty_added_and_removed_files_round_trip_patch() {
    let source = tempdir("history-empty-src");
    let home = tempdir("history-empty-home");
    std::fs::write(source.join("seed.txt"), "seed\n").unwrap();
    std::fs::write(source.join("existing-empty.txt"), "").unwrap();
    std::fs::write(source.join("existing-newline.txt"), "\n").unwrap();
    ok(call(&home, &["store", "create", "s"]));
    ok(call(
        &home,
        &["project", "init", "s/p", source.to_str().unwrap()],
    ));
    ok(call(&home, &["branch", "fork", "s/p", "dev"]));
    write(&home, "dev", "/added-empty.txt", b"");
    ok(call(
        &home,
        &["file", "rm", "s/p", "dev", "/existing-empty.txt"],
    ));
    write(&home, "dev", "/added-newline.txt", b"\n");
    ok(call(
        &home,
        &["file", "rm", "s/p", "dev", "/existing-newline.txt"],
    ));
    write(&home, "dev", "/seed.txt", b"seed\nmore\n");

    let diff_out = call(&home, &["commit", "diff", "s/p", "dev", "--with", "patch"]);
    assert!(diff_out.status.success(), "{}", text(&diff_out.stderr));
    assert_eq!(text(&diff_out.stderr), "");
    let patch = text(&diff_out.stdout);
    assert!(
        patch.contains("--- /dev/null\n+++ b/added-empty.txt\n@@ -0,0 +0,0 @@\n"),
        "{patch}"
    );
    assert!(
        patch.contains("--- a/existing-empty.txt\n+++ /dev/null\n@@ -0,0 +0,0 @@\n"),
        "{patch}"
    );
    assert!(
        patch.contains("--- /dev/null\n+++ b/added-newline.txt\n@@ -0,0 +1,1 @@\n+\n"),
        "{patch}"
    );
    assert!(
        !patch.contains("+++ b/added-newline.txt\n@@ -0,0 +0,0 @@"),
        "{patch}"
    );
    assert!(
        patch.contains("--- a/existing-newline.txt\n+++ /dev/null\n@@ -1,1 +0,0 @@\n-\n"),
        "{patch}"
    );
    assert!(
        patch.contains("--- a/seed.txt\n+++ b/seed.txt\n@@ "),
        "{patch}"
    );

    // Round-trip through `file apply --patch` on a fresh fork from main.
    ok(call(&home, &["branch", "fork", "s/p", "replay", "main"]));
    ok(run_with_stdin(
        &mut bare_layerfs(&home, &["file", "apply", "s/p", "replay", "--patch", "-"]),
        patch.as_bytes(),
    ));
    let added_empty = json::parse(&ok(call(
        &home,
        &[
            "file",
            "read",
            "s/p",
            "replay",
            "/added-empty.txt",
            "--json",
        ],
    )))
    .unwrap();
    assert_eq!(added_empty.get_text("text"), Some(""));
    assert!(!call(
        &home,
        &["file", "stat", "s/p", "replay", "/existing-empty.txt"]
    )
    .status
    .success());
    let added_nl = json::parse(&ok(call(
        &home,
        &[
            "file",
            "read",
            "s/p",
            "replay",
            "/added-newline.txt",
            "--json",
        ],
    )))
    .unwrap();
    assert_eq!(added_nl.get_text("text"), Some("\n"));
    assert!(!call(
        &home,
        &["file", "stat", "s/p", "replay", "/existing-newline.txt"]
    )
    .status
    .success());
    let seed = json::parse(&ok(call(
        &home,
        &["file", "read", "s/p", "replay", "/seed.txt", "--json"],
    )))
    .unwrap();
    assert_eq!(seed.get_text("text"), Some("seed\nmore\n"));

    // `--with patch --detail` on an added directory must keep the folder/link message.
    ok(call(&home, &["file", "mkdir", "s/p", "dev", "/added-dir"]));
    let detail_out = call(
        &home,
        &[
            "commit", "diff", "s/p", "dev", "--with", "patch", "--detail",
        ],
    );
    assert!(detail_out.status.success(), "{}", text(&detail_out.stderr));
    let detail_err = text(&detail_out.stderr);
    assert!(
        detail_err.contains(
            "layerfs: no text diff for /added-dir: no lines changed (a folder, a link, or only its mode or time changed)"
        ),
        "{detail_err}"
    );
    assert!(!detail_err.contains("empty file"), "{detail_err}");

    std::fs::remove_dir_all(source).unwrap();
    remove_home(&home);
}

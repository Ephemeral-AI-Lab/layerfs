//! The read habits agents bring to the CLI: several globs to one
//! `file glob`, `grep -i` and `-n`, a `file read --limit` past 2000 lines,
//! a grep page's next command line, and the message of a publication of
//! main.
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

fn file(home: &Path, op: &str, args: &[&str], input: &[u8]) -> Output {
    let words = [&["file", op, "s/p", "dev"][..], args].concat();
    run_with_stdin(&mut bare_layerfs(home, &words), input)
}

/// The `path` of each item of a JSON answer.
fn paths(answer: &str) -> Vec<String> {
    let answer = json::parse(answer).unwrap();
    let Some(SdkValue::List(items)) = answer.get("items") else {
        panic!("no items: {answer:?}");
    };
    (items.iter())
        .map(|item| {
            item.get_text("path")
                .expect("an item has a path")
                .to_owned()
        })
        .collect()
}

fn session(label: &str) -> std::path::PathBuf {
    let source = tempdir(&format!("{label}-src"));
    std::fs::create_dir_all(source.join("docs/deep")).unwrap();
    std::fs::write(source.join("a.txt"), "Hello\nfoo bar\nFOO\n").unwrap();
    std::fs::write(source.join("docs/b.md"), "b\n").unwrap();
    std::fs::write(source.join("docs/deep/c.md"), "c\n").unwrap();
    let home = tempdir(&format!("{label}-home"));
    ok(call(&home, &["store", "create", "s"]));
    ok(call(
        &home,
        &["project", "init", "s/p", source.to_str().unwrap()],
    ));
    ok(call(&home, &["branch", "fork", "s/p", "dev"]));
    std::fs::remove_dir_all(source).unwrap();
    home
}

#[test]
fn glob_takes_several_patterns_and_a_last_folder_and_answers_entries() {
    let home = session("agent-glob");
    // each item is an entry, as `file list` answers one
    let one = ok(file(&home, "glob", &["/*.txt", "--json"], b""));
    assert_eq!(
        one,
        "{\"items\":[{\"path\":\"/a.txt\",\"type\":\"file\"}]}\n"
    );
    // several patterns, none of them starting with /
    let several = ok(file(&home, "glob", &["*.md", "*.txt", "--json"], b""));
    assert_eq!(paths(&several), ["/a.txt", "/docs/b.md", "/docs/deep/c.md"]);
    // a last word that starts with / and holds no glob character is the
    // folder; one that holds one is a pattern
    let under = ok(file(
        &home,
        "glob",
        &["*.md", "/*.txt", "/docs", "--json"],
        b"",
    ));
    assert_eq!(paths(&under), ["/docs/b.md", "/docs/deep/c.md"]);
    let globbed = ok(file(
        &home,
        "glob",
        &["/*.txt", "/docs/*.md", "--json"],
        b"",
    ));
    assert_eq!(paths(&globbed), ["/a.txt", "/docs/b.md"]);
    // a glob with a / is matched from /, with or without a leading one
    let anchored = ok(file(&home, "glob", &["docs/*", "--json"], b""));
    assert_eq!(paths(&anchored), ["/docs/b.md", "/docs/deep"]);
    // the long row adds the inode; the text view is the listing's table
    let long = ok(file(&home, "glob", &["docs", "--json", "--detail"], b""));
    let long = json::parse(&long).unwrap();
    let Some(SdkValue::List(items)) = long.get("items") else {
        panic!("{long:?}");
    };
    assert_eq!(items[0].get_text("type"), Some("dir"));
    assert!(items[0].get_int("inode").is_some(), "{long:?}");
    let table = ok(file(&home, "glob", &["*.md", "/*.txt"], b""));
    assert!(table.starts_with("PATH"), "{table}");
    assert!(table.contains("/docs/deep/c.md  file"), "{table}");
    // extra globs given both ways are refused before any call
    let both = file(
        &home,
        "glob",
        &["*.md", "*.txt", "--patterns", "[\"*.rs\"]"],
        b"",
    );
    assert_eq!(both.status.code(), Some(2));
    assert!(
        text(&both.stderr).contains("not both"),
        "{}",
        text(&both.stderr)
    );
    remove_home(&home);
}

#[test]
fn grep_takes_i_and_n_and_read_takes_a_limit_past_2000() {
    let home = session("agent-grep");
    let folded = ok(file(&home, "grep", &["foo", "/a.txt", "-i"], b""));
    assert_eq!(folded, "/a.txt:2:foo bar\n/a.txt:3:FOO\n");
    let long = ok(file(
        &home,
        "grep",
        &["foo", "/a.txt", "--ignore-case"],
        b"",
    ));
    assert_eq!(long, folded);
    // every match answers its line already: -n changes nothing
    let numbered = ok(file(&home, "grep", &["foo", "/a.txt", "-n", "-i"], b""));
    assert_eq!(numbered, folded);
    let plain = ok(file(&home, "grep", &["foo", "/a.txt", "-n"], b""));
    assert_eq!(plain, "/a.txt:2:foo bar\n");
    // the next page keeps a pattern that reads `--cursor` with `_` as `-`
    // (#1642): only an option name is read that way
    ok(file(&home, "write", &["/u.txt"], b"__cursor\n__cursor\n"));
    let page = file(&home, "grep", &["__cursor", "/u.txt", "--limit", "1"], b"");
    let more = "more: layerfs file grep s/p dev __cursor /u.txt --limit 1 --cursor ";
    assert!(
        text(&page.stderr).starts_with(more),
        "{}",
        text(&page.stderr)
    );

    let many = "x\n".repeat(5000);
    ok(file(&home, "write", &["/many"], many.as_bytes()));
    let read = ok(file(
        &home,
        "read",
        &["/many", "--limit", "4500", "--json"],
        b"",
    ));
    let read = json::parse(&read).unwrap();
    assert_eq!(read.get_text("text").unwrap().lines().count(), 4500);
    assert_eq!(read.get_int("next_line"), Some(4501));
    let none = file(&home, "read", &["/many", "--limit", "0"], b"");
    assert_eq!(none.status.code(), Some(125));
    assert!(text(&none.stderr).contains("`limit` is 1 or more"));
    remove_home(&home);
}

#[test]
fn a_publication_shows_the_message_of_the_commit_it_published() {
    let home = session("agent-publish");
    ok(file(
        &home,
        "write",
        &["/n.txt", "-m", "corpus: 12 files"],
        b"n\n",
    ));
    let published = ok(call(&home, &["branch", "publish", "s/p", "dev", "--json"]));
    let published = json::parse(&published).unwrap();
    let layer = published.get_text("commit").unwrap();
    let got = ok(call(&home, &["commit", "get", "s/p", layer, "--json"]));
    let got = json::parse(&got).unwrap();
    assert_eq!(got.get_text("branch"), Some("main"));
    assert_eq!(got.get_text("message"), Some("corpus: 12 files"));
    // the tree is in the short form too
    assert_eq!(got.get_text("root").map(str::len), Some(64), "{got:?}");
    let listed = ok(call(&home, &["commit", "list", "s/p", "main"]));
    assert!(listed.contains(": corpus: 12 files"), "{listed}");
    remove_home(&home);
}

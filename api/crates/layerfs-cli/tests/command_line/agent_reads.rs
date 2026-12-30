//! The read habits agents bring to the CLI: several globs to one
//! `file glob`, `grep -i` and `-n`, a `file read --limit` past 2000 lines,
//! a grep page's next command line, and the message of a publication of
//! main.
#[cfg(unix)]
use crate::common::LAYERFS;
use crate::common::{bare_layerfs, remove_home, run, run_with_stdin, tempdir, text};
#[cfg(unix)]
use layerfs_cli::view::quote;
use layerfs_home::json;
use layerfs_protocol::sdk::SdkValue;
use std::path::Path;
use std::process::Output;
#[cfg(unix)]
use std::process::{Command, Stdio};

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

#[cfg(unix)]
#[test]
fn more_line_handles_double_dash_on_file_and_paged_calls() {
    let home = session("agent-more-ddash");
    ok(file(&home, "write", &["/many.txt"], b"1\n2\n3\n4\n"));
    ok(file(&home, "write", &["/dash.txt"], b"-x\n-x\n--\n--\n"));
    let run_more = |err: &str| {
        let rest = err
            .trim_end()
            .strip_prefix("more: layerfs ")
            .unwrap_or_else(|| panic!("missing more line: {err:?}"));
        let mut command = Command::new("/bin/sh");
        command
            .arg("-c")
            .arg(format!("{} {rest}", quote(LAYERFS)))
            .env("LAYERFS_ROOT", crate::root::root_of(&home))
            .env_remove("LAYERFS_LOGS")
            .env_remove("LAYERFS_LOGS_TAG")
            .stdin(Stdio::null());
        let out = run(&mut command);
        (out.status.code(), text(&out.stdout), text(&out.stderr))
    };

    // trailing `--` on `file read` must not turn continuation options into positionals (#1675)
    let page = file(&home, "read", &["/many.txt", "--limit", "2", "--"], b"");
    assert_eq!(page.status.code(), Some(0), "{}", text(&page.stderr));
    assert_eq!(text(&page.stdout), "     1\t1\n     2\t2\n");
    let err = text(&page.stderr);
    assert!(
        err.starts_with("more: layerfs file read s/p dev /many.txt --limit 2 --at ")
            && err.ends_with(" --line 3\n"),
        "{err:?}"
    );
    assert_eq!(
        run_more(&err),
        (Some(0), "     3\t3\n     4\t4\n".to_owned(), String::new())
    );

    // non-trailing `--` stays attached to its literal word while trailing `--` is dropped
    for (pattern, first, second) in [
        ("-x", "/dash.txt:1:-x\n", "/dash.txt:2:-x\n"),
        ("--", "/dash.txt:3:--\n", "/dash.txt:4:--\n"),
    ] {
        let page = file(
            &home,
            "grep",
            &["--", pattern, "/dash.txt", "--limit", "1", "--"],
            b"",
        );
        assert_eq!(page.status.code(), Some(0), "{}", text(&page.stderr));
        assert_eq!(text(&page.stdout), first);
        let err = text(&page.stderr);
        let prefix =
            format!("more: layerfs file grep s/p dev -- {pattern} /dash.txt --limit 1 --cursor ");
        assert!(
            err.starts_with(&prefix) && !err.ends_with(" --\n"),
            "{err:?}"
        );
        assert_eq!(run_more(&err), (Some(0), second.to_owned(), String::new()));
    }

    // `--` as an option's value stays intact; a trailing `--` after it is still dropped
    for args in [
        &["/many.txt", "--limit", "2", "--caller", "--"][..],
        &["/many.txt", "--limit", "2", "--caller", "--", "--"][..],
    ] {
        let page = file(&home, "read", args, b"");
        assert_eq!(
            page.status.code(),
            Some(0),
            "{args:?}: {}",
            text(&page.stderr)
        );
        let err = text(&page.stderr);
        assert!(
            err.starts_with(
                "more: layerfs file read s/p dev /many.txt --limit 2 --caller -- --at "
            ) && err.ends_with(" --line 3\n"),
            "{args:?}: {err:?}"
        );
        assert_eq!(
            run_more(&err),
            (Some(0), "     3\t3\n     4\t4\n".to_owned(), String::new())
        );
    }

    // non-`file` paginated calls place continuation options before a trailing `--`
    let page = call(&home, &["branch", "list", "s/p", "--limit", "1", "--"]);
    assert_eq!(page.status.code(), Some(0), "{}", text(&page.stderr));
    let page1 = text(&page.stdout);
    let err = text(&page.stderr);
    assert!(
        err.starts_with("more: layerfs branch list s/p --limit 1 --cursor ")
            && err.ends_with(" --\n"),
        "{err:?}"
    );
    let (code, next_out, next_err) = run_more(&err);
    assert_eq!((code, next_err.as_str()), (Some(0), ""), "{next_out}");
    let both = format!("{page1}{next_out}");
    assert!(
        both.contains("dev") && both.contains("main") && page1 != next_out,
        "{both}"
    );

    remove_home(&home);
}

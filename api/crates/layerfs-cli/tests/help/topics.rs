//! Help and the wrong command line: every family, argument and option of
//! the table has its words and every call an example (`layerfs_api::guide`);
//! `layerfs <family> --help` lists the family's calls; a call's help shows
//! its arguments, options, answer and example; a wrong command line names
//! what is wrong and shows the call's usage line.
use crate::common;
use common::{layerfs, run, tempdir, text};
use layerfs_api::{guide, Kind};

#[test]
fn every_family_argument_and_option_has_its_words_and_every_call_an_example() {
    let mut missing = Vec::new();
    for family in layerfs_api::families() {
        if guide::family(family.name).is_none() {
            missing.push(format!("family {}", family.name));
        }
    }
    for call in layerfs_api::calls() {
        let name = call.name();
        let shown = (call.args.iter().chain(call.options))
            .filter(|arg| arg.kind != Kind::Function || arg.name == "on_progress");
        for arg in shown {
            if guide::arg(&name, arg.name).is_none() {
                missing.push(format!("{name} {}", arg.name));
            }
        }
        let shell = format!("layerfs {} {}", call.family, call.call.replace('_', "-"));
        match guide::example(&name) {
            Some(example) if example.contains(&shell) => {}
            other => missing.push(format!("{name} example {other:?}")),
        }
    }
    assert!(missing.is_empty(), "{missing:#?}");
}

#[test]
fn a_file_calls_guards_say_a_later_commit_merges_and_strict_calls_do_not() {
    // #1306: a file call checks its guards when it starts; a Commit that
    // lands later merges. branch publish and workspace commit stay strict.
    let later = "a Commit that lands later merges, and refuses Conflict only where it cannot";
    for call in ["write", "edit", "rm", "mkdir", "mv", "cp", "apply"] {
        let words = guide::arg(&format!("file.{call}"), "expected").unwrap_or("");
        assert!(
            words.contains("when the call starts"),
            "file.{call}: {words}"
        );
        assert!(words.contains(later), "file.{call}: {words}");
        if call != "mkdir" {
            let words = guide::arg(&format!("file.{call}"), "unchanged_since").unwrap_or("");
            assert!(
                words.contains("the head the call starts on"),
                "file.{call}: {words}"
            );
            assert!(words.contains(later), "file.{call}: {words}");
        }
    }
    let create = guide::arg("file.write", "create").unwrap_or("");
    assert!(create.contains("when the call starts"), "{create}");
    assert!(
        create.contains("unless it holds the same bytes"),
        "{create}"
    );
    for call in ["branch.publish", "workspace.commit"] {
        let words = guide::arg(call, "expected").unwrap_or("");
        assert!(!words.contains("merges"), "{call}: {words}");
    }
}

#[test]
fn help_reads_at_every_level() {
    let home = tempdir("help-levels");
    // the top: concepts, a first session, the families, the options
    let out = run(&mut layerfs(&home, &["help"]));
    assert_eq!(out.status.code(), Some(0));
    let top = text(&out.stdout);
    for part in ["Concepts", "Get started", "Run commands", "--text, --json"] {
        assert!(top.contains(part), "{part}: {top}");
    }
    for family in layerfs_api::families() {
        assert!(
            top.contains(&format!("  {} ", family.name)),
            "{}",
            family.name
        );
    }
    // a family, by `help` and by `--help`/`-h` after it
    for words in [&["help", "file"][..], &["file", "--help"], &["file", "-h"]] {
        let out = run(&mut layerfs(&home, words));
        assert_eq!(out.status.code(), Some(0), "{words:?}");
        let listed = text(&out.stdout);
        assert!(listed.starts_with("file: "), "{listed}");
        assert!(listed.contains("  blame  "), "{listed}");
    }
    // a call: usage, arguments, options, answer, example
    let out = run(&mut layerfs(&home, &["file", "read", "--help"]));
    assert_eq!(out.status.code(), Some(0));
    let call = text(&out.stdout);
    assert!(
        call.starts_with("layerfs file read <project> <branch> <path>"),
        "{call}"
    );
    for part in [
        "Arguments",
        "  <path>  ",
        "Options",
        "--at C",
        "Answers",
        "Example",
    ] {
        assert!(call.contains(part), "{part}: {call}");
    }
    let _ = std::fs::remove_dir_all(home);
}

#[test]
fn a_wrong_command_line_names_what_is_wrong_and_shows_the_usage() {
    let home = tempdir("help-wrong");
    let wrong = |words: &[&str]| {
        let out = run(&mut layerfs(&home, words));
        assert_eq!(out.status.code(), Some(2), "{words:?}");
        assert!(out.stdout.is_empty(), "{words:?}");
        text(&out.stderr)
    };
    let err = wrong(&["file", "list", "shop/web", "main"]);
    assert!(
        err.starts_with("layerfs: file list is missing <path>\n"),
        "{err}"
    );
    assert!(
        err.contains("\nusage: layerfs file list <project> <branch> <path> "),
        "{err}"
    );
    assert!(err.contains("`layerfs help file list` for more"), "{err}");
    let err = wrong(&["file", "stat", "shop/web", "main", "/a", "/b"]);
    assert!(
        err.contains("takes 3 arguments; `/b` is one too many"),
        "{err}"
    );
    // too many positionals are the mistake even when an option follows them
    let err = wrong(&["file", "stat", "shop/web", "main", "/a", "/b", "--bogus"]);
    assert!(
        err.starts_with("layerfs: file stat takes 3 arguments; `/b --bogus` are too many\n"),
        "{err}"
    );
    // an unquoted command line is named quoted, with or without an option
    // among its words (#1204)
    let err = wrong(&["workspace", "exec", "host:x", "git", "status"]);
    assert!(
        err.starts_with(
            "layerfs: workspace exec takes 2 arguments; `status` is one too many; \
             quote the command line as one word: 'git status'\n"
        ),
        "{err}"
    );
    let err = wrong(&["workspace", "exec", "host:x", "git", "status", "--short"]);
    assert!(
        err.starts_with(
            "layerfs: workspace exec takes 2 arguments; `status --short` are too many; \
             quote the command line as one word: 'git status --short'\n"
        ),
        "{err}"
    );
    // an option before the family: the same words, options after the call
    let err = wrong(&["--caller", "me", "machine", "list"]);
    assert_eq!(
        err,
        "layerfs: no command `--caller`; options go after the call: \
         `layerfs machine list --caller me`\n"
    );
    let err = wrong(&["--json", "nothing"]);
    assert!(
        err.starts_with(
            "layerfs: no command `--json`; options go after the call: `layerfs <family> <call>"
        ),
        "{err}"
    );
    let _ = std::fs::remove_dir_all(home);
}

/// Text is the default even on a pipe; --text is a no-op.
#[test]
fn a_pipe_gets_text_unless_json_is_requested() {
    let home = tempdir("help-forms");
    let default = run(&mut crate::common::bare_layerfs(&home, &["home", "get"]));
    let text_form = run(&mut layerfs(&home, &["home", "get", "--text"]));
    assert_eq!(default.stdout, text_form.stdout);
    let out = run(&mut layerfs(&home, &["home", "get", "--json", "--text"]));
    assert!(
        text(&out.stdout).starts_with("{\"home\":"),
        "{}",
        text(&out.stdout)
    );
    let out = run(&mut layerfs(&home, &["home", "get", "--text"]));
    assert!(
        text(&out.stdout).starts_with("home "),
        "{}",
        text(&out.stdout)
    );
    let refused = |extra: &[&str]| {
        let mut words = vec!["home", "log", "--limit", "0"];
        words.extend(extra);
        let out = run(&mut layerfs(&home, &words));
        assert_eq!(out.status.code(), Some(125));
        text(&out.stderr)
    };
    assert!(refused(&[]).starts_with("{\"error\":\"InvalidInput\""));
    let err = refused(&["--text"]);
    assert!(
        err.starts_with("error: home.log: `limit` is 1 to "),
        "{err}"
    );
    assert!(err.trim_end().ends_with("(InvalidInput)"), "{err}");
    let _ = std::fs::remove_dir_all(home);
}

/// `file apply --help` shows both input forms, each with an example, and
/// the writes show their path guards.
#[test]
fn file_apply_help_shows_both_inputs_and_writes_their_guards() {
    let home = tempdir("help-apply");
    let out = run(&mut layerfs(&home, &["file", "apply", "--help"]));
    assert_eq!(out.status.code(), Some(0));
    let help = text(&out.stdout);
    for part in [
        "[--patch [<file>|-]] [--from <file>]",
        "Input",
        "a unified diff, with --patch",
        "    --- a/src/app.js",
        "    +++ b/src/app.js",
        "a JSON list of changes, without --patch",
        r#"[{"op":"edit","path":"/src/app.js","old_string":"80","new_string":"8080"},"#,
        "--unchanged-since C",
        "--patch -m",
    ] {
        assert!(help.contains(part), "{part}: {help}");
    }
    let out = run(&mut layerfs(&home, &["file", "write", "--help"]));
    let help = text(&out.stdout);
    for part in [
        "[--create]",
        "[--unchanged-since C]",
        "write only a new file",
    ] {
        assert!(help.contains(part), "{part}: {help}");
    }
    for call in ["edit", "rm", "mv", "cp"] {
        let out = run(&mut layerfs(&home, &["file", call, "--help"]));
        let usage = text(&out.stdout);
        assert!(usage.contains("[--unchanged-since C]"), "{call}: {usage}");
        assert!(!usage.contains("--create"), "{call}: {usage}");
    }
    let _ = std::fs::remove_dir_all(home);
}

//! The controller travels on a pipe. An option file must never be opened
//! and syntax diagnostics must never echo a value.
#![cfg(windows)]

use layerfs_api::find;
use layerfs_cli::parse::parse;
use std::fs;
use std::io::{Cursor, Write};
use std::path::PathBuf;

// The test binary can run on another host without a source checkout.
fn message_file(tag: &str) -> PathBuf {
    let dir = std::env::var_os("LAYERFS_TEST_TMPDIR")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let pid = std::process::id();
    let path = dir.join(format!("layerfs-controller-{tag}-{pid}.txt"));
    fs::File::create_new(&path)
        .unwrap()
        .write_all(include_bytes!("../Cargo.toml"))
        .unwrap();
    path
}

fn words(flags: &[&str]) -> Vec<String> {
    std::iter::once(format!("host:{}", "17".repeat(32)))
        .chain(flags.iter().map(|s| (*s).to_owned()))
        .collect()
}

#[test]
fn private_envelope_uses_stdin_once() {
    let call = find("workspace.status").unwrap();
    let json = "{\n  \"client\": \"private-marker\"\n}";
    let mut input = Cursor::new(format!("{json}\r\n").into_bytes());
    let result = parse(call, &words(&["--controller-stdin"]), &mut input)
        .unwrap_or_else(|e| panic!("unexpected usage: {}", e.0));
    assert_eq!(result.args.get_text("controller"), Some(json));
    assert_eq!(input.position(), input.get_ref().len() as u64);
}

#[test]
fn refuse_option_files_and_inline_credentials_without_reading() {
    let call = find("workspace.status").unwrap();
    for flags in [
        &["--controller-from", "private-marker"][..],
        &["--controller-from=private-marker"],
        &["--controller_from", "private-marker"],
        &["--controller", "private-marker"],
        &["--controller=private-marker"],
        &["--controller-stdin=private-marker"],
        &["--controller-stdin", "--controller-stdin"],
    ] {
        let mut input = Cursor::new(b"unread");
        let failure = parse(call, &words(flags), &mut input)
            .err()
            .expect("refuse before dispatch");
        assert!(!failure.0.contains("private-marker"));
        assert!(!failure.0.contains("cannot read"));
        assert!(failure.0.contains("--controller-stdin"));
        assert_eq!(input.position(), 0);
    }
}

#[test]
fn message_file_remains_available_alongside_controller_stdin() {
    let call = find("workspace.commit").unwrap();
    let fixture = message_file("read");
    let mut input = Cursor::new(b"credential");
    let parsed = parse(
        call,
        &words(&[
            "--message-from",
            fixture.to_str().unwrap(),
            "--controller-stdin",
        ]),
        &mut input,
    )
    .unwrap_or_else(|e| panic!("unexpected usage: {}", e.0));
    assert_eq!(
        parsed.args.get_text("message"),
        Some(fs::read_to_string(&fixture).unwrap().as_str())
    );
    assert_eq!(parsed.args.get_text("controller"), Some("credential"));
    fs::remove_file(fixture).unwrap();
}

#[test]
fn commit_accepts_only_one_message_before_reading_the_controller() {
    let call = find("workspace.commit").unwrap();
    let fixture = message_file("duplicate");
    let file = fixture.to_str().unwrap();
    for flags in [
        &["--message", "one", "--message-from", file][..],
        &["--message-from", file, "-m", "two"],
        &["--message_from", file, "--message=two"],
        &["--message-from", file, "--message_from", file],
        &["-m", "one", "--message-from", "file-that-must-not-open"],
    ] {
        let mut args = words(&["--controller-stdin"]);
        args.extend(flags.iter().map(|s| s.to_string()));
        let mut input = Cursor::new(b"unread");
        let failure = parse(call, &args, &mut input)
            .err()
            .expect("reject conflicting message sources");
        assert!(failure.0.contains("--message is given more than once"));
        assert_eq!(input.position(), 0);
    }
    fs::remove_file(fixture).unwrap();
}

#[test]
fn local_controller_never_reads_stdin_without_a_private_option() {
    for command in ["status", "unmount", "commit"] {
        let call = find(&format!("workspace.{command}")).unwrap();
        let mut input = Cursor::new(b"unread");
        let parsed = parse(call, &words(&[]), &mut input)
            .unwrap_or_else(|error| panic!("unexpected usage: {}", error.0));
        assert_eq!(input.position(), 0);
        assert!(parsed.args.get("controller").is_none());
        assert!(parsed.args.get("flush_files").is_none());
    }
}

#[test]
fn only_one_stdin_for_a_live_windows_commit() {
    let call = find("workspace.commit").unwrap();
    let mut input = Cursor::new(b"[\"notes.txt\"]\r\n");
    let parsed = parse(call, &words(&["--flush-files-stdin"]), &mut input)
        .unwrap_or_else(|error| panic!("unexpected usage: {}", error.0));
    assert_eq!(
        parsed.args.get_text("flush_files"),
        Some(r#"["notes.txt"]"#)
    );
    assert!(parsed.args.get("controller").is_none());
    assert_eq!(input.position(), input.get_ref().len() as u64);
    for flags in [
        &["--controller-stdin", "--flush-files-stdin"][..],
        &["--flush-files-stdin", "--controller-stdin"],
        &["--flush-files-stdin", "--flush-files-stdin"],
        &["--flush-files", "private-marker"],
        &["--flush-files=private-marker"],
        &["--flush_files_from", "private-marker"],
        &["--flush-files-from=private-marker"],
        &["--flush-files-stdin=private-marker"],
    ] {
        let mut input = Cursor::new(b"unread");
        let err = parse(call, &words(flags), &mut input)
            .err()
            .expect("reject conflicting private inputs");
        assert_eq!(input.position(), 0);
        assert!(!err.0.contains("private-marker"));
        assert!(!err.0.contains("cannot read"));
    }
}

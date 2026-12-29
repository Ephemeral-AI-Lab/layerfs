//! The controller travels on a pipe. An option file must never be opened
//! and syntax diagnostics must never echo a value.
#![cfg(windows)]

use layerfs_api::find;
use layerfs_cli::parse::parse;
use std::io::Cursor;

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
        &[],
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
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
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
        Some(std::fs::read_to_string(fixture).unwrap().as_str())
    );
    assert_eq!(parsed.args.get_text("controller"), Some("credential"));
}

#[test]
fn commit_accepts_only_one_message_before_reading_the_controller() {
    let call = find("workspace.commit").unwrap();
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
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
}

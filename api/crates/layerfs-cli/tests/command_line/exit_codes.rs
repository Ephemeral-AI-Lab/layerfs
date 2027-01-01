//! What each kind of outcome exits with, and how stdin, `--from` and `--`
//! are read: exit 2 is a wrong command line (nothing called), 125 is a
//! call LayerFS refused (the library answered), 0 is a call that was made.
//! None of these needs a Store: a call on a Store that does not exist is
//! refused `NoSuchStore` only after its arguments were read, which tells
//! it from a usage error.
use crate::common;
use common::{layerfs, run, run_with_stdin, tempdir, text};
use std::path::Path;

fn code(home: &Path, words: &[&str]) -> (Option<i32>, String, String) {
    let out = run(&mut layerfs(home, words));
    (out.status.code(), text(&out.stdout), text(&out.stderr))
}

#[test]
fn usage_error_refusal_and_success_have_their_own_codes() {
    let home = tempdir("codes");
    let (c, out, err) = code(&home, &["store", "list"]);
    assert_eq!((c, err.as_str()), (Some(0), ""), "{out}");
    assert!(out.starts_with('{') && out.ends_with("}\n"), "{out}");
    // the command line is wrong: exit 2, a line on stderr, nothing on stdout
    for words in [
        &["store", "get"][..],
        &["store", "list", "--bogus"],
        &["nope", "x"],
        &["store", "nope"],
    ] {
        let (c, out, err) = code(&home, words);
        assert_eq!(c, Some(2), "{words:?}: {err}");
        assert!(out.is_empty() && err.starts_with("layerfs: "), "{words:?}");
    }
    // so is a call that was removed: it is named, and nothing runs
    let (c, out, err) = code(&home, &["project", "remove", "shop/api"]);
    assert_eq!((c, out.as_str()), (Some(2), ""), "{err}");
    assert!(err.contains("no call `project remove`"), "{err}");
    assert!(!home.join("store").exists(), "no call reached a home");
    // the library refused: exit 125, a JSON refusal on stderr
    let (c, out, err) = code(&home, &["store", "get", "nope"]);
    assert_eq!(c, Some(125));
    assert!(out.is_empty(), "{out}");
    // one line: `error`, one of the public codes, then the message
    assert_eq!(
        err,
        "{\"error\":\"NotFound\",\"message\":\"no Store named nope\"}\n"
    );
    // the long form adds `fix` and `detail`, null when there is none
    let (c, _, err) = code(&home, &["store", "get", "nope", "--detail"]);
    assert_eq!(c, Some(125));
    assert!(err.ends_with("\"fix\":null,\"detail\":null}\n"), "{err}");
    // a code the library raises under its own name leaves under its public
    // one; the long form keeps the raised one
    let words = ["file", "read", "nope/p", "main", "/a", "--detail"];
    let (c, _, err) = code(&home, &words);
    assert_eq!(c, Some(125));
    assert!(err.starts_with(r#"{"error":"NotFound","#), "{err}");
    assert!(err.contains(r#""detail":{"code":"NoSuchStore"}"#), "{err}");
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn doctor_help_is_help_and_help_exits_0() {
    let home = tempdir("doctor-help");
    for words in [
        &["home", "doctor", "--help"][..],
        &["home", "doctor", "-h"],
        &["help", "home", "doctor"],
    ] {
        let (c, out, err) = code(&home, words);
        assert_eq!(c, Some(0), "{words:?}: {err}");
        assert!(
            out.starts_with("layerfs home doctor [--full] [--progress] [--fail-on never|error|warning|not_checked]\n"),
            "{out}"
        );
        assert!(err.is_empty(), "{err}");
    }
    // a flag it does not take is still a wrong command line
    assert_eq!(code(&home, &["home", "doctor", "--all"]).0, Some(2));
    assert!(!home.join("store").exists(), "help made no home");
    let (c, out, _) = code(&home, &["--version"]);
    assert_eq!(c, Some(0));
    assert!(out.starts_with("layerfs "), "{out}");
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn double_dash_makes_every_later_word_a_positional() {
    let home = tempdir("dashdash");
    let (c, _, err) = code(&home, &["store", "get", "--weird"]);
    assert_eq!(c, Some(2), "an option the call does not have: {err}");
    let (c, _, err) = code(&home, &["store", "get", "--", "--weird"]);
    assert_eq!(c, Some(125), "a Store name that is not found: {err}");
    assert!(err.contains("--weird"), "{err}");
    // a lone `-` is a positional too, with or without `--`
    assert_eq!(code(&home, &["store", "get", "-"]).0, Some(125));
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn stdin_and_from_feed_the_content_and_json_positionals() {
    let home = tempdir("stdin");
    let call = ["file", "apply", "s/p", "dev"];
    let json = br#"[{"op":"write","path":"/a","content":"x"}]"#;
    // valid JSON on stdin is read and the call made: refused, no such Store
    let out = run_with_stdin(&mut layerfs(&home, &call), json);
    assert_eq!(out.status.code(), Some(125), "{}", text(&out.stderr));
    assert!(text(&out.stderr).contains("no Store named s"));
    // JSON that is not JSON, or not UTF-8, is a wrong command line
    let out = run_with_stdin(&mut layerfs(&home, &call), b"{x");
    assert_eq!(out.status.code(), Some(2), "{}", text(&out.stderr));
    let out = run_with_stdin(&mut layerfs(&home, &call), b"\xff");
    assert_eq!(out.status.code(), Some(2), "{}", text(&out.stderr));
    assert!(text(&out.stderr).contains("not UTF-8"), "{:?}", out.stderr);
    // empty or closed stdin is empty input, not a failure to read
    let (c, _, err) = code(&home, &call);
    assert_eq!(c, Some(2), "empty is not JSON: {err}");
    // --from reads a file, and stdin is then not read. It is a file too: the
    // call can end before a pipe is written.
    let file = home.join("changes.json");
    std::fs::write(&file, json).unwrap();
    let unread = home.join("unread.json");
    std::fs::write(&unread, b"{x").unwrap();
    let words = [&call[..], &["--from", file.to_str().unwrap()]].concat();
    let out = run(layerfs(&home, &words).stdin(std::fs::File::open(&unread).unwrap()));
    assert_eq!(out.status.code(), Some(125), "{}", text(&out.stderr));
    assert!(text(&out.stderr).contains("no Store named s"));
    // a file that cannot be read is a wrong command line
    let missing = home.join("missing.json");
    let words = [&call[..], &["--from", missing.to_str().unwrap()]].concat();
    let (c, _, err) = code(&home, &words);
    assert_eq!(c, Some(2), "{err}");
    assert!(err.contains("cannot read"), "{err}");
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn binary_stdin_is_content_and_never_a_usage_error() {
    let home = tempdir("binary");
    let call = ["file", "write", "s/p", "dev", "/b.bin"];
    for bytes in [&b"\xff\xfe\x00z"[..], b"", b"plain\n"] {
        let out = run_with_stdin(&mut layerfs(&home, &call), bytes);
        assert_eq!(out.status.code(), Some(125), "{bytes:?}: {:?}", out.stderr);
        assert!(text(&out.stderr).contains("no Store named s"), "{bytes:?}");
    }
    std::fs::remove_dir_all(home).unwrap();
}

/// `--with` may be given more than once and its sections add up; any other
/// option given twice is a usage error (exit 2) naming it, never the
/// library's `unknown argument` (RF re-check N-F).
#[test]
fn a_repeated_option_is_a_usage_error_except_with() {
    let home = tempdir("repeat");
    assert_eq!(code(&home, &["home", "init"]).0, Some(0));
    let (c, out, err) = code(
        &home,
        &["home", "get", "--with", "tree", "--with", "platforms"],
    );
    assert_eq!(c, Some(0), "{err}");
    assert!(
        out.contains("\"tree\":") && out.contains("\"platforms\":"),
        "{out}"
    );
    for (words, flag) in [
        (&["store", "list", "--detail", "--detail"][..], "--detail"),
        (&["home", "log", "--limit", "1", "--limit", "2"], "--limit"),
        (&["store", "list", "--text", "--text"], "--text"),
    ] {
        let (c, out, err) = code(&home, words);
        assert_eq!(c, Some(2), "{words:?}: {err}");
        assert!(out.is_empty(), "{out}");
        assert!(
            err.contains(&format!("{flag} is given more than once")),
            "{words:?}: {err}"
        );
    }
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn from_option_cannot_duplicate_an_inline_option_or_positional() {
    let home = tempdir("repeat-from");
    let file = home.join("val.txt");
    std::fs::write(&file, "/other.txt").unwrap();
    let val = file.to_str().unwrap();

    for (words, flag) in [
        (
            &[
                "file",
                "write",
                "s/p",
                "dev",
                "/a.txt",
                "-m",
                "inline",
                "--message-from",
                val,
                "--from",
                val,
            ][..],
            "--message",
        ),
        (
            &[
                "file",
                "write",
                "s/p",
                "dev",
                "/a.txt",
                "--message-from",
                val,
                "-m",
                "inline",
                "--from",
                val,
            ][..],
            "--message",
        ),
        (
            &[
                "file",
                "write",
                "s/p",
                "dev",
                "/a.txt",
                "--message",
                "inline",
                "--message-from",
                val,
                "--from",
                val,
            ][..],
            "--message",
        ),
        (
            &[
                "file",
                "write",
                "s/p",
                "dev",
                "/a.txt",
                "--message-from",
                val,
                "--message-from",
                val,
                "--from",
                val,
            ][..],
            "--message",
        ),
        (
            &[
                "file",
                "grep",
                "s/p",
                "dev",
                "pat",
                "--cursor",
                "abc",
                "--cursor-from",
                val,
            ][..],
            "--cursor",
        ),
        (
            &[
                "branch",
                "list",
                "s/p",
                "--exclude_prefix=a",
                "--exclude-prefix-from",
                val,
            ][..],
            "--exclude-prefix",
        ),
        (
            &[
                "branch",
                "list",
                "s/p",
                "--exclude-prefix-from",
                val,
                "--exclude_prefix=a",
            ][..],
            "--exclude-prefix",
        ),
        (
            &[
                "branch",
                "list",
                "s/p",
                "--exclude_prefix=a",
                "--exclude-prefix=b",
            ][..],
            "--exclude-prefix",
        ),
        (
            &[
                "file",
                "grep",
                "s/p",
                "dev",
                "pat",
                "--path-from",
                val,
                "--path-from",
                val,
            ][..],
            "--path-from",
        ),
    ] {
        let (c, out, err) = code(&home, words);
        assert_eq!(c, Some(2), "{words:?}: {err}");
        assert!(out.is_empty(), "{out}");
        assert!(
            err.contains(&format!("{flag} is given more than once")),
            "{words:?}: {err}"
        );
    }

    let (c, out, err) = code(
        &home,
        &[
            "file",
            "grep",
            "s/p",
            "dev",
            "pat",
            "/a.txt",
            "--path-from",
            val,
        ],
    );
    assert_eq!(c, Some(2), "{err}");
    assert!(out.is_empty(), "{out}");
    assert!(
        err.contains("give `path` positionally or with --path-from, not both"),
        "{err}"
    );

    // Repeating text options still allow mixing inline and --<opt>-from values.
    let (c, _, err) = code(
        &home,
        &[
            "file",
            "edit",
            "s/p",
            "dev",
            "/a.txt",
            "--old-string",
            "a",
            "--old-string-from",
            val,
            "--new-string",
            "b",
            "--new-string-from",
            val,
        ],
    );
    assert_eq!(c, Some(125), "{err}");
    assert!(err.contains("no Store named s"), "{err}");

    std::fs::remove_dir_all(home).unwrap();
}

#[cfg(feature = "machine")]
#[test]
fn a_stopped_call_exits_130() {
    use layerfs_api::home::{paths, write_record};
    use layerfs_api::worker::{read_frame, write_frame, PROTOCOL};
    use layerfs_protocol::sdk::SdkValue;
    use std::net::TcpListener;
    use std::time::Duration;

    let home = tempdir("stopped-130");
    assert_eq!(code(&home, &["home", "init"]).0, Some(0));
    assert_eq!(code(&home, &["store", "create", "shop"]).0, Some(0));

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let t = SdkValue::text;
    write_record(
        &paths::machine_record(&home, "box"),
        &SdkValue::map([
            ("name", t("box")),
            ("platform", t("lima")),
            ("vm_name", t("layerfs-00000000-box")),
        ]),
    )
    .unwrap();
    write_record(
        &paths::worker_record(&home, "box"),
        &SdkValue::map([
            ("address", SdkValue::Text(address.to_string())),
            ("secret", t("k")),
        ]),
    )
    .unwrap();
    let store_path = paths::store_record(&home, "shop");
    let record = layerfs_api::home::read_record(&store_path)
        .unwrap()
        .unwrap();
    write_record(
        &store_path,
        &layerfs_api::home::with_field(record, "machine", t("box")),
    )
    .unwrap();

    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        assert!(read_frame(&mut stream).unwrap().is_some());
        write_frame(
            &mut stream,
            &SdkValue::map([
                ("ready", SdkValue::Bool(true)),
                ("protocol", SdkValue::Int(PROTOCOL)),
                ("bundle", SdkValue::Null),
            ]),
        )
        .unwrap();
        assert!(read_frame(&mut stream).unwrap().is_some());
        write_frame(
            &mut stream,
            &SdkValue::map([(
                "refused",
                SdkValue::map([
                    ("code", t("Stopped")),
                    ("message", t("stopped in mark")),
                    (
                        "detail",
                        SdkValue::map([
                            ("phase", t("mark")),
                            ("committed", SdkValue::Bool(false)),
                            ("where", SdkValue::Null),
                        ]),
                    ),
                ]),
            )]),
        )
        .unwrap();
    });

    let (c, out, err) = code(&home, &["store", "compact", "shop", "--detail"]);
    server.join().unwrap();
    assert_eq!(c, Some(130), "out={out} err={err}");
    assert!(out.is_empty(), "{out}");
    assert_eq!(
        err.trim(),
        r#"{"error":"Stopped","message":"stopped in mark","fix":null,"detail":{"phase":"mark","committed":false,"where":null}}"#
    );
    std::fs::remove_dir_all(home).unwrap();
}

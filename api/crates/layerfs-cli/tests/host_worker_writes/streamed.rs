//! S2.2: CLI file writes through the host worker, their input streamed in
//! bounded frames, each one logical call with one Commit (or none), and
//! outcomes a caller may not know kept on disk (§8.5).
#![cfg(all(feature = "machine", any(target_os = "macos", target_os = "linux")))]

use crate::writes;

use layerfs_home::json;
use layerfs_protocol::sdk::SdkValue;
use std::io::Write;
use std::os::unix::net::UnixStream;
use std::process::{Child, Command, Output, Stdio};
use std::time::Duration;
use writes::*;

#[test]
fn an_opaque_request_id_does_not_alias_a_hex_attempt() {
    let home = prepare(&["work"]);
    warm(&home);
    let exchange = home.dial_writes();
    let id = "+a000000000000000000000000000000";
    let mut socket = exchange.socket();
    socket
        .write_all(&content_frames(&exchange, id, b"x"))
        .unwrap();
    read_go(socket, id);
    assert!(raw_answer(socket).get("ok").is_some());
    let key = "0a000000000000000000000000000000";
    let missing = refused(
        &home.paths.home,
        &["commit", "get", "shop/api", "--attempt", key],
        b"",
        "NotFound",
    );
    assert_eq!(
        missing.get("detail").unwrap().get_text("code"),
        Some("NoSuchCommit")
    );
    drain(&home);
}

#[test]
fn every_write_streams_through_the_worker_as_one_commit() {
    let home = prepare(&["work"]);
    warm(&home);
    let path = &home.paths.home;
    let before = commits(path, "shop/api", "work");
    let binary = patterned(3 << 20);
    let from = path.join("binary.in");
    std::fs::write(&from, &binary).unwrap();
    let from = from.to_str().unwrap();
    let big = "z".repeat(1 << 20);
    let changes = format!(
        r#"[{{"op":"write","path":"/x","content":"x\n"}},{{"op":"mkdir","path":"/y"}},{{"op":"write","path":"/y/big","content":"{big}"}}]"#
    );
    let calls: Vec<(Vec<&str>, &[u8])> = vec![
        (
            vec!["file", "write", "shop/api", "work", "/a.txt"],
            b"alpha\n",
        ),
        (
            vec![
                "file", "write", "shop/api", "work", "/b.bin", "--from", from,
            ],
            b"",
        ),
        (
            vec![
                "file",
                "edit",
                "shop/api",
                "work",
                "/a.txt",
                "--old-string",
                "alpha",
                "--new-string",
                "between",
                "--old-string",
                "between",
                "--new-string",
                "beta",
            ],
            b"",
        ),
        (vec!["file", "mkdir", "shop/api", "work", "/d"], b""),
        (
            vec!["file", "cp", "shop/api", "work", "/a.txt", "/d/c.txt"],
            b"",
        ),
        (
            vec!["file", "mv", "shop/api", "work", "/d/c.txt", "/d/e.txt"],
            b"",
        ),
        // a copy as main holds it: `from` and `overwrite` pass the header
        (
            vec![
                "file",
                "cp",
                "shop/api",
                "work",
                "/hello",
                "/d/e.txt",
                "--from",
                "main",
                "--overwrite",
            ],
            b"",
        ),
        (vec!["file", "rm", "shop/api", "work", "/hello"], b""),
        (
            vec!["file", "apply", "shop/api", "work"],
            changes.as_bytes(),
        ),
    ];
    for (index, (words, stdin)) in calls.iter().enumerate() {
        let answer = ok(path, words, stdin);
        assert_eq!(answer.get_text("outcome"), Some("committed"), "{answer:?}");
        if words[1] == "edit" {
            assert_eq!(answer.get_int("replaced"), Some(2));
            assert!(
                matches!(answer.get("changed_lines"), Some(SdkValue::List(lines)) if lines.len() == 4)
            );
        }
        assert_eq!(routed(path), index + 1, "{words:?} was not routed");
    }
    assert_eq!(commits(path, "shop/api", "work"), before + calls.len());
    assert_eq!(read(path, "work", "/a.txt"), "beta\n");
    assert_eq!(read(path, "work", "/d/e.txt"), "hello\n");
    assert_eq!(read(path, "work", "/x"), "x\n");
    assert_eq!(size(path, "work", "/b.bin"), binary.len() as i64);
    assert_eq!(size(path, "work", "/y/big"), 1 << 20);
    let (gone, _) = run(path, &["file", "stat", "shop/api", "work", "/hello"], b"");
    assert!(!gone);

    // the same content again changes nothing: one call, no Commit
    let again = ok(
        path,
        &[
            "file", "write", "shop/api", "work", "/b.bin", "--from", from,
        ],
        b"",
    );
    assert_eq!(again.get_text("outcome"), Some("unchanged"), "{again:?}");
    assert_eq!(commits(path, "shop/api", "work"), before + calls.len());
    // a shorter and a longer write over the same file
    ok(
        path,
        &["file", "write", "shop/api", "work", "/a.txt"],
        b"be",
    );
    assert_eq!(read(path, "work", "/a.txt"), "be");
    ok(
        path,
        &["file", "write", "shop/api", "work", "/a.txt"],
        b"beta and more\n",
    );
    assert_eq!(read(path, "work", "/a.txt"), "beta and more\n");
    // main stays read-only with the same refusal and fix
    let main = refused(
        path,
        &["file", "write", "shop/api", "main", "/m"],
        b"m",
        "InvalidInput",
    );
    assert_eq!(
        main.get("detail").unwrap().get_text("code"),
        Some("ReadOnly")
    );
    assert!(json::print(&main).contains("branch fork"), "{main:?}");
    drain(&home);
}

#[test]
fn apply_rows_past_the_fused_limit_still_publish_one_commit() {
    let home = prepare(&["rows"]);
    warm(&home);
    let path = &home.paths.home;
    for (count, folder) in [(8_191, "a"), (8_192, "b")] {
        let before = commits(path, "shop/api", "rows");
        let mut changes = format!(r#"[{{"op":"mkdir","path":"/{folder}"}}"#);
        for index in 1..count {
            changes.push_str(&format!(
                r#",{{"op":"write","path":"/{folder}/{index}","content":"{index}"}}"#
            ));
        }
        changes.push(']');
        let file = path.join(format!("{folder}.json"));
        std::fs::write(&file, changes).unwrap();
        let answer = ok(
            path,
            &[
                "file",
                "apply",
                "shop/api",
                "rows",
                "--from",
                file.to_str().unwrap(),
            ],
            b"",
        );
        assert_eq!(answer.get_text("outcome"), Some("committed"), "{answer:?}");
        assert_eq!(commits(path, "shop/api", "rows"), before + 1, "{count}");
        let last = format!("/{folder}/{}", count - 1);
        assert_eq!(read(path, "rows", &last), (count - 1).to_string());
    }
    assert_eq!(routed(path), 2);
    drain(&home);
}

#[test]
fn stopped_or_refused_inputs_commit_nothing() {
    let home = prepare(&["work"]);
    warm(&home);
    let path = &home.paths.home;
    let before = commits(path, "shop/api", "work");
    // invalid JSON after a valid change: a wrong command line (exit 2), as
    // when the CLI reads the input itself, and nothing is committed
    let mut child = cli(path, &["file", "apply", "shop/api", "work"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(br#"[{"op":"mkdir","path":"/q"}, {"op": "#)
        .unwrap();
    let broken = finish(child);
    assert_eq!(broken.status.code(), Some(2), "{broken:?}");
    let err = String::from_utf8_lossy(&broken.stderr);
    assert!(err.contains("stdin is not JSON"), "{err}");
    // a change refused while more input follows: the worker's own refusal
    let large = "w".repeat(8 << 20);
    let changes = format!(
        r#"[{{"op":"mkdir","path":"/r"}},{{"op":"rm","path":"/missing"}},{{"op":"write","path":"/w","content":"{large}"}}]"#
    );
    refused(
        path,
        &["file", "apply", "shop/api", "work"],
        changes.as_bytes(),
        "NotFound",
    );
    // a write to a folder is refused before its content is read
    refused(
        path,
        &["file", "write", "shop/api", "work", "/"],
        &patterned(4 << 20),
        "InvalidInput",
    );
    assert_eq!(commits(path, "shop/api", "work"), before);
    assert_eq!(routed(path), 3);
    drain(&home);
}

#[test]
fn lost_inputs_and_unread_answers_leave_inspectable_evidence() {
    let home = prepare(&["work"]);
    let path = &home.paths.home;
    assert!(retained(path).is_empty());

    // SIGKILL while the CLI spools its piped input: nothing was sent, so
    // nothing commits, nothing is kept and no spool file is left
    ok(
        path,
        &["file", "write", "shop/api", "work", "/warm"],
        b"w\n",
    );
    let before = commits(path, "shop/api", "work");
    let routed_before = routed(path);
    let mut child = cli(path, &["file", "write", "shop/api", "work", "/killed"])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    input.write_all(&patterned(2 << 20)).unwrap();
    std::thread::sleep(Duration::from_millis(300));
    child.kill().unwrap();
    child.wait().unwrap();
    drop(input);
    let spool = path.join("machine").join(host()).join("spool");
    let left = std::fs::read_dir(&spool).map_or(0, |dir| dir.count());
    assert_eq!(left, 0, "a spool file was left in {}", spool.display());
    assert_eq!(routed(path), routed_before);

    // a raw caller gone mid-stream, after `go`: a definite refusal it
    // never reads; nothing commits and nothing is kept
    let exchange = home.dial_writes();
    let id = "000000000000000000000000000dead0";
    let mut socket: &UnixStream = exchange.socket();
    socket
        .write_all(&content_request(&exchange, id, "/killed"))
        .unwrap();
    read_go(exchange.socket(), id);
    socket
        .write_all(&frame(&patterned(64 << 10), true))
        .unwrap();
    wait_for("the stream to reach the worker", || {
        (home.ping().get_int("admitted") >= Some(2)).then_some(())
    });
    drop(exchange);
    wait_for("the dropped stream to end", || {
        (home.ping().get_int("admitted") == Some(1)).then_some(())
    });
    assert!(retained(path).is_empty(), "{:?}", retained(path));
    assert_eq!(commits(path, "shop/api", "work"), before);

    // a whole input whose answer is never read: committed, and kept
    unread_write(
        &home,
        "00000000000000000000000000c0ffee",
        &patterned(1 << 20),
    );
    let records = wait_for("the unread answer's record", || {
        let records = retained(path);
        (records.len() == 1).then_some(records)
    });
    let unread = records
        .iter()
        .find(|r| r.get_text("request_id") == Some("00000000000000000000000000c0ffee"))
        .unwrap();
    assert_eq!(unread.get_text("kind"), Some("undelivered"));
    assert_eq!(
        unread.get("outcome").unwrap().get_text("kind"),
        Some("Committed"),
        "{unread:?}"
    );
    assert_eq!(commits(path, "shop/api", "work"), before + 1);

    // the records survive drain, a SIGKILLed worker and its replacement
    drain(&home);
    let mut worker = home.start();
    wait_for("a replacement worker", || {
        home.paths.control.exists().then_some(())
    });
    worker.kill();
    ok(
        path,
        &["file", "write", "shop/api", "work", "/after"],
        b"after\n",
    );
    assert_eq!(commits(path, "shop/api", "work"), before + 2);
    let id = unread.get_text("request_id").unwrap();
    let found = ok(path, &["commit", "get", "shop/api", "--attempt", id], b"");
    assert_eq!(
        found.get_text("commit").unwrap(),
        unread.get("outcome").unwrap().get_text("head").unwrap()
    );
    assert_eq!(retained(path).len(), 1);
    // the record names the request and why it was kept (the host machine
    // has no worker node, so no doctor lists it: layerfs-project#227 §1.1)
    let report = json::print(&SdkValue::List(retained(path)));
    assert!(
        report.contains("c0ffee") && report.contains("undelivered"),
        "{report}"
    );
    let dir = path.join("machine").join(host()).join("retained");
    for record in std::fs::read_dir(&dir).unwrap() {
        std::fs::remove_file(record.unwrap().path()).unwrap();
    }
    assert!(retained(path).is_empty());
    drain(&home);
}

/// C2 and C3 (§16.1): concurrent CLI writes to one Branch, then each to a
/// Store of its own, one more than the worker has write threads, all through
/// the worker, none refused `Busy`, each one Commit.
#[test]
fn concurrent_writes_past_the_write_threads_each_commit_once() {
    const WRITERS: usize = 5;
    let home = prepare(&["work"]);
    warm(&home);
    let path = &home.paths.home;
    let before = commits(path, "shop/api", "work");
    let spawn = |words: Vec<String>, content: Vec<u8>| {
        let words: Vec<&str> = words.iter().map(String::as_str).collect();
        let mut child = cli(path, &words).stdin(Stdio::piped()).spawn().unwrap();
        let mut input = child.stdin.take().unwrap();
        std::thread::spawn(move || {
            let _ = input.write_all(&content);
        });
        child
    };
    let calls: Vec<Child> = (0..WRITERS)
        .map(|index| {
            let words = ["file", "write", "shop/api", "work", &format!("/c2-{index}")]
                .map(str::to_owned)
                .to_vec();
            spawn(words, patterned(300 << 10))
        })
        .collect();
    for call in calls {
        let output = finish(call);
        assert!(output.status.success(), "{output:?}");
    }
    assert_eq!(commits(path, "shop/api", "work"), before + WRITERS);
    assert_eq!(routed(path), WRITERS);

    let source = path.join("source");
    for index in 0..WRITERS {
        let store = format!("s{index}");
        ok(path, &["store", "create", &store], b"");
        let project = format!("{store}/p");
        ok(
            path,
            &["project", "init", &project, source.to_str().unwrap()],
            b"",
        );
        ok(path, &["branch", "fork", &project, "work"], b"");
    }
    let fresh = commits(path, "s0/p", "work");
    let calls: Vec<Child> = (0..WRITERS)
        .map(|index| {
            let words = ["file", "write", &format!("s{index}/p"), "work", "/c3"]
                .map(str::to_owned)
                .to_vec();
            spawn(words, patterned(300 << 10))
        })
        .collect();
    for call in calls {
        let output = finish(call);
        assert!(output.status.success(), "{output:?}");
    }
    for index in 0..WRITERS {
        assert_eq!(commits(path, &format!("s{index}/p"), "work"), fresh + 1);
    }
    // the first file writes, a branch fork in each Store, the second writes
    assert_eq!(routed(path), 3 * WRITERS);
    drain(&home);
}

/// C9 for writes (§8.5): the worker SIGKILLed while a write waits for its
/// Store. A caller still sending gets a definite refusal; a caller whose
/// whole input was sent gets `Unknown` with its request ID. Nothing is
/// committed and nothing is resent when a new worker serves the next call.
#[test]
fn a_killed_worker_leaves_unsent_writes_refused_and_sent_ones_unknown() {
    let home = prepare(&["work"]);
    let path = &home.paths.home;
    let before = commits(path, "shop/api", "work");
    ok(
        path,
        &["file", "write", "shop/api", "work", "/warm"],
        b"warm\n",
    );
    let pid = home.ping().get_int("pid").unwrap();
    let gate = layerfs_api::home::entity_lock::take(
        &layerfs_api::home::paths::store_dir(path, "shop").join("lock"),
        WAIT,
        "proof Store lock",
    )
    .unwrap();
    let spawn = |target: &str, content: Vec<u8>| {
        let mut child = cli(path, &["file", "write", "shop/api", "work", target])
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let mut input = child.stdin.take().unwrap();
        std::thread::spawn(move || {
            let _ = input.write_all(&content);
        });
        child
    };
    let sent = spawn("/sent", b"small\n".to_vec());
    let unsent = spawn("/unsent", patterned(16 << 20));
    wait_for("both writes to be admitted", || {
        (home.ping().get_int("admitted") >= Some(3)).then_some(())
    });
    std::thread::sleep(Duration::from_millis(300));
    let killed = Command::new("kill")
        .args(["-9", &pid.to_string()])
        .status()
        .unwrap();
    assert!(killed.success());
    drop(gate);
    let parse = |output: Output| {
        assert!(!output.status.success(), "{output:?}");
        let text = if output.stdout.is_empty() {
            output.stderr
        } else {
            output.stdout
        };
        json::parse(String::from_utf8_lossy(&text).trim()).unwrap()
    };
    let unknown = parse(finish(sent));
    assert_eq!(unknown.get_text("error"), Some("Unknown"), "{unknown:?}");
    assert!(json::print(&unknown).contains("request_id"), "{unknown:?}");
    let refused = parse(finish(unsent));
    assert_eq!(
        refused.get_text("error"),
        Some("Unavailable"),
        "{refused:?}"
    );
    assert!(
        refused
            .get_text("message")
            .unwrap()
            .contains("nothing was committed"),
        "{refused:?}"
    );
    // the next call starts a new worker; neither write was applied
    ok(
        path,
        &["file", "write", "shop/api", "work", "/next"],
        b"next\n",
    );
    assert_ne!(home.ping().get_int("pid"), Some(pid));
    assert_eq!(commits(path, "shop/api", "work"), before + 2);
    for gone in ["/sent", "/unsent"] {
        let (found, _) = run(path, &["file", "stat", "shop/api", "work", gone], b"");
        assert!(!found, "{gone} was applied");
    }
    drain(&home);
}

#[test]
fn a_deferred_apply_input_is_read_as_the_cli_reads_it_itself() {
    let home = prepare(&["work"]);
    warm(&home);
    let path = &home.paths.home;
    let run = |stdin: &[u8]| {
        let mut child = cli(path, &["file", "apply", "shop/api", "work"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(stdin).unwrap();
        finish(child)
    };
    ok(
        path,
        &["file", "apply", "shop/api", "work"],
        br#"[{"op":"write","path":"/d/keep","content":"keep\n"}]"#,
    );
    let before = commits(path, "shop/api", "work");
    // JSON that is not JSON: a wrong command line, exit 2
    let deep = format!("[{}{}]", "[".repeat(200), "]".repeat(200));
    for input in [
        "{x".to_owned(),
        String::new(),
        "[1".to_owned(),
        deep,
        r#"[{"op":"chmod","path":"/hello","mode":9223372036854775808}]"#.to_owned(),
    ] {
        let out = run(input.as_bytes());
        let err = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(2), "{input:.40}: {err}");
        assert!(err.contains("stdin is not JSON"), "{err}");
    }
    // valid JSON that is not a list: the call machinery's refusal
    for (input, message) in [
        (
            r#"{"op":"mkdir","path":"/z"}"#,
            "`changes` must be a list of changes or unified diff text",
        ),
        ("null", "file.apply: `changes` is required"),
    ] {
        let out = run(input.as_bytes());
        assert_eq!(out.status.code(), Some(125), "{input}");
        let refusal = json::parse(String::from_utf8_lossy(&out.stderr).trim()).unwrap();
        assert_eq!(refusal.get_text("message"), Some(message), "{input}");
    }
    // a refused change is named by its index, with the index in its detail
    let routed_before = routed(path);
    let out = run(br#"[{"op":"write","path":"/q.txt","content":{"base64":"not base64!"}}]"#);
    assert_eq!(out.status.code(), Some(125));
    let refusal = json::parse(String::from_utf8_lossy(&out.stderr).trim()).unwrap();
    assert_eq!(
        refusal.get_text("message"),
        Some("changes[0]: write content must be text or bytes")
    );
    assert_eq!(
        refusal.get("detail").and_then(|d| d.get_int("index")),
        Some(0)
    );
    assert_eq!(routed(path), routed_before + 1);

    // An incomplete final group must not truncate /hello or publish earlier changes.
    let head = || {
        ok(path, &["branch", "get", "shop/api", "work"], b"")
            .get_text("commit")
            .unwrap()
            .to_owned()
    };
    let original = head();
    let routed_before = routed(path);
    let out = run(br#"[{"op":"write","path":"/sentinel","content":"new"},
             {"op":"write","path":"/hello","content":{"base64":"Z"}}]"#);
    assert_eq!(out.status.code(), Some(125));
    let refusal = json::parse(String::from_utf8_lossy(&out.stderr).trim()).unwrap();
    assert_eq!(refusal.get_text("error"), Some("InvalidInput"));
    assert_eq!(
        refusal.get("detail").and_then(|d| d.get_int("index")),
        Some(1)
    );
    assert_eq!(routed(path), routed_before + 1);
    assert_eq!(head(), original);
    assert_eq!(read(path, "work", "/hello"), "hello\n");
    refused(
        path,
        &["file", "stat", "shop/api", "work", "/sentinel"],
        b"",
        "NotFound",
    );
    // a change takes its op's fields only, and a null field is one not
    // given, so `recursive: null` keeps a full folder (#1631); both reach the
    // worker
    let routed_before = routed(path);
    let out = run(br#"[{"op":"write","path":"/hello","content":"new\n","overwrite":false}]"#);
    assert_eq!(out.status.code(), Some(125));
    let refusal = json::parse(String::from_utf8_lossy(&out.stderr).trim()).unwrap();
    assert_eq!(
        refusal.get_text("message"),
        Some(
            "changes[0]: `overwrite` is not a field of op `write`, which takes path, content, mode"
        )
    );
    let out = run(br#"[{"op":"rm","path":"/d","recursive":null}]"#);
    assert_eq!(out.status.code(), Some(125));
    let refusal = json::parse(String::from_utf8_lossy(&out.stderr).trim()).unwrap();
    assert_eq!(
        refusal.get_text("error"),
        Some("InvalidInput"),
        "{refusal:?}"
    );
    assert_eq!(routed(path), routed_before + 2, "not routed");
    assert_eq!(read(path, "work", "/hello"), "hello\n");
    assert_eq!(read(path, "work", "/d/keep"), "keep\n");
    assert_eq!(head(), original);
    assert_eq!(commits(path, "shop/api", "work"), before);
    // a JSON string is a unified diff, as it is for the packages
    let out = run(br#""--- /dev/null\n+++ b/deferred-patch.txt\n@@ -0,0 +1 @@\n+p\n""#);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(commits(path, "shop/api", "work"), before + 1);
    // a null field is one not given (#1631): `recursive: true` is what
    // removes a full folder
    let words = ["file", "apply", "shop/api", "work"];
    ok(
        path,
        &words,
        br#"[{"op":"rm","path":"/d","recursive":true}]"#,
    );
    refused(
        path,
        &["file", "stat", "shop/api", "work", "/d"],
        b"",
        "NotFound",
    );
    drain(&home);
}

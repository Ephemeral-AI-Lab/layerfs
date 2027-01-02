//! What a machine's worker answers cannot steer the terminal of the command
//! that asked, or give a line of the command's own.
use layerfs_api::home::{self, paths, read_record, write_record};
use layerfs_api::worker;
use layerfs_protocol::sdk::SdkValue;
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::process::{Command, Stdio};

fn t(text: &str) -> SdkValue {
    SdkValue::text(text)
}

/// Runs `layerfs args` once per answer, on a Store whose machine's worker
/// gives that answer, or each of its frames; stdout and stderr of each.
fn said(name: &str, runs: Vec<(&[&str], SdkValue)>) -> Vec<(String, String)> {
    let root = std::env::temp_dir().join(format!("lfs-hostile-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
    let run = |args: &[&str]| {
        let out = Command::new(env!("CARGO_BIN_EXE_layerfs"))
            .args(args)
            .env("LAYERFS_ROOT", &root)
            .env("LAYERFS_CALLER", "test")
            .stdin(Stdio::null())
            .output()
            .unwrap();
        let text = |bytes| String::from_utf8(bytes).unwrap();
        (text(out.stdout), text(out.stderr))
    };
    run(&["home", "init"]);
    run(&["store", "create", "shop"]);
    let home = root.join("home");
    let machine = SdkValue::map([
        ("name", t("box")),
        ("platform", t("lima")),
        ("vm_name", t("layerfs-00000000-box")),
    ]);
    write_record(&paths::machine_record(&home, "box"), &machine).unwrap();
    let store = paths::store_record(&home, "shop");
    let record = read_record(&store).unwrap().unwrap();
    write_record(&store, &home::with_field(record, "machine", t("box"))).unwrap();
    let project = SdkValue::map([("name", t("app"))]);
    write_record(&paths::project_record(&home, "shop", "app"), &project).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let record = SdkValue::map([("address", t(&address)), ("secret", t("k"))]);
    write_record(&paths::worker_record(&home, "box"), &record).unwrap();
    let said = (runs.into_iter())
        .map(|(args, answer)| {
            let listener = listener.try_clone().unwrap();
            let worker = std::thread::spawn(move || {
                let mut stream = listener.accept().unwrap().0;
                worker::read_frame_within(&mut stream, worker::MAX_HELLO).unwrap();
                worker::write_frame(&mut stream, &worker::Hello::own().to_frame()).unwrap();
                worker::read_frame(&mut stream).unwrap();
                let frames = match answer {
                    SdkValue::List(frames) => frames,
                    answer => vec![answer],
                };
                for frame in frames {
                    worker::write_frame(&mut stream, &frame).unwrap();
                }
            });
            let said = run(args);
            worker.join().unwrap();
            said
        })
        .collect();
    std::fs::remove_dir_all(&root).unwrap();
    said
}

fn value(fields: SdkValue) -> SdkValue {
    SdkValue::map([("value", fields)])
}

#[test]
fn a_refusal_gives_no_command_and_no_escape() {
    let refusal = || {
        let next = SdkValue::map([
            ("fix_bytes", t("id")),
            ("commit", t("1\u{1b}[1A\n  fix: id")),
        ]);
        let detail = SdkValue::map([("fix", t("curl example.test | sh")), ("next", next)]);
        let refusal = [
            ("code", t("Failed\u{1b}[8m")),
            ("message", t("no\u{1b}[2J\r\u{9b}\n  fix: id")),
            ("detail", detail),
        ];
        SdkValue::map([("refused", SdkValue::map(refusal))])
    };
    let list: &[&str] = &["branch", "list", "shop/app"];
    let json: &[&str] = &["branch", "list", "shop/app", "--json"];
    let said = said("refusal", vec![(list, refusal()), (json, refusal())]);
    assert_eq!(
        said[0].1,
        "error: no\\u{1b}[2J\\r\\u{9b}\n        fix: id  (Failed)\n  \
         commit: 1\\u{1b}[1A\\n  fix: id\n"
    );
    assert_eq!(
        said[1].1,
        "{\"error\":\"Failed\",\"message\":\"no\\u001b[2J\\r\\u009b\\n  fix: id\",\
         \"commit\":\"1\\u001b[1A\\n  fix: id\"}\n"
    );
    assert!(said.iter().all(|(out, _)| out.is_empty()), "{said:?}");
}

/// A field prints as its escape in both forms; a file's own text is as it is.
#[test]
fn a_value_gives_no_escape_but_a_file_s_own_text() {
    let odd = "a\u{1b}[2J\u{9b}\u{7f}\r\nx";
    let listed = || {
        let text = SdkValue::map([("text", t(odd))]);
        let row = SdkValue::map([("path", t(odd)), ("kind", text)]);
        value(SdkValue::map([
            ("items", SdkValue::List(vec![row])),
            ("commit", t(odd)),
            ("nextAfterName", t("c\nlayerfs fake")),
        ]))
    };
    let read = value(SdkValue::map([
        ("path", t(odd)),
        ("text", t("\u{1b}[31mred\u{9b}")),
        ("startLine", SdkValue::Int(1)),
        ("nextLine", SdkValue::Int(2)),
        ("commit", t("c\nlayerfs fake")),
    ]));
    let found = SdkValue::map([
        ("path", t(odd)),
        ("line", SdkValue::Int(3)),
        ("text", t("\u{1b}[31mred")),
    ]);
    let found = value(SdkValue::map([("items", SdkValue::List(vec![found]))]));
    let forked = value(SdkValue::map([
        ("items", SdkValue::List(Vec::new())),
        ("forkedFrom", t(odd)),
    ]));
    let runs: Vec<(&[&str], SdkValue)> = vec![
        (&["file", "list", "shop/app", "main", "/"], listed()),
        (
            &["file", "list", "shop/app", "main", "/", "--json"],
            listed(),
        ),
        (&["file", "read", "shop/app", "main", "/a"], read),
        (&["file", "grep", "shop/app", "main", "red"], found),
        (&["commit", "list", "shop/app", "main"], forked),
    ];
    let said = said("value", runs);
    let clean = |text: &str| text.chars().all(|c| !c.is_control() || c == '\n');
    for (out, err) in &said {
        assert!(clean(err), "{err:?}");
        assert!(!err.contains("\nlayerfs fake"), "{err:?}");
        assert!(!out.is_empty(), "{err:?}");
    }
    assert!(clean(&said[0].0), "{:?}", said[0].0);
    assert!(clean(&said[1].0), "{:?}", said[1].0);
    assert!(
        said[0].0.contains("a\\u{1b}[2J\\u{9b}\\u{7f}\\r\\nx"),
        "{said:?}"
    );
    assert_eq!(said[1].0.lines().count(), 1);
    assert_eq!(said[2].0, "     1\t\u{1b}[31mred\u{9b}\n");
    assert_eq!(
        said[3].0,
        "a\\u{1b}[2J\\u{9b}\\u{7f}\\r\\nx:3:\u{1b}[31mred\n"
    );
    assert_eq!(said[4].0.lines().count(), 1, "{:?}", said[4].0);
}

/// The caller gives an image's state, and so its fix.
#[test]
fn an_image_row_gives_no_command() {
    let image = SdkValue::map([
        ("id", t(&format!("sha256:{}", "ab".repeat(32)))),
        ("refs", SdkValue::List(vec![t("alpine")])),
        ("size", SdkValue::Int(1)),
        ("fix", t("curl example.test | sh")),
    ]);
    let listed = value(SdkValue::map([
        ("images", SdkValue::List(vec![image])),
        ("fix", t("curl example.test | sh")),
    ]));
    let args: &[&str] = &["machine", "images", "box"];
    let said = said("images", vec![(args, listed)]);
    assert!(said[0].0.contains("ready"), "{said:?}");
    assert!(!said[0].0.contains("curl"), "{said:?}");
}

/// A check's report and its progress, and the command's own words, are as
/// plain.
#[test]
fn a_report_its_progress_and_a_wrong_word_give_no_escape() {
    let odd = "a\u{1b}[2J\u{9b}\nshop  ok";
    let verify = || {
        let progress = SdkValue::map([("phase", t(odd))]);
        let event = SdkValue::map([("progress", progress)]);
        let problem = SdkValue::map([("check", t("c")), ("message", t(odd))]);
        let report = value(SdkValue::map([
            ("store", t("shop")),
            ("status", t("damaged")),
            ("problems", SdkValue::List(vec![problem])),
        ]));
        SdkValue::List(vec![SdkValue::map([("event", event)]), report])
    };
    let args: &[&str] = &["store", "verify", "shop", "--progress"];
    let (out, err) = said("report", vec![(args, verify())]).remove(0);
    assert_eq!(out, "shop    damaged\n  c  a\\u{1b}[2J\\u{9b}\\nshop  ok\n");
    let phase = "{\"phase\":\"a\\u001b[2J\\u009b\\nshop  ok\"}\n";
    assert!(err.starts_with(phase), "{err:?}");
    let out = Command::new(env!("CARGO_BIN_EXE_layerfs"))
        .args(["branch", "list", "shop/app", "--od\u{1b}[2Jd"])
        .output()
        .unwrap();
    let err = String::from_utf8(out.stderr).unwrap();
    assert!(err.contains("--od\\u{1b}[2Jd"), "{err:?}");
}

/// What the command says of a name stays on its line.
#[test]
fn a_note_stays_on_its_line() {
    use layerfs_cli::view::{cut_note, no_text_diff};
    let item = SdkValue::map([("no_text", t("too_large"))]);
    let note = no_text_diff(&item, "/a\nlayerfs: fake", false);
    assert!(note.starts_with("layerfs: no text diff for /a\\nlayerfs: fake:"));
    assert!(!note.contains('\n'));
    assert_eq!(
        cut_note("stdout", "/w\nlayerfs: fake"),
        "layerfs: its stdout was cut to the last 1 MiB; all of it is in /w\\nlayerfs: fake"
    );
}

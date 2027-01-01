//! The call log (#659): one line per call in `trace/calls.jsonl`, its
//! `argv` rendered from the table before the scope rewrites the arguments,
//! free text and credentials as byte counts, the saved version a result
//! names, and `home.log` / `home.clear_log`. The environment is shared by the
//! test threads, so every test here takes one lock.
use layerfs_api::Scope;
use layerfs_home::disk::paths;
use layerfs_protocol::sdk::SdkValue;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The test's lock, with the log settings cleared.
fn serial() -> crate::env::EnvTurn {
    let guard = crate::env_lock();
    std::env::remove_var("LAYERFS_LOGS");
    std::env::remove_var("LAYERFS_LOGS_TAG");
    guard
}

fn tempdir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "layerfs-logs-{tag}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    dir
}

fn t(s: &str) -> SdkValue {
    SdkValue::text(s)
}

fn map(args: &[(&str, SdkValue)]) -> SdkValue {
    SdkValue::Map(
        args.iter()
            .map(|(n, v)| ((*n).to_owned(), v.clone()))
            .collect(),
    )
}

fn call(home: &Path, name: &str, args: &[(&str, SdkValue)]) -> Result<SdkValue, String> {
    layerfs_api::call(
        Some(crate::root::root_of(home)),
        name,
        map(args),
        &mut |_| {},
    )
    .map_err(|r| r.code)
}

fn scoped(home: &Path, scope: &Scope, name: &str, args: &[(&str, SdkValue)]) {
    let _ = layerfs_api::call_scoped(
        Some(crate::root::root_of(home)),
        Some(scope),
        name,
        map(args),
        &mut |_| {},
        layerfs_api::Client::Rust,
    );
}

fn ok(home: &Path, name: &str, args: &[(&str, SdkValue)]) -> SdkValue {
    call(home, name, args).unwrap_or_else(|code| panic!("{name}: {code}"))
}

/// A new home, opened.
fn home() -> PathBuf {
    let home = tempdir("home");
    layerfs_api::home::open(&home).unwrap();
    home
}

/// A home with project `shop/api` (one file, `README.md`).
fn project() -> (PathBuf, PathBuf) {
    let home = home();
    let folder = tempdir("folder");
    std::fs::write(folder.join("README.md"), "hello\n").unwrap();
    ok(&home, "store.create", &[("name", t("shop"))]);
    ok(
        &home,
        "project.init",
        &[p(), ("folder", t(&folder.display().to_string()))],
    );
    (home, folder)
}

fn p() -> (&'static str, SdkValue) {
    ("project", t("shop/api"))
}

/// Every line of the call log, oldest first.
fn lines(home: &Path) -> Vec<SdkValue> {
    match std::fs::read_to_string(paths::calls_file(home)) {
        Ok(text) => text
            .lines()
            .map(|line| layerfs_home::json::parse(line).unwrap())
            .collect(),
        Err(_) => Vec::new(),
    }
}

fn last(home: &Path) -> SdkValue {
    lines(home).pop().expect("a line")
}

fn argv(line: &SdkValue) -> Vec<String> {
    match line.get("argv") {
        Some(SdkValue::List(words)) => words
            .iter()
            .map(|w| match w {
                SdkValue::Text(text) => text.clone(),
                other => panic!("argv word {other:?}"),
            })
            .collect(),
        other => panic!("no argv: {other:?}"),
    }
}

fn bytes(n: usize) -> String {
    format!("<{n} bytes>")
}

#[test]
fn one_line_per_call_for_a_success_and_each_refusal() {
    let _env = serial();
    let home = home();
    ok(&home, "store.create", &[("name", t("shop"))]);
    let line = last(&home);
    assert_eq!(argv(&line), ["store", "create", "shop"]);
    assert_eq!(line.get_int("v"), Some(1));
    assert_eq!(line.get_text("outcome"), Some("ok"));
    assert_eq!(line.get_text("client"), Some("rust"));
    assert!(line.get_int("at").unwrap() > 1_700_000_000_000);
    assert!(line.get_int("ms").unwrap() >= 0);
    assert!(line.get("tag").is_none() && line.get("commit").is_none());
    // refused before its arguments are checked: [family, call] only
    assert_eq!(
        call(&home, "fs.read_all", &[("path", t("/x"))]),
        Err("InvalidInput".into())
    );
    let line = last(&home);
    assert_eq!(argv(&line), ["fs", "read-all"]);
    assert_eq!(line.get_text("outcome"), Some("InvalidInput"));
    assert!(call(&home, "store.get", &[("bogus", t("x"))]).is_err());
    assert_eq!(argv(&last(&home)), ["store", "get"]);
    // refused after the check: the whole argv
    let code = call(&home, "store.get", &[("store", t("nope"))]).unwrap_err();
    let line = last(&home);
    assert_eq!(argv(&line), ["store", "get", "nope"]);
    assert_eq!(line.get_text("outcome"), Some(code.as_str()));
    assert_eq!(lines(&home).len(), 4);
    let mode = std::fs::metadata(paths::calls_file(&home))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);
    let mode = std::fs::metadata(paths::trace_dir(&home))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o700);
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn argv_has_positionals_options_flags_and_the_scope_before_it_rewrites() {
    let _env = serial();
    let (home, folder) = project();
    let _ = call(
        &home,
        "file.grep",
        &[
            p(),
            ("branch", t("main")),
            ("pattern", t("login")),
            ("path", t("/src")),
            ("include", t("*.ts")),
            ("ignore_case", SdkValue::Bool(true)),
            ("limit", SdkValue::Int(5)),
        ],
    );
    let want: Vec<String> = vec![
        "file".into(),
        "grep".into(),
        "shop/api".into(),
        "main".into(),
        bytes("login".len()),
        bytes("src".len()),
        "--include".into(),
        bytes("*.ts".len()),
        "--ignore-case".into(),
        "--limit".into(),
        "5".into(),
    ];
    assert_eq!(argv(&last(&home)), want);
    // optional positionals stop at the first absent one
    let _ = call(&home, "backup.list", &[]);
    assert_eq!(argv(&last(&home)), ["backup", "list"]);
    // the scope composes Branch names and sets exec's default cwd; the line
    // shows what the caller asked for
    let scope = Scope::parse(&map(&[
        ("project", t("shop/api")),
        ("folder", t("/web")),
        ("branch", t("agent")),
    ]))
    .unwrap();
    scoped(
        &home,
        &scope,
        "branch.fork",
        &[p(), ("name", t("x")), ("from", t("main"))],
    );
    let scope_words = [
        "--scope",
        "/web",
        "--scope-project",
        "shop/api",
        "--scope-branch",
        "agent",
    ];
    let mut want = vec!["branch", "fork", "shop/api", "x", "main"];
    want.extend(scope_words);
    assert_eq!(argv(&last(&home)), want);
    scoped(
        &home,
        &scope,
        "workspace.exec",
        &[("workspace", t("none")), ("command", t("make test"))],
    );
    let mut want = vec!["workspace".to_owned(), "exec".into(), "none".into()];
    want.push(bytes("make test".len()));
    want.extend(scope_words.map(str::to_owned));
    assert_eq!(argv(&last(&home)), want);
    std::fs::remove_dir_all(home).unwrap();
    std::fs::remove_dir_all(folder).unwrap();
}

#[test]
fn free_text_credentials_content_and_json_are_byte_counts() {
    let _env = serial();
    let (home, folder) = project();
    ok(
        &home,
        "branch.fork",
        &[p(), ("name", t("dev")), ("from", t("main"))],
    );
    let body = "x".repeat(5321);
    ok(
        &home,
        "file.write",
        &[
            p(),
            ("branch", t("dev")),
            ("path", t("/a.ts")),
            ("content", t(&body)),
            ("message", t("add a")),
        ],
    );
    assert_eq!(
        argv(&last(&home)),
        [
            "file".to_owned(),
            "write".into(),
            "shop/api".into(),
            "dev".into(),
            bytes("a.ts".len()),
            bytes(5321),
            "--message".into(),
            bytes(5)
        ]
    );
    let _ = call(
        &home,
        "file.write",
        &[
            p(),
            ("branch", t("main")),
            ("path", t("/b")),
            ("content", SdkValue::Bytes(vec![0xff; 7])),
        ],
    );
    assert_eq!(argv(&last(&home))[5], bytes(7));
    // a path argument is logged as its byte length, never its text
    let long = format!("/{}", "é".repeat(300));
    let _ = call(
        &home,
        "file.stat",
        &[p(), ("branch", t("main")), ("path", t(&long))],
    );
    // a path logs the length of its normalized form: one leading `/` is
    // stripped, so this path counts 600 bytes, not 601
    assert_eq!(argv(&last(&home))[4], bytes(long.len() - 1));
    // text that is not redacted is cut at 200 characters
    let long = "n".repeat(300);
    let _ = call(&home, "store.get", &[("store", t(&long))]);
    let name = &argv(&last(&home))[2];
    assert_eq!(name.chars().count(), 201);
    assert!(name.ends_with('…'));
    // each named text argument
    let _ = call(
        &home,
        "file.edit",
        &[
            p(),
            ("branch", t("main")),
            ("path", t("/missing")),
            ("old_string", t("ab")),
            ("new_string", t("cde")),
        ],
    );
    let words = argv(&last(&home));
    assert_eq!(
        &words[5..],
        ["--old-string", &bytes(2), "--new-string", &bytes(3)]
    );
    let _ = call(
        &home,
        "store.connect",
        &[
            ("store", t("pg")),
            ("url", t("postgres://127.0.0.1:1/x")),
            ("user", t("app")),
            ("password", t("hunter2")),
        ],
    );
    let line = last(&home);
    let words = argv(&line);
    assert_eq!(
        &words[..4],
        ["store".to_owned(), "connect".into(), "pg".into(), bytes(24)]
    );
    assert!(
        words.windows(2).any(|w| w == ["--user", "app"]),
        "{words:?}"
    );
    let printed = layerfs_home::json::print(&line);
    assert!(!printed.contains("hunter2"), "{printed}");
    assert!(argv(&line).contains(&bytes(7)), "{printed}");
    assert!(
        argv(&line).contains(&"--password-stdin".to_owned()),
        "{printed}"
    );
    let _ = call(
        &home,
        "workspace.exec",
        &[("workspace", t("none")), ("command", t("echo secret"))],
    );
    assert_eq!(argv(&last(&home))[3], bytes(11));
    // json, encoded length
    let changes = SdkValue::List(vec![map(&[("op", t("rm")), ("path", t("/b"))])]);
    let encoded = layerfs_home::json::print(&changes).len();
    let _ = call(
        &home,
        "file.apply",
        &[p(), ("branch", t("main")), ("changes", changes)],
    );
    assert_eq!(argv(&last(&home))[4], bytes(encoded));
    let text = std::fs::read_to_string(paths::calls_file(&home)).unwrap();
    for secret in ["secret", "hunter2", "make", "add a"] {
        assert!(!text.contains(secret), "{secret} logged");
    }
    // a bucket's URL and its key's secret are byte counts; the key id is not
    // (after the scan above: the option's own name says `secret`)
    let _ = call(
        &home,
        "backup.connect",
        &[
            ("name", t("b1")),
            ("url", t("http://127.0.0.1:9/b/p")),
            ("access_key", t("AKID")),
            ("secret_key", t("s3cr3t-key")),
        ],
    );
    let words = argv(&last(&home));
    assert_eq!(&words[..4], ["backup", "connect", "b1", &bytes(22)]);
    assert!(words.contains(&"AKID".to_owned()), "{words:?}");
    assert!(words.contains(&bytes(10)), "{words:?}");
    assert!(!words.iter().any(|w| w.contains("s3cr3t")), "{words:?}");
    // the secret goes by the shell flag that reads it, not its option name
    let at = words
        .iter()
        .position(|w| w == "--key-stdin")
        .expect("--key-stdin");
    assert_eq!(words[at + 1], bytes(10), "{words:?}");
    assert!(!words.contains(&"--secret-key".to_owned()), "{words:?}");
    std::fs::remove_dir_all(home).unwrap();
    std::fs::remove_dir_all(folder).unwrap();
}

fn hex66(line: &SdkValue, field: &str) -> String {
    let id = line
        .get_text(field)
        .unwrap_or_else(|| panic!("{field}: {line:?}"));
    assert_eq!(id.len(), 66, "{id}");
    id.to_owned()
}

#[test]
fn saved_versions_are_logged_for_saving_calls_only() {
    let _env = serial();
    let (home, folder) = project();
    let write = |content: &str| {
        ok(
            &home,
            "file.write",
            &[
                p(),
                ("branch", t("work")),
                ("path", t("/f")),
                ("content", t(content)),
            ],
        )
    };
    // forked: a new Branch has no head, so main's head, the Layer it stands on
    let main = ok(&home, "branch.get", &[p(), ("branch", t("main"))]);
    ok(
        &home,
        "branch.fork",
        &[p(), ("name", t("work")), ("from", t("main"))],
    );
    let line = last(&home);
    assert_eq!(line.get_text("kind"), Some("forked"));
    assert_eq!(
        Some(hex66(&line, "commit").as_str()),
        main.get_text("commit")
    );
    assert!(line.get("layer").is_none());
    // committed: the new Commit
    let answer = write("one\n");
    let line = last(&home);
    assert_eq!(line.get_text("kind"), Some("committed"));
    assert_eq!(hex66(&line, "commit"), answer.get_text("commit").unwrap());
    assert!(line.get("layer").is_none());
    // unchanged: the head
    let answer = write("one\n");
    let line = last(&home);
    assert_eq!(line.get_text("kind"), Some("unchanged"));
    assert_eq!(hex66(&line, "commit"), answer.get_text("commit").unwrap());
    // forked from a Branch with a head: the head
    let forked = ok(
        &home,
        "branch.fork",
        &[p(), ("name", t("side")), ("from", t("work"))],
    );
    assert_eq!(last(&home).get_text("kind"), Some("forked"));
    assert_eq!(
        Some(hex66(&last(&home), "commit").as_str()),
        forked.get_text("commit")
    );
    // merged: the merge Commit
    ok(
        &home,
        "file.write",
        &[
            p(),
            ("branch", t("side")),
            ("path", t("/g")),
            ("content", t("g\n")),
        ],
    );
    let answer = ok(
        &home,
        "branch.merge",
        &[
            p(),
            ("branch", t("work")),
            ("from", t("side")),
            ("into", t("both")),
        ],
    );
    let line = last(&home);
    assert_eq!(line.get_text("kind"), Some("merged"));
    assert_eq!(
        Some(hex66(&line, "commit").as_str()),
        answer.get_text("commit")
    );
    // published: the new publication; again: unchanged, with it
    let answer = ok(&home, "branch.publish", &[p(), ("branch", t("work"))]);
    let line = last(&home);
    assert_eq!(line.get_text("kind"), Some("published"));
    let published = answer.get_text("commit").unwrap().to_owned();
    assert_eq!(hex66(&line, "commit"), published);
    assert!(line.get("layer").is_none());
    let answer = ok(&home, "branch.publish", &[p(), ("branch", t("work"))]);
    let line = last(&home);
    assert_eq!(line.get_text("kind"), Some("unchanged"), "{answer:?}");
    assert_eq!(hex66(&line, "commit"), published);
    // a read names no version
    ok(&home, "branch.get", &[p(), ("branch", t("work"))]);
    let line = last(&home);
    assert!(line.get("commit").is_none() && line.get("layer").is_none());
    std::fs::remove_dir_all(home).unwrap();
    std::fs::remove_dir_all(folder).unwrap();
}

#[test]
fn the_tag_comes_from_the_environment_or_the_call() {
    let _env = serial();
    let home = home();
    std::env::set_var("LAYERFS_LOGS_TAG", "dsh:s_1:r1");
    ok(&home, "store.list", &[]);
    assert_eq!(last(&home).get_text("tag"), Some("dsh:s_1:r1"));
    // log_tag overrides it and never reaches the table check
    ok(&home, "store.list", &[("log_tag", t("dsh:s_1:r2"))]);
    assert_eq!(last(&home).get_text("tag"), Some("dsh:s_1:r2"));
    // an oversized tag or one with control characters is dropped
    ok(&home, "store.list", &[("log_tag", t(&"x".repeat(129)))]);
    assert!(last(&home).get("tag").is_none());
    std::env::set_var("LAYERFS_LOGS_TAG", "bad\ntag");
    ok(&home, "store.list", &[]);
    assert!(last(&home).get("tag").is_none());
    std::env::set_var("LAYERFS_LOGS_TAG", "x".repeat(128));
    ok(&home, "store.list", &[]);
    assert_eq!(last(&home).get_text("tag").map(str::len), Some(128));
    // the JSON form takes it too, and names its client
    std::env::remove_var("LAYERFS_LOGS_TAG");
    let answer = layerfs_api::call_json(
        Some(crate::root::root_of(&home)),
        None,
        "store.list",
        r#"{"log_tag":"node:1"}"#,
        &mut |_| {},
        layerfs_api::Client::Node,
    );
    assert!(answer.starts_with(r#"{"value""#), "{answer}");
    let line = last(&home);
    assert_eq!(line.get_text("tag"), Some("node:1"));
    assert_eq!(line.get_text("client"), Some("node"));
    // bad JSON is refused before any check and still logged
    layerfs_api::call_json(
        Some(crate::root::root_of(&home)),
        None,
        "store.list",
        "{",
        &mut |_| {},
        layerfs_api::Client::Node,
    );
    let line = last(&home);
    assert_eq!(argv(&line), ["store", "list"]);
    assert_eq!(line.get_text("client"), Some("node"));
    assert_eq!(line.get_text("outcome"), Some("InvalidInput"));
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn the_logs_calls_and_logs_off_write_nothing() {
    let _env = serial();
    let home = home();
    ok(&home, "home.log", &[]);
    ok(&home, "home.clear_log", &[]);
    assert!(lines(&home).is_empty());
    std::env::set_var("LAYERFS_LOGS", "0");
    ok(&home, "store.list", &[]);
    assert!(!paths::calls_file(&home).exists());
    std::env::remove_var("LAYERFS_LOGS");
    ok(&home, "store.list", &[]);
    assert_eq!(lines(&home).len(), 1);
    // a root with no home yet gets no log, in it or in its `home/`
    let bare = tempdir("bare");
    std::fs::write(bare.join("kept.txt"), "kept").unwrap();
    let _ = call(&bare, "fs.read", &[]);
    assert!(!paths::trace_dir(&bare).exists());
    assert!(!bare.join("home").exists());
    std::fs::remove_dir_all(home).unwrap();
    std::fs::remove_dir_all(bare).unwrap();
}

#[test]
fn eight_threads_appending_leave_whole_lines() {
    let _env = serial();
    let home = home();
    std::thread::scope(|threads| {
        for thread in 0..8 {
            let home = &home;
            threads.spawn(move || {
                for i in 0..200 {
                    let line = map(&[
                        ("v", SdkValue::Int(1)),
                        ("argv", SdkValue::List(vec![t(&"w".repeat(300))])),
                        ("n", SdkValue::Int(thread * 1000 + i)),
                    ]);
                    layerfs_home::log::calls::append(home, &line);
                }
                ok(home, "store.list", &[]);
            });
        }
    });
    let all = lines(&home);
    assert_eq!(all.len(), 8 * 201);
    let page = ok(&home, "home.log", &[("limit", SdkValue::Int(1000)), DETAIL]);
    assert_eq!(page.get_int("skipped"), Some(0));
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn the_log_rotates_past_16_mib_and_reset_clears_both_files() {
    let _env = serial();
    let home = home();
    std::fs::create_dir_all(paths::trace_dir(&home)).unwrap();
    let filler = format!("{}\n", r#"{"v":1,"argv":["old"],"outcome":"ok"}"#);
    let count = (16 << 20) / filler.len() + 1;
    std::fs::write(paths::calls_file(&home), filler.repeat(count)).unwrap();
    ok(&home, "store.list", &[]);
    let rotated = std::fs::read_to_string(paths::calls_rotated(&home)).unwrap();
    assert_eq!(rotated.lines().count(), count + 1);
    assert!(!paths::calls_file(&home).exists());
    ok(&home, "store.list", &[]);
    assert_eq!(lines(&home).len(), 1);
    // newest first across both files
    let page = ok(&home, "home.log", &[("limit", SdkValue::Int(3)), DETAIL]);
    let SdkValue::List(items) = page.get("items").unwrap() else {
        panic!("no items")
    };
    let words: Vec<_> = items.iter().map(|l| argv(l)[0].clone()).collect();
    assert_eq!(words, ["store", "store", "old"]);
    let reset = ok(&home, "home.clear_log", &[DETAIL]);
    assert_eq!(reset.get_text("outcome"), Some("cleared"));
    assert_eq!(reset.get("ok"), Some(&SdkValue::Bool(true)));
    assert_eq!(reset.get_int("line_count"), Some(count as i64 + 2));
    assert!(!paths::calls_rotated(&home).exists());
    assert_eq!(
        std::fs::metadata(paths::calls_file(&home)).unwrap().len(),
        0
    );
    let reset = ok(&home, "home.clear_log", &[DETAIL]);
    assert_eq!(reset.get_int("line_count"), Some(0));
    // the short form has nothing to say
    let short = ok(&home, "home.clear_log", &[]);
    assert_eq!(short, map(&[("ok", SdkValue::Bool(true))]));
    std::fs::remove_dir_all(home).unwrap();
}

/// The long form, asked of a call.
const DETAIL: (&str, SdkValue) = ("detail", SdkValue::Bool(true));

/// One page of `home.log` in its long form: its rows, its `next_cursor`,
/// whether more remain and how many lines it skipped.
fn page(home: &Path, args: &[(&str, SdkValue)]) -> (Vec<SdkValue>, Option<String>, bool, i64) {
    let mut asked = args.to_vec();
    asked.push(DETAIL);
    let page = ok(home, "home.log", &asked);
    let SdkValue::List(items) = page.get("items").unwrap().clone() else {
        panic!("no items")
    };
    let next = page.get_text("next_cursor").map(str::to_owned);
    (
        items,
        next.clone(),
        next.is_some(),
        page.get_int("skipped").unwrap(),
    )
}

#[test]
fn home_log_filters_pages_and_refuses_a_stale_cursor() {
    let _env = serial();
    let (home, folder) = project();
    let since = layerfs_home::disk::now_ms();
    for i in 0..5 {
        std::env::set_var("LAYERFS_LOGS_TAG", format!("dsh:s{}:r{i}", i % 2));
        ok(&home, "store.list", &[]);
    }
    std::env::remove_var("LAYERFS_LOGS_TAG");
    let _ = call(&home, "store.get", &[("store", t("nope"))]);
    ok(
        &home,
        "file.read",
        &[p(), ("branch", t("main")), ("path", t("/README.md"))],
    );
    // call, project, tag prefix and exact tag, outcome, client, since
    let (items, ..) = page(&home, &[("call", t("store.list"))]);
    assert_eq!(items.len(), 5);
    let (items, ..) = page(&home, &[("call", t("file"))]);
    assert_eq!(items.len(), 1);
    // a row names its call and its project from the line's argv, and
    // splits the outcome word from the refusal code
    assert_eq!(items[0].get_text("call"), Some("file.read"));
    assert_eq!(items[0].get_text("project"), Some("shop/api"));
    assert_eq!(items[0].get_text("outcome"), Some("ok"));
    assert_eq!(items[0].get("error"), Some(&SdkValue::Null));
    let at = items[0].get_text("logged_at").unwrap();
    assert!(
        at.len() == 20 && at.ends_with('Z') && at.contains('T'),
        "{at}"
    );
    let (items, ..) = page(&home, &[("project", t("shop/api"))]);
    assert_eq!(items.len(), 2, "project.init and file.read");
    let (items, ..) = page(&home, &[("tag", t("dsh:s0:"))]);
    assert_eq!(items.len(), 3);
    let (items, ..) = page(&home, &[("tag", t("dsh:s1:r3"))]);
    assert_eq!(items.len(), 1);
    let (items, ..) = page(&home, &[("tag", t("dsh:s1"))]);
    assert!(items.is_empty(), "a tag without `:` is exact");
    let (items, ..) = page(&home, &[("outcome", t("NotFound"))]);
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].get_text("outcome"), Some("refused"));
    assert_eq!(items[0].get_text("error"), Some("NotFound"));
    let (items, ..) = page(&home, &[("outcome", t("refused"))]);
    assert_eq!(items.len(), 1);
    let (items, ..) = page(&home, &[("client", t("cli"))]);
    assert!(items.is_empty());
    let (items, ..) = page(&home, &[("since", SdkValue::Int(since))]);
    assert_eq!(items.len(), 7);
    // newest first, in pages
    let (first, next, more, _) = page(&home, &[("limit", SdkValue::Int(3))]);
    assert!(more);
    assert_eq!(argv(&first[0])[1], "read");
    let next = next.unwrap();
    let (second, _, more, _) = page(&home, &[("limit", SdkValue::Int(3)), ("cursor", t(&next))]);
    assert!(more);
    assert_eq!(second[0].get_text("tag"), Some("dsh:s1:r3"));
    // a cursor carries its call's filters: given with other filters it is refused
    assert_eq!(
        call(
            &home,
            "home.log",
            &[("cursor", t(&next)), ("client", t("cli"))]
        ),
        Err("InvalidInput".into())
    );
    // and a filtered walk keeps its filter on the next page without repeating it
    let (one, next_tagged, ..) = page(&home, &[("tag", t("dsh:s0:")), ("limit", SdkValue::Int(1))]);
    assert_eq!(one[0].get_text("tag"), Some("dsh:s0:r4"));
    let (rest, last_cursor, ..) = page(&home, &[("cursor", t(&next_tagged.unwrap()))]);
    let tags: Vec<_> = rest
        .iter()
        .map(|row| row.get_text("tag").unwrap())
        .collect();
    assert_eq!(tags, ["dsh:s0:r2", "dsh:s0:r0"]);
    assert!(last_cursor.is_none());
    let (all, next_all, more, _) = page(&home, &[]);
    assert_eq!(all.len(), 9);
    assert!(!more && next_all.is_none());
    assert_eq!(all[3], second[0]);
    for (args, why) in [
        (vec![("limit", SdkValue::Int(0))], "limit 0"),
        (vec![("limit", SdkValue::Int(1001))], "limit 1001"),
        (vec![("cursor", t("bogus"))], "a malformed cursor"),
    ] {
        assert_eq!(
            call(&home, "home.log", &args),
            Err("InvalidInput".into()),
            "{why}"
        );
    }
    // a torn last line is skipped and counted
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(paths::calls_file(&home))
        .unwrap();
    std::io::Write::write_all(&mut file, br#"{"v":1,"argv":["sto"#).unwrap();
    drop(file);
    let (items, _, _, skipped) = page(&home, &[]);
    assert_eq!((items.len(), skipped), (9, 1));
    // after a reset the cursor is stale
    ok(&home, "home.clear_log", &[]);
    ok(&home, "store.list", &[]);
    ok(&home, "store.list", &[]);
    ok(&home, "store.list", &[]);
    ok(&home, "store.list", &[]);
    assert_eq!(
        call(&home, "home.log", &[("cursor", t(&next))]),
        Err("InvalidInput".into())
    );
    std::fs::remove_dir_all(home).unwrap();
    std::fs::remove_dir_all(folder).unwrap();
}

/// The calls of each page's rows, newest first.
fn calls_of(home: &Path, args: &[(&str, SdkValue)]) -> Vec<String> {
    let (items, ..) = page(home, args);
    items
        .iter()
        .map(|row| row.get_text("call").unwrap().to_owned())
        .collect()
}

/// `home.log --store`, `--writes`, `--not-by`, `--not-tag` and
/// `--untagged` through the call surface: the write class is the table's,
/// `not_by` and `not_tag` take one text or a list, and `untagged` with
/// `tag` is refused.
#[test]
fn home_log_filters_by_store_write_class_and_exclusions() {
    let _env = serial();
    let (home, folder) = project();
    let by = |caller: &str| ("caller", t(caller));
    ok(&home, "store.list", &[by("dsh-admin")]);
    std::env::set_var("LAYERFS_LOGS_TAG", "agent:1");
    ok(
        &home,
        "branch.fork",
        &[
            p(),
            ("name", t("agent")),
            ("from", t("main")),
            by("agent_a"),
        ],
    );
    std::env::remove_var("LAYERFS_LOGS_TAG");
    let _ = call(&home, "store.get", &[("store", t("nope")), by("agent_a")]);
    // the class is the table's: reads are not writes, refused or not
    assert!(layerfs_api::find("branch.fork").unwrap().writes);
    assert!(!layerfs_api::find("store.get").unwrap().writes);
    assert!(!layerfs_api::find("home.log").unwrap().writes);
    assert_eq!(
        calls_of(&home, &[("writes", SdkValue::Bool(true))]),
        ["branch.fork", "project.init", "store.create"]
    );
    assert_eq!(
        calls_of(&home, &[("store", t("shop"))]),
        ["branch.fork", "project.init", "store.create"]
    );
    assert_eq!(
        calls_of(&home, &[("not_by", t("dsh-admin"))]),
        ["store.get", "branch.fork", "project.init", "store.create"]
    );
    let both = SdkValue::List(vec![t("dsh-admin"), t("agent_a")]);
    assert_eq!(
        calls_of(&home, &[("not_by", both)]),
        ["project.init", "store.create"]
    );
    assert_eq!(
        calls_of(&home, &[("not_tag", t("agent:"))]),
        ["store.get", "store.list", "project.init", "store.create"]
    );
    assert_eq!(
        calls_of(&home, &[("untagged", SdkValue::Bool(true))]),
        ["store.get", "store.list", "project.init", "store.create"]
    );
    for (args, why) in [
        (
            vec![("untagged", SdkValue::Bool(true)), ("tag", t("agent:"))],
            "untagged with a tag",
        ),
        (vec![("not_by", t("a,,b"))], "an empty caller"),
        (vec![("not_tag", t(""))], "an empty tag"),
    ] {
        assert_eq!(
            call(&home, "home.log", &args),
            Err("InvalidInput".into()),
            "{why}"
        );
    }
    std::fs::remove_dir_all(home).unwrap();
    std::fs::remove_dir_all(folder).unwrap();
}

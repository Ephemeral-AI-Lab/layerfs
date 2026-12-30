//! The call table and its dispatcher. Both platforms exercise argument
//! validation before effects. The Unix family and doctor cases require
//! the full table. Native Windows has its own direct calls and refusals.
#[cfg(windows)]
#[path = "native_table.rs"]
pub(super) mod native;
use layerfs_api::{families, json, keys, size, Call, Kind};
use layerfs_protocol::sdk::SdkValue;
use std::path::Path;

fn map(fields: &[(&str, SdkValue)]) -> SdkValue {
    SdkValue::Map(
        fields
            .iter()
            .map(|(n, v)| ((*n).to_owned(), v.clone()))
            .collect(),
    )
}

fn t(s: &str) -> SdkValue {
    SdkValue::text(s)
}

/// One call in a private temporary home, its events kept.
fn run(name: &str, args: SdkValue) -> (Result<SdkValue, (String, String)>, Vec<SdkValue>) {
    let home = tempdir();
    let mut events = Vec::new();
    let outcome = layerfs_api::call(
        Some(crate::root::root_of(&home)),
        name,
        args,
        &mut |event| events.push(event),
    );
    let _ = std::fs::remove_dir_all(&home);
    (outcome.map_err(|r| (r.code, r.message)), events)
}

static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn tempdir() -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "layerfs-calls-{}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn code(name: &str, args: SdkValue) -> String {
    match run(name, args).0 {
        Ok(value) => format!("ok {}", json::print(&value)),
        Err((code, message)) => format!("{code}: {message}"),
    }
}

#[cfg(unix)]
#[test]
fn dispatch_rules_match_the_original_call_sets() {
    const HOST_ROUTE: [&str; 26] = [
        "file.read",
        "file.stat",
        "file.list",
        "file.glob",
        "file.grep",
        "file.history",
        "file.blame",
        "file.write",
        "file.edit",
        "file.mkdir",
        "file.rm",
        "file.cp",
        "file.mv",
        "file.apply",
        "commit.get",
        "commit.list",
        "commit.diff",
        "branch.get",
        "branch.list",
        "branch.fork",
        "branch.remove",
        "branch.merge",
        "branch.publish",
        "project.stats",
        "project.hide_path",
        "store.get",
    ];
    const STOPPABLE: [&str; 7] = [
        "store.move",
        "store.compact",
        "store.upgrade",
        "backup.create",
        "backup.restore",
        "project.init",
        "project.export",
    ];

    const CANCELLABLE: [&str; 10] = [
        "home.doctor",
        "machine.doctor",
        "store.doctor",
        "sandbox.doctor",
        "project.doctor",
        "backup.doctor",
        "workspace.doctor",
        "store.verify",
        "project.verify",
        "backup.test_write",
    ];

    let calls = layerfs_api::calls();
    for expected in HOST_ROUTE.into_iter().chain(STOPPABLE).chain(CANCELLABLE) {
        assert!(
            calls.iter().any(|c| c.name() == expected),
            "missing {expected}"
        );
    }
    for call in calls {
        let name = call.name();
        let key = name.as_str();
        let cooperative = STOPPABLE.contains(&key);
        let cancellable = CANCELLABLE.contains(&key);
        assert_eq!(call.host_route(), HOST_ROUTE.contains(&key), "{name}");
        assert_eq!(call.handles_stop(), cooperative || cancellable, "{name}");
        assert_eq!(layerfs_api::is_stoppable(key), cooperative, "{name}");
        assert_eq!(layerfs_api::is_cancellable(key), cancellable, "{name}");
    }
    for name in [
        "missing",
        "missing.doctor",
        "file.missing",
        "store.verify.extra",
    ] {
        assert!(!layerfs_api::is_stoppable(name));
        assert!(!layerfs_api::is_cancellable(name));
    }
}

#[test]
fn each_family_holds_its_own_calls_and_names_are_unique() {
    // which calls exist is the contract test's to say (`tests/contract.rs`
    // compares the table with the frozen spec); no count is pinned here
    // while the families move to the 2.0 call surface one package at a time
    let all: Vec<&Call> = layerfs_api::calls();
    // each family holds only its own calls, and has at least one
    for family in families() {
        assert!(!family.calls().is_empty(), "{}", family.name);
        assert!(
            family.calls().iter().all(|c| c.family == family.name),
            "{}",
            family.name
        );
    }
    let mut names: Vec<_> = all.iter().map(|c| c.name()).collect();
    names.sort();
    names.dedup();
    assert_eq!(names.len(), all.len(), "call names are unique");
    // an optional positional is only ever followed by optional ones (D7)
    for c in &all {
        let first_optional = c.args.iter().position(|a| a.optional);
        if let Some(i) = first_optional {
            assert!(c.args[i..].iter().all(|a| a.optional), "{}", c.name());
        }
    }
}

#[test]
fn unknown_calls_and_arguments_are_refused_before_any_effect() {
    assert!(code("fs.read", SdkValue::Null).starts_with("InvalidInput: no call named `fs.read`"));
    #[cfg(unix)]
    assert!(code(
        "project.get",
        map(&[("project", t("shop/api")), ("bogus", t("x"))])
    )
    .starts_with("InvalidInput: project.get: unknown argument `bogus`"));
    #[cfg(windows)]
    assert!(code(
        "commit.get",
        map(&[("project", t("shop/api")), ("bogus", t("x"))])
    )
    .starts_with("InvalidInput: commit.get: unknown argument `bogus`"));
    // a function option never crosses into the library
    assert!(code(
        "store.move",
        map(&[
            ("store", t("s")),
            ("machine", t("m")),
            ("on_progress", t("f"))
        ])
    )
    .starts_with("InvalidInput"));
}

#[cfg(unix)]
#[test]
fn project_family() {
    for call in ["project.get", "project.delete"] {
        let refused = code(call, map(&[("project", SdkValue::Int(1))]));
        assert!(
            refused.starts_with("InvalidInput") && refused.contains("`project` must be a project"),
            "{call}: {refused}"
        );
    }
    assert!(code("project.get", map(&[("project", t("api"))]))
        .starts_with("InvalidInput: project `api` must be written with its Store"));
    assert!(
        code("project.init", map(&[("project", t("shop/api"))])).contains("`folder` is required")
    );
    assert!(code("project.export", map(&[("project", t("shop/api"))]))
        .contains("`destination` is required"));
    assert!(code(
        "project.export",
        map(&[
            ("project", t("shop/api")),
            ("destination", t("/tmp/out")),
            ("commit", t("00"))
        ])
    )
    .starts_with("InvalidInput: project.export: unknown argument `commit`"));
    assert!(code("project.get", map(&[("project", t("shop/API"))])).starts_with("InvalidInput"));
    let reached = code("project.get", map(&[("project", t("shop/api"))]));
    assert!(!reached.starts_with("InvalidInput"), "{reached}");
}

#[test]
fn branch_family() {
    assert!(code("branch.fork", map(&[("project", t("shop/api"))])).contains("`name` is required"));
    // the history calls moved to `commit`, with no alias
    for gone in ["branch.commits", "branch.get_commit", "branch.diff"] {
        assert!(layerfs_api::find(gone).is_none(), "{gone}");
        assert_eq!(
            code(gone, SdkValue::Null),
            format!("InvalidInput: no call named `{gone}`")
        );
    }
    // `from` is optional: main when left off
    let reached = code(
        "branch.fork",
        map(&[("project", t("shop/api")), ("name", t("fix"))]),
    );
    assert!(!reached.starts_with("InvalidInput"), "{reached}");
    let reached = code(
        "branch.fork",
        map(&[
            ("project", t("shop/api")),
            ("name", t("fix")),
            ("from", t("main")),
        ]),
    );
    assert!(!reached.starts_with("InvalidInput"), "{reached}");
}

#[cfg(unix)]
#[test]
fn branch_publish_declares_its_at_expected_and_force_options() {
    // The shell and Node front ends build their arguments from this
    // table, so these options (and their shapes) are the CLI's and SDK's.
    let call = layerfs_api::calls()
        .into_iter()
        .find(|call| call.family == "branch" && call.call == "publish")
        .expect("branch.publish is in the table");
    let declared: Vec<(&str, Kind, bool)> = call
        .options
        .iter()
        .map(|option| (option.name, option.kind, option.optional))
        .collect();
    assert_eq!(
        declared,
        vec![
            ("at", Kind::Name, true),
            ("expected", Kind::Name, true),
            ("force", Kind::Bool, true),
        ]
    );
    assert_eq!(
        call.help,
        "a Branch's head or Commit as main's next head, refusing a stale base"
    );
}

#[cfg(unix)]
#[test]
fn branch_publish_expectations_are_plumbed() {
    for (name, value, why) in [
        ("at", SdkValue::Int(1), "`at` must be text"),
        ("at", SdkValue::Bool(true), "`at` must be text"),
        ("expected", SdkValue::Bool(true), "`expected` must be text"),
        ("expected", SdkValue::Int(1), "`expected` must be text"),
        ("force", t("yes"), "`force` must be true or false"),
        ("force", SdkValue::Int(1), "`force` must be true or false"),
    ] {
        let refused = code(
            "branch.publish",
            map(&[
                ("project", t("shop/api")),
                ("branch", t("work")),
                (name, value),
            ]),
        );
        assert!(refused.contains(why), "{name}: {refused}");
    }
    // An option of the old form is not read as an argument of the call.
    let typo = code(
        "branch.publish",
        map(&[
            ("project", t("shop/api")),
            ("branch", t("work")),
            ("expected_base", t("00")),
        ]),
    );
    assert!(
        typo.starts_with("InvalidInput: branch.publish: unknown argument `expected_base`"),
        "{typo}"
    );
    // A well-shaped expectation reaches the call instead of being refused by
    // argument checking.
    let reached = code(
        "branch.publish",
        map(&[
            ("project", t("shop/api")),
            ("branch", t("work")),
            ("at", t("00")),
            ("expected", t("00")),
            ("force", SdkValue::Bool(true)),
        ]),
    );
    assert!(!reached.starts_with("InvalidInput"), "{reached}");
}

#[cfg(unix)]
#[test]
fn commit_family() {
    assert!(code(
        "commit.list",
        map(&[
            ("project", t("shop/api")),
            ("branch", t("main")),
            ("limit", t("9"))
        ])
    )
    .contains("`limit` must be a whole number"));
    let reached = code(
        "commit.list",
        map(&[("project", t("shop/api")), ("branch", t("main"))]),
    );
    assert!(!reached.starts_with("InvalidInput"), "{reached}");
}

#[cfg(unix)]
#[test]
fn file_family() {
    assert!(code(
        "file.write",
        map(&[
            ("project", t("shop/api")),
            ("branch", t("main")),
            ("path", t("/a"))
        ])
    )
    .contains("`content` is required"));
    assert!(code(
        "file.write",
        map(&[
            ("project", t("shop/api")),
            ("branch", t("main")),
            ("path", t("/a")),
            ("content", SdkValue::Int(1))
        ])
    )
    .contains("`content` must be text or bytes"));
    // a change names its fields as the single calls do (`from`, `to`), so
    // a folder scope sees its paths; the old names are refused
    let moved = SdkValue::List(vec![map(&[
        ("op", t("mv")),
        ("from_path", t("/a")),
        ("to", t("/b")),
    ])]);
    assert!(code(
        "file.apply",
        map(&[
            ("project", t("shop/api")),
            ("branch", t("main")),
            ("changes", moved)
        ])
    )
    .contains("`from_path` is not a change field"));
    // `--mode` is octal text, as `file stat` answers it
    assert!(code(
        "file.mkdir",
        map(&[
            ("project", t("shop/api")),
            ("branch", t("dev")),
            ("path", t("/d")),
            ("mode", t("644"))
        ])
    )
    .contains("`mode` is octal text"));
    // a window is 1 line or more (the reply budget bounds its answer, not
    // a line count); `--old-string` is required
    let read = |limit: &str| {
        code(
            "file.read",
            map(&[
                ("project", t("shop/api")),
                ("branch", t("main")),
                ("path", t("/a")),
                ("limit", SdkValue::Int(limit.parse().unwrap())),
            ]),
        )
    };
    assert!(read("0").contains("`limit` is 1 or more"), "{}", read("0"));
    assert!(!read("50000").contains("`limit`"), "{}", read("50000"));
    assert!(code(
        "file.edit",
        map(&[
            ("project", t("shop/api")),
            ("branch", t("dev")),
            ("path", t("/a")),
            ("new_string", t("x"))
        ])
    )
    .contains("file.edit: `old_string` is required"));
    let reached = code(
        "file.read",
        map(&[
            ("project", t("shop/api")),
            ("branch", t("main")),
            ("path", t("/a")),
        ]),
    );
    assert!(!reached.starts_with("InvalidInput"), "{reached}");
}

#[cfg(unix)]
#[test]
fn sandbox_family() {
    assert!(code("sandbox.create", map(&[])).contains("`name` is required"));
    // `machine` is optional (#536 §10): the create reaches the library
    let reached = code("sandbox.create", map(&[("name", t("tests"))]));
    assert!(!reached.contains("`machine`"), "{reached}");
    // records layout 4: a Sandbox is bound to no project, and mounts no
    // Workspace when it is made
    for (name, value) in [
        ("project", t("shop/api")),
        ("writeback", SdkValue::Bool(true)),
    ] {
        let refused = code(
            "sandbox.create",
            map(&[("name", t("tests")), (name, value)]),
        );
        assert_eq!(
            refused,
            format!("InvalidInput: sandbox.create: unknown argument `{name}`")
        );
    }
    // `--workspaces K` is bounded (1..=256)
    for k in [0, 257] {
        let refused = code(
            "sandbox.create",
            map(&[("name", t("tests")), ("workspaces", SdkValue::Int(k))]),
        );
        assert!(refused.starts_with("InvalidInput"), "{k}: {refused}");
    }
    let reached = code(
        "sandbox.remove",
        map(&[("sandbox", t("tests")), ("force", SdkValue::Bool(true))]),
    );
    assert!(!reached.starts_with("InvalidInput"), "{reached}");
    // ruling R1: the old names are gone, with no alias
    for gone in ["sandbox.close", "logs.sandbox"] {
        assert_eq!(
            code(gone, SdkValue::Null),
            format!("InvalidInput: no call named `{gone}`")
        );
    }
}

#[cfg(unix)]
#[test]
fn workspace_status_and_changes_check_their_path() {
    // #1646: a folder from the root, `/` at its ends trimmed as the daemon
    // does; a part no name can be matched no change and answered none
    let refused = |answer: &str| answer.starts_with("InvalidInput: `path` is a folder");
    let reached = |answer: &str| answer.starts_with("NotFound: no Sandbox named tests");
    let long = format!("src/{}", "a".repeat(256));
    let longest = format!("src/{}", "a".repeat(255));
    for name in ["workspace.status", "workspace.changes"] {
        let with = |path: &str| {
            let args = map(&[("workspace", t("tests:dev")), ("path", t(path))]);
            code(name, args)
        };
        let unmatched = ["./src", ".", "..", "src/.", "src/../src", "a//b", "/./"];
        let names = ["/src/./", "src/a\0b", "src\\lib", long.as_str()];
        for path in unmatched.into_iter().chain(names) {
            let answer = with(path);
            assert!(refused(&answer), "{name} {path}: {answer}");
        }
        let folders = ["src", "/src", "/src/", "src/lib", "//src", "src//", "/", ""];
        let names = [longest.as_str(), "src/.a", "..."];
        for path in folders.into_iter().chain(names) {
            let answer = with(path);
            assert!(reached(&answer), "{name} {path}: {answer}");
        }
    }
    // the path a `workspace.changes` cursor carries is checked the same way,
    // and a different explicit path is refused as before
    let cursor = |path: &str| {
        let fields = [("workspace", t("tests:dev")), ("path", t(path))];
        layerfs_home::reply::cursor::make("workspace.changes", t("i0"), &fields)
    };
    let resumed = |carried: &str, path: Option<&str>| {
        let cursor = t(&cursor(carried));
        let mut args = vec![("workspace", t("tests:dev")), ("cursor", cursor)];
        args.extend(path.map(|path| ("path", t(path))));
        code("workspace.changes", map(&args))
    };
    let carried = [
        ("./src", None),
        ("./src", Some("./src")),
        ("src\\lib", None),
    ];
    for (carried, path) in carried {
        let answer = resumed(carried, path);
        assert!(refused(&answer), "{carried} {path:?}: {answer}");
    }
    for (carried, path) in [("src", None), ("src", Some("src")), ("/src/", None)] {
        let answer = resumed(carried, path);
        assert!(reached(&answer), "{carried} {path:?}: {answer}");
    }
    let other = resumed("src", Some("lib"));
    assert!(other.contains("the cursor carries the filters"), "{other}");
}

#[cfg(unix)]
#[test]
fn workspace_family() {
    assert!(
        code("workspace.exec", map(&[("workspace", t("tests:dev"))]))
            .contains("`command` is required")
    );
    // a Workspace by its name (#536 C3); the path form is gone (2.0)
    let reached = code("workspace.status", map(&[("workspace", t("tests:dev"))]));
    assert!(!reached.starts_with("InvalidInput"), "{reached}");
    let refused = code(
        "workspace.status",
        map(&[("workspace", t("tests:/workspaces/1"))]),
    );
    assert!(refused.starts_with("InvalidInput"), "{refused}");
    // the changes page by page: its limit and cursor are checked before
    // the Workspace is reached
    let changes = layerfs_api::find("workspace.changes").unwrap();
    assert_eq!(changes.paging, layerfs_api::Paging::Cursor);
    let limit = code(
        "workspace.changes",
        map(&[("workspace", t("tests:dev")), ("limit", SdkValue::Int(0))]),
    );
    assert!(limit.contains("`limit` is 1 to 1000"), "{limit}");
    let cursor = code(
        "workspace.changes",
        map(&[
            ("workspace", t("tests:dev")),
            ("cursor", t("bm90LWEtY3Vyc29y")),
        ]),
    );
    assert!(
        cursor.contains("`cursor` is not the `next_cursor`"),
        "{cursor}"
    );
    let mount = layerfs_api::find("workspace.mount").unwrap();
    let options: Vec<_> = mount.options.iter().map(|o| (o.name, o.kind)).collect();
    // records layout 4: a mount names its project and Branch, and the
    // Sandbox it runs in or the host (host mode, H-2)
    let args: Vec<_> = mount.args.iter().map(|a| a.name).collect();
    assert_eq!(args, ["project", "branch"]);
    assert_eq!(
        options,
        [
            ("sandbox", Kind::Name),
            ("host", Kind::Bool),
            ("path", Kind::Text),
            ("name", Kind::Name),
            ("writeback", Kind::Bool),
            ("allow_other", Kind::Bool),
            ("force", Kind::Bool)
        ]
    );
    let refused = code(
        "workspace.mount",
        map(&[("project", t("shop/api")), ("branch", t("main"))]),
    );
    assert!(refused.starts_with("InvalidInput"), "{refused}");
    assert!(refused.contains("--sandbox <sandbox>"), "{refused}");
    assert!(refused.contains("--host"), "{refused}");
    // cancel (was exec_cancel): the Workspace, and an exec id to end one
    let cancel = layerfs_api::find("workspace.cancel").unwrap();
    let args: Vec<_> = cancel.args.iter().map(|a| (a.name, a.kind)).collect();
    assert_eq!(args, [("workspace", Kind::Text)]);
    let options: Vec<_> = cancel.options.iter().map(|o| (o.name, o.kind)).collect();
    assert_eq!(options, [("exec", Kind::Text)]);
    assert!(layerfs_api::find("workspace.exec_cancel").is_none());
    let exec = layerfs_api::find("workspace.exec").unwrap();
    assert!(!exec.options.iter().any(|o| o.name == "exec_id"));
    assert!(exec.options.iter().any(|o| o.name == "env" && o.repeat));
}

#[cfg(unix)]
#[test]
fn machine_family() {
    assert!(code(
        "machine.create",
        map(&[
            ("name", t("dev")),
            ("platform", t("lima")),
            ("memory", t("8Q"))
        ])
    )
    .contains("`memory` is a size"));
    let reached = code("machine.list", SdkValue::Null);
    assert!(!reached.starts_with("InvalidInput"), "{reached}");
}

#[cfg(unix)]
#[test]
fn store_family() {
    assert!(code("store.move", map(&[("store", t("shop"))])).contains("`machine` is required"));
    // a required option is refused before the call runs
    for call in ["store.attach", "store.detach"] {
        assert!(code(call, map(&[("store", t("pg"))])).contains("`machine` is required"));
    }
    // the old names are gone, with no alias
    for gone in [
        "store.status",
        "store.stats",
        "store.push",
        "store.pull",
        "store.save_auth",
        "store.auths",
        "store.remove_auth",
        "store.update",
    ] {
        assert!(layerfs_api::find(gone).is_none(), "{gone}");
    }
    let reached = code("store.list", SdkValue::Null);
    assert!(!reached.starts_with("InvalidInput"), "{reached}");
}

#[cfg(unix)]
#[test]
fn backup_family() {
    assert!(code("backup.create", map(&[("store", t("shop"))])).contains("`bucket` is required"));
    assert!(code(
        "backup.restore",
        map(&[("bucket", t("b")), ("store", t("shop"))])
    )
    .contains("`file` is required"));
    // the key's secret is an option; both key options are required
    let connect = map(&[("name", t("b")), ("url", t("http://127.0.0.1:9/b"))]);
    assert!(code("backup.connect", connect).contains("`access_key` is required"));
    let connect = map(&[
        ("name", t("b")),
        ("url", t("http://127.0.0.1:9/b")),
        ("access_key", t("AKID")),
    ]);
    assert!(code("backup.connect", connect).contains("`secret_key` is required"));
    // the table says so, and its JSON tells the front ends
    let table = json::parse(&layerfs_api::table_json()).unwrap();
    let entry = |name: &str| {
        let SdkValue::List(calls) = &table else {
            panic!("the table is a list")
        };
        let (family, call) = name.split_once('.').unwrap();
        calls
            .iter()
            .find(|c| c.get_text("family") == Some(family) && c.get_text("call") == Some(call))
            .cloned()
            .unwrap()
    };
    for (name, required) in [
        ("backup.connect", ["access_key", "secret_key"]),
        ("store.attach", ["machine", "machine"]),
        ("file.edit", ["old_string", "new_string"]),
    ] {
        let Some(SdkValue::List(options)) = entry(name).get("options").cloned() else {
            panic!("{name}: options")
        };
        for option in options {
            let want = required.contains(&option.get_text("name").unwrap());
            let said = option.get("required") == Some(&SdkValue::Bool(true));
            assert_eq!(said, want, "{name} {:?}", option.get_text("name"));
        }
    }
    let reached = code("backup.list", SdkValue::Null);
    assert!(!reached.starts_with("InvalidInput"), "{reached}");
}

#[test]
fn json_round_trips_every_value() {
    let value = map(&[
        ("a", SdkValue::Int(-12)),
        ("b", t("x\"y\\z\n\u{1}é😀")),
        (
            "c",
            SdkValue::List(vec![
                SdkValue::Null,
                SdkValue::Bool(true),
                SdkValue::Bool(false),
            ]),
        ),
        ("d", SdkValue::Bytes(vec![0xff, 0x00, 0x10])),
        ("e", SdkValue::Bytes(b"plain".to_vec())),
    ]);
    let text = json::print(&value);
    let back = json::parse(&text).unwrap();
    let expect = map(&[
        ("a", SdkValue::Int(-12)),
        ("b", t("x\"y\\z\n\u{1}é😀")),
        (
            "c",
            SdkValue::List(vec![
                SdkValue::Null,
                SdkValue::Bool(true),
                SdkValue::Bool(false),
            ]),
        ),
        ("d", SdkValue::Bytes(vec![0xff, 0x00, 0x10])),
        ("e", t("plain")),
    ]);
    assert_eq!(back, expect);
    assert_eq!(json::parse("\"\\ud83d\\ude00\"").unwrap(), t("😀"));
    for bad in [
        "1.5",
        "{\"a\":1,\"a\":2}",
        "[1,",
        "nul",
        "\"\\ud83d\"",
        "1 2",
    ] {
        assert!(json::parse(bad).is_err(), "{bad}");
    }
    assert_eq!(
        json::unbase64(&json::base64(b"any carnal pleas")).unwrap(),
        b"any carnal pleas"
    );
}

#[test]
fn sizes_and_keys() {
    assert_eq!(size("512"), Some(512));
    assert_eq!(size("64K"), Some(64 << 10));
    assert_eq!(size("8G"), Some(8 << 30));
    assert_eq!(size("8T"), None);
    assert_eq!(keys::snake_name("exitCode"), "exit_code");
    assert_eq!(keys::snake_name("nextPagePos"), "next_page_pos");
    assert_eq!(keys::snake_name("/src/README.md"), "/src/README.md");
    assert_eq!(keys::snake_name("Makefile"), "Makefile");
    assert!(layerfs_api::calls()
        .into_iter()
        .flat_map(|c| c.args.iter().chain(c.options))
        .all(|a| a.name == a.name.to_lowercase()));
    #[cfg(unix)]
    assert!(layerfs_api::calls()
        .into_iter()
        .flat_map(|c| c.options)
        .any(|a| a.kind == Kind::Function));
    #[cfg(windows)]
    assert!(layerfs_api::calls()
        .into_iter()
        .flat_map(|c| c.options)
        .all(|a| a.kind != Kind::Function));
}

#[test]
fn an_explicit_home_must_be_absolute() {
    let mut events = Vec::new();
    let refused = layerfs_api::call(
        Some(crate::root::root_of(Path::new("relative"))),
        "machine.list",
        SdkValue::Null,
        &mut |e| events.push(e),
    )
    .unwrap_err();
    assert_eq!(refused.code, "InvalidInput");
}

#[path = "../support/windows_table.rs"]
mod windows_table;

#[cfg(unix)]
#[test]
fn the_source_is_one_file_per_call_under_its_family() {
    // src/ holds lib.rs, the call machinery (dispatch/, layerfs-project#107),
    // the host worker (worker/) and families/ (#828), which holds its mod.rs
    // and one folder per family plus the separately checked Windows tree.
    // Each family has one <call>.rs per call, here or in a purpose
    // subfolder (#828), and a mod.rs in each folder, nothing else.
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let names = |dir: &std::path::Path| -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    };
    assert_eq!(names(&root), ["dispatch", "families", "lib.rs", "worker"]);
    let src = root.join("families");
    let mut expected: Vec<String> = families().iter().map(|f| f.name.to_owned()).collect();
    expected.push("mod.rs".to_owned());
    expected.push("windows".to_owned());
    expected.sort();
    assert_eq!(names(&src), expected);
    #[cfg(unix)]
    assert!(layerfs_api::find("workspace.rename").is_none());
    // the call files under `dir`, each folder holding its mod.rs
    fn call_files(dir: &std::path::Path, files: &mut Vec<String>) {
        let mut has_mod = false;
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            let name = path.file_name().unwrap().to_str().unwrap().to_owned();
            if path.is_dir() {
                call_files(&path, files);
            } else if name == "mod.rs" {
                has_mod = true;
            } else {
                files.push(name);
            }
        }
        assert!(has_mod, "{} has no mod.rs", dir.display());
    }
    for family in families() {
        let mut expected: Vec<String> = family
            .calls()
            .iter()
            .map(|c| format!("{}.rs", c.call))
            .collect();
        expected.sort();
        let mut files = Vec::new();
        call_files(&src.join(family.name), &mut files);
        files.sort();
        assert_eq!(files, expected, "{}", family.name);
    }
}

#[cfg(all(feature = "machine", target_os = "macos"))]
#[test]
fn native_machine_images_reports_host_userland_without_a_bundle() {
    let args = map(&[
        ("machine", t(layerfs_home::names::HOST_MACHINE)),
        ("detail", SdkValue::Bool(true)),
    ]);
    let (outcome, events) = run("machine.images", args);
    let result = outcome.unwrap();
    assert_eq!(result.get_text("mode"), Some("host"));
    assert_eq!(result.get("items"), Some(&SdkValue::List(vec![])));
    // the host's Docker is read only with `--with docker`
    assert_eq!(result.get("images"), None);
    assert!(events.is_empty());
    // no image on macOS native: a load or prune is refused, naming why
    for (call, args) in [
        (
            "machine.load_image",
            map(&[
                ("machine", t(layerfs_home::names::HOST_MACHINE)),
                ("image", t("alpine:3")),
            ]),
        ),
        (
            "machine.prune",
            map(&[
                ("machine", t(layerfs_home::names::HOST_MACHINE)),
                ("unused", SdkValue::Bool(true)),
            ]),
        ),
    ] {
        let home = tempdir();
        let error = layerfs_api::call(Some(crate::root::root_of(&home)), call, args, &mut |_| {})
            .unwrap_err();
        let _ = std::fs::remove_dir_all(&home);
        assert_eq!(error.code, "Unsupported", "{call}");
        assert_eq!(error.detail.get_text("reason"), Some("host"), "{call}");
    }
}

#[cfg(unix)]
#[test]
fn a_migrated_entry_declares_its_forms_and_the_others_declare_none() {
    use layerfs_api::{Paging, Profile};
    let migrated: Vec<String> = layerfs_api::calls()
        .into_iter()
        .filter(|call| call.form.is_some())
        .map(|call| call.name())
        .collect();
    let machine = [
        "machine.list",
        "machine.get",
        "machine.images",
        "machine.load_image",
        "machine.prune",
        "machine.stats",
        "machine.files",
        "machine.log",
        "machine.start",
        "machine.stop",
        "machine.create",
        "machine.remove",
        "machine.update",
        "machine.tree",
        "machine.doctor",
    ];
    let home = [
        "home.init",
        "home.get",
        "home.log",
        "home.clear_log",
        "home.doctor",
        "home.move",
    ];
    let branch = [
        "branch.list",
        "branch.get",
        "branch.fork",
        "branch.merge",
        "branch.publish",
        "branch.remove",
    ];
    let commit = ["commit.list", "commit.get", "commit.diff"];
    let file = [
        "file.read",
        "file.stat",
        "file.list",
        "file.glob",
        "file.grep",
        "file.history",
        "file.blame",
        "file.write",
        "file.edit",
        "file.rm",
        "file.mkdir",
        "file.mv",
        "file.cp",
        "file.apply",
    ];
    let project = [
        "project.init",
        "project.list",
        "project.get",
        "project.stats",
        "project.doctor",
        "project.verify",
        "project.export",
        "project.delete",
        "project.hide_path",
    ];
    let sandbox = [
        "sandbox.create",
        "sandbox.list",
        "sandbox.get",
        "sandbox.remove",
        "sandbox.files",
        "sandbox.log",
        "sandbox.tree",
        "sandbox.doctor",
    ];
    let workspace = [
        "workspace.list",
        "workspace.mount",
        "workspace.exec",
        "workspace.cancel",
        "workspace.commit",
        "workspace.unmount",
        "workspace.status",
        "workspace.changes",
        "workspace.doctor",
    ];
    let store = [
        "store.list",
        "store.get",
        "store.create",
        "store.connect",
        "store.disconnect",
        "store.attach",
        "store.detach",
        "store.move",
        "store.remove",
        "store.compact",
        "store.upgrade",
        "store.repair_mount_holders",
        "store.tree",
        "store.doctor",
        "store.verify",
    ];
    let after = [
        "backup.connect",
        "backup.disconnect",
        "backup.list",
        "backup.create",
        "backup.restore",
        "backup.doctor",
        "backup.test_write",
    ];
    // in family order: home, project, branch, commit, file, sandbox, …
    assert_eq!(
        migrated,
        [
            &home[..],
            &project[..],
            &branch[..],
            &commit[..],
            &file[..],
            &sandbox[..],
            &workspace[..],
            &machine[..],
            &store[..],
            &after[..],
        ]
        .concat()
    );
    for call in layerfs_api::calls() {
        if let Some(form) = call.form {
            // every short key is a long key, and no key is listed twice
            for key in form.always.iter().chain(form.sometimes) {
                assert!(form.long.contains(key), "{}: {key}", call.name());
                assert!(
                    !(form.always.contains(key) && form.sometimes.contains(key)),
                    "{}: {key}",
                    call.name()
                );
            }
            // a paged call answers items and a cursor
            if call.paging == Paging::Cursor {
                assert!(form.part("items").is_some(), "{}", call.name());
                assert!(form.sometimes.contains(&"next_cursor"), "{}", call.name());
                assert!(call.arg("limit").is_some() && call.arg("cursor").is_some());
            }
        } else {
            // not migrated: nothing of the new surface is declared yet
            assert!(call.with.is_empty(), "{}", call.name());
            assert_eq!(call.paging, Paging::None, "{}", call.name());
            assert_eq!(call.profile, Profile::Full, "{}", call.name());
        }
    }
    let get = layerfs_api::find("home.get").unwrap();
    let sections: Vec<_> = get.with.iter().map(|section| section.name).collect();
    assert_eq!(sections, ["platforms", "tree"]);
}

#[cfg(unix)]
#[test]
fn the_global_options_are_taken_out_before_the_check_on_every_call() {
    // `detail` is accepted by a call that is not migrated and changes nothing
    let reached = code("backup.list", map(&[("detail", SdkValue::Bool(true))]));
    assert!(reached.starts_with("ok "), "{reached}");
    assert!(code("backup.list", map(&[("detail", t("yes"))]))
        .starts_with("InvalidInput: backup.list: `detail` must be true or false"));
    // a section the entry does not declare is refused, naming what it takes
    let refused = code(
        "home.get",
        map(&[("with", SdkValue::List(vec![t("live")]))]),
    );
    assert_eq!(
        refused,
        "InvalidInput: home.get: `with` names `live`; this call takes platforms, tree"
    );
    let refused = code("backup.list", map(&[("with", t("live"))]));
    assert_eq!(
        refused,
        "InvalidInput: backup.list: `with` names `live`, and this call takes no section"
    );
    let refused = code("store.list", map(&[("with", t("live"))]));
    assert_eq!(
        refused,
        "InvalidInput: store.list: `with` names `live`; this call takes stats, format"
    );
    // an empty list asks for nothing
    let reached = code("store.list", map(&[("with", SdkValue::List(vec![]))]));
    assert!(reached.starts_with("ok "), "{reached}");
}

#[test]
fn every_argument_the_old_name_list_redacted_is_flagged_on_its_entry() {
    // the dispatcher's name list is gone: until its family is migrated, an
    // argument of one of its names keeps its flag, so no value it hid
    // enters the call log
    use layerfs_api::Redact;
    let bytes = [
        "command", "message", "old", "new", "password", "url", "pattern",
    ];
    let paths = [
        "path",
        "left_path",
        "right_path",
        "from_path",
        "to_path",
        "path_prefix",
    ];
    for call in layerfs_api::calls() {
        for arg in call.args.iter().chain(call.options) {
            if arg.kind != Kind::Text {
                continue;
            }
            if bytes.contains(&arg.name) {
                assert_eq!(arg.redact, Redact::Bytes, "{} {}", call.name(), arg.name);
            } else if paths.contains(&arg.name) {
                assert_eq!(arg.redact, Redact::Path, "{} {}", call.name(), arg.name);
            }
        }
    }
}

/// The guest worker's build (no `machine` feature) refuses each machine call
/// that runs on the host, naming it.
#[cfg(all(unix, not(feature = "machine")))]
#[test]
fn a_guest_build_refuses_a_machine_call_naming_it() {
    for (name, args) in [
        ("machine.list", SdkValue::Null),
        ("machine.stop", map(&[("machine", t("dev"))])),
    ] {
        let (outcome, _) = run(name, args);
        assert_eq!(
            outcome.unwrap_err(),
            ("Unsupported".to_owned(), format!("{name} runs on the host"))
        );
    }
}

/// `--full` left `project doctor` and `backup doctor` with no alias: the
/// library refuses it as an unknown argument before anything is read; the
/// other doctors and the trees take it.
#[cfg(unix)]
#[test]
fn the_full_that_left_two_doctors_is_refused_with_no_alias() {
    for (name, word, value) in [
        ("project.doctor", "project", "shop/web"),
        ("backup.doctor", "bucket", "r2"),
    ] {
        let refused = code(
            name,
            map(&[(word, t(value)), ("full", SdkValue::Bool(true))]),
        );
        assert_eq!(
            refused,
            format!("InvalidInput: {name}: unknown argument `full`")
        );
    }
    // a Workspace doctor names its Workspace as `<sandbox>:<name>`
    let refused = code("workspace.doctor", map(&[("workspace", t("dev"))]));
    assert!(
        refused.starts_with("InvalidInput: workspace.doctor: "),
        "{refused}"
    );
    let refused = code(
        "workspace.doctor",
        map(&[("workspace", t("dev:a")), ("full", SdkValue::Bool(true))]),
    );
    assert_eq!(
        refused,
        "InvalidInput: workspace.doctor: unknown argument `full`"
    );
}

/// A remedy's shell words come from the call table as `layerfs help`
/// prints the call: positionals in order, then each option; a step the
/// shell cannot say has none.
#[cfg(unix)]
#[test]
fn a_remedy_step_s_argv_is_the_call_table_s() {
    use layerfs_inspect::doctor::remedy::{Safety, Step};
    let step = |call: &'static str, args: &[(&str, SdkValue)]| Step {
        call,
        args: map(args),
        safety: Safety::Disruptive,
    };
    // the Ephemeral-AI-Lab/layerfs#748 candidate, spelled either way
    for call in ["store.repair-mount-holders", "store.repair_mount_holders"] {
        let words = layerfs_api::argv(&step(
            call,
            &[
                ("project", t("lab/app")),
                ("branch", t("work")),
                ("action", t("settle")),
                ("op", t("00112233445566778899aabbccddeeff")),
                ("force", SdkValue::Bool(true)),
            ],
        ));
        assert_eq!(
            words.unwrap(),
            [
                "layerfs",
                "store",
                "repair-mount-holders",
                "lab/app",
                "work",
                "settle",
                "--op",
                "00112233445566778899aabbccddeeff",
                "--force"
            ]
        );
    }
    let words = layerfs_api::argv(&step(
        "store.repair_mount_holders",
        &[
            ("project", t("lab/app")),
            ("branch", t("--force")),
            ("action", t("settle")),
            ("op", t("00112233445566778899aabbccddeeff")),
            ("expect_dead", SdkValue::Bool(true)),
        ],
    ));
    assert_eq!(
        words.unwrap(),
        [
            "layerfs",
            "store",
            "repair-mount-holders",
            "--op",
            "00112233445566778899aabbccddeeff",
            "--expect-dead",
            "--",
            "lab/app",
            "--force",
            "settle",
        ],
    );
    // a false flag and a null value are left out; a number is its digits
    let words = layerfs_api::argv(&step(
        "sandbox.remove",
        &[("sandbox", t("dev")), ("force", SdkValue::Bool(false))],
    ));
    assert_eq!(words.unwrap(), ["layerfs", "sandbox", "remove", "dev"]);
    let words = layerfs_api::argv(&step(
        "store.repair_mount_holders",
        &[
            ("project", t("lab/app")),
            ("branch", t("work")),
            ("action", t("list")),
            ("limit", SdkValue::Int(10)),
            ("cursor", SdkValue::Null),
        ],
    ));
    assert_eq!(
        words.unwrap(),
        [
            "layerfs",
            "store",
            "repair-mount-holders",
            "lab/app",
            "work",
            "list",
            "--limit",
            "10"
        ]
    );
    // a Commit message is `-m`
    let words = layerfs_api::argv(&step(
        "workspace.commit",
        &[("workspace", t("dev:a")), ("message", t("save"))],
    ));
    assert_eq!(
        words.unwrap(),
        ["layerfs", "workspace", "commit", "dev:a", "-m", "save"]
    );
    // what the shell cannot say: no such call, an undeclared or missing
    // argument, a secret read from stdin, content read from stdin
    for (call, args) in [
        ("store.nope", vec![("store", t("s"))]),
        (
            "sandbox.remove",
            vec![("sandbox", t("dev")), ("bogus", t("x"))],
        ),
        ("sandbox.remove", vec![]),
        (
            "store.connect",
            vec![
                ("name", t("pg")),
                ("url", t("postgresql://db/x")),
                ("password", t("pw")),
            ],
        ),
        (
            "file.write",
            vec![
                ("project", t("s/p")),
                ("branch", t("b")),
                ("path", t("/a")),
                ("content", t("x")),
            ],
        ),
    ] {
        assert_eq!(layerfs_api::argv(&step(call, &args)), None, "{call}");
    }
    // every call the table names is sayable with its required arguments
    // only, when none is read from stdin
    for entry in layerfs_api::calls() {
        let needs_stdin = (entry.args.iter().chain(entry.options)).any(|arg| {
            (!arg.optional || arg.required)
                && (arg.shell.is_some() || matches!(arg.kind, Kind::Content | Kind::Json))
        });
        if needs_stdin {
            continue;
        }
        let args: Vec<(&str, SdkValue)> = (entry.args.iter().filter(|arg| !arg.optional))
            .chain(entry.options.iter().filter(|arg| arg.required))
            .map(|arg| {
                let value = match arg.kind {
                    Kind::Int => SdkValue::Int(1),
                    Kind::Bool => SdkValue::Bool(true),
                    _ => t("x"),
                };
                (arg.name, value)
            })
            .collect();
        let name: &'static str = Box::leak(entry.name().into_boxed_str());
        let words =
            layerfs_api::argv(&step(name, &args)).unwrap_or_else(|| panic!("{name}: no argv"));
        let shell = format!("layerfs {} {}", entry.family, entry.call.replace('_', "-"));
        assert!(words.join(" ").starts_with(&shell), "{name}: {words:?}");
    }
}

/// An empty Commit id (`--expected ""` from a failed shell lookup) is
/// refused `InvalidInput` as the Store refuses any text that is no Commit
/// id, before any route is chosen: in an empty home, so no Store is read.
#[test]
fn an_empty_commit_id_is_refused_before_any_route() {
    let refusal =
        "InvalidInput: `` is not a Commit id: give its 66 characters, or a prefix of 8 or more";
    let mut marked = Vec::new();
    for entry in layerfs_api::calls() {
        let all = || entry.args.iter().chain(entry.options);
        for guard in all().filter(|arg| arg.commit_id) {
            marked.push(format!("{}.{}", entry.name(), guard.name));
            let args: Vec<(&str, SdkValue)> = all()
                .filter(|arg| arg.name == guard.name || !arg.optional || arg.required)
                .map(|arg| {
                    let value = match arg.kind {
                        _ if arg.name == guard.name => t(""),
                        Kind::Project => t("shop/api"),
                        Kind::Int => SdkValue::Int(1),
                        Kind::Bool => SdkValue::Bool(true),
                        Kind::Json => SdkValue::List(Vec::new()),
                        _ if arg.name == "path" || arg.name == "to" => t("/a"),
                        _ => t("x"),
                    };
                    (arg.name, value)
                })
                .collect();
            let name = entry.name();
            assert_eq!(code(&name, map(&args)), refusal, "{name} {}", guard.name);
        }
    }
    // every head guard, path guard and `at`, and the references that may
    // name a Commit
    for entry in layerfs_api::calls() {
        for arg in entry.options {
            if matches!(arg.name, "expected" | "unchanged_since" | "at") {
                assert!(arg.commit_id, "{}.{}", entry.name(), arg.name);
            }
        }
    }
    #[cfg(unix)]
    for named in [
        "file.write.unchanged_since",
        "file.edit.expected",
        "file.rm.unchanged_since",
        "file.mv.expected",
        "file.cp.from",
        "file.apply.expected",
        "commit.get.commit",
        "commit.diff.ref",
        "commit.diff.from",
        "branch.fork.from",
        "branch.fork.at",
        "branch.merge.expected",
        "branch.publish.expected",
        "workspace.commit.expected",
    ] {
        assert!(marked.iter().any(|m| m == named), "{named} is not marked");
    }
    #[cfg(windows)]
    assert_eq!(
        marked,
        ["branch.fork.from", "branch.fork.at", "commit.get.commit"]
    );
}

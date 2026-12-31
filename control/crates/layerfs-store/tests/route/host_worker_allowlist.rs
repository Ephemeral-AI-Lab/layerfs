//! The host worker's allowlists, through its public entries: `read::serve`
//! knows every bounded read and refuses writes and unbounded arguments
//! before it touches the home; `write::header` takes the metadata writes
//! (branch fork, remove, merge, publish and project hide_path) from SQLite
//! and PostgreSQL callers alike.
use layerfs_protocol::sdk::SdkValue;
use layerfs_store::admin::host_worker::{read, write};
use std::path::{Path, PathBuf};

const READS: [&str; 13] = [
    "file.read",
    "file.stat",
    "file.list",
    "file.glob",
    "file.grep",
    "file.history",
    "file.blame",
    "commit.get",
    "commit.list",
    "commit.diff",
    "branch.list",
    "project.stats",
    "store.stats",
];

/// An empty home of this test's own: a request that passes the allowlist
/// fails later, on the missing Store, never on the allowlist.
fn home(tag: &str) -> PathBuf {
    let home = std::env::temp_dir().join(format!("lfs-allowlist-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(&home).unwrap();
    home
}

fn read_code(home: &Path, method: &str, project: &str, fields: SdkValue) -> String {
    let request = SdkValue::map([
        ("method", SdkValue::text(method)),
        ("store", SdkValue::text("bench")),
        ("project", SdkValue::text(project)),
        ("fields", fields),
    ]);
    match read::serve(home, &request) {
        Ok(_) => "ok".to_owned(),
        Err(refusal) => refusal.code,
    }
}

fn project_of(method: &str) -> &'static str {
    match method {
        "store.stats" => "",
        _ => "app",
    }
}

#[test]
fn read_allowlist_covers_read_methods_and_refuses_writes() {
    let home = home("reads");
    for method in READS {
        let code = read_code(&home, method, project_of(method), SdkValue::map([]));
        assert_ne!(code, "Unsupported", "missing {method}");
    }
    for write in [
        "file.write",
        "file.edit",
        "file.mkdir",
        "file.rm",
        "file.cp",
        "file.mv",
        "file.apply",
        "file.missing",
        "branch.fork",
        "branch.remove",
        "branch.merge",
        "branch.publish",
        "project.hide_path",
    ] {
        let code = read_code(&home, write, "app", SdkValue::map([]));
        assert_eq!(code, "Unsupported", "must reject {write}");
    }
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn file_methods_must_be_classified_before_routing() {
    use layerfs_home::reply::events::Events;
    use layerfs_store::admin::record::store::StoreRecord;
    use layerfs_store::admin::route::{call::store_call, resolve::Target};
    use layerfs_store::data::{file::FileOp, StoreOp};

    let home = home("classification");
    let record = StoreRecord::from_record(
        "bench",
        SdkValue::map([
            ("kind", SdkValue::text("sqlite")),
            ("machine", SdkValue::text("linux-host")),
        ]),
    );
    let target = Target {
        store: "bench".into(),
        project: "app".into(),
        store_ref: record.store_ref().unwrap().clone(),
        record,
    };
    let run = |method| {
        let op = FileOp {
            method,
            args: Vec::new(),
        };
        let op = StoreOp::File(&op);
        let mut sink = |_| {};
        let err = store_call(&home, &mut Events::new(&mut sink), &target, &op).unwrap_err();
        (op.is_write(), err)
    };
    let (_, missing) = run("file.missing");
    assert_eq!(missing.code, "UnknownMethod");
    assert_eq!(missing.message, "no Store method file.missing");
    assert_eq!(missing.detail, SdkValue::Null);
    assert!(home.read_dir().unwrap().next().is_none());
    for method in READS.into_iter().filter(|m| m.starts_with("file.")) {
        let (write, err) = run(method);
        assert_ne!(err.code, "UnknownMethod", "missing {method}");
        assert!(!write, "{method}");
    }
    for method in [
        "file.write",
        "file.edit",
        "file.mkdir",
        "file.rm",
        "file.cp",
        "file.mv",
        "file.apply",
    ] {
        let (write, err) = run(method);
        assert_ne!(err.code, "UnknownMethod", "missing {method}");
        assert!(write, "{method}");
    }
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn read_arguments_are_bounded() {
    let home = home("bounds");
    let refused = |method: &str, fields: SdkValue| {
        read_code(&home, method, project_of(method), fields) == "InvalidInput"
    };
    let main = || SdkValue::text("main");
    let needle = || SdkValue::text("needle");

    assert!(!refused("store.stats", SdkValue::map([])));
    assert!(refused(
        "store.stats",
        SdkValue::map([("extra", SdkValue::Int(1))])
    ));
    // a Store-wide read names no project
    assert_eq!(
        read_code(&home, "store.stats", "app", SdkValue::map([])),
        "InvalidInput"
    );

    assert!(!refused(
        "commit.get",
        SdkValue::map([("commit", SdkValue::text("abc"))])
    ));
    assert!(refused("commit.get", SdkValue::map([])));
    let attempt = || {
        (
            "attempt",
            SdkValue::text("0123456789abcdef0123456789abcdef"),
        )
    };
    assert!(!refused("commit.get", SdkValue::map([attempt()])));
    assert!(refused(
        "commit.get",
        SdkValue::map([attempt(), ("commit", SdkValue::text("abc"))])
    ));

    assert!(!refused("branch.list", SdkValue::map([("name", main())])));
    assert!(refused(
        "branch.list",
        SdkValue::map([("limit", SdkValue::Int(0))])
    ));

    assert!(!refused(
        "file.grep",
        SdkValue::map([
            ("branch", main()),
            ("pattern", needle()),
            ("extended", SdkValue::Bool(true)),
            ("pageSize", SdkValue::Int(50)),
        ])
    ));
    assert!(refused(
        "file.grep",
        SdkValue::map([
            ("branch", main()),
            ("pattern", needle()),
            ("unexpectedField", SdkValue::Bool(true)),
        ])
    ));
    assert!(refused(
        "file.grep",
        SdkValue::map([
            ("branch", main()),
            ("pattern", needle()),
            ("page", SdkValue::Int(1)),
        ])
    ));

    assert!(!refused(
        "file.glob",
        SdkValue::map([("branch", main()), ("pattern", SdkValue::text("**/*.txt"))])
    ));
    assert!(refused(
        "file.glob",
        SdkValue::map([
            ("branch", main()),
            ("pattern", SdkValue::text("**/*.txt")),
            ("page", SdkValue::Int(1)),
        ])
    ));
    assert!(refused(
        "file.list",
        SdkValue::map([
            ("branch", main()),
            ("path", SdkValue::text("/")),
            ("pageSize", SdkValue::Int(50)),
            ("page", SdkValue::Int(1)),
        ])
    ));
    assert!(!refused(
        "file.history",
        SdkValue::map([
            ("branch", main()),
            ("path", SdkValue::text("/a.txt")),
            ("page", SdkValue::Int(1)),
            ("pageSize", SdkValue::Int(20)),
        ])
    ));
    let _ = std::fs::remove_dir_all(&home);
}

/// `file.glob` and `file.grep` pages after the first carry their keyset
/// resume arguments (#1003); the host worker takes them, so later pages stay
/// on the warm worker instead of opening the Store in the CLI.
#[test]
fn list_glob_and_grep_resume_arguments_are_accepted() {
    let home = home("resume");
    let refused =
        |method: &str, fields: SdkValue| read_code(&home, method, "app", fields) == "InvalidInput";
    let main = || SdkValue::text("main");
    let glob = |after: SdkValue| {
        SdkValue::map([
            ("branch", main()),
            ("pattern", SdkValue::text("**/*")),
            ("afterPath", after),
        ])
    };
    assert!(!refused("file.glob", glob(SdkValue::text("/d000/f001.py"))));
    assert!(refused("file.glob", glob(SdkValue::Int(1))));
    // more globs travel as a list of texts
    let globs = |patterns: SdkValue| {
        SdkValue::map([
            ("branch", main()),
            ("pattern", SdkValue::text("*.md")),
            ("patterns", patterns),
        ])
    };
    let listed = SdkValue::List(vec![SdkValue::text("*.txt"), SdkValue::text("/src/*")]);
    assert!(!refused("file.glob", globs(listed)));
    assert!(refused("file.glob", globs(SdkValue::text("*.txt"))));
    assert!(refused(
        "file.glob",
        globs(SdkValue::List(vec![SdkValue::Int(1)]))
    ));

    let grep = |skip: i64| {
        SdkValue::map([
            ("branch", main()),
            ("pattern", SdkValue::text("needle")),
            ("afterPath", SdkValue::text("/d000/f001.py")),
            ("afterRoot", SdkValue::text("/")),
            ("afterSkip", SdkValue::Int(skip)),
            ("afterSkipped", SdkValue::Int(0)),
        ])
    };
    assert!(!refused("file.grep", grep(3)));
    assert!(refused("file.grep", grep(-1)));

    let grep_offset = |offset: i64, line: i64, following: i64| {
        SdkValue::map([
            ("branch", main()),
            ("pattern", SdkValue::text("needle")),
            ("afterPath", SdkValue::text("/big.log")),
            ("afterRoot", SdkValue::text("/")),
            ("afterOffset", SdkValue::Int(offset)),
            ("afterLine", SdkValue::Int(line)),
            ("afterProof", SdkValue::text("a".repeat(64))),
            ("afterFollowing", SdkValue::Int(following)),
            ("afterSkipped", SdkValue::Int(0)),
        ])
    };
    assert!(!refused("file.grep", grep_offset(4096, 42, 2)));
    assert!(refused("file.grep", grep_offset(-1, 42, 0)));
    assert!(refused("file.grep", grep_offset(4096, 0, 0)));
    assert!(refused("file.grep", grep_offset(4096, 42, 2001)));

    let grep_done = SdkValue::map([
        ("branch", main()),
        ("pattern", SdkValue::text("needle")),
        ("afterPath", SdkValue::text("/d000/f001.py")),
        ("afterRoot", SdkValue::text("/")),
        ("afterDone", SdkValue::Bool(true)),
        ("afterSkipped", SdkValue::Int(1)),
    ]);
    assert!(!refused("file.grep", grep_done));

    let read_offset = |commit: Option<&str>, offset: i64, proof: Option<&str>| {
        let mut fields = vec![
            ("branch", main()),
            ("path", SdkValue::text("/big.log")),
            ("startLine", SdkValue::Int(100)),
            ("endLine", SdkValue::Int(200)),
            ("startOffset", SdkValue::Int(offset)),
            ("binary", SdkValue::Bool(true)),
        ];
        if let Some(c) = commit {
            fields.push(("commit", SdkValue::text(c)));
        }
        if let Some(proof) = proof {
            fields.push(("offsetProof", SdkValue::text(proof)));
        }
        SdkValue::Map(fields.into_iter().map(|(k, v)| (k.to_owned(), v)).collect())
    };
    let proof = "a".repeat(64);
    assert!(!refused(
        "file.read",
        read_offset(Some("abcdef01"), 4096, Some(&proof))
    ));
    assert!(refused("file.read", read_offset(None, 4096, Some(&proof))));
    assert!(refused(
        "file.read",
        read_offset(Some("abcdef01"), -1, None)
    ));
    assert!(refused(
        "file.read",
        read_offset(Some("abcdef01"), 4096, None)
    ));
    // a window of any number of lines: the reply budget bounds the answer
    let window = |start: i64, end: i64| {
        SdkValue::map([
            ("branch", main()),
            ("path", SdkValue::text("/big.log")),
            ("startLine", SdkValue::Int(start)),
            ("endLine", SdkValue::Int(end)),
            ("binary", SdkValue::Bool(true)),
        ])
    };
    assert!(!refused("file.read", window(1, 50_000)));
    assert!(refused("file.read", window(10, 9)));

    let list_after = |after: SdkValue| {
        SdkValue::map([
            ("branch", main()),
            ("path", SdkValue::text("/")),
            ("pageSize", SdkValue::Int(50)),
            ("afterName", after),
        ])
    };
    assert!(!refused(
        "file.list",
        list_after(SdkValue::text("f001.txt"))
    ));
    assert!(refused("file.list", list_after(SdkValue::text(""))));
    assert!(refused("file.list", list_after(SdkValue::Int(1))));
    let _ = std::fs::remove_dir_all(&home);
}

fn write_request(method: &str, fields: SdkValue, postgresql: bool) -> SdkValue {
    let mut request = vec![
        ("method", SdkValue::text(method)),
        ("store", SdkValue::text("bench")),
        ("project", SdkValue::text("app")),
        ("body", SdkValue::text("none")),
        ("fields", fields),
    ];
    if postgresql {
        request.push(("login_revision", SdkValue::text("rev-1")));
        request.push(("password", SdkValue::text("secret")));
    }
    SdkValue::Map(
        request
            .into_iter()
            .map(|(name, value)| (name.to_owned(), value))
            .collect(),
    )
}

#[test]
fn metadata_writes_accepted_on_both_stores() {
    let cases: &[(&str, SdkValue)] = &[
        (
            "branch.fork",
            SdkValue::map([
                ("name", SdkValue::text("feat")),
                ("from", SdkValue::text("main")),
            ]),
        ),
        (
            "branch.remove",
            SdkValue::map([("branch", SdkValue::text("feat"))]),
        ),
        (
            "branch.merge",
            SdkValue::map([
                ("branch", SdkValue::text("main")),
                ("with", SdkValue::text("feat")),
                (
                    "units",
                    SdkValue::List(vec![
                        SdkValue::text("*.rs"),
                        SdkValue::map([
                            ("name", SdkValue::text("docs")),
                            ("patterns", SdkValue::List(vec![SdkValue::text("docs/**")])),
                        ]),
                    ]),
                ),
            ]),
        ),
        (
            "branch.publish",
            SdkValue::map([
                ("branch", SdkValue::text("main")),
                ("force", SdkValue::Bool(false)),
            ]),
        ),
        (
            "project.hide_path",
            SdkValue::map([("path", SdkValue::text("/secret"))]),
        ),
    ];
    for (method, fields) in cases {
        let sqlite = write_request(method, fields.clone(), false);
        assert!(
            write::header(&sqlite).is_ok(),
            "SQLite should accept {method}"
        );
        let postgresql = write_request(method, fields.clone(), true);
        assert!(
            write::header(&postgresql).is_ok(),
            "PostgreSQL should accept {method}"
        );
    }

    // an unknown field on a metadata write is refused InvalidInput
    let bad = write_request(
        "branch.fork",
        SdkValue::map([
            ("name", SdkValue::text("feat")),
            ("unknown", SdkValue::text("x")),
        ]),
        false,
    );
    assert_eq!(write::header(&bad).unwrap_err().code, "InvalidInput");
}

/// Every host-worker read method also passes `postgresql::checks` with the
/// same bounded argument contract, and all 7 file writes + 5 metadata writes
/// are accepted by `write::header` on both SQLite and PostgreSQL.
#[test]
fn postgresql_read_checks_and_all_file_writes_match_allowlist() {
    use layerfs_store::admin::host_worker::postgresql;

    let read_cases: &[(&str, SdkValue)] = &[
        (
            "file.read",
            SdkValue::map([
                ("branch", SdkValue::text("main")),
                ("path", SdkValue::text("/a.txt")),
                ("startLine", SdkValue::Int(1)),
                ("endLine", SdkValue::Int(20)),
                ("binary", SdkValue::Bool(true)),
            ]),
        ),
        (
            "file.stat",
            SdkValue::map([
                ("branch", SdkValue::text("main")),
                ("path", SdkValue::text("/a.txt")),
            ]),
        ),
        (
            "file.list",
            SdkValue::map([
                ("branch", SdkValue::text("main")),
                ("path", SdkValue::text("/")),
                ("pageSize", SdkValue::Int(50)),
            ]),
        ),
        (
            "file.glob",
            SdkValue::map([
                ("branch", SdkValue::text("main")),
                ("pattern", SdkValue::text("**/*")),
                ("afterPath", SdkValue::text("/a.txt")),
            ]),
        ),
        (
            "file.grep",
            SdkValue::map([
                ("branch", SdkValue::text("main")),
                ("pattern", SdkValue::text("needle")),
                ("afterPath", SdkValue::text("/a.txt")),
                ("afterRoot", SdkValue::text("/")),
                ("afterSkip", SdkValue::Int(1)),
                ("afterSkipped", SdkValue::Int(0)),
            ]),
        ),
        (
            "file.history",
            SdkValue::map([
                ("branch", SdkValue::text("main")),
                ("path", SdkValue::text("/a.txt")),
                ("pageSize", SdkValue::Int(20)),
            ]),
        ),
        (
            "file.blame",
            SdkValue::map([
                ("branch", SdkValue::text("main")),
                ("path", SdkValue::text("/a.txt")),
                ("fromLine", SdkValue::Int(1)),
                ("lineCount", SdkValue::Int(10)),
            ]),
        ),
        (
            "commit.get",
            SdkValue::map([("commit", SdkValue::text("abc"))]),
        ),
        (
            "commit.list",
            SdkValue::map([
                ("branch", SdkValue::text("main")),
                ("limit", SdkValue::Int(20)),
            ]),
        ),
        (
            "commit.diff",
            SdkValue::map([
                ("ref", SdkValue::text("main")),
                ("limit", SdkValue::Int(20)),
            ]),
        ),
        ("branch.list", SdkValue::map([("limit", SdkValue::Int(20))])),
        ("project.stats", SdkValue::map([])),
        ("store.stats", SdkValue::map([])),
    ];
    assert_eq!(read_cases.len(), READS.len());
    for (method, fields) in read_cases {
        let request = SdkValue::map([
            ("method", SdkValue::text(*method)),
            ("store", SdkValue::text("bench")),
            ("project", SdkValue::text(project_of(method))),
            ("fields", fields.clone()),
            ("login_revision", SdkValue::text("rev-1")),
            ("password", SdkValue::text("secret")),
        ]);
        assert!(
            postgresql::checks(&request),
            "postgresql::checks should accept {method}"
        );
    }

    for file_write in ["file.edit", "file.mkdir", "file.rm", "file.cp", "file.mv"] {
        let fields = SdkValue::map([
            ("branch", SdkValue::text("main")),
            ("path", SdkValue::text("/a.txt")),
        ]);
        assert!(
            write::header(&write_request(file_write, fields.clone(), false)).is_ok(),
            "SQLite write::header should accept {file_write}"
        );
        assert!(
            write::header(&write_request(file_write, fields, true)).is_ok(),
            "PostgreSQL write::header should accept {file_write}"
        );
    }
}

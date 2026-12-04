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

    assert!(!refused(
        "file.glob",
        SdkValue::map([
            ("branch", main()),
            ("pattern", SdkValue::text("**/*.txt")),
            ("afterPath", SdkValue::text("/d0/f0")),
            ("afterRoot", SdkValue::text("/")),
            ("afterSkip", SdkValue::Int(0)),
            ("afterSkipped", SdkValue::Int(0)),
        ])
    ));
    assert!(refused(
        "file.glob",
        SdkValue::map([
            ("branch", main()),
            ("pattern", SdkValue::text("**/*.txt")),
            ("afterSkip", SdkValue::Int(-1)),
        ])
    ));
    assert!(!refused(
        "file.grep",
        SdkValue::map([
            ("branch", main()),
            ("pattern", needle()),
            ("afterPath", SdkValue::text("/d0/f0")),
            ("afterRoot", SdkValue::text("/")),
            ("afterSkip", SdkValue::Int(1)),
            ("afterSkipped", SdkValue::Int(2)),
        ])
    ));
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

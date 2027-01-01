//! The doctors and trees (layerfs-project#227 §3) against temporary homes,
//! records only: each doctor answers its node in both forms; a node that is
//! not there is refused and no doctor or tree makes or converts a home; a
//! sqlite project without its manifest is `project.manifest`
//! (Ephemeral-AI-Lab/layerfs#749); a silent PostgreSQL server fails
//! `store.connection` within its budget; the trees list what the records
//! hold. The home's and a machine's doctors, which ask a provider, are
//! `home_machine.rs`'s. Most cases reach the walk or the tree (S1 pieces B
//! and C): built `--no-run` until integration.
use crate::nodes::{call, check_root, id_of, keys, list, long, node, short, status, t, FULL};
use layerfs_api::home::{paths, write_entity};
use layerfs_api::NodeKind;
use layerfs_home::json;
use layerfs_protocol::sdk::SdkValue;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT: AtomicU64 = AtomicU64::new(0);

fn tempdir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "layerfs-doctor-{tag}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

/// `home.init` of the home in `home`: an empty folder named as the root
/// is made the home first (see `support/root.rs`), so `home.init` answers
/// `unchanged` and the records below land in `home` itself.
fn init(home: &Path) {
    std::fs::create_dir_all(home).unwrap();
    short(home, "home.init", &[]);
}

/// A sqlite Store record `name` on `machine`, with a made-up identity.
fn sqlite_store(home: &Path, name: &str, machine: &str) {
    write_entity(
        &paths::store_record(home, name),
        &SdkValue::map([
            ("name", t(name)),
            ("kind", t("sqlite")),
            ("machine", t(machine)),
            ("binding", SdkValue::Bytes(vec![1; 16])),
            ("cursor", SdkValue::Bytes(vec![7; 32])),
        ]),
    )
    .unwrap();
}

/// A PostgreSQL Store record `name` at `url`, its password saved.
fn postgresql_store(home: &Path, name: &str, url: &str) {
    layerfs_store::backend::postgresql::login::save(home, name, "pw").unwrap();
    write_entity(
        &paths::store_record(home, name),
        &SdkValue::map([
            ("name", t(name)),
            ("kind", t("postgresql")),
            ("url", t(url)),
            ("user", t("owner")),
            ("schema", t("layerfs")),
            ("synchronous_commit", t("local")),
            ("binding", SdkValue::Bytes(vec![1; 16])),
            ("cursor", SdkValue::Bytes(vec![7; 32])),
        ]),
    )
    .unwrap();
}

/// A project record `store/name` with a stack and no manifest.
fn project_without_manifest(home: &Path, store: &str, name: &str) {
    write_entity(
        &paths::project_record(home, store, name),
        &SdkValue::map([
            ("v", SdkValue::Int(1)),
            ("name", t(name)),
            ("stack", t("0101010101010101010101010101010101")),
            ("created", SdkValue::Int(1)),
        ]),
    )
    .unwrap();
}

#[test]
fn a_home_that_does_not_exist_is_reported_and_stays_absent() {
    let home = tempdir("absent");
    let report = long(&home, "home.doctor", &[]);
    assert!(!home.exists(), "the doctor made the home");
    check_root("home.doctor", &report, "home");
    let answer = short(&home, "home.doctor", &[FULL]);
    assert!(!home.exists(), "the doctor made the home: {answer:?}");
    // a short form is `ok` alone or the path to what is not ok
    if answer.get("ok").is_some() {
        assert_eq!(json::print(&answer), r#"{"ok":true}"#);
    }
}

#[test]
fn what_is_not_there_is_refused_and_no_home_is_made() {
    let home = tempdir("missing");
    for (name, pairs) in [
        ("machine.doctor", vec![("machine", t("dev"))]),
        ("store.doctor", vec![("store", t("shop"))]),
        ("project.doctor", vec![("project", t("shop/api"))]),
        ("sandbox.doctor", vec![("sandbox", t("sb"))]),
        ("workspace.doctor", vec![("workspace", t("sb:w"))]),
        ("backup.doctor", vec![("bucket", t("r2"))]),
        ("machine.tree", vec![("machine", t("dev"))]),
        ("sandbox.tree", vec![("sandbox", t("sb"))]),
        ("store.tree", vec![("store", t("shop"))]),
    ] {
        let refused = call(&home, name, &pairs).0.unwrap_err();
        assert!(refused.starts_with("NotFound: "), "{name}: {refused}");
    }
    assert!(!home.exists(), "a doctor or tree made the home");
    // `--machine` adds a PostgreSQL Store's reach; a sqlite Store is refused
    init(&home);
    sqlite_store(&home, "shop", layerfs_home::names::HOST_MACHINE);
    let refused = call(
        &home,
        "store.doctor",
        &[("store", t("shop")), ("machine", t("lab"))],
    )
    .0;
    assert!(refused.unwrap_err().starts_with("InvalidInput: "));
    // the old names and options are gone, with no alias
    for gone in ["doctor.run", "home.check"] {
        assert!(call(&home, gone, &[]).0.is_err());
    }
    for (name, pairs) in [
        ("home.doctor", vec![("timeout", t("1s"))]),
        ("project.doctor", vec![("project", t("shop/api")), FULL]),
        ("backup.doctor", vec![("bucket", t("r2")), FULL]),
    ] {
        let refused = call(&home, name, &pairs).0.unwrap_err();
        assert!(refused.starts_with("InvalidInput: "), "{name}: {refused}");
    }
    let _ = std::fs::remove_dir_all(home);
}

#[test]
#[cfg_attr(not(feature = "machine"), ignore = "needs the machine feature")]
fn a_sqlite_project_without_its_manifest_is_project_manifest() {
    let home = tempdir("missing-manifest");
    init(&home);
    short(&home, "store.create", &[("name", t("shop"))]);
    project_without_manifest(&home, "shop", "api");
    let (answer, events) = call(&home, "project.doctor", &[("project", t("shop/api"))]);
    let answer = answer.unwrap();
    assert_eq!(
        id_of(&answer).as_deref(),
        Some("project:shop/api"),
        "{answer:?}"
    );
    let report = long(&home, "project.doctor", &[("project", t("shop/api"))]);
    check_root("project.doctor", &report, "project:shop/api");
    // The Store responds, then the manifest is missing (#749).
    assert_eq!(status(&report), "error", "{report:?}");
    assert_eq!(report.get_text("check"), Some("project.manifest"));
    // no call restores a manifest (§2.4): no remedy, and why
    assert_eq!(report.get("remedy"), Some(&SdkValue::Null), "{report:?}");
    assert!(report.get_text("no_fix_reason").is_some(), "{report:?}");
    assert_eq!(status(&answer), "error", "{answer:?}");
    assert_eq!(events.len(), 1, "one node, one event");
    // a PostgreSQL project record holds no manifest: never project.manifest
    postgresql_store(&home, "pg", "postgresql://db.invalid:5432/layerfs_db");
    project_without_manifest(&home, "pg", "app");
    let report = long(&home, "project.doctor", &[("project", t("pg/app"))]);
    assert_ne!(
        report.get_text("check"),
        Some("project.manifest"),
        "{report:?}"
    );
    let _ = std::fs::remove_dir_all(home);
}

#[test]
fn a_bucket_doctor_sends_no_progress_and_writes_nothing() {
    let home = tempdir("bucket");
    init(&home);
    write_entity(
        &paths::bucket_record(&home, "b1"),
        &SdkValue::map([("name", t("b1"))]),
    )
    .unwrap();
    let (answer, events) = call(&home, "backup.doctor", &[("bucket", t("b1"))]);
    let answer = answer.unwrap();
    assert!(events.is_empty(), "backup doctor sends no progress");
    // a record with no address or key cannot be reached
    let found = node(&answer, "bucket:b1");
    assert_eq!(status(found), "error", "{answer:?}");
    let check = found.get_text("check").unwrap_or("");
    assert!(check.starts_with("bucket."), "{found:?}");
    let report = long(&home, "backup.doctor", &[("bucket", t("b1"))]);
    check_root("backup.doctor", &report, "bucket:b1");
    let _ = std::fs::remove_dir_all(home);
}

/// A record of a kind this build does not read lists with its remove fix
/// (UI pass 2, F6); `store list` reads records only.
#[test]
fn a_store_record_of_an_unknown_kind_lists_its_remove_fix() {
    let home = tempdir("store-fix");
    init(&home);
    write_entity(
        &paths::store_record(&home, "odd"),
        &SdkValue::map([("name", t("odd")), ("kind", t("mysql"))]),
    )
    .unwrap();
    let listed = short(&home, "store.list", &[]);
    let odd = (list(&listed, "items").iter())
        .find(|item| item.get_text("store") == Some("odd"))
        .cloned()
        .unwrap_or_else(|| panic!("{listed:?}"));
    assert_eq!(odd.get_text("fix"), Some("layerfs store remove odd"));
    let _ = std::fs::remove_dir_all(home);
}

/// A server that accepts the socket and then says nothing (a paused
/// container, area 4): `store doctor` fails `store.connection` within the
/// handshake limit, inside its 5 s budget, without dialling twice; `store
/// get --with live` reads the Store `broken` `unreachable` within the same
/// limit.
#[test]
fn a_silent_server_fails_its_connection_within_the_handshake_limit() {
    use std::time::{Duration, Instant};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    // holds every socket it accepts and never answers; it ends with the
    // test process, and no other thread waits on it
    std::thread::spawn(move || {
        let mut held = Vec::new();
        for stream in listener.incoming() {
            held.push(stream);
        }
    });
    let home = tempdir("silent");
    init(&home);
    let url = format!("postgresql://127.0.0.1:{port}/layerfs_db?sslmode=disable");
    postgresql_store(&home, "silent", &url);
    // both reads wait out the limit, side by side
    let (report, took, live, live_took) = std::thread::scope(|scope| {
        let live = scope.spawn(|| {
            let started = Instant::now();
            let with = SdkValue::List(vec![t("live")]);
            let live = long(
                &home,
                "store.get",
                &[("store", t("silent")), ("with", with)],
            );
            (live, started.elapsed())
        });
        let started = Instant::now();
        let report = long(&home, "store.doctor", &[("store", t("silent"))]);
        let took = started.elapsed();
        let (live, live_took) = live.join().unwrap();
        (report, took, live, live_took)
    });
    assert!(took < Duration::from_secs(9), "{took:?}");
    check_root("store.doctor", &report, "store:silent");
    assert_eq!(status(&report), "not_checked", "{report:?}");
    assert_eq!(report.get_text("check"), Some("store.connection"));
    assert_eq!(report.get_text("reason"), Some("timeout"));
    assert!(report.get_text("message").is_some(), "{report:?}");
    // what needs the Store is not tried
    for project in list(&report, "projects") {
        assert_eq!(status(project), "not_checked", "{project:?}");
    }
    assert!(live_took < Duration::from_secs(9), "{live_took:?}");
    assert_eq!(live.get_text("state"), Some("broken"), "{live:?}");
    assert_eq!(live.get_text("reason"), Some("unreachable"), "{live:?}");
    let _ = std::fs::remove_dir_all(home);
}

/// The trees (§2.1, §3.1) list what the records hold, keyed by kind with
/// `id`, and probe nothing: a Store with its projects; a Sandbox with its
/// daemon; the host machine with its Sandbox.
#[test]
fn the_trees_list_what_the_records_hold() {
    let home = tempdir("trees");
    init(&home);
    let host = layerfs_home::names::HOST_MACHINE;
    sqlite_store(&home, "shop", host);
    for name in ["api", "web"] {
        write_entity(
            &paths::project_record(&home, "shop", name),
            &SdkValue::map([("name", t(name))]),
        )
        .unwrap();
    }
    write_entity(
        &paths::sandbox_record(&home, "sb"),
        &SdkValue::map([
            ("layout", SdkValue::Int(5)),
            ("name", t("sb")),
            ("machine", t(host)),
            ("id", t("sb")),
            (
                "daemons",
                SdkValue::List(vec![SdkValue::map([
                    ("store", t("shop")),
                    ("state", t("started")),
                ])]),
            ),
        ]),
    )
    .unwrap();
    let tree = short(&home, "store.tree", &[("store", t("shop"))]);
    assert_eq!(id_of(&tree).as_deref(), Some("store:shop"), "{tree:?}");
    let projects: Vec<String> = list(&tree, "projects").iter().filter_map(id_of).collect();
    assert_eq!(projects, ["project:shop/api", "project:shop/web"]);
    // one level and full are the same for a Store: projects have no children
    assert_eq!(
        short(&home, "store.tree", &[("store", t("shop")), FULL]),
        tree
    );
    let tree = short(&home, "sandbox.tree", &[("sandbox", t("sb"))]);
    assert_eq!(id_of(&tree).as_deref(), Some("sandbox:sb"), "{tree:?}");
    let daemons: Vec<String> = list(&tree, "daemons").iter().filter_map(id_of).collect();
    assert_eq!(daemons, ["daemon:sb/shop"]);
    let tree = short(&home, "machine.tree", &[("machine", t(host))]);
    assert_eq!(
        id_of(&tree).as_deref(),
        Some(format!("machine:{host}").as_str())
    );
    let sandboxes = list(&tree, "sandboxes");
    assert_eq!(sandboxes.len(), 1, "{tree:?}");
    // a child with children of its own says so, unexpanded
    assert_eq!(
        sandboxes[0].get("more"),
        Some(&SdkValue::Bool(true)),
        "{tree:?}"
    );
    assert!(list(&sandboxes[0], "daemons").is_empty());
    let full = short(&home, "machine.tree", &[("machine", t(host)), FULL]);
    let sandbox = node(&full, "sandbox:sb");
    assert_eq!(list(sandbox, "daemons").len(), 1, "{full:?}");
    // a tree answers the node `home get --with tree` shows: its long form
    // holds only the keys the node form declares
    let form = layerfs_api::find("machine.tree").unwrap().form.unwrap();
    assert!(!form.made);
    let long = long(&home, "machine.tree", &[("machine", t(host)), FULL]);
    for key in keys(&long) {
        assert!(form.long.contains(&key), "machine.tree: `{key}`");
    }
    assert!(keys(&long)
        .iter()
        .any(|key| NodeKind::ALL.iter().any(|kind| kind.list() == *key)));
    let _ = std::fs::remove_dir_all(home);
}

//! Design D on a non-host (docker) record (#848 §6.5 condition 1): the sweep
//! holds the kind-5 name key across the worker's `sandbox.forget` read, the
//! fresh Store read, the phase and the worker/home deletes. A reachable
//! worker's record and the home record both go in one scan; an unreachable
//! worker keeps both and writes `left(worker-record)`.
//!
//! The worker is a real `layerfs worker` of this build, serving a root that
//! holds its own `sandbox/<name>/record.json`; nothing Docker or a daemon
//! runs.
#![cfg(all(unix, feature = "machine"))]
use layerfs_api::home::{self, paths};
use layerfs_home::disk::{self, write_record};
use layerfs_home::names::StoreName;
use layerfs_protocol::sdk::SdkValue;
use layerfs_sandbox::lifecycle::collect::records;
use layerfs_sandbox::record::SandboxTombstone;
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

const MACHINE: &str = "box";
const NAME: &str = "s1";
const STORE: &str = "shop";
const SECRET: &str = "k";
const GENERATION: &str = "p1:aa11.sandbox:0000000000000010:aa";

fn t(s: &str) -> SdkValue {
    SdkValue::text(s)
}

/// A scratch directory on the machine's disk (`$HOME/tmp`, not the
/// workspace's FUSE mount): a direct SQLite Store needs a filesystem the
/// kernel guard admits (ext4/xfs/btrfs), and the workspace is not one.
fn scratch(tag: &str) -> PathBuf {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let dir = home
        .join("tmp")
        .join(format!("lfs-worker-forget-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    dir
}

/// Sandbox `NAME`'s record as its machine keeps it.
fn record(machine: &str) -> SdkValue {
    SdkValue::map([
        ("v", SdkValue::Int(1)),
        ("layout", SdkValue::Int(4)),
        ("name", t(NAME)),
        ("machine", t(machine)),
        ("generation", t(GENERATION)),
        (
            "daemons",
            SdkValue::List(vec![SdkValue::map([
                ("store", t(STORE)),
                ("workspaces", SdkValue::Int(4)),
                ("state", t("started")),
            ])]),
        ),
        ("id", t("runtime-1")),
    ])
}

/// The home and the worker root: the home has the docker machine `box`, the
/// shared SQLite Store `shop` (visible to both sides, design D §6.5
/// condition 3), the home record with a same-generation tombstone, and the
/// worker root has the worker's own record of the same name.
fn placed(tag: &str, worker: &TcpListener) -> (PathBuf, PathBuf) {
    let base = scratch(tag);
    let home = base.join("home");
    let root = base.join("data");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o700)).unwrap();
    home::open(&home).unwrap();
    // a sqlite Store on the home, the directory the sweep and the daemon
    // share (the stand-in for a shared Store directory)
    layerfs_store::backend::sqlite::create::create(&home, &StoreName::parse(STORE).unwrap(), None)
        .unwrap();
    write_record(
        &paths::machine_record(&home, MACHINE),
        &SdkValue::map([
            ("name", t(MACHINE)),
            ("platform", t("docker")),
            ("vm_name", t("layerfs-0000000000000000-box")),
            ("state", t("running")),
        ]),
    )
    .unwrap();
    let address = worker.local_addr().unwrap();
    write_record(
        &paths::worker_record(&home, MACHINE),
        &SdkValue::map([("address", t(&address.to_string())), ("secret", t(SECRET))]),
    )
    .unwrap();
    let home_dir = paths::sandbox_dir(&home, NAME);
    std::fs::create_dir_all(&home_dir).unwrap();
    std::fs::set_permissions(&home_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    write_record(&home_dir.join("record.json"), &record(MACHINE)).unwrap();
    SandboxTombstone {
        name: NAME.to_owned(),
        machine: MACHINE.to_owned(),
        generation: GENERATION.to_owned(),
        retired_ms: disk::now_ms(),
    }
    .write(&home)
    .unwrap();
    let worker_dir = paths::sandbox_dir(&root, NAME);
    std::fs::create_dir_all(&worker_dir).unwrap();
    std::fs::set_permissions(&worker_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    write_record(&worker_dir.join("record.json"), &record(MACHINE)).unwrap();
    (home, root)
}

fn scan_lines(home: &Path) -> Vec<SdkValue> {
    let log = std::fs::read_to_string(paths::log_dir(home).join("sweep.jsonl")).unwrap_or_default();
    (log.lines())
        .filter_map(|line| layerfs_home::json::parse(line).ok())
        .collect()
}

/// The worker record is deleted under the key, then the home record: both
/// are gone after one scan, `removed` is one and there is no `left` line.
#[test]
fn a_non_host_record_is_deleted_with_its_worker_under_the_key() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let (home, root) = placed("reachable", &listener);
    let served = root.clone();
    std::thread::spawn(move || {
        layerfs_api::worker::serve::serve(listener, SECRET.to_owned(), served)
    });
    let scan = records(&home).expect("the sweep");
    assert_eq!(scan.get_text("kind"), Some("scan"));
    let counts = scan.get("counts").expect("counts");
    assert_eq!(counts.get_int("candidates"), Some(1), "{counts:?}");
    assert_eq!(counts.get_int("removed"), Some(1), "{counts:?}");
    assert_eq!(counts.get_int("left"), Some(0), "{counts:?}");
    assert!(
        !paths::sandbox_dir(&home, NAME).exists(),
        "the home record survived"
    );
    assert!(
        !paths::sandbox_dir(&root, NAME).exists(),
        "the worker record survived"
    );
    let lines = scan_lines(&home);
    let scans = lines
        .iter()
        .filter(|line| line.get_text("kind") == Some("scan"))
        .count();
    let left = lines
        .iter()
        .filter(|line| line.get_text("kind") == Some("left"))
        .count();
    assert_eq!(scans, 1, "one scan line");
    assert_eq!(left, 0, "no left line");
}

/// An unreachable worker cannot confirm its side: both records stay and the
/// sweep writes one `left(worker-record)`, never deleting by name.
#[test]
fn an_unreachable_worker_keeps_both_records() {
    // a port nothing listens on: binding and closing it makes the dial refuse
    let closed = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = closed.local_addr().unwrap();
    drop(closed);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let (home, root) = placed("unreachable", &listener);
    drop(listener);
    // rewrite the worker record to the closed address
    write_record(
        &paths::worker_record(&home, MACHINE),
        &SdkValue::map([("address", t(&address.to_string())), ("secret", t(SECRET))]),
    )
    .unwrap();
    let scan = records(&home).expect("the sweep");
    let counts = scan.get("counts").expect("counts");
    assert_eq!(counts.get_int("candidates"), Some(1), "{counts:?}");
    assert_eq!(counts.get_int("removed"), Some(0), "{counts:?}");
    assert_eq!(counts.get_int("left"), Some(1), "{counts:?}");
    assert!(
        paths::sandbox_dir(&home, NAME).exists(),
        "the home record was deleted"
    );
    assert!(
        paths::sandbox_dir(&root, NAME).exists(),
        "the worker record was deleted"
    );
    let lines = scan_lines(&home);
    let left = lines
        .iter()
        .find(|line| line.get_text("kind") == Some("left"))
        .expect("one left line");
    assert_eq!(left.get_text("reason"), Some("worker-record"), "{left:?}");
}

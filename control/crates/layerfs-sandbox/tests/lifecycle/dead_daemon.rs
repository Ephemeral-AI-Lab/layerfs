//! A daemon found dead in a running Sandbox (records layout 4): before the
//! next daemon of its Store starts (`route::place`), `reclaim_daemon`
//! clears the mount points its Workspace records name (on macOS a dead NFS
//! daemon's mounts stay in the one kernel until forced off, and the engine
//! no longer clears the shared mount home when a daemon starts), deletes
//! its folder and forgets its records. Another Store's daemon, records and
//! mount points in the same Sandbox are untouched.
//!
//! Nothing runs a daemon: an ended `sleep` stands for the dead one, and the
//! mount points are plain folders (a real NFS mount needs the daemon).
#![cfg(target_os = "macos")]
use layerfs_home::disk::{self, paths, write_record};
use layerfs_os::process::LocalProcess;
use layerfs_protocol::sdk::SdkValue;
use layerfs_sandbox::record::{discovery, DaemonRecord, Local, WorkspaceRecord};
use layerfs_sandbox::route::machine::Host;
use std::path::{Path, PathBuf};

fn t(s: &str) -> SdkValue {
    SdkValue::text(s)
}

/// A process that has ended, as a record of it names it.
fn ended() -> LocalProcess {
    let mut child = std::process::Command::new("/bin/sleep")
        .arg("30")
        .spawn()
        .unwrap();
    let seen = LocalProcess::observe(child.id()).unwrap();
    child.kill().unwrap();
    child.wait().unwrap();
    seen
}

/// A native record named `name` in `directory`, of `process` when given.
fn local(name: &str, directory: &Path, process: Option<LocalProcess>) -> DaemonRecord {
    DaemonRecord::local(Local {
        platform: "mac".to_owned(),
        name: name.to_owned(),
        container: "ab".repeat(32),
        runtime: "process",
        uid: layerfs_home::lock::flock::euid(),
        gid: layerfs_home::lock::flock::egid(),
        directory: directory.display().to_string(),
        port: process.map(|_| 9),
        process: process.map(|p| (p.pid, p.start, format!("{:032x}", p.boot.unwrap()))),
        image: "local".to_owned(),
        labels: Vec::new(),
        network: None,
    })
}

/// Workspace `n` of Store `store`, mounted at `path`, as its record keeps it.
fn workspace(records: &Path, n: u8, store: &str, path: &Path) -> PathBuf {
    let id = format!("{n:064x}");
    let file = records.join(format!("{id}.json"));
    WorkspaceRecord::mounted(
        id,
        None,
        ("api", store),
        ("main", path.to_str().unwrap()),
        i64::from(n),
    )
    .write(&file)
    .unwrap();
    file
}

#[test]
fn a_dead_daemon_s_mounts_are_cleared_before_its_store_s_next_daemon() {
    let home = std::env::temp_dir()
        .canonicalize()
        .unwrap()
        .join(format!("lfs-dead-daemon-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    disk::private_dir(&home).unwrap();
    disk::ensure(&home).unwrap();
    let host = layerfs_sandbox::lifecycle::force_remove::local_host(&home, "s1").unwrap();
    let given = layerfs_sandbox::lifecycle::serve::sandbox_name(host.deploy(), "s1").unwrap();
    // the environment (folders only) and its two daemons' folders
    let env = paths::run_root(&home).join(&given);
    for store in ["shop", "docs"] {
        std::fs::create_dir_all(env.join("daemon").join(store)).unwrap();
    }
    let started = |store: &str| SdkValue::map([("store", t(store)), ("state", t("started"))]);
    write_record(
        &paths::sandbox_record(&home, "s1"),
        &SdkValue::map([
            ("layout", SdkValue::Int(4)),
            ("name", t("s1")),
            ("machine", t(layerfs_home::names::HOST_MACHINE)),
            ("id", t("s1")),
            ("environment", local(&given, &env, None).to_record()),
            (
                "daemons",
                SdkValue::List(vec![started("shop"), started("docs")]),
            ),
        ]),
    )
    .unwrap();
    // the daemon of shop ended by itself; the one of docs is left alone
    let folder = paths::sandbox_dir(&home, "s1");
    for store in ["shop", "docs"] {
        let daemon = local(&given, &env.join("daemon").join(store), Some(ended()));
        let records = discovery::daemon_dir(&folder, store);
        disk::private_dir(records.parent().unwrap()).unwrap();
        disk::private_dir(&records).unwrap();
        write_record(
            &records.join("record.json"),
            &daemon.of_store(store, 4).to_record(),
        )
        .unwrap();
    }
    // their Workspaces' mount points in the Sandbox's one mount home
    let mounts = folder.join("workspaces");
    let records = folder.join("workspace");
    std::fs::create_dir_all(&records).unwrap();
    let points = [mounts.join("a"), mounts.join("b"), mounts.join("c")];
    for point in &points {
        std::fs::create_dir_all(point).unwrap();
    }
    let shop = [
        workspace(&records, 1, "shop", &points[0]),
        workspace(&records, 2, "shop", &points[1]),
    ];
    let docs = workspace(&records, 3, "docs", &points[2]);

    let host = Host {
        store: "shop".to_owned(),
        ..host
    };
    layerfs_sandbox::lifecycle::serve::reclaim_daemon(&host, "shop").unwrap();

    // shop's mount points are free for its next daemon, its records gone
    for (point, record) in points[..2].iter().zip(&shop) {
        assert!(!point.exists(), "{} was not cleared", point.display());
        assert!(!record.exists(), "{} stays", record.display());
    }
    assert!(!env.join("daemon").join("shop").exists());
    assert_eq!(discovery::daemon_stores(&folder).unwrap(), ["docs"]);
    // docs' daemon, Workspace and mount point are untouched
    assert!(points[2].is_dir());
    assert!(docs.is_file());
    assert!(env.join("daemon").join("docs").is_dir());
    std::fs::remove_dir_all(&home).unwrap();
}

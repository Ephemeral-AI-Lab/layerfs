//! A host daemon that was lost (its recorded process is gone, its log has
//! no idle marker) with a Workspace record of its Store left: that
//! Workspace may hold uncommitted changes in the overlay the daemon left,
//! so the Store stays held and a Store call refuses `InUse`, naming it,
//! with the unmount that forgets it as its fix; the Store's next placement
//! (`reclaim_daemon`) refuses `InUse` the same way while the overlay is
//! there, and reclaims nothing. That unmount refuses `Dirty` while the
//! overlay is there, and forgets it with `--discard`; then the Store call
//! goes through and deletes the daemon as `reclaim_daemon` deletes one (its
//! run folder and record folder go, its entry leaves the host record). A
//! daemon whose recorded process, or the process its run folder notes,
//! runs is neither lost, reclaimed nor forgotten.
//!
//! Nothing runs a daemon: an ended `sleep` stands for the dead one, and
//! this test process for a live one.
#![cfg(target_os = "macos")]
use layerfs_home::disk::{self, paths, write_record};
use layerfs_home::names::{HOST_ENVIRONMENT, HOST_MACHINE};
use layerfs_os::process::LocalProcess;
use layerfs_protocol::sdk::SdkValue;
use layerfs_sandbox::record::{built_ins, discovery, DaemonRecord, Local, WorkspaceRecord};
use layerfs_sandbox::route::machine::Host;
use layerfs_sandbox::status::inventory;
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

/// An open home whose host environment records a daemon of Store `docs`
/// run by `process`, with Workspace `w` of it (namespace 1) recorded: the
/// home, the host's view on Store `docs`, its record folder, and the
/// daemon's run folder.
fn lost_home(tag: &str, process: LocalProcess) -> (PathBuf, Host, PathBuf, PathBuf) {
    let home = std::env::temp_dir()
        .canonicalize()
        .unwrap()
        .join(format!("lfs-orphan-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    disk::private_dir(&home).unwrap();
    disk::ensure(&home).unwrap();
    let host =
        layerfs_sandbox::lifecycle::force_remove::local_host(&home, HOST_ENVIRONMENT).unwrap();
    let given =
        layerfs_sandbox::lifecycle::serve::sandbox_name(host.deploy(), HOST_ENVIRONMENT).unwrap();
    let env = paths::run_root(&home).join(&given);
    let run = env.join("daemon").join("docs");
    std::fs::create_dir_all(&run).unwrap();
    write_record(
        &paths::sandbox_record(&home, HOST_ENVIRONMENT),
        &SdkValue::map([
            ("layout", SdkValue::Int(4)),
            ("name", t(HOST_ENVIRONMENT)),
            ("machine", t(HOST_MACHINE)),
            ("id", t(HOST_ENVIRONMENT)),
            ("environment", local(&given, &env, None).to_record()),
            (
                "daemons",
                SdkValue::List(vec![SdkValue::map([
                    ("store", t("docs")),
                    ("state", t("started")),
                ])]),
            ),
        ]),
    )
    .unwrap();
    let folder = paths::sandbox_dir(&home, HOST_ENVIRONMENT);
    let records = discovery::daemon_dir(&folder, "docs");
    disk::private_dir(records.parent().unwrap()).unwrap();
    disk::private_dir(&records).unwrap();
    write_record(
        &records.join("record.json"),
        &local(&given, &run, Some(process))
            .of_store("docs", 4)
            .to_record(),
    )
    .unwrap();
    let workspaces = folder.join("workspace");
    std::fs::create_dir_all(&workspaces).unwrap();
    let point = home.join("w");
    std::fs::create_dir_all(&point).unwrap();
    let id = format!("{:064x}", 1);
    WorkspaceRecord::mounted(
        id.clone(),
        Some("w"),
        ("api", "docs"),
        ("main", point.to_str().unwrap()),
        1,
    )
    .write(&workspaces.join(format!("{id}.json")))
    .unwrap();
    let host = Host {
        store: "docs".to_owned(),
        ..host
    };
    (home, host, folder, run)
}

/// The names of the Workspace records left in host folder `folder`.
fn left(folder: &Path) -> Vec<String> {
    (discovery::workspaces(folder).unwrap().into_iter())
        .filter_map(|(_, record)| record.name().map(str::to_owned))
        .collect()
}

#[test]
fn a_lost_daemon_s_workspace_holds_its_store_until_its_unmount_forgets_it() {
    let (home, host, folder, run) = lost_home("lost", ended());
    // its overlay of `w`, with changes no Commit took
    let overlay = run.join("overlay").join("1.sqlite");
    std::fs::create_dir_all(overlay.parent().unwrap()).unwrap();
    std::fs::write(&overlay, b"changes").unwrap();
    // lost, but its Workspace's record keeps the Store held
    assert!(built_ins::lost(&folder, "docs"));
    assert_eq!(
        built_ins::left_behind(&folder, "docs").map(|kept| kept.len()),
        Some(1)
    );
    assert_eq!(
        inventory::sandboxes_of_store(&home, "docs").unwrap(),
        [HOST_ENVIRONMENT]
    );
    // a Store call refuses, naming the Workspace and its unmount
    let refusal = inventory::store_idle(&home, "docs").unwrap_err();
    assert_eq!(refusal.code, "InUse", "{refusal:?}");
    assert!(refusal.message.contains("host:w"), "{refusal:?}");
    assert_eq!(
        refusal.detail.get_text("fix"),
        Some("layerfs workspace unmount host:w"),
        "{refusal:?}"
    );
    assert!(run.is_dir() && discovery::daemon_record(&folder, "docs").unwrap().is_some());
    // the Store's next placement refuses too, and reclaims nothing
    let placed = layerfs_sandbox::lifecycle::serve::reclaim_daemon(&host, "docs").unwrap_err();
    assert_eq!(placed.code, "InUse", "{placed:?}");
    assert!(placed.message.contains("host:w"), "{placed:?}");
    assert_eq!(
        placed.detail.get_text("fix"),
        Some("layerfs workspace unmount host:w"),
        "{placed:?}"
    );
    assert!(overlay.is_file() && run.is_dir());
    assert_eq!(left(&folder), ["w"]);
    // the unmount refuses `Dirty` while the overlay is there
    let dirty = discovery::forget_orphan(&host, "w", false, false).unwrap_err();
    assert_eq!(dirty.code, "Dirty", "{dirty:?}");
    assert_eq!(
        dirty.detail.get_text("fix"),
        Some("layerfs workspace unmount host:w --discard"),
        "{dirty:?}"
    );
    assert_eq!(left(&folder), ["w"]);
    // discarded: the Workspace and its overlay are forgotten
    assert!(discovery::forget_orphan(&host, "w", true, false).unwrap());
    assert!(left(&folder).is_empty() && !overlay.exists());
    assert!(built_ins::lost(&folder, "docs"));
    assert_eq!(built_ins::left_behind(&folder, "docs"), Some(Vec::new()));
    // the Store call goes through and deletes the daemon
    inventory::store_idle(&home, "docs").unwrap();
    let recorded = std::fs::read_to_string(paths::sandbox_record(&home, HOST_ENVIRONMENT)).unwrap();
    assert!(!recorded.contains("\"docs\""), "{recorded}");
    assert!(!run.exists(), "its run folder goes");
    assert!(!discovery::daemon_dir(&folder, "docs").exists());
    std::fs::remove_dir_all(&home).unwrap();
}

#[test]
fn a_live_recorded_daemon_is_neither_lost_nor_forgotten() {
    let me = LocalProcess::observe(std::process::id()).unwrap();
    let (home, host, folder, _run) = lost_home("live", me);
    assert!(built_ins::left_behind(&folder, "docs").is_none());
    assert!(!built_ins::lost(&folder, "docs"));
    assert_eq!(
        inventory::sandboxes_of_store(&home, "docs").unwrap(),
        [HOST_ENVIRONMENT]
    );
    // a placement that read it as gone reclaims nothing
    let placed = layerfs_sandbox::lifecycle::serve::reclaim_daemon(&host, "docs").unwrap_err();
    assert_eq!(placed.code, "Busy", "{placed:?}");
    assert_eq!(left(&folder), ["w"]);
    let refusal = inventory::store_idle(&home, "docs").unwrap_err();
    assert_eq!(refusal.code, "InUse", "{refusal:?}");
    assert!(refusal.message.contains("never removed"), "{refusal:?}");
    // its Workspace is not forgotten: the daemon runs
    assert_eq!(discovery::forget_orphan(&host, "w", true, true), Ok(false));
    assert_eq!(left(&folder), ["w"]);
    assert!(discovery::daemon_record(&folder, "docs").unwrap().is_some());
    std::fs::remove_dir_all(&home).unwrap();
}

#[test]
fn a_noted_live_process_keeps_a_daemon_alive() {
    let (home, _host, folder, run) = lost_home("noted", ended());
    // its run folder notes a process that runs (this one)
    let me = LocalProcess::observe(std::process::id()).unwrap();
    std::fs::write(
        run.join("daemon.process"),
        format!("{} {} {:032x}\n", me.pid, me.start, me.boot.unwrap()),
    )
    .unwrap();
    std::fs::remove_dir_all(folder.join("workspace")).unwrap();
    assert!(built_ins::left_behind(&folder, "docs").is_none());
    assert!(!built_ins::lost(&folder, "docs"));
    assert_eq!(
        inventory::sandboxes_of_store(&home, "docs").unwrap(),
        [HOST_ENVIRONMENT]
    );
    // an unreadable note proves nothing either
    std::fs::write(run.join("daemon.process"), b"garbage").unwrap();
    assert!(!built_ins::lost(&folder, "docs"));
    // a note of a gone process does not keep it
    let gone = ended();
    std::fs::write(
        run.join("daemon.process"),
        format!("{} {} {:032x}\n", gone.pid, gone.start, gone.boot.unwrap()),
    )
    .unwrap();
    assert!(built_ins::lost(&folder, "docs"));
    std::fs::remove_dir_all(&home).unwrap();
}

/// A daemon whose log ends with the idle marker ended itself: it is never
/// taken for a lost one (it is not deleted as one), and with no Workspace
/// record left it holds nothing; one left keeps its Store held, and a
/// Store call forgets neither it nor the daemon's overlays.
#[test]
fn an_idle_ended_daemon_is_never_taken_for_a_lost_one() {
    let (home, _host, folder, run) = lost_home("ended", ended());
    std::fs::write(
        run.join("daemon.log"),
        "LAYERFS_DAEMON_LISTEN 127.0.0.1:1\nLAYERFS_DAEMON_IDLE_EXIT\n",
    )
    .unwrap();
    let overlay = run.join("overlay").join("1.sqlite");
    std::fs::create_dir_all(overlay.parent().unwrap()).unwrap();
    std::fs::write(&overlay, b"changes").unwrap();
    assert!(built_ins::ended(&folder, "docs"));
    assert!(!built_ins::lost(&folder, "docs"));
    // its Workspace record left: still held, nothing forgotten
    let kept = built_ins::left_behind(&folder, "docs").unwrap();
    assert_eq!(kept.len(), 1);
    let refusal = inventory::store_idle(&home, "docs").unwrap_err();
    assert_eq!(refusal.code, "InUse", "{refusal:?}");
    assert!(overlay.is_file() && run.is_dir());
    // with none left it holds nothing and is forgotten
    std::fs::remove_dir_all(folder.join("workspace")).unwrap();
    assert_eq!(built_ins::left_behind(&folder, "docs"), Some(Vec::new()));
    inventory::store_idle(&home, "docs").unwrap();
    assert!(!run.exists() && !discovery::daemon_dir(&folder, "docs").exists());
    std::fs::remove_dir_all(&home).unwrap();
}

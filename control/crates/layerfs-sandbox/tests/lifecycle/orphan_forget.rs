//! A host daemon that was lost (its recorded process is gone, its log has
//! no idle marker) with a Workspace record of its Store left: the Store
//! stays held and a Store call refuses `InUse`, naming it. When the overlay
//! the daemon left holds changes (some may be uncommitted), the refusal
//! has no fix and names `--discard`, the Store's next placement
//! (`reclaim_daemon`) refuses `InUse` the same way and reclaims nothing,
//! and the unmount refuses `Dirty` until `--discard`; then the Store call
//! goes through and deletes the daemon as `reclaim_daemon` deletes one (its
//! run folder and record folder go, its entry leaves the host record). An
//! overlay that holds no change (the empty template every overlay starts
//! as) is the fix's plain unmount, and the placement reclaims it without a
//! word. A daemon whose recorded process, or the process its run folder
//! notes, runs is neither lost, reclaimed nor forgotten.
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

/// An overlay at `path` as a daemon starts one, a copy of the overlay
/// crate's schema with no rows; `changed` adds a directory entry, a change.
fn overlay_at(path: &Path, changed: bool) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let db = rusqlite::Connection::open(path).unwrap();
    db.execute_batch(include_str!(
        "../../../../../engine/crates/layerfs-overlay/sql/schema.sql"
    ))
    .unwrap();
    if changed {
        db.execute("INSERT INTO fs_entry VALUES (1, x'61', 1, 2, 0)", [])
            .unwrap();
    }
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
    overlay_at(&overlay, true);
    let bytes = std::fs::read(&overlay).unwrap();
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
    // a Store call refuses, naming the Workspace and the one step that
    // frees it, which drops its changes: no fix
    let refusal = inventory::store_idle(&home, "docs").unwrap_err();
    assert_eq!(refusal.code, "InUse", "{refusal:?}");
    assert!(
        refusal
            .message
            .contains("`layerfs workspace unmount host:w --discard`"),
        "{refusal:?}"
    );
    assert_eq!(refusal.detail.get_text("fix"), None, "{refusal:?}");
    let unsaved = refusal
        .detail
        .get("next")
        .and_then(|next| next.get("unsaved"));
    assert_eq!(
        unsaved,
        Some(&SdkValue::List(vec![t("host:w")])),
        "{refusal:?}"
    );
    assert!(run.is_dir() && discovery::daemon_record(&folder, "docs").unwrap().is_some());
    // the Store's next placement refuses too, and reclaims nothing
    let placed = layerfs_sandbox::lifecycle::serve::reclaim_daemon(&host, "docs").unwrap_err();
    assert_eq!(placed.code, "InUse", "{placed:?}");
    assert!(
        placed
            .message
            .contains("`layerfs workspace unmount host:w --discard`"),
        "{placed:?}"
    );
    assert_eq!(placed.detail.get_text("fix"), None, "{placed:?}");
    assert!(run.is_dir() && left(&folder) == ["w"]);
    // the changes survive every refusal, byte for byte
    assert_eq!(std::fs::read(&overlay).unwrap(), bytes);
    // the unmount refuses `Dirty` while the overlay is there
    let dirty = discovery::forget_orphan(&host, "w", false, false).unwrap_err();
    assert_eq!(dirty.code, "Dirty", "{dirty:?}");
    assert_eq!(
        dirty.detail.get_text("fix"),
        Some("layerfs workspace unmount host:w --discard"),
        "{dirty:?}"
    );
    assert_eq!(left(&folder), ["w"]);
    assert_eq!(std::fs::read(&overlay).unwrap(), bytes);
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

/// A Workspace whose overlay holds no change: the Store call's fix is its
/// plain unmount, and the Store's next placement reclaims the daemon with
/// it, without a word.
#[test]
fn an_unchanged_workspace_of_a_lost_daemon_goes_without_discard() {
    let (home, host, folder, run) = lost_home("unchanged", ended());
    let overlay = run.join("overlay").join("1.sqlite");
    overlay_at(&overlay, false);
    let refusal = inventory::store_idle(&home, "docs").unwrap_err();
    assert_eq!(refusal.code, "InUse", "{refusal:?}");
    assert_eq!(
        refusal.detail.get_text("fix"),
        Some("layerfs workspace unmount host:w"),
        "{refusal:?}"
    );
    assert!(!refusal.message.contains("--discard"), "{refusal:?}");
    // reading it changed nothing: still the template, no journal beside it
    let names: Vec<_> = std::fs::read_dir(overlay.parent().unwrap())
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(names, ["1.sqlite"]);
    // the placement reclaims the daemon, its Workspace with it
    layerfs_sandbox::lifecycle::serve::reclaim_daemon(&host, "docs").unwrap();
    assert!(left(&folder).is_empty());
    assert!(!run.exists() && discovery::daemon_record(&folder, "docs").unwrap().is_none());
    std::fs::remove_dir_all(&home).unwrap();
}

/// Rows of the overlay's orphan domain (generation -1: files unlinked
/// while open, which no name reaches) are no change: a Workspace whose
/// overlay holds only those goes without `--discard`. Any row of another
/// generation is one.
#[test]
fn orphan_domain_rows_are_no_change() {
    let (home, host, folder, run) = lost_home("orphans", ended());
    let overlay = run.join("overlay").join("1.sqlite");
    overlay_at(&overlay, false);
    let db = rusqlite::Connection::open(&overlay).unwrap();
    db.execute_batch(
        "INSERT INTO fs_inode (inode, generation, kind, mode, mtime_seconds, \
           mtime_nanoseconds, nlink, size, inherited_cutoff, born, entries, subdirs, epoch, \
           height) VALUES (5, -1, 1, 420, 0, 0, 0, 3, 0, 0, 0, 0, 0, 0);
         INSERT INTO fs_data (inode, generation, cell_offset, epoch, data)
           VALUES (5, -1, 0, 0, x'616263');
         INSERT INTO fs_digest VALUES (5, 1, 3, zeroblob(32));
         INSERT INTO fs_predecessor VALUES (5, 4);",
    )
    .unwrap();
    drop(db);
    let refusal = inventory::store_idle(&home, "docs").unwrap_err();
    assert_eq!(
        refusal.detail.get_text("fix"),
        Some("layerfs workspace unmount host:w"),
        "{refusal:?}"
    );
    // a row of a live generation is a change
    let db = rusqlite::Connection::open(&overlay).unwrap();
    db.execute(
        "INSERT INTO fs_inode (inode, generation, kind, mode, mtime_seconds, \
           mtime_nanoseconds, nlink, size, inherited_cutoff, born, entries, subdirs, epoch, \
           height) VALUES (6, 1, 1, 420, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0)",
        [],
    )
    .unwrap();
    let dirty = discovery::forget_orphan(&host, "w", false, false).unwrap_err();
    assert_eq!(dirty.code, "Dirty", "{dirty:?}");
    db.execute("DELETE FROM fs_inode WHERE generation = 1", [])
        .unwrap();
    drop(db);
    assert!(discovery::forget_orphan(&host, "w", false, false).unwrap());
    assert!(left(&folder).is_empty() && !overlay.exists());
    std::fs::remove_dir_all(&home).unwrap();
}

/// A Workspace record whose overlay cannot be placed (it names no
/// namespace) is taken to hold changes: the placement refuses `InUse`,
/// the unmount `Dirty` until `--discard`; nothing is deleted.
#[test]
fn an_overlay_the_records_cannot_place_holds_changes() {
    let (home, host, folder, run) = lost_home("unplaced", ended());
    let overlay = run.join("overlay").join("1.sqlite");
    overlay_at(&overlay, false);
    let json = (std::fs::read_dir(folder.join("workspace")).unwrap())
        .map(|entry| entry.unwrap().path())
        .find(|path| path.extension().is_some_and(|e| e == "json"))
        .unwrap();
    let SdkValue::Map(fields) = disk::read_record(&json).unwrap().unwrap() else {
        panic!("a record is a map")
    };
    let fields = fields
        .into_iter()
        .filter(|(n, _)| n != "namespace")
        .collect();
    write_record(&json, &SdkValue::Map(fields)).unwrap();
    let placed = layerfs_sandbox::lifecycle::serve::reclaim_daemon(&host, "docs").unwrap_err();
    assert_eq!(placed.code, "InUse", "{placed:?}");
    assert!(placed.message.contains("host:w"), "{placed:?}");
    let dirty = discovery::forget_orphan(&host, "w", false, false).unwrap_err();
    assert_eq!(dirty.code, "Dirty", "{dirty:?}");
    assert!(dirty.message.contains("cannot be told"), "{dirty:?}");
    assert!(dirty.detail.get("next").is_none(), "{dirty:?}");
    assert!(overlay.is_file() && left(&folder) == ["w"]);
    assert!(discovery::forget_orphan(&host, "w", true, false).unwrap());
    assert!(left(&folder).is_empty());
    std::fs::remove_dir_all(&home).unwrap();
}

/// With no daemon of the Store recorded, a placement's start removes the
/// folder an unrecorded daemon left, overlays and all: a Workspace record
/// of that Store keeping changes there refuses it `InUse` first; one with
/// none does not.
#[test]
fn a_placement_with_no_daemon_recorded_keeps_changed_overlays() {
    let (home, host, folder, run) = lost_home("unrecorded", ended());
    std::fs::remove_dir_all(discovery::daemon_dir(&folder, "docs")).unwrap();
    let overlay = run.join("overlay").join("1.sqlite");
    overlay_at(&overlay, true);
    let refused = layerfs_sandbox::lifecycle::serve::unrecorded_daemon(&host, "docs").unwrap_err();
    assert_eq!(refused.code, "InUse", "{refused:?}");
    assert!(
        refused
            .message
            .contains("`layerfs workspace unmount host:w --discard`"),
        "{refused:?}"
    );
    std::fs::remove_file(&overlay).unwrap();
    overlay_at(&overlay, false);
    layerfs_sandbox::lifecycle::serve::unrecorded_daemon(&host, "docs").unwrap();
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
    // a placement that read it as gone reclaims nothing, and says how to
    // look at the process
    let placed = layerfs_sandbox::lifecycle::serve::reclaim_daemon(&host, "docs").unwrap_err();
    assert_eq!(placed.code, "Busy", "{placed:?}");
    assert!(
        placed.message.contains(&format!("`ps -p {}`", me.pid)),
        "{placed:?}"
    );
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

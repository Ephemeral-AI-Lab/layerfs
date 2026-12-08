//! The unmount of a Workspace whose Store's daemon ended: the host
//! environment runs no daemon of that Store, so no daemon can unmount it,
//! and the records it left are forgotten (the Workspace leaves `workspace
//! list`), settled as an unmount settles them. A record of another Store is
//! left alone; a command still running, or a mount point still mounted,
//! refuses it `Busy`, and `force` cancels the commands first (and forces a
//! mount off, on macOS here); an overlay the dead daemon left holding
//! changes refuses it `Dirty` until `--discard`, and one that holds none
//! (the empty template every overlay starts as) goes with the records; the
//! unmount record and its lease go with it. A record with no name is
//! unmounted by its id (`host:<id>`).
use layerfs_home::disk::{paths, write_entity};
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use layerfs_sandbox::record::discovery;
use layerfs_sandbox::record::WorkspaceRecord;
use layerfs_sandbox::route::machine::{Call, Host, Message};
use layerfs_workspace::machine::serve;
use layerfs_workspace::route::dispatch;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

/// The Sandbox of these tests: the host environment, a process Sandbox on
/// every host (its mounts are in this kernel's table).
const SANDBOX: &str = layerfs_home::names::HOST_ENVIRONMENT;

fn private(directory: &Path) {
    std::fs::create_dir_all(directory).unwrap();
    std::fs::set_permissions(directory, std::fs::Permissions::from_mode(0o700)).unwrap();
}

fn host(home: &Path) -> Host {
    Host {
        home: home.to_owned(),
        store: "shop".to_owned(),
        project: "api".to_owned(),
        sandbox: Some(SANDBOX.to_owned()),
        store_record: None,
        store_path: None,
        deploy: None,
        postgresql: None,
        message: Message::Absent,
        started: None,
        reach_hint: None,
        others: Vec::new(),
    }
}

/// Workspace record `name` of Store `store` with id byte `n`, at folder
/// `<home>/<name>`.
fn recorded(home: &Path, n: u8, store: &str, name: &str) -> PathBuf {
    let folder = home.join(name);
    std::fs::create_dir_all(&folder).unwrap();
    let id = layerfs_protocol::sdk::hex(&[n; 32]);
    let directory = paths::sandbox_dir(home, SANDBOX);
    WorkspaceRecord::mounted(
        id.clone(),
        Some(name),
        ("api", store),
        ("main", folder.to_str().unwrap()),
        7,
    )
    .write(&directory.join("workspace").join(format!("{id}.json")))
    .unwrap();
    private(&directory.join("workspace").join(&id));
    folder
}

/// A home whose started host environment runs a daemon of no Store (its
/// run folder `<home>/run`), with a Workspace record of Store `shop`
/// (`agent`) and one of Store `other` (`peer`).
fn home(tag: &str) -> PathBuf {
    let home = std::env::temp_dir().join(format!("lfs-unmorphan-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    private(&home);
    let directory = paths::sandbox_dir(&home, SANDBOX);
    private(&directory);
    private(&directory.join("workspace"));
    let text = |value: &str| SdkValue::text(value);
    layerfs_home::record::file::write_record(
        &directory.join("record.json"),
        &SdkValue::map([
            ("layout", SdkValue::Int(4)),
            ("name", text(SANDBOX)),
            ("daemons", SdkValue::List(Vec::new())),
            ("machine", text(layerfs_home::names::HOST_MACHINE)),
            ("id", text("s-1")),
            (
                "environment",
                SdkValue::map([
                    ("runtime", text("process")),
                    ("directory", text(home.join("run").to_str().unwrap())),
                ]),
            ),
        ]),
    )
    .unwrap();
    recorded(&home, 1, "shop", "agent");
    recorded(&home, 2, "other", "peer");
    home
}

fn unmount(home: &Path, path: &str) -> Result<SdkValue, SdkRefusal> {
    unmount_with(home, path, false, false)
}

fn unmount_with(
    home: &Path,
    path: &str,
    discard: bool,
    force: bool,
) -> Result<SdkValue, SdkRefusal> {
    dispatch::call(
        host(home),
        Call::Unmount {
            path: Some(path.to_owned()),
            discard: Some(discard),
            force: Some(force),
        },
    )
}

/// The folder `workspace/<id>/` of Workspace `n` of the host environment.
fn folder_of(home: &Path, n: u8) -> PathBuf {
    let id = layerfs_protocol::sdk::hex(&[n; 32]);
    paths::sandbox_dir(home, SANDBOX).join("workspace").join(id)
}

/// A command record of Workspace `n` (at `path`), owned by this process,
/// so it runs: what refuses its unmount `Busy`.
fn running(home: &Path, n: u8, path: &Path) -> PathBuf {
    let id = layerfs_sandbox::exec::id::ExecId::parse("e1").unwrap();
    let ws = layerfs_protocol::sdk::hex(&[n; 32]);
    let made =
        layerfs_sandbox::record::exec::ExecRecord::new(&id, &ws, (path.to_str().unwrap(), None));
    let file = layerfs_sandbox::record::exec::file(&paths::sandbox_dir(home, SANDBOX), &ws, "e1");
    private(file.parent().unwrap());
    write_entity(&file, &made.encode()).unwrap();
    file
}

/// The names of the Workspace records left in the host environment.
fn left(home: &Path) -> Vec<String> {
    let mut names: Vec<String> = discovery::workspaces(&paths::sandbox_dir(home, SANDBOX))
        .unwrap()
        .into_iter()
        .filter_map(|(_, record)| record.name().map(str::to_owned))
        .collect();
    names.sort();
    names
}

#[test]
fn an_unmount_forgets_a_workspace_whose_daemon_ended() {
    let home = home("path");
    let folder = home.join("agent");
    let answer = unmount(&home, folder.to_str().unwrap()).unwrap();
    assert_eq!(answer.get_text("kind"), Some("Unmounted"), "{answer:?}");
    // only its own record went, with its folder; another Store's stays
    assert_eq!(left(&home), ["peer"]);
    let id = layerfs_protocol::sdk::hex(&[1; 32]);
    assert!(!paths::sandbox_dir(&home, SANDBOX)
        .join("workspace")
        .join(id)
        .exists());
    // nothing is left to unmount: the daemon's absence is answered again
    let again = unmount(&home, folder.to_str().unwrap()).unwrap_err();
    assert_eq!(again.code, "NotMounted", "{again:?}");
}

#[test]
fn an_unmount_never_forgets_another_store_s_workspace() {
    let home = home("other");
    // `peer` is Store `other`'s, which this home does not hold: routed, the
    // call goes to its own Store, and nothing is forgotten
    let peer = home.join("peer");
    let refused = unmount(&home, peer.to_str().unwrap()).unwrap_err();
    assert_eq!(refused.code, "NoSuchStore", "{refused:?}");
    assert_eq!(left(&home), ["agent", "peer"]);
    // asked on Store `shop` (no daemon of it runs), by path and by name,
    // the Store filter leaves `peer`'s record and folder alone
    let shop = host(&home);
    for named in [peer.to_str().unwrap(), "peer"] {
        let refused = serve::unmount(&shop, Some(named), false, true).unwrap_err();
        assert_eq!(refused.code, "NotMounted", "{refused:?}");
        assert!(!discovery::forget_orphan(&shop, named, true, true).unwrap());
    }
    assert_eq!(left(&home), ["agent", "peer"]);
    assert!(folder_of(&home, 2).is_dir());
}

#[test]
fn a_running_command_refuses_the_forgetting_and_force_cancels_it() {
    let home = home("busy");
    let folder = home.join("agent");
    let command = running(&home, 1, &folder);
    let refused = unmount(&home, folder.to_str().unwrap()).unwrap_err();
    assert_eq!(refused.code, "Busy", "{refused:?}");
    assert!(
        refused.message.contains("still runs 1 command"),
        "{refused:?}"
    );
    assert!(command.is_file(), "a refusal removes nothing");
    assert_eq!(left(&home), ["agent", "peer"]);
    // forced: the command is cancelled first, then its records go
    let answer = unmount_with(&home, "agent", false, true).unwrap();
    assert_eq!(answer.get_text("kind"), Some("Unmounted"), "{answer:?}");
    assert_eq!(left(&home), ["peer"]);
    assert!(!command.exists());
    assert!(!folder_of(&home, 1).exists());
}

#[test]
fn the_unmount_record_and_its_lease_go_with_the_workspace() {
    let home = home("records");
    let json = folder_of(&home, 1).with_extension("json");
    let unmount_record = json.with_extension("unmount");
    let lease = json.with_extension("unmount-lock");
    // an earlier attempt's terminal record and its (free) lease
    layerfs_store::data::project::record::discovery::save(
        &unmount_record,
        SdkValue::map([
            ("v", SdkValue::Int(1)),
            ("state", SdkValue::text("Retained")),
            ("path", SdkValue::text(home.join("agent").to_str().unwrap())),
        ]),
    )
    .unwrap();
    std::fs::write(&lease, b"").unwrap();
    let answer = unmount(&home, "agent").unwrap();
    assert_eq!(answer.get_text("kind"), Some("Unmounted"), "{answer:?}");
    assert!(!json.exists() && !unmount_record.exists() && !lease.exists());
}

#[test]
fn a_mount_point_still_mounted_refuses_the_forgetting() {
    let home = home("mounted");
    // a Workspace record whose mount point is a mount point of this kernel
    // (`/dev`, devfs on macOS, devtmpfs or tmpfs on Linux): it is never
    // forced here, only refused
    let id = layerfs_protocol::sdk::hex(&[3; 32]);
    let directory = paths::sandbox_dir(&home, SANDBOX);
    WorkspaceRecord::mounted(
        id.clone(),
        Some("held"),
        ("api", "shop"),
        ("main", "/dev"),
        7,
    )
    .write(&directory.join("workspace").join(format!("{id}.json")))
    .unwrap();
    let refused = unmount(&home, "held").unwrap_err();
    assert_eq!(refused.code, "Busy", "{refused:?}");
    assert_eq!(
        refused.detail.get_text("fix"),
        Some("layerfs workspace unmount host:held --force"),
        "{refused:?}"
    );
    assert_eq!(left(&home), ["agent", "held", "peer"]);
}

#[test]
fn an_overlay_the_dead_daemon_left_needs_discard() {
    let home = home("overlay");
    // the dead daemon's private copy of `agent`'s changes (namespace 7)
    let overlay = home.join("run/daemon/shop/overlay/7.sqlite");
    std::fs::create_dir_all(overlay.parent().unwrap()).unwrap();
    std::fs::write(&overlay, b"changes").unwrap();
    std::fs::write(overlay.with_extension("sqlite-wal"), b"wal").unwrap();
    let refused = unmount(&home, "agent").unwrap_err();
    assert_eq!(refused.code, "Dirty", "{refused:?}");
    assert!(refused.message.contains("daemon is gone"), "{refused:?}");
    assert_eq!(
        refused.detail.get_text("fix"),
        Some("layerfs workspace unmount host:agent --discard"),
        "{refused:?}"
    );
    assert!(overlay.is_file(), "a refusal removes nothing");
    assert_eq!(left(&home), ["agent", "peer"]);
    // discarded: the overlay goes with the records
    let answer = unmount_with(&home, "agent", true, false).unwrap();
    assert_eq!(answer.get_text("kind"), Some("Unmounted"), "{answer:?}");
    assert_eq!(left(&home), ["peer"]);
    assert!(!overlay.exists() && !overlay.with_extension("sqlite-wal").exists());
    // an empty overlay holds nothing: no flag is needed
    let home = self::home("empty-overlay");
    let overlay = home.join("run/daemon/shop/overlay/7.sqlite");
    std::fs::create_dir_all(overlay.parent().unwrap()).unwrap();
    std::fs::write(&overlay, b"").unwrap();
    let answer = unmount(&home, "agent").unwrap();
    assert_eq!(answer.get_text("kind"), Some("Unmounted"), "{answer:?}");
    assert!(!overlay.exists());
}

/// An overlay at `path` as a daemon starts one, a copy of the overlay
/// crate's schema with no rows; `changed` adds a directory entry, a change.
fn overlay_at(path: &Path, changed: bool) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let db = rusqlite::Connection::open(path).unwrap();
    db.execute_batch(include_str!(
        "../../../../engine/crates/layerfs-overlay/sql/schema.sql"
    ))
    .unwrap();
    if changed {
        db.execute("INSERT INTO fs_entry VALUES (1, x'61', 1, 2, 0)", [])
            .unwrap();
    }
}

/// Every overlay starts as a copy of the empty template: one the daemon
/// never wrote a change to holds none, and goes with the records without
/// `--discard`; one with a change refuses `Dirty`, survives the refusal
/// byte for byte, and goes only with `--discard`.
#[test]
fn only_an_overlay_holding_changes_needs_discard() {
    let home = home("template");
    let overlay = home.join("run/daemon/shop/overlay/7.sqlite");
    overlay_at(&overlay, false);
    let answer = unmount(&home, "agent").unwrap();
    assert_eq!(answer.get_text("kind"), Some("Unmounted"), "{answer:?}");
    assert_eq!(left(&home), ["peer"]);
    assert!(!overlay.exists());
    let home = self::home("changed");
    let overlay = home.join("run/daemon/shop/overlay/7.sqlite");
    overlay_at(&overlay, true);
    let bytes = std::fs::read(&overlay).unwrap();
    let refused = unmount(&home, "agent").unwrap_err();
    assert_eq!(refused.code, "Dirty", "{refused:?}");
    assert_eq!(
        refused.detail.get_text("fix"),
        Some("layerfs workspace unmount host:agent --discard"),
        "{refused:?}"
    );
    // read only: the same bytes, and no journal beside it
    assert_eq!(std::fs::read(&overlay).unwrap(), bytes);
    let beside: Vec<_> = std::fs::read_dir(overlay.parent().unwrap())
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(beside, ["7.sqlite"]);
    assert_eq!(left(&home), ["agent", "peer"]);
    let answer = unmount_with(&home, "agent", true, false).unwrap();
    assert_eq!(answer.get_text("kind"), Some("Unmounted"), "{answer:?}");
    assert!(!overlay.exists());
}

/// A record with no name (one mounted before every mount had a name) is
/// listed as `host:<id>`, and that handle unmounts it; an id no record has
/// is `NotMounted`.
#[test]
fn a_nameless_record_is_unmounted_by_its_id() {
    let home = home("nameless");
    let id = layerfs_protocol::sdk::hex(&[4; 32]);
    let folder = home.join("nameless");
    std::fs::create_dir_all(&folder).unwrap();
    let directory = paths::sandbox_dir(&home, SANDBOX);
    WorkspaceRecord::mounted(
        id.clone(),
        None,
        ("api", "shop"),
        ("main", folder.to_str().unwrap()),
        8,
    )
    .write(&directory.join("workspace").join(format!("{id}.json")))
    .unwrap();
    let handle = layerfs_home::names::WorkspaceRef::parse(&format!("host:{id}")).unwrap();
    assert_eq!(handle.at.as_str(), id);
    let unknown = layerfs_protocol::sdk::hex(&[5; 32]);
    let refused = unmount(&home, &unknown).unwrap_err();
    assert_eq!(refused.code, "NotMounted", "{refused:?}");
    let answer = unmount(&home, &id).unwrap();
    assert_eq!(answer.get_text("kind"), Some("Unmounted"), "{answer:?}");
    let ids: Vec<_> = (discovery::workspaces(&directory).unwrap().into_iter())
        .filter_map(|(_, record)| record.id().map(str::to_owned))
        .collect();
    assert!(!ids.contains(&id), "{ids:?}");
    assert_eq!(left(&home), ["agent", "peer"]);
}

/// A 1 MiB HFS+ image attached at `point` (`hdiutil`, as this user): a
/// real mount of this kernel, with its device to detach it by.
#[cfg(target_os = "macos")]
fn attached(image: &Path, point: &Path) -> String {
    let run = |args: &[&str]| {
        let out = std::process::Command::new("hdiutil")
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "hdiutil {args:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap()
    };
    let image = image.to_str().unwrap();
    run(&[
        "create", "-size", "1m", "-fs", "HFS+", "-volname", "lfs", image,
    ]);
    std::fs::create_dir_all(point).unwrap();
    let out = run(&[
        "attach",
        image,
        "-mountpoint",
        point.to_str().unwrap(),
        "-nobrowse",
    ]);
    let device = out
        .split_whitespace()
        .find(|word| word.starts_with("/dev/disk"));
    device.unwrap().to_owned()
}

#[cfg(target_os = "macos")]
#[test]
fn force_takes_a_still_mounted_point_off() {
    let home = home("forced");
    let point = home.join("held");
    let device = attached(&home.join("held.dmg"), &point);
    let id = layerfs_protocol::sdk::hex(&[3; 32]);
    let directory = paths::sandbox_dir(&home, SANDBOX);
    WorkspaceRecord::mounted(
        id.clone(),
        Some("held"),
        ("api", "shop"),
        ("main", point.to_str().unwrap()),
        9,
    )
    .write(&directory.join("workspace").join(format!("{id}.json")))
    .unwrap();
    let refused = unmount(&home, "held").unwrap_err();
    let answer = unmount_with(&home, "held", false, true);
    let mounted = layerfs_sandbox::Daemon::mounted(std::slice::from_ref(&point)).unwrap();
    // the image's device stays attached after its volume is forced off
    let _ = std::process::Command::new("hdiutil")
        .args(["detach", &device, "-force"])
        .output();
    assert_eq!(refused.code, "Busy", "{refused:?}");
    let answer = answer.unwrap();
    assert_eq!(answer.get_text("kind"), Some("Unmounted"), "{answer:?}");
    assert!(mounted.is_empty(), "forced off: {mounted:?}");
    assert_eq!(left(&home), ["agent", "peer"]);
}

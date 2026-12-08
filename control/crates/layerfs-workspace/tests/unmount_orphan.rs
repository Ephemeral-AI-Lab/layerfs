//! The unmount of a Workspace whose Store's daemon ended: the Sandbox runs
//! no daemon of that Store, so no daemon can unmount it, and the records it
//! left are forgotten (the Workspace leaves `workspace list`), settled as an
//! unmount settles them. A record of another Store is left alone; a command
//! still running, or a mount point still mounted, refuses it `Busy`, and
//! `force` cancels the commands first; the unmount record and its lease go
//! with it.
use layerfs_home::disk::{paths, write_entity};
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use layerfs_sandbox::record::discovery;
use layerfs_sandbox::record::WorkspaceRecord;
use layerfs_sandbox::route::machine::{Call, Host, Message};
use layerfs_workspace::machine::serve;
use layerfs_workspace::route::dispatch;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

fn private(directory: &Path) {
    std::fs::create_dir_all(directory).unwrap();
    std::fs::set_permissions(directory, std::fs::Permissions::from_mode(0o700)).unwrap();
}

fn host(home: &Path) -> Host {
    Host {
        home: home.to_owned(),
        store: "shop".to_owned(),
        project: "api".to_owned(),
        sandbox: Some("s1".to_owned()),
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
    let directory = paths::sandbox_dir(home, "s1");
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

/// A home whose started Sandbox `s1` runs a daemon of no Store, with a
/// Workspace record of Store `shop` (`agent`) and one of Store `other`
/// (`peer`).
fn home(tag: &str) -> PathBuf {
    let home = std::env::temp_dir().join(format!("lfs-unmorphan-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    private(&home);
    let directory = paths::sandbox_dir(&home, "s1");
    private(&directory);
    private(&directory.join("workspace"));
    let text = |value: &str| SdkValue::text(value);
    layerfs_home::record::file::write_record(
        &directory.join("record.json"),
        &SdkValue::map([
            ("layout", SdkValue::Int(4)),
            ("name", text("s1")),
            ("daemons", SdkValue::List(Vec::new())),
            ("machine", text(layerfs_home::names::HOST_MACHINE)),
            ("id", text("s-1")),
            ("environment", SdkValue::map([("runtime", text("process"))])),
        ]),
    )
    .unwrap();
    recorded(&home, 1, "shop", "agent");
    recorded(&home, 2, "other", "peer");
    home
}

fn unmount(home: &Path, path: &str) -> Result<SdkValue, SdkRefusal> {
    unmount_with(home, path, false)
}

fn unmount_with(home: &Path, path: &str, force: bool) -> Result<SdkValue, SdkRefusal> {
    dispatch::call(
        host(home),
        Call::Unmount {
            path: Some(path.to_owned()),
            discard: None,
            force: Some(force),
        },
    )
}

/// The folder `workspace/<id>/` of Workspace `n` of Sandbox `s1`.
fn folder_of(home: &Path, n: u8) -> PathBuf {
    let id = layerfs_protocol::sdk::hex(&[n; 32]);
    paths::sandbox_dir(home, "s1").join("workspace").join(id)
}

/// A command record of Workspace `n` (at `path`), owned by this process,
/// so it runs: what refuses its unmount `Busy`.
fn running(home: &Path, n: u8, path: &Path) -> PathBuf {
    let id = layerfs_sandbox::exec::id::ExecId::parse("e1").unwrap();
    let ws = layerfs_protocol::sdk::hex(&[n; 32]);
    let made =
        layerfs_sandbox::record::exec::ExecRecord::new(&id, &ws, (path.to_str().unwrap(), None));
    let file = layerfs_sandbox::record::exec::file(&paths::sandbox_dir(home, "s1"), &ws, "e1");
    private(file.parent().unwrap());
    write_entity(&file, &made.encode()).unwrap();
    file
}

/// The names of the Workspace records left in Sandbox `s1`.
fn left(home: &Path) -> Vec<String> {
    let mut names: Vec<String> = discovery::workspaces(&paths::sandbox_dir(home, "s1"))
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
    assert!(!paths::sandbox_dir(&home, "s1")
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
        assert!(!discovery::forget_orphan(&shop, named, true).unwrap());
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
    let answer = unmount_with(&home, "agent", true).unwrap();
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
    let directory = paths::sandbox_dir(&home, "s1");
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
    assert!(
        refused
            .detail
            .get_text("fix")
            .is_some_and(|fix| fix.ends_with("--force")),
        "{refused:?}"
    );
    assert_eq!(left(&home), ["agent", "held", "peer"]);
}

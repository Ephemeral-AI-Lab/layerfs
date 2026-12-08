//! The unmount of a Workspace whose Store's daemon ended: the Sandbox runs
//! no daemon of that Store, so no daemon can unmount it, and the record it
//! left is forgotten (the Workspace leaves `workspace list`). A record of
//! another Store, or a folder a mount still holds, is left alone.
use layerfs_home::disk::paths;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use layerfs_sandbox::record::discovery;
use layerfs_sandbox::record::WorkspaceRecord;
use layerfs_sandbox::route::machine::{Call, Host, Message};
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
    dispatch::call(
        host(home),
        Call::Unmount {
            path: Some(path.to_owned()),
            discard: None,
            force: None,
        },
    )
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
    // `peer` is Store `other`'s, which this home does not hold: the call
    // goes to its own Store, and nothing is forgotten
    let peer = home.join("peer");
    let refused = unmount(&home, peer.to_str().unwrap()).unwrap_err();
    assert_eq!(refused.code, "NoSuchStore", "{refused:?}");
    assert_eq!(left(&home), ["agent", "peer"]);
}

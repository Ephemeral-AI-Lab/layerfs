//! A Workspace whose host daemon was killed (one-root §3.4a): its recorded
//! endpoint refuses connections, a definitive answer, so the daemon is
//! gone. A mount under the same name closes that daemon with its
//! Workspaces first (`reclaim_if_gone`: records removed, overlay deleted,
//! whatever it held), so the name is free again and never refused
//! `Exists`; an unmount of its Workspace closes it the same way and
//! answers as unmounted (`Unmounted::Closed`).
//!
//! Nothing runs a real daemon: the record names a process that is proven
//! gone (a boot id that is not this kernel's) and a loopback port nothing
//! listens on. The home records no Store `docs`, so the mount stops at its
//! placement after what it closed.
#![cfg(target_os = "macos")]
use layerfs_home::disk::{self, paths, write_record};
use layerfs_home::names::{HOST_ENVIRONMENT, HOST_MACHINE};
use layerfs_protocol::sdk::SdkValue;
use layerfs_sandbox::record::{discovery, DaemonRecord, Local, WorkspaceRecord};
use layerfs_sandbox::route::machine::{Call, Host};
use layerfs_workspace::route::dispatch;
use std::net::TcpListener;
use std::path::{Path, PathBuf};

fn t(s: &str) -> SdkValue {
    SdkValue::text(s)
}

/// A process daemon record named `name` in `directory`: a killed daemon's,
/// its process proven gone, on loopback port `port`.
fn killed(name: &str, directory: &Path, port: Option<u16>) -> DaemonRecord {
    DaemonRecord::local(Local {
        platform: "mac".to_owned(),
        name: name.to_owned(),
        container: "ab".repeat(32),
        runtime: "process",
        uid: layerfs_home::lock::flock::euid(),
        gid: layerfs_home::lock::flock::egid(),
        directory: directory.display().to_string(),
        port,
        process: port.map(|_| (1, 1, "0".repeat(32))),
        image: "local".to_owned(),
        labels: Vec::new(),
        network: None,
    })
}

struct Fixture {
    home: PathBuf,
    host: Host,
    folder: PathBuf,
    run: PathBuf,
    point: PathBuf,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.home);
    }
}

/// A home whose host environment records a killed daemon of Store `docs`
/// with Workspace `w` (mounted at `<home>/w`) and its overlay holding a
/// change no Commit took.
fn fixture(tag: &str) -> Fixture {
    let home = std::env::temp_dir()
        .canonicalize()
        .unwrap()
        .join(format!("lfs-gone-{tag}-{}", std::process::id()));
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
            ("environment", killed(&given, &env, None).to_record()),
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
    // a port nothing listens on: the killed daemon's
    let endpoint = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    write_record(
        &records.join("record.json"),
        &killed(&given, &run, Some(endpoint.port()))
            .of_store("docs", 4)
            .to_record(),
    )
    .unwrap();
    layerfs_home::secret::keys::save_daemon_keys(
        &records,
        &SdkValue::map([
            ("endpoint", t(&endpoint.to_string())),
            ("secret", SdkValue::Bytes(vec![2; 32])),
            ("peer", SdkValue::Bytes(vec![4; 32])),
            ("instance", SdkValue::Bytes(vec![3; 32])),
        ]),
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
        ("b1", point.to_str().unwrap()),
        1,
    )
    .write(&workspaces.join(format!("{id}.json")))
    .unwrap();
    let overlay = run.join("overlay").join("1.sqlite");
    std::fs::create_dir_all(overlay.parent().unwrap()).unwrap();
    std::fs::write(&overlay, b"a change no Commit took").unwrap();
    let host = Host {
        store: "docs".to_owned(),
        project: "api".to_owned(),
        ..host
    };
    Fixture {
        home,
        host,
        folder,
        run,
        point,
    }
}

/// The gone daemon and its Workspace were closed: no Workspace record, no
/// daemon record, its run folder (with the overlay) deleted.
fn closed(fixture: &Fixture) {
    assert!(discovery::workspaces(&fixture.folder).unwrap().is_empty());
    assert!(discovery::daemon_record(&fixture.folder, "docs")
        .unwrap()
        .is_none());
    assert!(!fixture.run.join("overlay").exists(), "the overlay is left");
}

#[test]
fn a_killed_daemon_s_workspace_name_mounts_again() {
    let fixture = fixture("mount");
    let refusal = dispatch::call(
        fixture.host.clone(),
        Call::Mount {
            branch: Some("b1".to_owned()),
            name: Some("w".to_owned()),
            writeback: false,
            allow_other: false,
            workspaces: None,
            target: None,
            force: false,
            caller: None,
        },
    )
    .unwrap_err();
    // the name was freed: the mount went on to its placement, which stops
    // at the Store this home does not record
    assert_ne!(refusal.code, "Exists", "{refusal:?}");
    assert_ne!(refusal.code, "Busy", "{refusal:?}");
    closed(&fixture);
}

#[test]
fn a_killed_daemon_s_workspace_unmount_closes_it() {
    let fixture = fixture("unmount");
    let answer = dispatch::call(
        fixture.host.clone(),
        Call::Unmount {
            path: Some(fixture.point.to_str().unwrap().to_owned()),
            discard: Some(false),
            force: Some(false),
        },
    )
    .unwrap();
    assert_eq!(answer.get_text("kind"), Some("Unmounted"), "{answer:?}");
    closed(&fixture);
}

#[test]
fn a_killed_daemon_s_repeated_forced_unmount_replays_terminal_and_rejects_unknown_path() {
    let fixture = fixture("repeat-force");
    let path = fixture.point.to_str().unwrap();
    let first =
        layerfs_workspace::machine::serve::unmount(&fixture.host, Some(path), true, true).unwrap();
    let second =
        layerfs_workspace::machine::serve::unmount(&fixture.host, Some(path), true, true).unwrap();
    assert_eq!(first.get_text("kind"), Some("Unmounted"), "{first:?}");
    assert_eq!(second, first, "{second:?}");
    closed(&fixture);

    let unknown_path = fixture.home.join("never-mounted");
    let unknown = layerfs_workspace::machine::serve::unmount(
        &fixture.host,
        Some(unknown_path.to_str().unwrap()),
        true,
        true,
    )
    .unwrap_err();
    assert_eq!(unknown.code, "NotMounted", "{unknown:?}");
}

//! A worker start that succeeded after its caller's record disappeared: the
//! caller closes that new runtime once, under the same discovery turn.
#![cfg(any(target_os = "linux", target_os = "macos"))]
use layerfs_home::disk::paths;
use layerfs_home::reply::outcome::Outcome;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use layerfs_sandbox::route::machine::{Call, Host, Started};
use std::sync::atomic::{AtomicUsize, Ordering};

static CLOSES: AtomicUsize = AtomicUsize::new(0);
static EXISTING_CLOSES: AtomicUsize = AtomicUsize::new(0);

fn deleted_record(
    host: Host,
    call: Call,
    _turn: &layerfs_store::data::project::record::discovery::Guard,
) -> Outcome {
    match call {
        Call::Create { .. } => {
            std::fs::remove_file(paths::sandbox_record(&host.home, "deleted")).unwrap();
            Ok(Started {
                sandbox: host.sandbox.clone(),
                name: Some("layerfs-test-deleted".to_owned()),
                image: Some("local".to_owned()),
                platform: Some("linux".to_owned()),
                runtime: Some("process".to_owned()),
                route: Some("fuse".to_owned()),
                runtime_id: Some("ab".repeat(32)),
                network: None,
                control: None,
                existing: false,
            }
            .encode())
        }
        Call::Close { force, .. } => {
            assert!(force, "abandoned runtime cleanup must not need admission");
            CLOSES.fetch_add(1, Ordering::SeqCst);
            Ok(SdkValue::map([("kind", SdkValue::text("Closed"))]))
        }
        _ => panic!("unexpected call after the caller record was deleted"),
    }
}

fn existing_record(
    host: Host,
    call: Call,
    _turn: &layerfs_store::data::project::record::discovery::Guard,
) -> Outcome {
    match call {
        Call::Create { .. } => {
            std::fs::remove_file(paths::sandbox_record(&host.home, "existing")).unwrap();
            Ok(Started {
                sandbox: host.sandbox.clone(),
                name: Some("layerfs-test-existing".to_owned()),
                image: Some("local".to_owned()),
                platform: Some("linux".to_owned()),
                runtime: Some("process".to_owned()),
                route: Some("fuse".to_owned()),
                runtime_id: Some("ab".repeat(32)),
                network: None,
                control: None,
                existing: true,
            }
            .encode())
        }
        Call::Close { .. } => {
            EXISTING_CLOSES.fetch_add(1, Ordering::SeqCst);
            panic!("an existing runtime must not be closed")
        }
        _ => panic!("unexpected call after the caller record was deleted"),
    }
}

fn home(tag: &str) -> std::path::PathBuf {
    let home = std::env::temp_dir().join(format!("lfs-caller-delete-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    layerfs_home::disk::private_dir(&home).unwrap();
    layerfs_home::disk::ensure(&home).unwrap();
    layerfs_machine::record::machine::MachineRecord::built_in(
        layerfs_home::names::HOST_MACHINE,
        "home-id",
    )
    .write(&home)
    .unwrap();
    let (daemon, _) = layerfs_machine::host_daemon_place().unwrap();
    std::fs::create_dir_all(daemon.parent().unwrap()).unwrap();
    // Both tests share the daemon path even though their homes differ.
    static INSTALL: std::sync::Once = std::sync::Once::new();
    INSTALL.call_once(|| {
        if !daemon.exists() {
            std::os::unix::fs::symlink("/bin/sh", daemon).unwrap();
        }
    });
    home
}

#[test]
fn a_caller_record_deleted_after_start_closes_the_new_runtime_once() {
    let home = home("new");
    let mut sink = |_| {};
    let mut events = layerfs_home::reply::events::Events::new(&mut sink);
    let request = layerfs_sandbox::family::CreateRequest {
        name: "deleted".to_owned(),
        ..Default::default()
    };
    let refusal: SdkRefusal =
        layerfs_sandbox::family::create_on(&home, &mut events, &request, deleted_record)
            .err()
            .expect("the deleted caller record refuses the create");
    assert_eq!(refusal.code, "NoSuchSandbox", "{refusal:?}");
    assert_eq!(CLOSES.load(Ordering::SeqCst), 1);
    assert!(!paths::sandbox_record(&home, "deleted").exists());
    let _ = std::fs::remove_dir_all(home);
}

#[test]
fn a_deleted_caller_record_never_closes_an_existing_runtime() {
    let home = home("existing");
    let mut sink = |_| {};
    let mut events = layerfs_home::reply::events::Events::new(&mut sink);
    let request = layerfs_sandbox::family::CreateRequest {
        name: "existing".to_owned(),
        ..Default::default()
    };
    let refusal = layerfs_sandbox::family::create_on(&home, &mut events, &request, existing_record)
        .err()
        .expect("the deleted caller record refuses the create");
    assert_eq!(refusal.code, "NoSuchSandbox", "{refusal:?}");
    assert_eq!(EXISTING_CLOSES.load(Ordering::SeqCst), 0);
    assert!(!paths::sandbox_record(&home, "existing").exists());
    let _ = std::fs::remove_dir_all(home);
}

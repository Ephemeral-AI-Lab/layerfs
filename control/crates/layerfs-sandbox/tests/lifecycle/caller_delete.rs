//! A worker start that succeeded after its caller's record disappeared: the
//! caller closes that new runtime once, under the same discovery turn.
#![cfg(any(target_os = "linux", target_os = "macos"))]
use layerfs_home::disk::paths;
use layerfs_home::reply::outcome::Outcome;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use layerfs_sandbox::route::machine::{Call, Host, Started};
use std::sync::atomic::{AtomicUsize, Ordering};

static CLOSES: AtomicUsize = AtomicUsize::new(0);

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

fn fresh_record(
    host: Host,
    call: Call,
    turn: &layerfs_store::data::project::record::discovery::Guard,
) -> Outcome {
    let Call::Create {
        place: Some((_, generation)),
        ..
    } = call
    else {
        panic!("an incomplete record without a runtime must not be closed")
    };
    // A delayed cleanup for the old generation must leave this new
    // claim untouched, even though both use the same name.
    let stale = layerfs_sandbox::route::machine::dispatch::unclosing_held(
        host.clone(),
        Call::CloseClaim("old-generation".to_owned()),
        turn,
    )
    .unwrap_err();
    assert_eq!(stale.code, "Busy");
    // Even the matching generation cannot turn a missing environment
    // into proof of absence while the record survives.
    let missing = layerfs_sandbox::route::machine::dispatch::unclosing_held(
        host.clone(),
        Call::CloseClaim(generation),
        turn,
    )
    .unwrap_err();
    assert_eq!(missing.code, "Busy");
    Ok(Started {
        sandbox: host.sandbox.clone(),
        name: Some("layerfs-test-restart".to_owned()),
        image: Some("local".to_owned()),
        platform: Some("linux".to_owned()),
        runtime: Some("process".to_owned()),
        route: Some("fuse".to_owned()),
        runtime_id: Some("cd".repeat(32)),
        network: None,
        control: None,
    }
    .encode())
}

/// Keep the stand-in daemon out of Cargo's shared output and any installed build.
/// Only the isolated child changes the build used by the calls under test.
fn in_private_build(case: &str) -> bool {
    if std::env::var_os("LAYERFS_CALLER_DELETE_CHILD").is_some() {
        return true;
    }
    let case = &format!("caller_delete::{case}");
    let build = std::env::temp_dir().join(format!("lfs-delete-{}-{case}", std::process::id()));
    std::fs::create_dir(&build).unwrap();
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", case, "--nocapture"])
        .env("LAYERFS_BUILD", &build)
        .env("LAYERFS_CALLER_DELETE_CHILD", "1")
        .status();
    let exercised = build.read_dir().unwrap().next().is_some();
    std::fs::remove_dir_all(build).unwrap();
    assert!(
        status.unwrap().success() && exercised,
        "{case} did not pass"
    );
    false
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
    let build = std::env::var_os("LAYERFS_BUILD").unwrap();
    assert!(daemon.starts_with(build), "expected a private daemon path");
    std::fs::create_dir_all(daemon.parent().unwrap()).unwrap();
    if !daemon.exists() {
        std::os::unix::fs::symlink("/bin/sh", daemon).unwrap();
    }
    home
}

#[test]
fn a_caller_record_deleted_after_start_closes_the_new_runtime_once() {
    if !in_private_build("a_caller_record_deleted_after_start_closes_the_new_runtime_once") {
        return;
    }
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
fn an_incomplete_record_without_a_runtime_is_recreated_fresh() {
    if !in_private_build("an_incomplete_record_without_a_runtime_is_recreated_fresh") {
        return;
    }
    let home = home("restart");
    layerfs_sandbox::record::SandboxRecord::from_record(
        "restart",
        SdkValue::map([
            ("layout", SdkValue::Int(5)),
            ("name", SdkValue::text("restart")),
            ("machine", SdkValue::text(layerfs_home::names::HOST_MACHINE)),
            ("generation", SdkValue::text("old-generation")),
        ]),
    )
    .write(&home)
    .unwrap();
    let mut sink = |_| {};
    let mut events = layerfs_home::reply::events::Events::new(&mut sink);
    let request = layerfs_sandbox::family::CreateRequest {
        name: "restart".to_owned(),
        ..Default::default()
    };
    let created =
        layerfs_sandbox::family::create_on(&home, &mut events, &request, fresh_record).unwrap();
    assert_eq!(created.record.id(), Some("restart"));
    assert_ne!(created.record.generation(), Some("old-generation"));
    let record = created.record.to_record();
    assert!(record.get("op").is_none() && record.get("last_op").is_none());
    let _ = std::fs::remove_dir_all(home);
}

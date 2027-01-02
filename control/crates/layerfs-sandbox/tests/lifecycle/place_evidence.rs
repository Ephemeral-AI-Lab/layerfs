//! Place evidence on the Sandbox side (#783 gaps 1–3): a worker's own record
//! keeps the machine and generation its caller minted, written with its
//! start, so its mounts carry them; a tombstone is written on the removal
//! paths that stopped the runtime and goes once the name is recreated with a
//! newer generation. Missing evidence is never death.
use layerfs_home::json::parse;
use layerfs_sandbox::record::discovery::write_started;
use layerfs_sandbox::record::{mount_place, retire, DaemonRecord, SandboxRecord, SandboxTombstone};
use std::path::PathBuf;

/// A fresh folder of its own under the temp directory: a worker's root
/// (not a home) unless `home` opens it as one.
fn scratch(tag: &str, home: bool) -> PathBuf {
    let root = std::env::temp_dir().join(format!("lfs-place-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    if home {
        layerfs_home::disk::layout::open(&root).expect("a new home");
    }
    root
}

/// What a Sandbox's own side records once its environment started
/// (`discovery::save_environment` writes it through
/// `discovery::write_started`): its facts and environment.
fn started() -> ([String; 3], DaemonRecord) {
    let environment = parse(r#"{"runtime":"namespaces","name":"lfs-t1"}"#).unwrap();
    (
        ["namespaces".to_owned(), "fuse".to_owned(), "ab".repeat(32)],
        DaemonRecord::from_record(&environment),
    )
}

#[test]
fn a_worker_record_keeps_the_callers_place_and_its_mounts_read_it() {
    let root = scratch("worker", false);
    let directory = root.join("sandbox").join("t1");
    std::fs::create_dir_all(&directory).unwrap();
    let generation = "p1:aa11.sandbox:0000000000000010:aa".to_owned();
    let place = ("box".to_owned(), generation.clone());
    // the start's one write records the Sandbox started and its place
    write_started(&directory, "t1", started(), (Some(&place), true)).unwrap();
    let placed = mount_place(&root, &directory, "t1").unwrap();
    assert_eq!(placed.sandbox.as_deref(), Some("t1"));
    assert_eq!(placed.machine.as_deref(), Some("box"));
    assert_eq!(placed.generation.as_deref(), Some(generation.as_str()));
    // a worker's root keeps no machine record: no incarnation is guessed
    assert_eq!(placed.machine_incarnation, None);
    let _ = std::fs::remove_dir_all(&root);
}

/// A worker's record an interrupted removal left behind names an older
/// generation: the new start's write records the caller's newer one, or,
/// sent no place, none, never the old one (a mount recording it would look
/// retired beside the home's newer record: wrong evidence, worse than none).
#[test]
fn a_leftover_worker_record_never_keeps_its_older_generation() {
    let root = scratch("leftover", false);
    let directory = root.join("sandbox").join("t1");
    std::fs::create_dir_all(&directory).unwrap();
    let old = "p1:aa11.sandbox:0000000000000010:aa";
    let leftover = || {
        SandboxRecord::from_record(
            "t1",
            parse(&format!(
                r#"{{"layout":5,"name":"t1","machine":"box","generation":"{old}"}}"#
            ))
            .unwrap(),
        )
        .write_in(&directory)
        .unwrap();
    };
    leftover();
    let newer = (
        "box".to_owned(),
        "p1:aa11.sandbox:0000000000000020:bb".to_owned(),
    );
    write_started(&directory, "t1", started(), (Some(&newer), true)).unwrap();
    let replaced = SandboxRecord::read_in(&directory, "t1").unwrap().unwrap();
    assert_eq!(replaced.generation(), Some(newer.1.as_str()));
    assert_eq!(replaced.machine(), "box");
    assert!(
        replaced.daemon().is_some(),
        "recorded started in the same write"
    );

    // a caller that sent no place: the worker's record names none
    leftover();
    write_started(&directory, "t1", started(), (None, true)).unwrap();
    let bare = mount_place(&root, &directory, "t1").unwrap();
    assert_eq!(bare.generation, None, "the older generation stayed");
    assert_eq!(bare.machine, None);

    // on `native` the record is the home's own, whose place stays
    leftover();
    write_started(&directory, "t1", started(), (None, false)).unwrap();
    let home = SandboxRecord::read_in(&directory, "t1").unwrap().unwrap();
    assert_eq!(home.generation(), Some(old));
    let _ = std::fs::remove_dir_all(&root);
}

/// The tombstone is a home record: a worker's root, which no place view
/// reads, gets none (its caller writes the home's), while a home does.
#[test]
fn a_tombstone_is_written_in_a_home_and_never_in_a_worker_root() {
    let record = SandboxRecord::from_record(
        "t1",
        parse(
            r#"{"name":"t1","machine":"box","generation":"p1:aa11.sandbox:0000000000000010:aa"}"#,
        )
        .unwrap(),
    );
    let root = scratch("root", false);
    layerfs_home::disk::guest::serve_root(&root);
    retire(&root, &record).unwrap();
    assert!(!layerfs_home::disk::paths::sandbox_tombstone(&root, "box", "t1").exists());
    let _ = std::fs::remove_dir_all(&root);

    let home = scratch("home", true);
    retire(&home, &record).unwrap();
    let tombstone = SandboxTombstone::read(&home, "box", "t1").unwrap().unwrap();
    assert_eq!(tombstone.generation, "p1:aa11.sandbox:0000000000000010:aa");
    let _ = std::fs::remove_dir_all(&home);
}

/// A Sandbox recreated under a retired name mints a newer generation; once
/// it is recorded the old tombstone goes (the newer record proves the old
/// generation's mounts dead by itself), so tombstones do not pile up.
#[test]
fn a_recreated_name_drops_its_older_tombstone() {
    let home = scratch("recreate", true);
    let id = layerfs_home::disk::opened(&home).unwrap().id;
    let old = format!("p1:{id}.sandbox:0000000000000010:aa");
    SandboxTombstone {
        name: "t1".to_owned(),
        machine: "box".to_owned(),
        generation: old.clone(),
        retired_ms: 1,
    }
    .write(&home)
    .unwrap();
    let record = SandboxRecord::creating(&home, "t1", "box", None).unwrap();
    // a tombstone newer than the record (a restore) is kept
    let newer = format!("p1:{id}.sandbox:{:016}:bb", u64::MAX / 4);
    SandboxTombstone {
        name: "t1".to_owned(),
        machine: "box".to_owned(),
        generation: newer.clone(),
        retired_ms: 2,
    }
    .write(&home)
    .unwrap();
    layerfs_sandbox::record::drop_retired(&home, &record);
    let kept = SandboxTombstone::read(&home, "box", "t1").unwrap().unwrap();
    assert_eq!(kept.generation, newer, "a newer tombstone stays");

    // the older one goes
    SandboxTombstone {
        name: "t1".to_owned(),
        machine: "box".to_owned(),
        generation: old,
        retired_ms: 1,
    }
    .write(&home)
    .unwrap();
    layerfs_sandbox::record::drop_retired(&home, &record);
    assert!(SandboxTombstone::read(&home, "box", "t1")
        .unwrap()
        .is_none());
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn runtime_error_code_and_launch_failure_preserve_unsupported_and_unavailable() {
    use layerfs_sandbox::lifecycle::boot::{finish_launch_failure, runtime_error_code};
    use layerfs_sandbox::{LaunchFailure, LaunchPhase, RuntimeError};

    let unsupported = RuntimeError::Unsupported("missing capability");
    let unavailable = RuntimeError::Unavailable("stopped".to_owned());
    let protocol = RuntimeError::Protocol("bad spec");
    let io_err = RuntimeError::Io(std::io::Error::other("io"));
    let json_err = RuntimeError::Json("bad json".to_owned());

    assert_eq!(
        runtime_error_code(&unsupported, "InvalidInput", false),
        "Unsupported"
    );
    assert_eq!(
        runtime_error_code(&unavailable, "InvalidInput", false),
        "InvalidInput"
    );
    assert_eq!(
        runtime_error_code(&protocol, "InvalidInput", false),
        "InvalidInput"
    );
    assert_eq!(
        runtime_error_code(&io_err, "InvalidInput", false),
        "InvalidInput"
    );
    assert_eq!(
        runtime_error_code(&json_err, "InvalidInput", false),
        "InvalidInput"
    );

    assert_eq!(
        runtime_error_code(&unsupported, "Failed", true),
        "Unsupported"
    );
    assert_eq!(
        runtime_error_code(&unavailable, "Failed", true),
        "Unavailable"
    );
    assert_eq!(runtime_error_code(&protocol, "Failed", true), "Failed");
    assert_eq!(runtime_error_code(&io_err, "Failed", true), "Failed");
    assert_eq!(runtime_error_code(&json_err, "Failed", true), "Failed");

    let failure = |phase, cause| LaunchFailure {
        phase,
        instance: None,
        cause,
    };
    let refusal = finish_launch_failure("t1", failure(LaunchPhase::Validate, unsupported));
    assert_eq!(refusal.code, "Unsupported", "{refusal:?}");
    let refusal = finish_launch_failure("t1", failure(LaunchPhase::Validate, unavailable));
    assert_eq!(refusal.code, "Unavailable", "{refusal:?}");
    let refusal = finish_launch_failure("t1", failure(LaunchPhase::Create, io_err));
    assert_eq!(refusal.code, "Failed", "{refusal:?}");
}

#[cfg(target_os = "linux")]
#[test]
fn serve_create_distinguishes_host_capabilities_from_invalid_deployment() {
    use layerfs_sandbox::lifecycle::{force_remove::local_host, serve::create};
    use layerfs_sandbox::record::discovery::sandbox_dir;
    use layerfs_sandbox::{NamespaceProvider, RuntimeError};
    use std::os::unix::fs::PermissionsExt;

    let home = scratch("refusal", true);
    std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o700)).unwrap();
    let run = scratch("runtime", false);
    std::fs::set_permissions(&run, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut host = local_host(&home, "t1").unwrap();
    let directory = sandbox_dir(&host).unwrap();
    let deploy = host.deploy.as_mut().unwrap();
    deploy.sandbox = Some("namespaces".to_owned());
    deploy.local_dir = Some(run.display().to_string());

    // Leave the daemon unset so even a capable host stops before launch.
    let refusal = create(&host, None, None).unwrap_err();
    if !nix::unistd::geteuid().is_root() {
        assert_eq!(refusal.code, "Unsupported", "{refusal:?}");
    } else if let Err(RuntimeError::Unsupported(reason)) = NamespaceProvider::new(&run) {
        assert_eq!(refusal.code, "Unsupported", "{refusal:?}");
        assert!(refusal.message.contains(reason), "{refusal:?}");
    } else {
        assert_eq!(refusal.code, "InvalidInput", "{refusal:?}");
    }
    assert!(!directory.try_exists().unwrap());

    // A bad runtime path must still be InvalidInput on every host.
    let deploy = host.deploy.as_mut().unwrap();
    deploy.sandbox = Some("process".to_owned());
    deploy.local_dir = Some("relative".to_owned());
    let refusal = create(&host, None, None).unwrap_err();
    assert_eq!(refusal.code, "InvalidInput", "{refusal:?}");
    assert!(refusal.message.contains("deploy.localDir relative"));
    assert!(!directory.try_exists().unwrap());
    std::fs::remove_dir_all(&home).unwrap();
    std::fs::remove_dir_all(&run).unwrap();
}

// Linux only: it deploys the `namespaces` runtime, which macOS refuses.
#[cfg(target_os = "linux")]
#[test]
fn serve_create_rejects_a_started_record_for_every_generation() {
    use layerfs_sandbox::lifecycle::serve::create;
    use layerfs_sandbox::route::machine::{Deploy, Host, Message};
    use std::os::unix::fs::PermissionsExt;

    let root = scratch("serve-takeover", false);
    let directory = root.join("sandbox").join("t1");
    std::fs::create_dir_all(&directory).unwrap();
    std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::set_permissions(root.join("sandbox"), std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700)).unwrap();
    let generation = "p1:aa11.sandbox:0000000000000010:aa".to_owned();
    let place = ("box".to_owned(), generation.clone());
    write_started(&directory, "t1", started(), (Some(&place), true)).unwrap();

    let host = Host {
        home: root.clone(),
        store: String::new(),
        project: String::new(),
        sandbox: Some("t1".to_owned()),
        store_record: None,
        store_path: None,
        deploy: Some(Deploy {
            sandbox: Some("namespaces".to_owned()),
            container_prefix: Some("layerfs-test-".to_owned()),
            local_dir: Some(root.join("sandbox").display().to_string()),
            ..Deploy::default()
        }),
        postgresql: None,
        message: Message::Absent,
        reach_hint: None,
        others: Vec::new(),
    };

    // Place is mount evidence, not permission to replay a create.
    let refusal = create(&host, None, Some(&place)).unwrap_err();
    assert_eq!(refusal.code, "Exists", "{refusal:?}");

    // A differing generation is refused the same way.
    let other_place = (
        "box".to_owned(),
        "p1:aa11.sandbox:0000000000000020:bb".to_owned(),
    );
    let refusal = create(&host, None, Some(&other_place)).unwrap_err();
    assert_eq!(refusal.code, "Exists", "{refusal:?}");

    let _ = std::fs::remove_dir_all(&root);
}

//! Real native runtime lifecycle and partial launch custody through the
//! Runtime enum (records layout 4: an environment, then one Store's daemon
//! in it). Native is macOS only (#533 O27).
#![cfg(target_os = "macos")]
use layerfs_sandbox::process::ProcessProvider;
use layerfs_sandbox::{
    CommandIdentity, Daemon, Image, LaunchPhase, LaunchRequest, ProviderLaunchOptions, Runtime,
    RuntimeError,
};
use std::{fs, io, net::SocketAddr, os::unix::fs::PermissionsExt, time::Duration};

/// The native runtime this host offers, over `root`.
fn native(root: &std::path::Path) -> Runtime {
    Runtime::Process(ProcessProvider::new(root).unwrap())
}

#[test]
fn runtime_preserves_partial_launch_owner_and_reopens_the_exact_process() {
    let base = std::env::temp_dir()
        .canonicalize()
        .unwrap()
        .join(format!("layerfs-provider-{}", std::process::id()));
    fs::create_dir(&base).unwrap();
    fs::set_permissions(&base, fs::Permissions::from_mode(0o755)).unwrap();
    let binary = base.join("daemon");
    fs::write(
        &binary,
        "#!/bin/sh\necho LAYERFS_DAEMON_LISTEN 127.0.0.1:40404\nexec /bin/sleep 30\n",
    )
    .unwrap();
    fs::set_permissions(&binary, fs::Permissions::from_mode(0o755)).unwrap();
    let provider = native(&base);
    assert_eq!(provider.capabilities().unwrap().name, "process-macos");
    let request = |name: &str| LaunchRequest {
        name: name.into(),
        daemon_executable: binary.clone(),
        daemon_config: b"private setup".to_vec(),
        labels: vec![],
        startup_timeout: Duration::from_secs(2),
        options: ProviderLaunchOptions::Local {
            command_identity: CommandIdentity {
                uid: nix::unistd::Uid::effective().as_raw(),
                gid: nix::unistd::Gid::effective().as_raw(),
            },
            environment: vec![],
            mount_home: Some(base.join("home")),
        },
    };
    // the environment: folders only, no daemon of its own
    let mut env = provider.launch(request("box")).unwrap();
    env.live().unwrap();
    // one Store's daemon in it, reopened as that exact process
    let mut daemon = provider.start_daemon(&env, request("shop")).ok().unwrap();
    assert!(daemon.directory().ends_with("daemon/shop"));
    let id = daemon.identity();
    let record = daemon.local_record().unwrap();
    let reopened = Daemon::reopen(daemon.directory().to_path_buf(), id, &record, true).unwrap();
    assert_eq!(reopened.identity(), id);
    assert_eq!(reopened.endpoint().unwrap(), daemon.endpoint().unwrap());
    drop(reopened);
    daemon.stop(1).unwrap();
    let directory = daemon.directory().to_path_buf();
    // whether a daemon runs is its answer (one-root §3.4a), not its pid: a
    // stopped one reopens as the stopped observation, or its endpoint
    // answers nothing
    match Daemon::reopen(directory, id, &record, true) {
        Err(failure) => assert!(failure.container_stopped(), "{failure:?}"),
        Ok(reopened) => {
            assert!(std::net::TcpStream::connect(reopened.endpoint().unwrap()).is_err())
        }
    }
    daemon.delete().unwrap();
    // a daemon that does not listen keeps what it made for one stop
    fs::write(&binary, "#!/bin/sh\nexit 3\n").unwrap();
    let failure = provider
        .start_daemon(&env, request("failure"))
        .err()
        .unwrap();
    assert_eq!(failure.phase, LaunchPhase::Listener);
    let mut partial = failure.daemon.expect("created resource retained");
    partial.stop(1).unwrap();
    partial.delete().unwrap();
    let mut invalid = request("../escape");
    invalid.daemon_config = b"NEVER_PRINT_THIS_SECRET".to_vec();
    assert!(!format!("{invalid:?}").contains("NEVER_PRINT_THIS_SECRET"));
    assert_eq!(
        provider.start_daemon(&env, invalid).err().unwrap().phase,
        LaunchPhase::Validate
    );
    let mut wrong_options = request("wrong-options");
    wrong_options.options = ProviderLaunchOptions::Namespaces {
        command_identity: CommandIdentity { uid: 501, gid: 20 },
        environment: vec![],
        image: Image::parse(&format!("sha256:{}", "b".repeat(64))).unwrap(),
        archive: "/does-not-exist/image.tar".into(),
        closed_ports: Vec::new(),
        image_environment: Vec::new(),
    };
    assert_eq!(
        provider.launch(wrong_options).err().unwrap().phase,
        LaunchPhase::Validate
    );
    env.stop(1).unwrap();
    env.delete().unwrap();
    assert!(env.live().is_err());
    fs::remove_dir_all(base).unwrap();
}

#[test]
fn listener_discovers_endpoint_after_fast_window_and_times_out_when_silent() {
    let base = std::env::temp_dir()
        .canonicalize()
        .unwrap()
        .join(format!("layerfs-provider-listener-{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    fs::create_dir(&base).unwrap();
    fs::set_permissions(&base, fs::Permissions::from_mode(0o755)).unwrap();

    let delayed_binary = base.join("delayed-daemon");
    fs::write(
        &delayed_binary,
        "#!/bin/sh\n/bin/sleep 0.35\necho starting\necho LAYERFS_DAEMON_LISTEN 127.0.0.1:40405\nexec /bin/sleep 30\n",
    )
    .unwrap();
    fs::set_permissions(&delayed_binary, fs::Permissions::from_mode(0o755)).unwrap();

    let silent_binary = base.join("silent-daemon");
    fs::write(&silent_binary, "#!/bin/sh\nexec /bin/sleep 30\n").unwrap();
    fs::set_permissions(&silent_binary, fs::Permissions::from_mode(0o755)).unwrap();

    let provider = ProcessProvider::new(&base).unwrap();
    let request =
        |name: &str, executable: &std::path::Path, startup_timeout: Duration| LaunchRequest {
            name: name.into(),
            daemon_executable: executable.to_path_buf(),
            daemon_config: b"private setup".to_vec(),
            labels: vec![],
            startup_timeout,
            options: ProviderLaunchOptions::Local {
                command_identity: CommandIdentity {
                    uid: nix::unistd::Uid::effective().as_raw(),
                    gid: nix::unistd::Gid::effective().as_raw(),
                },
                environment: vec![],
                mount_home: Some(base.join("home")),
            },
        };

    let mut env = provider
        .launch(request("box", &delayed_binary, Duration::from_secs(5)))
        .unwrap();

    // Stub daemon delays past `spawn/listener.rs` FAST_WINDOW (200 ms) before
    // emitting the listener line; polling must still find the endpoint within
    // `startup_timeout`.
    let mut delayed = provider
        .start_daemon(
            &env,
            request("delayed", &delayed_binary, Duration::from_secs(5)),
        )
        .ok()
        .unwrap();
    assert_eq!(
        delayed.endpoint().unwrap(),
        SocketAddr::from(([127, 0, 0, 1], 40405))
    );
    delayed.stop(1).unwrap();
    delayed.delete().unwrap();

    // Stub daemon never prints the listener line and outlives FAST_WINDOW;
    // `start_daemon` must time out in `Listener` and retain the daemon for stop.
    let failure = provider
        .start_daemon(
            &env,
            request("silent", &silent_binary, Duration::from_millis(350)),
        )
        .err()
        .unwrap();
    assert_eq!(failure.phase, LaunchPhase::Listener);
    assert!(
        matches!(&failure.cause, RuntimeError::Io(err) if err.kind() == io::ErrorKind::TimedOut),
        "expected TimedOut in Listener phase, got {:?}",
        failure.cause
    );
    let mut partial = failure.instance.expect("created daemon retained");
    partial.stop(1).unwrap();
    partial.delete().unwrap();

    env.stop(1).unwrap();
    env.delete().unwrap();
    fs::remove_dir_all(&base).unwrap();
}

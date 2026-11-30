//! What each backend's adapter fixes (its stored name, description and
//! capabilities), and the Runtime enum's refusal of a bind where the backend
//! does not bind. The docker backend is retired (D-8, layerfs-project#111).
#![cfg(unix)]
use layerfs_sandbox::{Backend, IsolationModel, MountDriver};

/// Records keep their values: `Backend::Process` is stored as `"native"` (G6).
#[test]
fn stored_names_parse_back_and_do_not_follow_the_rust_names() {
    let names: Vec<&str> = Backend::ALL.iter().map(|b| b.stored_name()).collect();
    assert_eq!(names, ["process", "namespaces"]);
    for backend in Backend::ALL {
        assert_eq!(Backend::parse(backend.stored_name()), Some(backend));
        assert!(!backend.description().is_empty(), "{backend:?}");
    }
    assert_eq!(Backend::parse("host_process"), None);
    assert_eq!(Backend::parse("Native"), None);
    // a record of the retired docker backend names no backend
    assert_eq!(Backend::parse("docker"), None);
}

#[test]
fn each_backend_fixes_its_capabilities() {
    let host = layerfs_sandbox::backend_capabilities(Backend::Process);
    // Linux runs only the host environment on it, over FUSE
    let (name, driver) = match cfg!(target_os = "linux") {
        true => ("process-linux", MountDriver::Fuse),
        false => ("process-macos", MountDriver::LoopbackNfs),
    };
    assert_eq!(
        (host.name, host.isolation, host.mount_driver),
        (name, IsolationModel::HostProcess, driver)
    );
    assert!(!host.requires_image);
    let namespaces = layerfs_sandbox::backend_capabilities(Backend::Namespaces);
    assert_eq!(
        (
            namespaces.name,
            namespaces.isolation,
            namespaces.mount_driver
        ),
        (
            "namespaces-linux",
            IsolationModel::Namespaces,
            MountDriver::Fuse
        )
    );
    assert!(namespaces.requires_image);
}

/// #535 §6.3: only the namespaces backend binds host directories; a
/// host-process daemon shares the host's files, so a bind is refused before
/// any effect (nothing is made under the root).
#[cfg(target_os = "macos")]
#[test]
fn a_bind_is_refused_where_the_backend_does_not_bind() {
    use layerfs_sandbox::{
        Bind, CommandIdentity, LaunchRequest, ProcessProvider, ProviderLaunchOptions, Runtime,
        RuntimeError,
    };
    use std::time::Duration;
    let bind = Bind::stores(std::path::Path::new("/srv/store")).unwrap();
    let request = LaunchRequest {
        name: "binds-1".into(),
        daemon_executable: "/does-not-exist/layerfs-daemon".into(),
        daemon_config: b"setup".to_vec(),
        labels: Vec::new(),
        startup_timeout: Duration::from_secs(1),
        options: ProviderLaunchOptions::Local {
            command_identity: CommandIdentity { uid: 501, gid: 20 },
            environment: Vec::new(),
            mount_home: None,
        },
    };
    let root = std::env::temp_dir().join(format!("lfs-binds-{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    let runtime = Runtime::Process(ProcessProvider::new(&root).unwrap());
    let failure = runtime.launch_with_binds(request, vec![bind]).unwrap_err();
    assert!(
        matches!(failure.cause, RuntimeError::Unsupported(why) if why.contains("no bind")),
        "{:?}",
        failure.cause
    );
    assert!(failure.instance.is_none());
    assert_eq!(std::fs::read_dir(&root).unwrap().count(), 0);
    std::fs::remove_dir_all(&root).unwrap();
}

/// The flag a process daemon is started with on Linux (host mode) is the
/// one `layerfs-daemon` reads for a session of its own.
#[test]
fn the_new_session_flag_is_the_daemon_s() {
    assert_eq!(
        layerfs_sandbox::spawn::NEW_SESSION,
        layerfs_daemon::application::NEW_SESSION
    );
}

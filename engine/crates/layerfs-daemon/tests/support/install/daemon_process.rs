//! Start a daemon process for the application and Hello version tests.
//! Keep the fixture separate so neither binary runs the other's tests.
use crate::host;
use layerfs_protocol::{
    duplex,
    provision::daemon_setup::{DaemonLimits, DaemonSetup},
    DaemonStore, KernelRoute,
};
use std::{
    fs::{self, File},
    io::{BufRead, BufReader},
    net::SocketAddr,
    os::unix::{fs::MetadataExt, fs::PermissionsExt, process::CommandExt},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::mpsc,
    thread,
    time::Duration,
};

pub(crate) const CLIENT_PRIVATE: [u8; 32] = [81; 32];
pub(crate) const SERVER_PRIVATE: [u8; 32] = [82; 32];

/// One real daemon executable and the directory holding its files.
pub(crate) struct Launched {
    pub child: Child,
    pub address: Option<SocketAddr>,
    pub stderr: PathBuf,
    pub directory: PathBuf,
}
impl Drop for Launched {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = fs::remove_dir_all(&self.directory);
    }
}
pub(crate) fn private_directory(path: &Path) {
    fs::create_dir_all(path).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
}
pub(crate) fn directory(label: &str) -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let directory = std::env::temp_dir().join(format!(
        "layerfs-lifetime-{label}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&directory);
    private_directory(&directory);
    directory
}
/// A setup with no installed Store: the daemon serves startup control only.
pub(crate) fn setup(directory: &Path) -> DaemonSetup {
    let mounts = directory.join("mounts");
    private_directory(&mounts);
    let identity = fs::metadata(directory).unwrap();
    DaemonSetup {
        listen: "127.0.0.1:0".into(),
        private_key: SERVER_PRIVATE,
        control_peer: duplex::public_key(&CLIENT_PRIVATE).unwrap(),
        route: KernelRoute::Nfs,
        overlay: directory
            .join("overlay/template.sqlite")
            .display()
            .to_string(),
        mounts: mounts.display().to_string(),
        command_uid: identity.uid(),
        command_gid: identity.gid(),
        limits: DaemonLimits {
            connections: 8,
            handshake_ms: 10_000,
            idle_ttl_ms: 60_000,
            request_deadline_ms: 60_000,
            cache_bytes: 1024 * 1024,
            namespaces: 16,
            pager_kib: 1024,
            serial_low_water: 256,
        },
        store: DaemonStore::Sqlite {
            locator: directory.join("store/store.sqlite").display().to_string(),
            install: None,
        },
        idle_exit: None,
    }
}
/// [`setup`] with an installed Store, so the daemon reaches ControlReady.
pub(crate) fn ready_setup(directory: &Path, label: &str) -> DaemonSetup {
    let mut setup = setup(directory);
    let store = directory.join("store");
    private_directory(&store);
    let store = store.join("store.sqlite");
    let fixture = host::Fixture::new(&format!("lifetime-{label}"), store.to_str());
    fs::copy(&fixture.project.store.path, &store).unwrap();
    let mut manifest = fixture.project.manifest.clone();
    manifest.daemon_sqlite = Some("3.50.4".to_owned());
    fixture.cleanup();
    fs::set_permissions(&store, fs::Permissions::from_mode(0o600)).unwrap();
    setup.store = DaemonStore::Sqlite {
        locator: manifest.locator.clone(),
        install: Some(manifest),
    };
    setup
}

/// Where a daemon launched from `directory` writes its log (its stderr).
pub(crate) fn log(directory: &Path) -> PathBuf {
    directory.join("daemon.log")
}
/// Writes `setup` and prepares the executable's command with `extra`
/// arguments, its log at [`log`].
pub(crate) fn command(
    directory: &Path,
    setup: &DaemonSetup,
    extra: &[&str],
    group: bool,
) -> Command {
    let config = directory.join("config");
    private_directory(&config);
    let config = config.join("daemon.setup");
    fs::write(&config, setup.encode().unwrap()).unwrap();
    fs::set_permissions(&config, fs::Permissions::from_mode(0o600)).unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_layerfs-daemon"));
    command
        .arg("--config")
        .arg(&config)
        .args(extra)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::from(File::create(log(directory)).unwrap()));
    if group {
        command.process_group(0);
    }
    command
}
/// Spawns `command` and, when `listening`, returns once the daemon reported
/// its listener.
pub(crate) fn started(mut command: Command, directory: PathBuf, listening: bool) -> Launched {
    let stderr = log(&directory);
    let child = command.spawn().expect("spawn layerfs-daemon");
    let mut launched = Launched {
        child,
        address: None,
        stderr,
        directory,
    };
    if listening {
        let stdout = launched.child.stdout.take().unwrap();
        let (send, receive) = mpsc::sync_channel(1);
        thread::spawn(move || {
            let mut line = String::new();
            let result = BufReader::new(stdout).read_line(&mut line).map(|_| line);
            let _ = send.send(result);
        });
        match receive.recv_timeout(Duration::from_secs(10)) {
            Ok(Ok(line)) if line.starts_with("LAYERFS_DAEMON_LISTEN ") => {
                launched.address = line["LAYERFS_DAEMON_LISTEN ".len()..].trim().parse().ok();
            }
            other => panic!(
                "daemon never reported a listener ({other:?}); log:\n{}",
                fs::read_to_string(&launched.stderr).unwrap_or_default()
            ),
        }
    }
    launched
}

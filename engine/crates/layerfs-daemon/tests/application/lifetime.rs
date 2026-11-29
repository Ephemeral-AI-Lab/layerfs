//! How a real daemon process lives and ends: `--new-session` puts it in a
//! session of its own (host mode outlives its terminal).
//!
//! Each test starts the package's own `layerfs-daemon` executable on the NFS
//! route, which needs no FUSE device, and reads its listener line.

#![cfg(any(target_os = "linux", target_os = "macos"))]

use layerfs_protocol::{
    duplex,
    provision::daemon_setup::{DaemonLimits, DaemonSetup},
    DaemonStore, KernelRoute,
};
use std::{
    fs::{self, File},
    io::{BufRead, BufReader},
    os::unix::{fs::MetadataExt, fs::PermissionsExt, process::CommandExt},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::mpsc,
    thread,
    time::Duration,
};

const CLIENT_PRIVATE: [u8; 32] = [81; 32];
const SERVER_PRIVATE: [u8; 32] = [82; 32];

/// One real daemon executable and the directory holding its files.
pub(crate) struct Launched {
    pub child: Child,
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
fn private_directory(path: &Path) {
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
    }
}
/// Writes `setup`, starts the executable with `extra` arguments and, when
/// `listening`, returns once it reported its listener.
pub(crate) fn launch(
    directory: PathBuf,
    setup: &DaemonSetup,
    extra: &[&str],
    group: bool,
    listening: bool,
) -> Launched {
    let config = directory.join("config");
    private_directory(&config);
    let config = config.join("daemon.setup");
    fs::write(&config, setup.encode().unwrap()).unwrap();
    fs::set_permissions(&config, fs::Permissions::from_mode(0o600)).unwrap();
    let stderr = directory.join("daemon.log");
    let mut command = Command::new(env!("CARGO_BIN_EXE_layerfs-daemon"));
    command
        .arg("--config")
        .arg(&config)
        .args(extra)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::from(File::create(&stderr).unwrap()));
    if group {
        command.process_group(0);
    }
    let child = command.spawn().expect("spawn layerfs-daemon");
    let mut launched = Launched {
        child,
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
            Ok(Ok(line)) if line.starts_with("LAYERFS_DAEMON_LISTEN ") => {}
            other => panic!(
                "daemon never reported a listener ({other:?}); log:\n{}",
                fs::read_to_string(&launched.stderr).unwrap_or_default()
            ),
        }
    }
    launched
}
/// Waits at most `limit` for the child to end, without signalling it.
pub(crate) fn ended(launched: &mut Launched, limit: Duration) -> Option<std::process::ExitStatus> {
    let deadline = std::time::Instant::now() + limit;
    loop {
        if let Some(status) = launched.child.try_wait().unwrap() {
            return Some(status);
        }
        if std::time::Instant::now() >= deadline {
            return None;
        }
        thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn new_session_puts_the_daemon_in_a_session_of_its_own() {
    let directory = directory("session");
    let setup = setup(&directory);
    let launched = launch(directory, &setup, &["--new-session"], false, true);
    let pid = nix::unistd::Pid::from_raw(launched.child.id() as i32);
    assert_eq!(nix::unistd::getsid(Some(pid)).unwrap(), pid);
}

#[test]
fn without_the_flag_the_daemon_stays_in_its_launcher_s_session() {
    let directory = directory("no-session");
    let setup = setup(&directory);
    let launched = launch(directory, &setup, &[], false, true);
    let pid = nix::unistd::Pid::from_raw(launched.child.id() as i32);
    assert_eq!(
        nix::unistd::getsid(Some(pid)).unwrap(),
        nix::unistd::getsid(None).unwrap()
    );
}

/// A process group leader cannot start a session: the one `setsid` attempt
/// fails and the daemon does not start.
#[test]
fn a_group_leader_asked_for_a_new_session_does_not_start() {
    let directory = directory("leader");
    let setup = setup(&directory);
    let mut launched = launch(directory, &setup, &["--new-session"], true, false);
    let status = ended(&mut launched, Duration::from_secs(10)).expect("daemon ended");
    assert!(!status.success());
    let log = fs::read_to_string(&launched.stderr).unwrap();
    assert!(
        log.contains("EPERM") || log.contains("not permitted"),
        "{log}"
    );
}

#[test]
fn an_unknown_trailing_argument_is_refused() {
    let directory = directory("unknown");
    let setup = setup(&directory);
    let mut launched = launch(directory, &setup, &["--other"], false, false);
    let status = ended(&mut launched, Duration::from_secs(10)).expect("daemon ended");
    assert!(!status.success());
}

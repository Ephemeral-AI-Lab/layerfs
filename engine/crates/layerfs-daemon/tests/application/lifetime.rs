//! How a real daemon process lives and ends: `--new-session` puts it in a
//! session of its own (host mode outlives its terminal), and the opt-in
//! idle ending (`DaemonSetup::idle_exit`) ends it once it held no Workspace
//! for the quiet period and took its launcher's guard.
//!
//! Each test starts the package's own `layerfs-daemon` executable on the NFS
//! route, which needs no FUSE device, and reads its listener line.

#![cfg(any(target_os = "linux", target_os = "macos"))]

use crate::host;

use layerfs_history::{BranchId, WorkspaceId};
use layerfs_protocol::{
    daemon::{Answer, Call, DaemonPhase, HelloRequest, Reply, Request, StoreSession},
    duplex::{self, Connection},
    provision::daemon_setup::{DaemonLimits, DaemonSetup, IdleExit},
    DaemonStore, KernelRoute,
};
use std::{
    fs::{self, File},
    io::{BufRead, BufReader},
    net::{SocketAddr, TcpStream},
    os::unix::{fs::MetadataExt, fs::PermissionsExt, process::CommandExt},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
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
/// A setup with an installed Store, so the daemon reaches ControlReady.
pub(crate) fn ready_setup(directory: &Path, label: &str) -> DaemonSetup {
    let mounts = directory.join("mounts");
    private_directory(&mounts);
    let identity = fs::metadata(directory).unwrap();
    let store = directory.join("store");
    private_directory(&store);
    let store = store.join("store.sqlite");
    let fixture = host::Fixture::new(&format!("lifetime-{label}"), store.to_str());
    fs::copy(&fixture.project.store.path, &store).unwrap();
    let mut manifest = fixture.project.manifest.clone();
    manifest.daemon_sqlite = Some("3.50.4".to_owned());
    fixture.cleanup();
    fs::set_permissions(&store, fs::Permissions::from_mode(0o600)).unwrap();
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
            cache_bytes: 1024 * 1024,
            namespaces: 16,
            pager_kib: 1024,
            serial_low_water: 256,
        },
        store: DaemonStore::Sqlite {
            locator: manifest.locator.clone(),
            install: manifest,
        },
        idle_exit: None,
    }
}
/// [`ready_setup`] with the idle ending after `after_ms` and the guard file
/// it returns.
fn idle_setup(directory: &Path, label: &str, after_ms: u32) -> (DaemonSetup, PathBuf) {
    let mut setup = ready_setup(directory, label);
    let guard = directory.join("lock");
    File::create(&guard).unwrap();
    setup.idle_exit = Some(IdleExit {
        after_ms,
        guard: guard.display().to_string(),
    });
    (setup, guard)
}
/// One authenticated control connection that saw ControlReady.
fn control(address: SocketAddr) -> Connection {
    let stream = TcpStream::connect_timeout(&address, Duration::from_secs(2)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    stream
        .set_write_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let server = duplex::public_key(&SERVER_PRIVATE).unwrap();
    let mut connection = duplex::initiate(stream, &CLIENT_PRIVATE, server).unwrap();
    let hello = Request::Hello(HelloRequest {
        expected_instance: None,
    });
    match exchange(&mut connection, 1, hello) {
        Reply::Hello(status) => {
            assert_eq!(status.phase, DaemonPhase::ControlReady);
            // The installed Store's session is open and nothing failed (D11).
            assert_eq!(status.store_session, StoreSession::Open);
        }
        other => panic!("unexpected Hello reply: {other:?}"),
    }
    connection
}
pub(crate) fn exchange(connection: &mut Connection, id: u64, request: Request) -> Reply {
    let call = Call { id, request };
    connection.send.send(&call.encode().unwrap()).unwrap();
    let answer = Answer::decode(connection.receive.receive().unwrap()).unwrap();
    assert_eq!(answer.id, id);
    answer.reply
}
#[cfg(target_os = "linux")]
#[test]
fn hello_keeps_a_stale_session_after_a_local_workspace_status() {
    let folder = directory("stale-store");
    let (mut setup, _) = idle_setup(&folder, "stale-store", 1000);
    setup.idle_exit = None;
    if setup.command_uid == 0 {
        setup.command_uid = 65534;
    }
    if setup.command_gid == 0 {
        setup.command_gid = 65534;
    }
    let DaemonStore::Sqlite {
        install: manifest,
        locator,
    } = &setup.store
    else {
        panic!("missing SQLite fixture");
    };
    let file = PathBuf::from(locator);
    let branch = BranchId::from_bytes(manifest.branch).unwrap();
    let launched = launch(folder, &setup, &[], false, true);
    let mut connection = control(launched.address.unwrap());
    let workspace = WorkspaceId::from_authority([51; 32]).unwrap();
    let bound = exchange(
        &mut connection,
        2,
        Request::Mount {
            workspace,
            target: layerfs_protocol::daemon::BindTarget::Id(branch),
            place: layerfs_protocol::daemon::MountPlace::default(),
            options: layerfs_protocol::daemon::MountOptions::default(),
        },
    );
    let Reply::Mounted { token, .. } = bound else {
        panic!("mount: {bound:?}");
    };

    let copy = file.with_extension("replacement");
    fs::copy(&file, &copy).unwrap();
    fs::rename(&copy, &file).unwrap();
    let stale = exchange(
        &mut connection,
        3,
        Request::Mount {
            workspace: WorkspaceId::from_authority([52; 32]).unwrap(),
            target: layerfs_protocol::daemon::BindTarget::Id(branch),
            place: layerfs_protocol::daemon::MountPlace::default(),
            options: layerfs_protocol::daemon::MountOptions::default(),
        },
    );
    assert!(matches!(stale, Reply::Refused(_)), "{stale:?}");
    let local = exchange(&mut connection, 4, Request::Status(token));
    assert!(matches!(local, Reply::Status(_)), "{local:?}");
    let hello = exchange(
        &mut connection,
        5,
        Request::Hello(HelloRequest {
            expected_instance: None,
        }),
    );
    assert!(matches!(hello, Reply::Hello(status) if status.store_session == StoreSession::Stale));
}

fn marked(launched: &Launched) -> bool {
    fs::read_to_string(&launched.stderr)
        .unwrap_or_default()
        .lines()
        .any(|line| line == layerfs_daemon::application::IDLE_EXIT)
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
    #[cfg(not(target_os = "macos"))]
    {
        command
            .env("LAYERFS_NFS_MOUNT", "/usr/bin/true")
            .env("LAYERFS_NFS_FORCE", "/usr/bin/true");
    }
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
/// [`command`] and [`started`] in one step.
pub(crate) fn launch(
    directory: PathBuf,
    setup: &DaemonSetup,
    extra: &[&str],
    group: bool,
    listening: bool,
) -> Launched {
    started(
        command(&directory, setup, extra, group),
        directory,
        listening,
    )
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
fn startup_reaches_control_ready_in_one_hello_exchange() {
    let directory = directory("one-hello");
    let setup = ready_setup(&directory, "one-hello");
    let launched = launch(directory, &setup, &[], false, true);
    let stream =
        TcpStream::connect_timeout(&launched.address.unwrap(), Duration::from_secs(2)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    stream
        .set_write_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let server = duplex::public_key(&SERVER_PRIVATE).unwrap();
    let mut connection = duplex::initiate(stream, &CLIENT_PRIVATE, server).unwrap();
    let reply = exchange(
        &mut connection,
        1,
        Request::Hello(HelloRequest {
            expected_instance: None,
        }),
    );
    match reply {
        Reply::Hello(status) => {
            assert_eq!(status.phase, DaemonPhase::ControlReady);
            assert_eq!(status.store_session, StoreSession::Open);
        }
        other => panic!("unexpected Hello reply: {other:?}"),
    }
    assert_eq!(connection.send.work().records, 1);
    assert_eq!(connection.receive.work().records, 1);
    let end = exchange(&mut connection, 2, Request::EndSession);
    assert_eq!(end, Reply::SessionEnded);
    assert_eq!(connection.send.work().records, 2);
    assert_eq!(connection.receive.work().records, 2);
}

#[test]
fn new_session_puts_the_daemon_in_a_session_of_its_own() {
    let directory = directory("session");
    let setup = ready_setup(&directory, "session");
    let launched = launch(directory, &setup, &["--new-session"], false, true);
    let pid = nix::unistd::Pid::from_raw(launched.child.id() as i32);
    assert_eq!(nix::unistd::getsid(Some(pid)).unwrap(), pid);
}

#[test]
fn without_the_flag_the_daemon_stays_in_its_launcher_s_session() {
    let directory = directory("no-session");
    let setup = ready_setup(&directory, "no-session");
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
    let setup = ready_setup(&directory, "leader");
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
    let setup = ready_setup(&directory, "unknown");
    let mut launched = launch(directory, &setup, &["--other"], false, false);
    let status = ended(&mut launched, Duration::from_secs(10)).expect("daemon ended");
    assert!(!status.success());
}

/// Idle from the start: the daemon ends after its quiet period, exits 0 and
/// writes the marker; never before the period passed.
#[test]
fn an_idle_daemon_ends_after_its_quiet_period_with_the_marker() {
    let directory = directory("idle");
    let (setup, _guard) = idle_setup(&directory, "idle", 400);
    let started = Instant::now();
    let mut launched = launch(directory, &setup, &[], false, true);
    let status = ended(&mut launched, Duration::from_secs(20)).expect("idle daemon ended");
    assert!(started.elapsed() >= Duration::from_millis(400));
    assert_eq!(status.code(), Some(0), "{status:?}");
    assert!(marked(&launched));
}

/// The launcher holds the guard (a placement or mount runs): the daemon
/// does not end; once the guard is free it ends at a later period.
#[test]
fn a_held_guard_keeps_the_daemon_alive() {
    use nix::fcntl::{Flock, FlockArg};
    let directory = directory("guarded");
    let (setup, guard) = idle_setup(&directory, "guarded", 200);
    let held = Flock::lock(File::open(&guard).unwrap(), FlockArg::LockExclusive).unwrap();
    let mut launched = launch(directory, &setup, &[], false, true);
    assert!(ended(&mut launched, Duration::from_millis(1500)).is_none());
    assert!(!marked(&launched));
    drop(held);
    let status = ended(&mut launched, Duration::from_secs(20)).expect("ended once free");
    assert_eq!(status.code(), Some(0), "{status:?}");
    assert!(marked(&launched));
}

/// A bind during the quiet period cancels it; the daemon lives while the
/// Workspace is bound and ends a full period after its unmount.
#[test]
fn a_bind_cancels_the_quiet_period() {
    let directory = directory("bound");
    let (setup, _guard) = idle_setup(&directory, "bound", 1000);
    let mut launched = launch(directory, &setup, &[], false, true);
    let mut connection = control(launched.address.unwrap());
    let mount = Request::Mount {
        workspace: WorkspaceId::from_authority([91; 32]).unwrap(),
        target: layerfs_protocol::daemon::BindTarget::Id(BranchId::from_authority([55; 16])),
        place: layerfs_protocol::daemon::MountPlace::default(),
        options: layerfs_protocol::daemon::MountOptions::default(),
    };
    let token = match exchange(&mut connection, 2, mount) {
        Reply::Mounted { token, .. } => token,
        other => panic!("unexpected Mount reply: {other:?}"),
    };
    assert!(ended(&mut launched, Duration::from_millis(2500)).is_none());
    // Pause the first connection after revocation. The recovering
    // connection rotates its unconsumed ticket before the old one resumes.
    assert_eq!(
        exchange(&mut connection, 3, Request::RevokeForUnmount(token)),
        Reply::Revoked(token, 1)
    );
    let mut resumed = control(launched.address.unwrap());
    assert_eq!(
        exchange(&mut resumed, 2, Request::RevokeForUnmount(token)),
        Reply::Revoked(token, 2)
    );
    assert!(matches!(
        exchange(&mut connection, 4, Request::DetachRevoked(token, 1)),
        Reply::Refused(ref refusal) if refusal.code == layerfs_protocol::daemon::ControlCode::Invalid
    ));
    match exchange(&mut resumed, 3, Request::DetachRevoked(token, 2)) {
        Reply::ForceUnmounted(done) => assert_eq!(done.token, token),
        other => panic!("unexpected Unmount reply: {other:?}"),
    }
    drop(resumed);
    let released = Instant::now();
    drop(connection);
    let status = ended(&mut launched, Duration::from_secs(20)).expect("ended after unmount");
    assert!(released.elapsed() >= Duration::from_millis(900));
    assert_eq!(status.code(), Some(0), "{status:?}");
    assert!(marked(&launched));
}

/// CPU seconds (user + system) the process `pid` has used so far.
fn cpu_seconds(pid: u32) -> f64 {
    #[cfg(target_os = "linux")]
    {
        let stat = fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
        let fields: Vec<&str> = stat.rsplit_once(") ").unwrap().1.split(' ').collect();
        // utime and stime are the 14th and 15th fields; 12th and 13th after `)`
        let ticks: u64 = fields[11].parse::<u64>().unwrap() + fields[12].parse::<u64>().unwrap();
        let hertz = nix::unistd::sysconf(nix::unistd::SysconfVar::CLK_TCK)
            .unwrap()
            .unwrap();
        ticks as f64 / hertz as f64
    }
    #[cfg(not(target_os = "linux"))]
    {
        // `ps` prints [[dd-]hh:]mm:ss.cc
        let out = Command::new("ps")
            .args(["-o", "time=", "-p", &pid.to_string()])
            .output()
            .unwrap();
        let text = String::from_utf8(out.stdout).unwrap();
        let text = text.trim();
        let (days, rest) = text.split_once('-').unwrap_or(("0", text));
        let mut seconds = days.parse::<f64>().unwrap() * 86_400.0;
        for part in rest.split(':') {
            seconds = seconds * 60.0 + part.parse::<f64>().unwrap();
        }
        seconds
    }
}

/// While a Workspace is bound the watcher sleeps until the registry
/// changes: across two seconds bound the daemon uses a small fraction of a
/// CPU second (a spinning watcher used about one per second).
#[test]
fn a_bound_workspace_leaves_the_watcher_asleep() {
    let directory = directory("asleep");
    let (setup, _guard) = idle_setup(&directory, "asleep", 200);
    let mut launched = launch(directory, &setup, &[], false, true);
    let mut connection = control(launched.address.unwrap());
    let mount = Request::Mount {
        workspace: WorkspaceId::from_authority([92; 32]).unwrap(),
        target: layerfs_protocol::daemon::BindTarget::Id(BranchId::from_authority([55; 16])),
        place: layerfs_protocol::daemon::MountPlace::default(),
        options: layerfs_protocol::daemon::MountOptions::default(),
    };
    let token = match exchange(&mut connection, 2, mount) {
        Reply::Mounted { token, .. } => token,
        other => panic!("unexpected Mount reply: {other:?}"),
    };
    let pid = launched.child.id();
    let before = cpu_seconds(pid);
    thread::sleep(Duration::from_secs(2));
    let used = cpu_seconds(pid) - before;
    assert!(
        used < 0.5,
        "the daemon used {used:.2} CPU s in 2 s while bound"
    );
    assert!(ended(&mut launched, Duration::from_millis(10)).is_none());
    assert_eq!(
        exchange(&mut connection, 3, Request::RevokeForUnmount(token)),
        Reply::Revoked(token, 1)
    );
    assert!(matches!(
        exchange(&mut connection, 4, Request::DetachRevoked(token, 1)),
        Reply::ForceUnmounted(done) if done.token == token
    ));
    drop(connection);
    let status = ended(&mut launched, Duration::from_secs(20)).expect("ended after unmount");
    assert_eq!(status.code(), Some(0), "{status:?}");
    assert!(marked(&launched));
}

/// `--flush-volume <dir>` flushes the volume that holds the folder and ends,
/// serving nothing; a folder that is not there, or none named, fails.
#[test]
fn the_flush_mode_flushes_one_volume_and_ends() {
    let run = |words: &[&std::ffi::OsStr]| {
        Command::new(env!("CARGO_BIN_EXE_layerfs-daemon"))
            .args(words)
            .output()
            .unwrap()
    };
    let flag = std::ffi::OsStr::new("--flush-volume");
    let folder = std::env::temp_dir();
    let done = run(&[flag, folder.as_os_str()]);
    assert!(done.status.success() && done.stdout.is_empty(), "{done:?}");
    assert!(!run(&[flag]).status.success());
    let extra = [flag, folder.as_os_str(), folder.as_os_str()];
    assert!(!run(&extra).status.success());
    #[cfg(target_os = "macos")]
    assert!(!run(&[flag, folder.join("layerfs-absent").as_os_str()])
        .status
        .success());
}

/// A daemon on a Mac runs the write-back before a status in a child of its
/// own program: with the served folder gone the child's exit status is in the
/// refusal, which a flush in the daemon's own process would not have.
#[cfg(target_os = "macos")]
#[test]
fn a_drain_writes_back_in_a_child_of_the_daemon_s_program() {
    let folder = directory("write-back");
    let setup = ready_setup(&folder, "write-back");
    let DaemonStore::Sqlite {
        install: manifest, ..
    } = &setup.store
    else {
        panic!("missing SQLite fixture");
    };
    let branch = BranchId::from_bytes(manifest.branch).unwrap();
    let mut command = command(&folder, &setup, &[], false);
    command
        .env("LAYERFS_NFS_MOUNT", "/usr/bin/true")
        .env("LAYERFS_NFS_FORCE", "/usr/bin/true")
        .env_remove("LAYERFS_NFS_FLUSH");
    let launched = started(command, folder, true);
    let mut connection = control(launched.address.unwrap());
    let workspace = WorkspaceId::from_authority([53; 32]).unwrap();
    let bound = exchange(
        &mut connection,
        2,
        Request::Mount {
            workspace,
            target: layerfs_protocol::daemon::BindTarget::Id(branch),
            place: layerfs_protocol::daemon::MountPlace::default(),
            options: layerfs_protocol::daemon::MountOptions::default(),
        },
    );
    let Reply::Mounted {
        token,
        ready: Some(ready),
        ..
    } = bound
    else {
        panic!("mount: {bound:?}");
    };
    let drained = exchange(&mut connection, 4, Request::Drain(token));
    assert_eq!(drained, Reply::Drained(token));
    fs::remove_dir(&ready.directory).unwrap();
    let refused = exchange(&mut connection, 5, Request::Drain(token));
    let Reply::Refused(refusal) = refused else {
        panic!("drain: {refused:?}");
    };
    assert_eq!(refusal.phase, "drain");
    assert!(
        refusal.detail.starts_with("exit status: 1") && refusal.detail.contains("sync_volume_np"),
        "{}",
        refusal.detail
    );
}

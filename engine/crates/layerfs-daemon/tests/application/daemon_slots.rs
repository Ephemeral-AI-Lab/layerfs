//! Regression coverage for flat control-connection admission (`CONNECTIONS = 32`).
//!
//! Each test starts the package's own `layerfs-daemon` executable with a
//! protected configuration record and talks to it over the authenticated
//! Noise channel exactly as a client does. No product `Service` is composed
//! inside the test process, and no test-only product API is used.

#![cfg(any(target_os = "linux", target_os = "macos"))]

use crate::host;

use layerfs_history::{BranchId, CommitOutcome, WorkspaceId};
use layerfs_protocol::daemon::{
    Answer, Call, CapacityModel, CommitControl, ControlCode, DaemonPhase, HelloRequest, Reply,
    Request, StoreSession, OPERATION,
};
use layerfs_protocol::{
    duplex::{self, ChannelError, Connection},
    provision::daemon_setup::{DaemonLimits, DaemonSetup},
    sdk::{SdkCall, SdkValue},
    DaemonStore, KernelRoute,
};
use std::{
    fs::{self, File},
    io::{BufRead, BufReader, Read},
    net::{SocketAddr, TcpStream},
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{mpsc, Arc, Condvar, Mutex},
    thread,
    time::{Duration, Instant},
};

const CLIENT_PRIVATE: [u8; 32] = [71; 32];
const SERVER_PRIVATE: [u8; 32] = [72; 32];
const CONNECTIONS: u16 = 32;
/// Failures past the single limit, verifying failed workers release slots.
const ROUNDS: usize = CONNECTIONS as usize + 4;
/// A record that is received but fails `InitialRecord::decode`, so the worker
/// retains the exact failure. It is not a decoded request: the daemon executes
/// nothing for it.
const DIE: &[u8] = b"client-died-before-reading-reply";

/// One real daemon executable and the directory holding its protected files.
struct Daemon {
    child: Child,
    address: SocketAddr,
    stderr: PathBuf,
    directory: PathBuf,
}

fn fixture_mounts(table: &str) -> impl DoubleEndedIterator<Item = String> + '_ {
    table.lines().filter_map(|line| {
        let (fields, fs) = line.split_once(" - ")?;
        let kind = fs.split(' ').next()?;
        if kind != "fuse" && !kind.starts_with("fuse.") {
            return None;
        }
        // Decode backslashes last so a literal octal escape is not decoded twice.
        Some(
            fields
                .split(' ')
                .nth(4)?
                .replace(r"\040", " ")
                .replace(r"\011", "\t")
                .replace(r"\012", "\n")
                .replace(r"\134", "\\"),
        )
    })
}

#[test]
fn reserved_slot_mount_paths_preserve_literal_escapes() {
    let table = r"1 0 0:1 / /tmp/a\040b\134040c\011d\012e rw - fuse.layerfs fuse rw";
    assert_eq!(
        fixture_mounts(table).next().unwrap(),
        "/tmp/a b\\040c\td\ne"
    );
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        // An Attach reply may be lost. After the daemon exits, no new mount
        // can appear under this fixture's private mount home.
        #[cfg(target_os = "linux")]
        if let Ok(table) = fs::read_to_string("/proc/self/mountinfo") {
            let home = self.directory.join("mounts");
            for target in fixture_mounts(&table).rev() {
                if Path::new(&target).starts_with(&home) {
                    let _ = Command::new("umount").args(["-l", "--", &target]).output();
                }
            }
        }
        let _ = fs::remove_dir_all(&self.directory);
    }
}

fn private_directory(path: &Path) {
    fs::create_dir_all(path).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
}

/// Starts the actual executable with an installed Store and returns it once it
/// reports its listener.
fn start(label: &str, handshake_ms: u32) -> Daemon {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let directory = std::env::temp_dir().join(format!(
        "layerfs-547-{label}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&directory);
    private_directory(&directory);
    let mounts = directory.join("mounts");
    private_directory(&mounts);
    let identity = fs::metadata(&directory).unwrap();
    let store_path = directory.join("store.sqlite");
    let fixture = host::Fixture::new(
        &format!("slots-{label}"),
        Some(store_path.to_str().unwrap()),
    );
    fs::copy(&fixture.project.store.path, &store_path).unwrap();
    let mut manifest = fixture.project.manifest.clone();
    manifest.daemon_sqlite = Some("3.50.4".to_owned());
    fixture.cleanup();
    fs::set_permissions(&store_path, fs::Permissions::from_mode(0o600)).unwrap();
    let setup = DaemonSetup {
        listen: "127.0.0.1:0".into(),
        private_key: SERVER_PRIVATE,
        control_peer: duplex::public_key(&CLIENT_PRIVATE).unwrap(),
        // The native NFS route needs no FUSE device, on either platform.
        route: KernelRoute::Nfs,
        overlay: directory.join("overlay.sqlite").display().to_string(),
        mounts: mounts.display().to_string(),
        command_uid: identity.uid(),
        command_gid: identity.gid(),
        limits: DaemonLimits {
            connections: CONNECTIONS,
            handshake_ms,
            cache_bytes: 1024 * 1024,
            namespaces: 16,
            pager_kib: 1024,
            serial_low_water: 256,
        },
        store: DaemonStore::Sqlite {
            locator: manifest.locator.clone(),
            install: Some(manifest),
        },
        idle_exit: None,
    };
    let config = directory.join("daemon.config");
    fs::write(&config, setup.encode().unwrap()).unwrap();
    fs::set_permissions(&config, fs::Permissions::from_mode(0o600)).unwrap();
    let stderr = directory.join("daemon.stderr");
    let child = Command::new(env!("CARGO_BIN_EXE_layerfs-daemon"))
        .arg("--config")
        .arg(&config)
        .env("LAYERFS_NFS_MOUNT", "/usr/bin/true")
        .env("LAYERFS_NFS_FORCE", "/usr/bin/true")
        .env("LAYERFS_NFS_FLUSH", "/usr/bin/true")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::from(File::create(&stderr).unwrap()))
        .spawn()
        .expect("spawn layerfs-daemon");
    let mut child = Daemon {
        child,
        address: "127.0.0.1:0".parse().unwrap(),
        stderr,
        directory,
    };
    let stdout = child.child.stdout.take().unwrap();
    let (send, receive) = mpsc::sync_channel(1);
    let reader = thread::spawn(move || {
        let mut line = String::new();
        let result = BufReader::new(stdout).read_line(&mut line).map(|_| line);
        let _ = send.send(result);
    });
    let line = match receive.recv_timeout(Duration::from_secs(10)) {
        Ok(Ok(line)) => line,
        _ => {
            let output = fs::read_to_string(&child.stderr).unwrap_or_default();
            panic!("daemon never reported a listener; stderr:\n{output}");
        }
    };
    reader.join().unwrap();
    child.address = line
        .strip_prefix("LAYERFS_DAEMON_LISTEN ")
        .unwrap_or_else(|| panic!("unexpected daemon startup line: {line:?}"))
        .trim()
        .parse()
        .unwrap();
    child
}

fn handshake(address: SocketAddr) -> Result<Connection, ChannelError> {
    let stream = TcpStream::connect_timeout(&address, Duration::from_secs(2)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    duplex::initiate(
        stream,
        &CLIENT_PRIVATE,
        duplex::public_key(&SERVER_PRIVATE).unwrap(),
    )
}

/// How long a test waits for the daemon to free a slot its client gave up.
const SETTLE: Duration = Duration::from_secs(10);

/// Connects once the daemon admits the connection. A worker frees its slot
/// when it sees its client's close, a moment after the client dropped the
/// connection (#1253); until then a caller who needs that slot gets the
/// capacity notice, so this tries again for up to [`SETTLE`]. A test that
/// expects the notice opens its own stream.
fn connect(address: SocketAddr) -> Connection {
    let deadline = Instant::now() + SETTLE;
    loop {
        match handshake(address) {
            Ok(connection) => return connection,
            Err(ChannelError::Admission(_)) if Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(20));
            }
            Err(error) => panic!("the daemon did not admit the connection: {error:?}"),
        }
    }
}

/// One authenticated client that reaches its Hello reply and then holds the
/// connection idle; the worker stays blocked in `receive()` and keeps its slot.
fn hello(address: SocketAddr) -> Connection {
    let mut connection = connect(address);
    let call = Call {
        id: 1,
        request: Request::Hello(HelloRequest {
            expected_instance: None,
            wait_for_store: false,
        }),
    };
    connection.send.send(&call.encode().unwrap()).unwrap();
    match Answer::decode(connection.receive.receive().unwrap())
        .unwrap()
        .reply
    {
        Reply::Hello(status) => {
            assert_eq!(status.phase, DaemonPhase::ControlReady);
            assert_eq!(status.store_session, StoreSession::Open);
        }
        other => panic!("unexpected Hello reply: {other:?}"),
    }
    connection
}

/// The daemon's capacity model once `running` pool workers run, the query's
/// own included. A worker whose client just closed may still be running
/// (#1253), and so may an earlier query's, so this asks again until the
/// count is `running` or [`SETTLE`] passed, and answers the last model.
fn settled(address: SocketAddr, open: i64) -> CapacityModel {
    let deadline = Instant::now() + SETTLE;
    loop {
        let model = capacity(address);
        if model.open == open || Instant::now() >= deadline {
            return model;
        }
        thread::sleep(Duration::from_millis(20));
    }
}

/// The daemon's own control-capacity read model.
fn capacity(address: SocketAddr) -> CapacityModel {
    let mut connection = connect(address);
    let call = Call {
        id: 7,
        request: Request::Sdk(SdkCall {
            method: OPERATION.to_owned(),
            args: SdkValue::Null,
        }),
    };
    connection.send.send(&call.encode().unwrap()).unwrap();
    match Answer::decode(connection.receive.receive().unwrap())
        .unwrap()
        .reply
    {
        Reply::Sdk(value) => CapacityModel::parse(&value),
        other => panic!("capacity query was not answered: {other:?}"),
    }
}

fn wait_for_log(path: &Path, needle: &str, count: usize) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let text = fs::read_to_string(path).unwrap_or_default();
        let found = text.lines().filter(|line| line.starts_with(needle)).count();
        if found >= count {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {count} {needle:?} line(s) in {}; saw {found}\n{text}",
            path.display()
        );
        thread::sleep(Duration::from_millis(20));
    }
}

/// Clients send a record the daemon cannot decode and then disappear. Every
/// retained failure must free its slot: a fresh authenticated client is
/// admitted, the pool is whole, and one log line names each failure (#540).
#[test]
fn undecodable_records_do_not_consume_control_slots() {
    let daemon = start("slots", 2000);
    for round in 0..ROUNDS {
        let mut connection = connect(daemon.address);
        connection.send.send(DIE).unwrap();
        // The daemon records the failure and closes its end; wait for that
        // close so the failure is retained rather than only seen as EOF.
        assert!(
            connection.receive.receive().is_err(),
            "round {round}: the daemon kept the connection after a recorded failure"
        );
        drop(connection);
    }

    // A fresh authenticated client is admitted and reaches its Hello reply
    // after every failed worker released its slot.
    drop(hello(daemon.address));

    // Once that client's worker saw its close, the query connection is the
    // only worker running.
    let model = settled(daemon.address, 1);
    assert_eq!(model.open, 1);
    assert_eq!(model.limit, i64::from(CONNECTIONS));

    wait_for_log(&daemon.stderr, "ConnectionFailure {", ROUNDS);
}

/// With all 32 ordinary slots and the reserved slot held, the next caller gets one 24-byte
/// `LAYERFS-CAPACITY` notice instead of a bare EOF.
#[test]
fn no_vacant_slot_writes_the_capacity_notice() {
    let daemon = start("notice", 10_000);
    let mut holders = Vec::new();
    for _ in 0..CONNECTIONS {
        holders.push(hello(daemon.address));
    }
    let _reserved = connect(daemon.address);
    let mut probe = TcpStream::connect_timeout(&daemon.address, Duration::from_secs(2)).unwrap();
    probe
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();

    let mut framed = [0u8; 26];
    probe.read_exact(&mut framed).unwrap();
    assert_eq!(
        u16::from_be_bytes([framed[0], framed[1]]) as usize,
        layerfs_protocol::duplex::admission::BODY_LEN
    );
    assert_eq!(
        &framed[2..2 + 16],
        layerfs_protocol::duplex::admission::MAGIC
    );
    let notice = layerfs_protocol::duplex::admission::classify(&framed[2..])
        .expect("the body is not a capacity notice");
    assert_eq!(
        notice.reason,
        layerfs_protocol::duplex::admission::AdmissionReason::no_pool_slot()
    );
    assert_eq!(notice.retained, 0);
    assert_eq!(notice.pool_vacant, 0);
    assert_eq!(notice.reserved_vacant, 0);

    // An authenticated peer on the reserved slot that never sends a request
    // must give up the slot before the 10 s I/O timeout (the 5 s fence).
    drop(probe);
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        match handshake(daemon.address) {
            Ok(_) => break,
            Err(ChannelError::Admission(_)) if Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(100));
            }
            other => panic!("reserved slot was not reclaimed: {:?}", other.err()),
        }
    }
}

/// Sixteen threads each die repeatedly. The accept loop must not deadlock,
/// every worker must finish, the ring stays bounded and exact, and a fresh
/// authenticated client is still admitted afterwards.
#[test]
fn concurrent_failures_do_not_deadlock_or_leak() {
    let daemon = start("concurrent", 3000);
    let address = daemon.address;
    let mut threads = Vec::new();
    for _ in 0..16 {
        threads.push(thread::spawn(move || {
            for _ in 0..4 {
                loop {
                    let Ok(stream) = TcpStream::connect_timeout(&address, Duration::from_secs(2))
                    else {
                        thread::sleep(Duration::from_millis(5));
                        continue;
                    };
                    stream
                        .set_read_timeout(Some(Duration::from_secs(5)))
                        .unwrap();
                    stream
                        .set_write_timeout(Some(Duration::from_secs(5)))
                        .unwrap();
                    match duplex::initiate(
                        stream,
                        &CLIENT_PRIVATE,
                        duplex::public_key(&SERVER_PRIVATE).unwrap(),
                    ) {
                        Ok(mut connection) => {
                            connection.send.send(DIE).unwrap();
                            let _ = connection.receive.receive();
                            break;
                        }
                        Err(ChannelError::Admission(_)) | Err(ChannelError::Io(_)) => {
                            // Full pool or a connection lost in the storm:
                            // neither attempted anything, so retry is safe.
                            thread::sleep(Duration::from_millis(5));
                        }
                        Err(error) => panic!("unexpected open failure: {error:?}"),
                    }
                }
            }
        }));
    }
    for thread in threads {
        thread.join().unwrap();
    }

    // Once every worker saw its client's close, only the query runs.
    let model = settled(address, 1);
    assert_eq!(model.open, 1);
    assert_eq!(model.limit, i64::from(CONNECTIONS));

    // A fresh authenticated client is admitted after the storm.
    drop(hello(address));
    wait_for_log(&daemon.stderr, "ConnectionFailure {", 1);
}

/// An authenticated client that reaches its Hello reply on a ControlReady
/// daemon and then holds the connection idle.
fn hello_ready(address: SocketAddr) -> Connection {
    hello_phase(address, DaemonPhase::ControlReady)
}

fn hello_phase(address: SocketAddr, phase: DaemonPhase) -> Connection {
    let mut connection = connect(address);
    let call = Call {
        id: 1,
        request: Request::Hello(HelloRequest {
            expected_instance: None,
            wait_for_store: false,
        }),
    };
    connection.send.send(&call.encode().unwrap()).unwrap();
    match Answer::decode(connection.receive.receive().unwrap())
        .unwrap()
        .reply
    {
        Reply::Hello(status) => assert_eq!(status.phase, phase),
        other => panic!("unexpected Hello reply: {other:?}"),
    }
    connection
}

/// Starts the real executable with an installed Store, so it reports
/// ControlReady: the phase where the reserved slot is the recovery class.
fn start_ready(
    label: &str,
    connections: u16,
    namespaces: u32,
    route: KernelRoute,
) -> (Daemon, BranchId) {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let directory = std::env::temp_dir().join(format!(
        "layerfs-547-ready-{label}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&directory);
    private_directory(&directory);
    let mounts = directory.join("mounts");
    // The FUSE daemon creates a traversable mount home for its command user.
    if route != KernelRoute::Fuse {
        private_directory(&mounts);
    }
    let identity = fs::metadata(&directory).unwrap();

    // Build an installed Store at this daemon's own path. Init only seals;
    // the install step is a copy to the manifest's locator. Then set the
    // post-install metadata the daemon's protected-config gate expects.
    let store_path = directory.join("store.sqlite");
    let fixture = host::Fixture::new(label, Some(store_path.to_str().unwrap()));
    fs::copy(&fixture.project.store.path, &store_path).unwrap();
    let mut manifest = fixture.project.manifest.clone();
    manifest.daemon_sqlite = Some("3.50.4".to_owned());
    let branch = layerfs_history::BranchId::from_bytes(manifest.branch).unwrap();
    fixture.cleanup();
    fs::set_permissions(&store_path, fs::Permissions::from_mode(0o600)).unwrap();

    let setup = DaemonSetup {
        listen: "127.0.0.1:0".into(),
        private_key: SERVER_PRIVATE,
        control_peer: duplex::public_key(&CLIENT_PRIVATE).unwrap(),
        route,
        overlay: directory.join("overlay.sqlite").display().to_string(),
        mounts: mounts.display().to_string(),
        command_uid: if route == KernelRoute::Fuse {
            501
        } else {
            identity.uid()
        },
        command_gid: if route == KernelRoute::Fuse {
            20
        } else {
            identity.gid()
        },
        limits: DaemonLimits {
            connections,
            handshake_ms: 60_000,
            cache_bytes: 1024 * 1024,
            namespaces,
            pager_kib: 1024,
            serial_low_water: 256,
        },
        store: DaemonStore::Sqlite {
            locator: manifest.locator.clone(),
            install: Some(manifest),
        },
        idle_exit: None,
    };
    let config = directory.join("daemon.config");
    fs::write(&config, setup.encode().unwrap()).unwrap();
    fs::set_permissions(&config, fs::Permissions::from_mode(0o600)).unwrap();
    let stderr = directory.join("daemon.stderr");
    let child = Command::new(env!("CARGO_BIN_EXE_layerfs-daemon"))
        .arg("--config")
        .arg(&config)
        .env("LAYERFS_NFS_MOUNT", "/usr/bin/true")
        .env("LAYERFS_NFS_FORCE", "/usr/bin/true")
        .env("LAYERFS_NFS_FLUSH", "/usr/bin/true")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::from(File::create(&stderr).unwrap()))
        .spawn()
        .expect("spawn layerfs-daemon");
    let mut child = Daemon {
        child,
        address: "127.0.0.1:0".parse().unwrap(),
        stderr,
        directory,
    };
    let stdout = child.child.stdout.take().unwrap();
    let (send, receive) = mpsc::sync_channel(1);
    let reader = thread::spawn(move || {
        let mut line = String::new();
        let result = BufReader::new(stdout).read_line(&mut line).map(|_| line);
        let _ = send.send(result);
    });
    let line = match receive.recv_timeout(Duration::from_secs(10)) {
        Ok(Ok(line)) => line,
        _ => {
            let output = fs::read_to_string(&child.stderr).unwrap_or_default();
            panic!("daemon never reported a listener; stderr:\n{output}");
        }
    };
    reader.join().unwrap();
    child.address = line
        .strip_prefix("LAYERFS_DAEMON_LISTEN ")
        .unwrap_or_else(|| {
            panic!(
                "unexpected daemon startup line: {line:?}, stderr: {}",
                fs::read_to_string(&child.stderr).unwrap_or_default()
            )
        })
        .trim()
        .parse()
        .unwrap();
    (child, branch)
}

#[test]
fn reserved_slot_revokes_and_detaches_with_all_32_connections_held() {
    saturated_detach(KernelRoute::Nfs);
}

#[cfg(target_os = "linux")]
#[test]
fn reserved_slot_detaches_live_fuse_with_all_32_connections_held() {
    if !nix::unistd::Uid::effective().is_root() || !host::private_fuse() {
        eprintln!("NOT_RUN: needs root and a /dev/fuse of its own: `run_tests.py default --mount`");
        return;
    }
    host::shared_control();
    saturated_detach(KernelRoute::Fuse);
}

fn saturated_detach(route: KernelRoute) {
    use crate::lifetime::exchange;
    let (daemon, branch) = start_ready("saturated", 32, 16, route);
    let mut holders: Vec<_> = (0..32).map(|_| hello_ready(daemon.address)).collect();
    let workspace = layerfs_history::WorkspaceId::from_authority([71; 32]).unwrap();
    let bound = exchange(
        &mut holders[0],
        2,
        Request::Mount {
            workspace,
            target: layerfs_protocol::daemon::BindTarget::Id(branch),
            place: layerfs_protocol::daemon::MountPlace::default(),
            options: layerfs_protocol::daemon::MountOptions::default(),
        },
    );
    let Reply::Mounted { token, ready, .. } = bound else {
        panic!("mount: {bound:?}")
    };
    let mounted = |directory: &str| {
        fixture_mounts(&fs::read_to_string("/proc/self/mountinfo").unwrap())
            .any(|path| path == directory)
    };
    let directory = if route == KernelRoute::Fuse {
        let ready = ready.expect("FUSE mount must return ReadyMount");
        assert!(mounted(&ready.directory));
        let file = Path::new(&ready.directory).join("dirty.txt");
        fs::write(&file, b"discard me").unwrap();
        assert_eq!(fs::read(file).unwrap(), b"discard me");
        Some(ready.directory)
    } else {
        None
    };
    let recover = |request| {
        let mut connection = hello_phase(daemon.address, DaemonPhase::Recovery);
        let reply = exchange(&mut connection, 2, request);
        assert!(connection.receive.receive().is_err());
        reply
    };
    let started = Instant::now();
    let revoked = recover(Request::RevokeForUnmount(token));
    let Reply::Revoked(actual, ticket) = revoked else {
        panic!("revoke: {revoked:?}")
    };
    assert_eq!(actual, token);
    let detached = recover(Request::DetachRevoked(token, ticket));
    if let Some(directory) = directory {
        let Reply::ForceUnmounted(done) = detached else {
            panic!("detach: {detached:?}")
        };
        assert_eq!(done.token, token);
        assert!(!mounted(&directory), "still mounted: {directory}");
    } else {
        assert!(
            matches!(
                &detached,
                Reply::ForceUnmounted(done) if done.token == token && done.commit == layerfs_protocol::daemon::CommitKnowledge::Absent
            ),
            "{detached:?}"
        );
    }
    eprintln!("reserved revoke and detach: {:?}", started.elapsed());
    for id in 2.. {
        let status = exchange(&mut holders[1], id, Request::Status(token));
        match status {
            Reply::Refused(r) if r.code == ControlCode::Missing => break,
            Reply::Refused(r)
                if r.code == ControlCode::Busy && started.elapsed() < Duration::from_secs(5) =>
            {
                thread::yield_now()
            }
            Reply::Status(s)
                if s.broken.is_some() && started.elapsed() < Duration::from_secs(5) =>
            {
                thread::yield_now()
            }
            other => panic!("expected retirement after detach: {other:?}"),
        }
    }
}

/// Once the daemon is ControlReady, a full pool admits one connection into
/// the reserved slot (recovery class): it serves the recovery set and refuses
/// anything else with `Capacity` and a close (#547 slice 3).
#[test]
fn reserved_slot_serves_recovery_and_refuses_everything_else() {
    let (daemon, _) = start_ready("recovery", CONNECTIONS, 32, KernelRoute::Nfs);
    // Hold every pool slot idle; the daemon reclaims no idle connection.
    // Each holder's Hello reply shows the daemon opened its Store and reports
    // ControlReady. None is dropped first: a dropped client's slot comes free
    // only once its worker saw the close (#1253).
    let holders: Vec<Connection> = (0..CONNECTIONS)
        .map(|_| hello_ready(daemon.address))
        .collect();

    // Force must reach Workspace admission even at capacity. A nonexistent
    // token proves dispatch without involving a kernel mount.
    {
        let mut recovery = hello_phase(daemon.address, DaemonPhase::Recovery);
        let call = Call {
            id: 2,
            request: Request::RevokeForUnmount(layerfs_protocol::daemon::WorkspaceToken {
                workspace: layerfs_history::WorkspaceId::from_authority([1; 32]).unwrap(),
                namespace: 7,
            }),
        };
        recovery.send.send(&call.encode().unwrap()).unwrap();
        match Answer::decode(recovery.receive.receive().unwrap())
            .unwrap()
            .reply
        {
            Reply::Refused(refusal) => assert_eq!(refusal.code, ControlCode::Missing),
            other => panic!("unexpected force reply: {other:?}"),
        }
        assert!(recovery.receive.receive().is_err());
    }

    // An extra connection is admitted to the reserved slot and serves one
    // recovery operation: the operator read model.
    {
        let mut recovery = connect(daemon.address);
        recovery
            .send
            .send(
                &Call {
                    id: 1,
                    request: Request::Hello(HelloRequest {
                        expected_instance: None,
                        wait_for_store: false,
                    }),
                }
                .encode()
                .unwrap(),
            )
            .unwrap();
        // its Hello says which slot it is on, before anything else is sent
        assert!(matches!(
            Answer::decode(recovery.receive.receive().unwrap())
                .unwrap()
                .reply,
            Reply::Hello(status) if status.phase == DaemonPhase::Recovery
        ));
        recovery
            .send
            .send(
                &Call {
                    id: 2,
                    request: Request::Sdk(SdkCall {
                        method: OPERATION.to_owned(),
                        args: SdkValue::Null,
                    }),
                }
                .encode()
                .unwrap(),
            )
            .unwrap();
        match Answer::decode(recovery.receive.receive().unwrap())
            .unwrap()
            .reply
        {
            Reply::Sdk(value) => {
                let model = CapacityModel::parse(&value);
                assert_eq!(model.open, i64::from(CONNECTIONS));
            }
            other => panic!("recovery operation was not served: {other:?}"),
        }
    }

    // A new connection is also admitted to the reserved slot, once the
    // previous worker gave it back, but a non-recovery request is refused
    // `Capacity` and the connection closes.
    {
        let mut refused = connect(daemon.address);
        refused
            .send
            .send(
                &Call {
                    id: 1,
                    request: Request::Hello(HelloRequest {
                        expected_instance: None,
                        wait_for_store: false,
                    }),
                }
                .encode()
                .unwrap(),
            )
            .unwrap();
        assert!(matches!(
            Answer::decode(refused.receive.receive().unwrap())
                .unwrap()
                .reply,
            Reply::Hello(_)
        ));
        refused
            .send
            .send(
                &Call {
                    id: 2,
                    request: Request::Sdk(SdkCall {
                        method: "sandbox.list_workspaces".to_owned(),
                        args: SdkValue::Null,
                    }),
                }
                .encode()
                .unwrap(),
            )
            .unwrap();
        match Answer::decode(refused.receive.receive().unwrap())
            .unwrap()
            .reply
        {
            Reply::Refused(refusal) => {
                assert_eq!(
                    refusal.code,
                    layerfs_protocol::daemon::ControlCode::Capacity
                )
            }
            other => panic!("non-recovery request was not refused: {other:?}"),
        }
    }

    drop(holders);
}

/// A ready daemon admits 32 concurrent connections, reports exact
/// `{ "open": 32, "limit": 32 }`, and refuses the 34th with `NoPoolSlot`.
#[test]
fn thirty_two_concurrent_connections_admitted_and_one_recovery_then_capacity() {
    let (daemon, _) = start_ready("cap32", CONNECTIONS, 32, KernelRoute::Nfs);
    let mut holders: Vec<Connection> = (0..CONNECTIONS)
        .map(|_| hello_ready(daemon.address))
        .collect();

    holders[0]
        .send
        .send(
            &Call {
                id: 2,
                request: Request::Sdk(SdkCall {
                    method: OPERATION.to_owned(),
                    args: SdkValue::Null,
                }),
            }
            .encode()
            .unwrap(),
        )
        .unwrap();
    let model_value = match Answer::decode(holders[0].receive.receive().unwrap())
        .unwrap()
        .reply
    {
        Reply::Sdk(value) => value,
        other => panic!("capacity query was not answered: {other:?}"),
    };
    let SdkValue::Map(fields) = &model_value else {
        panic!("expected map: {model_value:?}");
    };
    let keys: Vec<&str> = fields.iter().map(|(k, _)| k.as_str()).collect();
    assert_eq!(keys, vec!["open", "limit"], "{model_value:?}");
    let model = CapacityModel::parse(&model_value);
    assert_eq!(model.open, 32);
    assert_eq!(model.limit, 32);

    let recovery = hello_phase(daemon.address, DaemonPhase::Recovery);
    let err = handshake(daemon.address).err().expect("34th admitted");
    drop(recovery);
    match err {
        ChannelError::Admission(notice) => {
            assert_eq!(
                notice.reason,
                layerfs_protocol::duplex::admission::AdmissionReason::no_pool_slot()
            );
            assert_eq!(notice.retained, 0);
            assert_eq!(notice.pool_vacant, 0);
            assert_eq!(notice.reserved_vacant, 0);
        }
        other => panic!("expected Admission(NoPoolSlot), got {other:?}"),
    }

    for mut connection in holders {
        connection
            .send
            .send(
                &Call {
                    id: 3,
                    request: Request::EndSession,
                }
                .encode()
                .unwrap(),
            )
            .unwrap();
        assert_eq!(
            Answer::decode(connection.receive.receive().unwrap())
                .unwrap()
                .reply,
            Reply::SessionEnded
        );
    }
    let after = settled(daemon.address, 1);
    assert_eq!(after.open, 1);
    assert_eq!(after.limit, 32);
}

/// A connection that says nothing keeps its slot, also when every slot is held
/// and another client asks for one.
#[test]
fn idle_control_connections_are_not_reaped_for_an_extra_client() {
    let (daemon, _) = start_ready("no-reap", CONNECTIONS, 32, KernelRoute::Nfs);
    let holders: Vec<Connection> = (0..CONNECTIONS)
        .map(|_| hello_ready(daemon.address))
        .collect();
    thread::sleep(Duration::from_millis(600));
    let recovery = hello_phase(daemon.address, DaemonPhase::Recovery);
    let refusal = handshake(daemon.address)
        .err()
        .expect("an idle slot was reaped for a new client");
    drop(recovery);
    match refusal {
        ChannelError::Admission(notice) => assert_eq!(
            notice.reason,
            layerfs_protocol::duplex::admission::AdmissionReason::no_pool_slot()
        ),
        other => panic!("expected Admission(NoPoolSlot), got {other:?}"),
    }
    drop(holders);
    let after = settled(daemon.address, 1);
    assert_eq!((after.open, after.limit), (1, i64::from(CONNECTIONS)));
}

/// Thirty-two mounts at once and then thirty-two Commits at once, over 32 open
/// connections, all succeed without a `Capacity` refusal.
#[test]
fn thirty_two_concurrent_commits_are_all_served() {
    struct ReadyGate {
        ready: usize,
        go: bool,
        aborted: bool,
    }

    struct AbortGuard<'a> {
        gate: &'a (Mutex<ReadyGate>, Condvar),
        disarmed: bool,
    }

    impl Drop for AbortGuard<'_> {
        fn drop(&mut self) {
            if self.disarmed {
                return;
            }
            if let Ok(mut state) = self.gate.0.lock() {
                state.aborted = true;
                self.gate.1.notify_all();
            }
        }
    }

    let (daemon, branch) = start_ready("commits32", CONNECTIONS, 32, KernelRoute::Nfs);
    let address = daemon.address;
    let total = usize::from(CONNECTIONS);
    let connections: Vec<_> = (0..total).map(|_| hello_ready(address)).collect();

    let gate = Arc::new((
        Mutex::new(ReadyGate {
            ready: 0,
            go: false,
            aborted: false,
        }),
        Condvar::new(),
    ));
    let timeout = Duration::from_secs(30);
    let workers: Vec<_> = connections
        .into_iter()
        .enumerate()
        .map(|(index, mut connection)| {
            let gate = gate.clone();
            thread::spawn(move || {
                let mut guard = AbortGuard {
                    gate: &gate,
                    disarmed: false,
                };
                let mut seed = [0u8; 32];
                seed[0] = index as u8 + 1;
                connection
                    .send
                    .send(
                        &Call {
                            id: 2,
                            request: Request::Mount {
                                workspace: WorkspaceId::from_authority(seed).unwrap(),
                                target: layerfs_protocol::daemon::BindTarget::Id(branch),
                                place: layerfs_protocol::daemon::MountPlace::default(),
                                options: layerfs_protocol::daemon::MountOptions::default(),
                            },
                        }
                        .encode()
                        .unwrap(),
                    )
                    .unwrap();
                let token = match Answer::decode(connection.receive.receive().unwrap())
                    .unwrap()
                    .reply
                {
                    Reply::Mounted { token, .. } => token,
                    other => panic!("slot {index} bind failed: {other:?}"),
                };
                {
                    let (lock, cvar) = &*gate;
                    let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
                    state.ready += 1;
                    if state.ready == total {
                        state.go = true;
                        cvar.notify_all();
                    }
                    let (mut state, wait) = cvar
                        .wait_timeout_while(state, timeout, |s| !s.go && !s.aborted)
                        .unwrap_or_else(|e| e.into_inner());
                    if wait.timed_out() || state.aborted {
                        state.aborted = true;
                        cvar.notify_all();
                        drop(state);
                        panic!(
                            "slot {index} commit gate aborted (timed_out={})",
                            wait.timed_out()
                        );
                    }
                    guard.disarmed = true;
                }
                connection
                    .send
                    .send(
                        &Call {
                            id: 3,
                            request: Request::Commit(
                                CommitControl {
                                    caller: None,
                                    token,
                                    force: false,
                                    message: None,
                                    expected: None,
                                },
                                None,
                            ),
                        }
                        .encode()
                        .unwrap(),
                    )
                    .unwrap();
                match Answer::decode(connection.receive.receive().unwrap())
                    .unwrap()
                    .reply
                {
                    Reply::Committed {
                        outcome: CommitOutcome::UpToDate { .. },
                        merged: None,
                        folded: false,
                    } => {}
                    other => panic!("slot {index} commit failed: {other:?}"),
                }
                connection
                    .send
                    .send(
                        &Call {
                            id: 4,
                            request: Request::EndSession,
                        }
                        .encode()
                        .unwrap(),
                    )
                    .unwrap();
                assert_eq!(
                    Answer::decode(connection.receive.receive().unwrap())
                        .unwrap()
                        .reply,
                    Reply::SessionEnded
                );
            })
        })
        .collect();
    let results: Vec<_> = workers.into_iter().map(thread::JoinHandle::join).collect();
    for (index, result) in results.into_iter().enumerate() {
        if let Err(payload) = result {
            panic!("slot {index} worker panicked: {payload:?}");
        }
    }
    let after = settled(address, 1);
    assert_eq!(after.open, 1);
    assert_eq!(after.limit, 32);
}

/// Why this host cannot deny the daemon a thread: only Linux's `prlimit`
/// sets another process's limit from here, and the kernel exempts root and
/// holders of `CAP_SYS_ADMIN` or `CAP_SYS_RESOURCE` from `RLIMIT_NPROC`.
fn nproc_unavailable() -> Option<String> {
    if !cfg!(target_os = "linux") {
        return Some("only Linux counts a non-root process's threads".into());
    }
    let status = fs::read_to_string("/proc/self/status").ok()?;
    let field = |name: &str| {
        status
            .lines()
            .find(|line| line.starts_with(name))
            .and_then(|line| {
                line.split_whitespace()
                    .nth(if name == "Uid:" { 2 } else { 1 })
            })
            .map(str::to_owned)
    };
    if field("Uid:").as_deref() == Some("0") {
        return Some("root is exempt from RLIMIT_NPROC".into());
    }
    let exempt = (1 << 21) | (1 << 24);
    if field("CapEff:")
        .and_then(|caps| u64::from_str_radix(&caps, 16).ok())
        .is_some_and(|caps| caps & exempt != 0)
    {
        return Some("CAP_SYS_ADMIN or CAP_SYS_RESOURCE is exempt from RLIMIT_NPROC".into());
    }
    let named = Command::new("prlimit")
        .args(["--pid", &std::process::id().to_string()])
        .output();
    if !named.is_ok_and(|named| named.status.success()) {
        return Some("no prlimit to set the daemon's limit".into());
    }
    None
}

/// `pid`'s `RLIMIT_NPROC`, soft and hard, as `prlimit` names them.
fn nproc(pid: u32) -> (String, String) {
    let text = fs::read_to_string(format!("/proc/{pid}/limits")).unwrap();
    let line = text
        .lines()
        .find(|line| line.starts_with("Max processes"))
        .unwrap();
    let mut words = line.split_whitespace().skip(2).map(str::to_owned);
    (words.next().unwrap(), words.next().unwrap())
}

/// Sets `pid`'s `RLIMIT_NPROC` to `soft` and `hard`.
fn set_nproc(pid: u32, soft: &str, hard: &str) {
    let set = Command::new("prlimit")
        .arg(format!("--pid={pid}"))
        .arg(format!("--nproc={soft}:{hard}"))
        .output()
        .expect("prlimit runs");
    assert!(
        set.status.success(),
        "prlimit --pid={pid} --nproc={soft}:{hard}: {}",
        String::from_utf8_lossy(&set.stderr)
    );
}

/// A control worker the OS refused to start (layerfs-project#213): its
/// connection closes before any byte of a hello, its slot is released and
/// the refusal is recorded; the same daemon process serves on once threads
/// are admitted.
#[test]
fn thread_limit_a_worker_the_os_refused_closes_its_connection_before_the_hello() {
    if let Some(reason) = nproc_unavailable() {
        eprintln!("NOT_RUN thread_limit: {reason}");
        return;
    }
    let mut daemon = start("thread-limit", 10_000);
    let before = capacity(daemon.address);
    let pid = daemon.child.id();
    let (soft, hard) = nproc(pid);
    set_nproc(pid, "1", &hard);
    let mut refused = TcpStream::connect_timeout(&daemon.address, Duration::from_secs(2)).unwrap();
    refused
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut byte = [0u8; 64];
    let at = Instant::now();
    let read = refused.read(&mut byte);
    let took = at.elapsed();
    // lifted before anything is asserted: a failure leaves no limited daemon
    set_nproc(pid, &soft, &hard);
    let stderr = fs::read_to_string(&daemon.stderr).unwrap();
    eprintln!("refused connection: {read:?} after {took:?}; daemon said:\n{stderr}");
    assert!(
        matches!(read, Ok(0)),
        "the daemon wrote to the connection or kept it: {read:?}"
    );
    assert!(took < Duration::from_secs(3), "the close waited: {took:?}");
    assert!(
        daemon.child.try_wait().unwrap().is_none(),
        "the daemon ended over a refused thread"
    );
    assert!(!stderr.contains("panic"), "{stderr}");
    assert!(stderr.contains("dropped before completion"), "{stderr}");

    drop(hello(daemon.address));
    let after = settled(daemon.address, before.open);
    eprintln!("capacity before the refusal: {before:?}\nafter it: {after:?}");
    assert_eq!(after, before);
}

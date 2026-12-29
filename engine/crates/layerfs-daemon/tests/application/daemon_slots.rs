//! #547 regression coverage for the real daemon's control-slot custody.
//!
//! #543 deleted the inline tests that proved #540: connections whose received
//! record the daemon cannot decode must not remove admission capacity, no
//! vacant slot must answer with the advisory capacity notice instead of a
//! bare EOF, and a failure storm must neither deadlock nor leak a slot.
//!
//! Each test starts the package's own `layerfs-daemon` executable with a
//! protected configuration record and talks to it over the authenticated
//! Noise channel exactly as a client does. No product `Service` is composed
//! inside the test process, and no test-only product API is used.

#![cfg(any(target_os = "linux", target_os = "macos"))]

use crate::host;

use layerfs_protocol::daemon::{
    Answer, Call, CapacityModel, ControlCode, DaemonPhase, HelloRequest, Reply, Request,
    StoreSession, OPERATION, RECLAIM,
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
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

const CLIENT_PRIVATE: [u8; 32] = [71; 32];
const SERVER_PRIVATE: [u8; 32] = [72; 32];
const CONNECTIONS: u16 = 8;
/// Deaths past every slot (the pool plus the reserved one), so a daemon that
/// retains a failed slot runs out of admission capacity.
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

/// Starts the actual executable and returns it once it reports its listener.
fn start(label: &str, handshake_ms: u32, idle_ttl_ms: u32, request_deadline_ms: u32) -> Daemon {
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
            idle_ttl_ms,
            request_deadline_ms,
            cache_bytes: 1024 * 1024,
            namespaces: 16,
            pager_kib: 1024,
            serial_low_water: 256,
        },
        // No installed Store: the daemon serves startup control only, which
        // is enough to prove admission custody and needs no Store service.
        store: DaemonStore::Sqlite {
            locator: directory.join("store.sqlite").display().to_string(),
            install: None,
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
            assert_eq!(status.phase, DaemonPhase::InstallPending);
            // No Store is installed yet, so no Store session exists (D11).
            assert_eq!(status.store_session, StoreSession::NotOpen);
        }
        other => panic!("unexpected Hello reply: {other:?}"),
    }
    connection
}

/// The daemon's capacity model once `running` pool workers run, the query's
/// own included. A worker whose client just closed may still be running
/// (#1253), and so may an earlier query's, so this asks again until the
/// count is `running` or [`SETTLE`] passed, and answers the last model.
fn settled(address: SocketAddr, running: i64) -> CapacityModel {
    let deadline = Instant::now() + SETTLE;
    loop {
        let model = capacity(address);
        if model.admission.pool_running == running || Instant::now() >= deadline {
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
    let daemon = start("slots", 2000, 60_000, 60_000);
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
    assert_eq!(model.admission.pool_running, 1);
    assert_eq!(model.admission.pool_vacant, i64::from(CONNECTIONS) - 1);
    assert_eq!(
        model.admission.pool_vacant + model.admission.pool_running,
        i64::from(CONNECTIONS)
    );
    assert_eq!(model.retained.limit, 64);
    assert_eq!(model.retained.recorded, ROUNDS as i64);
    assert_eq!(model.retained.count, ROUNDS as i64);
    assert_eq!(model.retained.dropped, 0);
    for record in &model.retained.failures {
        assert_eq!(record.class, "pool");
        assert!(record.generation > 0);
        assert!(
            record.owner.contains("layerfs-control-"),
            "{}",
            record.owner
        );
        assert_eq!(record.received_bytes, Some(DIE.len() as i64));
        assert_eq!(record.request, None);
        assert!(!record.reply_sent);
        assert!(record.cause.contains("kernel request"), "{}", record.cause);
    }

    wait_for_log(&daemon.stderr, "ConnectionFailure {", ROUNDS);
}

/// With every pool slot held and the reserved slot occupied by a connection
/// that never completes its handshake, the next caller gets one 24-byte
/// `LAYERFS-CAPACITY` body instead of a bare EOF (#540).
#[test]
fn no_vacant_slot_writes_the_capacity_notice() {
    let daemon = start("notice", 10_000, 60_000, 60_000);
    let mut holders = Vec::new();
    for _ in 0..CONNECTIONS {
        holders.push(hello(daemon.address));
    }
    // Take the reserved slot with a raw connection that never speaks: its
    // worker blocks in the Noise handshake and keeps the last slot.
    let reserved = TcpStream::connect_timeout(&daemon.address, Duration::from_secs(2)).unwrap();
    reserved
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    thread::sleep(Duration::from_millis(300));
    // This one must be refused before any handshake.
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
    // No Store is installed, so the daemon is still starting.
    assert_eq!(
        notice.reason,
        layerfs_protocol::duplex::admission::AdmissionReason::starting()
    );
    assert_eq!(notice.pool_vacant, 0);
    assert_eq!(notice.reserved_vacant, 0);

    drop(probe);
    drop(reserved);
    holders.clear();
}

/// Sixteen threads each die repeatedly. The accept loop must not deadlock,
/// every worker must finish, the ring stays bounded and exact, and a fresh
/// authenticated client is still admitted afterwards.
#[test]
fn concurrent_failures_do_not_deadlock_or_leak() {
    let daemon = start("concurrent", 3000, 60_000, 60_000);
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
    assert_eq!(model.admission.pool_running, 1);
    assert_eq!(model.admission.pool_vacant, i64::from(CONNECTIONS) - 1);
    assert!(model.retained.count >= 1, "{model:?}");
    assert!(model.retained.count <= model.retained.limit);
    assert_eq!(
        model.retained.count + model.retained.dropped,
        model.retained.recorded
    );

    // A fresh authenticated client is admitted after the storm.
    drop(hello(address));
    wait_for_log(&daemon.stderr, "ConnectionFailure {", 1);
}

/// Eight idle clients hold every pool slot. Once they have been parked in
/// `receive()` past `idle_ttl`, a ninth client is admitted by idle
/// reclamation instead of being refused (#547 slice 4). The ninth reaches its
/// Hello reply, which it could not do on the installer-only reserved slot.
#[test]
fn idle_clients_are_reclaimed_for_a_new_connection() {
    const IDLE_TTL_MS: u32 = 300;
    let daemon = start("idle", 60_000, IDLE_TTL_MS, 60_000);
    let holders: Vec<Connection> = (0..CONNECTIONS).map(|_| hello(daemon.address)).collect();
    // Let every idle worker pass the TTL so the next admission reclaims one.
    thread::sleep(Duration::from_millis(u64::from(IDLE_TTL_MS) + 400));
    // A ninth client is admitted and reaches its Hello reply: the accept loop
    // reclaimed an idle pool slot under pressure.
    drop(hello(daemon.address));

    // The reclamation freed the whole idle pool: once the ninth client's
    // worker saw its close, only the capacity query's own connection runs.
    let model = settled(daemon.address, 1);
    assert_eq!(model.admission.pool_running, 1);
    assert_eq!(model.admission.pool_vacant, i64::from(CONNECTIONS) - 1);

    drop(holders);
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
    route: KernelRoute,
) -> (Daemon, layerfs_history::BranchId) {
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
            idle_ttl_ms: 60_000,
            request_deadline_ms: 60_000,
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
#[ignore = "requires root and /dev/fuse in a private mount namespace"]
fn reserved_slot_detaches_live_fuse_with_all_32_connections_held() {
    host::shared_control();
    saturated_detach(KernelRoute::Fuse);
}

fn saturated_detach(route: KernelRoute) {
    use crate::lifetime::exchange;
    let (daemon, branch) = start_ready("saturated", 32, route);
    let mut holders: Vec<_> = (0..32).map(|_| hello_ready(daemon.address)).collect();
    let workspace = layerfs_history::WorkspaceId::from_authority([71; 32]).unwrap();
    let bound = exchange(&mut holders[0], 2, Request::Mount { workspace, branch });
    let Reply::Bound { token, .. } = bound else {
        panic!("bind: {bound:?}")
    };
    let mounted = |directory: &str| {
        fixture_mounts(&fs::read_to_string("/proc/self/mountinfo").unwrap())
            .any(|path| path == directory)
    };
    let directory = if route == KernelRoute::Fuse {
        let attached = exchange(&mut holders[0], 3, Request::Attach(token));
        let Reply::Ready(ready) = attached else {
            panic!("attach: {attached:?}")
        };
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
        assert_eq!(
            done.outcome.facts.detach,
            layerfs_protocol::daemon::DetachDisposition::Detached
        );
        assert!(!mounted(&directory), "still mounted: {directory}");
    } else {
        assert!(
            matches!(&detached, Reply::Unmounted(actual) | Reply::UnmountPending(actual, layerfs_protocol::daemon::CommitKnowledge::Absent) if *actual == token),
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
    let (daemon, _) = start_ready("recovery", CONNECTIONS, KernelRoute::Nfs);
    // Hold every pool slot idle; `idle_ttl` is large, so no reclamation runs.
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

    // A ninth connection is admitted to the reserved slot and serves one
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
                assert_eq!(model.admission.pool_running, i64::from(CONNECTIONS));
            }
            other => panic!("recovery operation was not served: {other:?}"),
        }
    }

    // A tenth connection is also admitted to the reserved slot, once the
    // ninth's worker gave it back, but a non-recovery request is refused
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

/// A worker whose decoded request passes `request_deadline` is expired: its
/// slot is freed, its socket is closed (so the caller observes the loss), and
/// one `Expired` retained failure is recorded (#547 slice 5). The interrupted
/// operation's effect is unknown, so it is never released as clean.
#[test]
fn in_flight_expiry_records_expired_and_closes_the_socket() {
    const DEADLINE_MS: u32 = 300;
    let daemon = start("expiry", 60_000, 60_000, DEADLINE_MS);
    // Park one worker in-flight: a Hello that waits for a Store that never
    // installs blocks its worker in `hello()` past the request deadline.
    let mut parked = connect(daemon.address);
    parked
        .send
        .send(
            &Call {
                id: 1,
                request: Request::Hello(HelloRequest {
                    expected_instance: None,
                    wait_for_store: true,
                }),
            }
            .encode()
            .unwrap(),
        )
        .unwrap();
    thread::sleep(Duration::from_millis(u64::from(DEADLINE_MS) + 400));

    // The capacity query's admission sweeps the expired slot first, so the
    // read model already carries the Expired record.
    let model = capacity(daemon.address);

    // The parked worker's socket was closed by expiry: the caller observes
    // EOF, never a silent hang.
    assert!(parked.receive.receive().is_err());

    let expired = model
        .retained
        .failures
        .iter()
        .find(|record| record.cause == "Expired")
        .expect("no Expired retained failure");
    assert_eq!(expired.class, "pool");
    assert!(!expired.reply_sent);
    assert!(expired.generation > 0);
    // The slot was freed: only the query's own connection is running now.
    assert_eq!(model.admission.pool_running, 1);
    assert_eq!(model.admission.pool_vacant, i64::from(CONNECTIONS) - 1);
}

/// `backend.daemon.reclaim { slot, generation }` closes the named worker's
/// socket, records `Reclaimed` and is one-shot: a second reclaim of the same
/// generation answers `Invalid` (#547 slice 5).
#[test]
fn reclaim_closes_the_named_worker_and_answers_invalid_on_mismatch() {
    let daemon = start("reclaim", 60_000, 60_000, 60_000);
    // The first admitted worker: slot 0, generation 1.
    let mut parked = connect(daemon.address);
    parked
        .send
        .send(
            &Call {
                id: 1,
                request: Request::Hello(HelloRequest {
                    expected_instance: None,
                    wait_for_store: true,
                }),
            }
            .encode()
            .unwrap(),
        )
        .unwrap();
    thread::sleep(Duration::from_millis(200));

    let reclaim = |slot: i64, generation: i64| {
        let mut operator = connect(daemon.address);
        operator
            .send
            .send(
                &Call {
                    id: 9,
                    request: Request::Sdk(SdkCall {
                        method: RECLAIM.to_owned(),
                        args: SdkValue::map([
                            ("slot", SdkValue::Int(slot)),
                            ("generation", SdkValue::Int(generation)),
                        ]),
                    }),
                }
                .encode()
                .unwrap(),
            )
            .unwrap();
        Answer::decode(operator.receive.receive().unwrap())
            .unwrap()
            .reply
    };

    // The exact generation succeeds and frees the slot.
    match reclaim(0, 1) {
        Reply::Sdk(value) => {
            assert_eq!(value.get_text("outcome"), Some("reclaimed"));
            assert_eq!(value.get_int("slot"), Some(0));
            assert_eq!(value.get_int("generation"), Some(1));
        }
        other => panic!("reclaim was not answered: {other:?}"),
    }
    // The parked worker's socket was closed by the reclaim.
    assert!(parked.receive.receive().is_err());

    // One-shot: the same generation now answers Invalid.
    match reclaim(0, 1) {
        Reply::Refused(refusal) => assert_eq!(refusal.code, ControlCode::Invalid),
        other => panic!("stale reclaim was not refused: {other:?}"),
    }
    // A wrong generation on the now-reoccupied slot answers Invalid too.
    match reclaim(0, 999) {
        Reply::Refused(refusal) => assert_eq!(refusal.code, ControlCode::Invalid),
        other => panic!("mismatched reclaim was not refused: {other:?}"),
    }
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
    let mut daemon = start("thread-limit", 10_000, 60_000, 60_000);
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
    let after = settled(daemon.address, before.admission.pool_running);
    eprintln!("capacity before the refusal: {before:?}\nafter it: {after:?}");
    assert_eq!(
        (after.admission.pool_vacant, after.admission.pool_running),
        (before.admission.pool_vacant, before.admission.pool_running)
    );
    assert_eq!(
        after.retained.recorded,
        before.retained.recorded + 1,
        "{after:?}"
    );
    let kept = &after.retained.failures[before.retained.failures.len()..];
    assert_eq!(kept.len(), 1, "{after:?}");
    let record = &kept[0];
    eprintln!("retained by the refused worker: {record:?}");
    assert_eq!(record.class, "pool", "{record:?}");
    assert!(record.owner.contains("layerfs-control-"), "{record:?}");
    assert_eq!(
        (
            record.received_bytes,
            record.request.as_deref(),
            record.reply_sent
        ),
        (None, None, false),
        "{record:?}"
    );
    assert!(
        record.cause.contains("dropped before completion"),
        "{record:?}"
    );
}

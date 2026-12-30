//! Independent acceptance checks for the single daemon control-connection limit.
#![cfg(any(target_os = "linux", target_os = "macos"))]

#[allow(dead_code)]
#[path = "support/install/host.rs"]
mod host;

use layerfs_history::{BranchId, CommitOutcome, WorkspaceId};
use layerfs_protocol::daemon::{
    Answer, Call, CapacityModel, CommitControl, DaemonPhase, HelloRequest, Reply, Request,
    OPERATION,
};
use layerfs_protocol::duplex::admission::AdmissionReason;
use layerfs_protocol::{
    duplex::{self, ChannelError, Connection},
    provision::daemon_setup::{DaemonLimits, DaemonSetup},
    sdk::{SdkCall, SdkValue},
    DaemonStore, KernelRoute,
};
use std::{
    fs::{self, File},
    io::{BufRead, BufReader},
    net::{SocketAddr, TcpStream},
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        atomic::{AtomicU64, Ordering},
        mpsc, Arc, Condvar, Mutex,
    },
    thread,
    time::{Duration, Instant},
};

const CLIENT_PRIVATE: [u8; 32] = [71; 32];
const SERVER_PRIVATE: [u8; 32] = [72; 32];
const LIMIT: u16 = 32;
const DIE: &[u8] = b"acceptance-undecodable-record";

struct Daemon {
    child: Child,
    address: SocketAddr,
    stderr: PathBuf,
    directory: PathBuf,
}

impl Drop for Daemon {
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

fn pause_step() {
    let (_held, receiver) = mpsc::channel::<()>();
    let _ = receiver.recv_timeout(Duration::from_millis(10));
}

fn start_ready(label: &str, idle_ttl_ms: u32) -> Daemon {
    let sequence = AtomicU64::new(0).fetch_add(1, Ordering::Relaxed);
    let directory = std::env::temp_dir().join(format!(
        "layerfs-acc556-{label}-{}-{sequence}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&directory);
    private_directory(&directory);
    let mounts = directory.join("mounts");
    private_directory(&mounts);
    let identity = fs::metadata(&directory).unwrap();

    let store_path = directory.join("store.sqlite");
    let fixture = host::Fixture::new(label, Some(store_path.to_str().unwrap()));
    fs::copy(&fixture.project.store.path, &store_path).unwrap();
    let mut manifest = fixture.project.manifest.clone();
    manifest.daemon_sqlite = Some("3.50.4".to_owned());
    fixture.cleanup();
    fs::set_permissions(&store_path, fs::Permissions::from_mode(0o600)).unwrap();

    let setup = DaemonSetup {
        listen: "127.0.0.1:0".into(),
        private_key: SERVER_PRIVATE,
        control_peer: duplex::public_key(&CLIENT_PRIVATE).unwrap(),
        route: KernelRoute::Nfs,
        overlay: directory.join("overlay.sqlite").display().to_string(),
        mounts: mounts.display().to_string(),
        command_uid: identity.uid(),
        command_gid: identity.gid(),
        limits: DaemonLimits {
            connections: LIMIT,
            handshake_ms: 5_000,
            idle_ttl_ms,
            request_deadline_ms: 60_000,
            cache_bytes: 1024 * 1024,
            namespaces: 32,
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
    let mut daemon = Daemon {
        child,
        address: "127.0.0.1:0".parse().unwrap(),
        stderr,
        directory,
    };
    let stdout = daemon.child.stdout.take().unwrap();
    let (send, receive) = mpsc::sync_channel(1);
    let reader = thread::spawn(move || {
        let mut line = String::new();
        let result = BufReader::new(stdout).read_line(&mut line).map(|_| line);
        let _ = send.send(result);
    });
    let line = match receive.recv_timeout(Duration::from_secs(10)) {
        Ok(Ok(line)) => line,
        _ => {
            let output = fs::read_to_string(&daemon.stderr).unwrap_or_default();
            panic!("daemon never reported a listener; stderr:\n{output}");
        }
    };
    reader.join().unwrap();
    daemon.address = line
        .strip_prefix("LAYERFS_DAEMON_LISTEN ")
        .unwrap_or_else(|| panic!("unexpected daemon startup line: {line:?}"))
        .trim()
        .parse()
        .unwrap();
    daemon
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

fn hello_ready(address: SocketAddr) -> Connection {
    hello_phase(address, DaemonPhase::ControlReady)
}

fn hello_phase(address: SocketAddr, phase: DaemonPhase) -> Connection {
    let mut connection = handshake(address).expect("control connection was refused");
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

fn end_session(connection: &mut Connection) {
    connection
        .send
        .send(
            &Call {
                id: 9,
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

fn read_capacity(connection: &mut Connection, id: u64) -> SdkValue {
    connection
        .send
        .send(
            &Call {
                id,
                request: Request::Sdk(SdkCall {
                    method: OPERATION.to_owned(),
                    args: SdkValue::Null,
                }),
            }
            .encode()
            .unwrap(),
        )
        .unwrap();
    match Answer::decode(connection.receive.receive().unwrap())
        .unwrap()
        .reply
    {
        Reply::Sdk(value) => value,
        other => panic!("capacity query was not answered: {other:?}"),
    }
}

fn assert_capacity_exact(value: &SdkValue, open: i64, limit: i64) {
    let SdkValue::Map(fields) = value else {
        panic!("capacity is not a map: {value:?}");
    };
    let keys: Vec<&str> = fields.iter().map(|(key, _)| key.as_str()).collect();
    assert_eq!(keys, vec!["open", "limit"], "{value:?}");
    assert_eq!(value.get_int("open"), Some(open), "{value:?}");
    assert_eq!(value.get_int("limit"), Some(limit), "{value:?}");
    for gone in [
        "admission",
        "retained",
        "pool_vacant",
        "pool_running",
        "reserved_vacant",
        "reserved_running",
    ] {
        assert!(
            value.get(gone).is_none(),
            "{gone} still present in {value:?}"
        );
    }
    let parsed = CapacityModel::parse(value);
    assert_eq!(parsed.to_sdk(), *value);
}

fn capacity_settled(address: SocketAddr, open: i64) -> SdkValue {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let mut connection = match handshake(address) {
            Ok(connection) => connection,
            Err(ChannelError::Admission(_)) if Instant::now() < deadline => {
                pause_step();
                continue;
            }
            Err(error) => panic!("query connection refused: {error:?}"),
        };
        let value = read_capacity(&mut connection, 7);
        if value.get_int("open") == Some(open) || Instant::now() >= deadline {
            let _ = connection.send.send(
                &Call {
                    id: 8,
                    request: Request::EndSession,
                }
                .encode()
                .unwrap(),
            );
            let _ = connection.receive.receive();
            return value;
        }
        drop(connection);
        pause_step();
    }
}

#[test]
fn thirty_two_control_connections_are_admitted_and_one_recovery_connection_is_reserved() {
    let daemon = start_ready("accept-limit", 60_000);
    let mut holders: Vec<Connection> = (0..LIMIT).map(|_| hello_ready(daemon.address)).collect();
    let value = read_capacity(&mut holders[0], 2);
    assert_capacity_exact(&value, 32, 32);

    let at = Instant::now();
    let recovery = hello_phase(daemon.address, DaemonPhase::Recovery);
    let refusal = match handshake(daemon.address) {
        Ok(_) => panic!("34th connection was admitted"),
        Err(error) => error,
    };
    assert!(at.elapsed() < Duration::from_secs(2));
    drop(recovery);
    match refusal {
        ChannelError::Admission(notice) => {
            assert_eq!(notice.reason, AdmissionReason::no_pool_slot());
            assert_eq!(notice.retained, 0);
            assert_eq!(notice.pool_vacant, 0);
            assert_eq!(notice.reserved_vacant, 0);
        }
        other => panic!("expected a Capacity refusal, got {other:?}"),
    }

    for mut holder in holders {
        end_session(&mut holder);
    }
    let released_at = Instant::now();
    let after = capacity_settled(daemon.address, 1);
    assert!(
        released_at.elapsed() < Duration::from_secs(3),
        "a released slot took {:?}",
        released_at.elapsed()
    );
    assert_capacity_exact(&after, 1, 32);

    let mut fresh = hello_ready(daemon.address);
    end_session(&mut fresh);
}

#[test]
fn idle_control_connections_are_not_reaped_for_an_extra_client() {
    let daemon = start_ready("accept-no-reap", 50);
    let holders: Vec<Connection> = (0..LIMIT).map(|_| hello_ready(daemon.address)).collect();
    let (_held, receiver) = mpsc::channel::<()>();
    let _ = receiver.recv_timeout(Duration::from_millis(600));
    let recovery = hello_phase(daemon.address, DaemonPhase::Recovery);
    let refusal = match handshake(daemon.address) {
        Ok(_) => panic!("idle slot was reaped for a new client"),
        Err(error) => error,
    };
    drop(recovery);
    match refusal {
        ChannelError::Admission(notice) => {
            assert_eq!(notice.reason, AdmissionReason::no_pool_slot());
        }
        other => panic!("expected a Capacity refusal, got {other:?}"),
    }
    drop(holders);
    let after = capacity_settled(daemon.address, 1);
    assert_capacity_exact(&after, 1, 32);
}

#[test]
fn failed_connections_leave_no_retained_capacity_or_slots() {
    let daemon = start_ready("accept-failures", 60_000);
    for _ in 0..4 {
        let mut connection = handshake(daemon.address).unwrap();
        connection.send.send(DIE).unwrap();
        assert!(connection.receive.receive().is_err());
    }
    let mut holders: Vec<Connection> = (0..LIMIT).map(|_| hello_ready(daemon.address)).collect();
    let value = read_capacity(&mut holders[0], 2);
    assert_capacity_exact(&value, 32, 32);
    for mut holder in holders {
        end_session(&mut holder);
    }
    let after = capacity_settled(daemon.address, 1);
    assert_capacity_exact(&after, 1, 32);
    assert!(
        !fs::read_to_string(&daemon.stderr)
            .unwrap_or_default()
            .contains("RetainedFailure {"),
        "a failed connection was retained"
    );
}

#[test]
fn thirty_two_concurrent_commits_are_all_served_at_the_limit() {
    let daemon = start_ready("accept-commits", 60_000);
    let address = daemon.address;
    let holders: Vec<Connection> = (0..LIMIT).map(|_| hello_ready(address)).collect();
    let gate = Arc::new((Mutex::new((0usize, false)), Condvar::new()));
    let mut workers = Vec::new();
    for (index, mut connection) in holders.into_iter().enumerate() {
        let gate = gate.clone();
        workers.push(thread::spawn(move || {
            let mut seed = [0u8; 32];
            seed[0] = index as u8 + 1;
            connection
                .send
                .send(
                    &Call {
                        id: 2,
                        request: Request::Mount {
                            workspace: WorkspaceId::from_authority(seed).unwrap(),
                            branch: BranchId::from_authority([55; 16]),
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
                Reply::Bound { token, .. } => token,
                other => panic!("workspace {index} bind failed: {other:?}"),
            };
            {
                let (lock, ready) = &*gate;
                let mut state = lock.lock().unwrap_or_else(|p| p.into_inner());
                state.0 += 1;
                ready.notify_all();
                while !state.1 {
                    state = ready.wait(state).unwrap_or_else(|p| p.into_inner());
                }
            }
            connection
                .send
                .send(
                    &Call {
                        id: 3,
                        request: Request::Commit(CommitControl {
                            caller: None,
                            token,
                            force: false,
                            message: None,
                            expected: None,
                        }),
                    }
                    .encode()
                    .unwrap(),
                )
                .unwrap();
            match Answer::decode(connection.receive.receive().unwrap())
                .unwrap()
                .reply
            {
                Reply::Committed(CommitOutcome::UpToDate { .. }) => {}
                other => panic!("workspace {index} commit refused: {other:?}"),
            }
            end_session(&mut connection);
        }));
    }
    {
        let (lock, ready) = &*gate;
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut state = lock.lock().unwrap_or_else(|p| p.into_inner());
        while state.0 < usize::from(LIMIT) {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                state.1 = true;
                ready.notify_all();
                panic!("only {} workspaces bound", state.0);
            }
            state = ready
                .wait_timeout(state, left)
                .unwrap_or_else(|p| p.into_inner())
                .0;
        }
        state.1 = true;
        ready.notify_all();
    }
    for worker in workers {
        worker.join().unwrap();
    }
    let after = capacity_settled(address, 1);
    assert_capacity_exact(&after, 1, 32);
}

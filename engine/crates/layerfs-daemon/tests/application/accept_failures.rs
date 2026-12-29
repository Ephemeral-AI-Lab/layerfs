//! #211 regression coverage for the daemon's accept loop: running out of
//! descriptors is an ordinary runtime condition, not the daemon's end.
//!
//! The real `layerfs-daemon` executable starts under a low `RLIMIT_NOFILE`
//! with an installed Store. The test holds idle control connections until the
//! daemon cannot admit another, so its `accept` fails with `EMFILE` while a
//! Workspace is bound (and, on the platform's NFS route, mounted): the daemon
//! logs one rate-limited line, stays up, answers control calls again once
//! descriptors are free, and the Workspace's content is unchanged.
//!
//! A control connection holds four descriptors, two while it waits for its
//! handshake. Which ones the daemon holds on its own decide whether
//! connections can take its last free descriptor: a run left with one is
//! repeated with one more descriptor allowed.

#![cfg(any(target_os = "linux", target_os = "macos"))]

use crate::lifetime::{self, Launched};
use layerfs_history::{BranchId, WorkspaceId};
use layerfs_protocol::{
    daemon::{
        Answer, Call, CapacityModel, DaemonPhase, HelloRequest, Reply, Request, WorkspaceToken,
        OPERATION,
    },
    duplex::{self, ChannelError, Connection},
    sdk::{SdkCall, SdkValue},
};
use lifetime::CLIENT_PRIVATE;
use nix::sys::resource::{setrlimit, Resource};
use std::{
    fs,
    net::{SocketAddr, TcpStream},
    os::unix::process::CommandExt,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    thread,
    time::{Duration, Instant},
};

/// Descriptors the daemon may open: a few of its own (its Store, the overlay
/// and its kernel serving), then four per control connection.
const DESCRIPTORS: u64 = 97;
/// Pool slots: more than the descriptors allow, so a connection the daemon
/// cannot admit is always the descriptors' doing.
const CONNECTIONS: u16 = 256;
/// The start of the line the daemon writes for an `accept` failure it passes over.
const PASSED: &str = "layerfs-daemon: accept failed (";
/// The change written through the mount and never committed.
#[cfg(target_os = "macos")]
const UNCOMMITTED: &str = "uncommitted content\n";

static NEXT: AtomicU64 = AtomicU64::new(1);

/// Starts the real executable, allowed at most `descriptors` open descriptors.
fn limited(descriptors: u64) -> Launched {
    let directory = lifetime::directory("descriptors");
    let mut setup = lifetime::ready_setup(&directory, &format!("descriptors-{descriptors}"));
    setup.limits.connections = CONNECTIONS;
    let mut command = lifetime::command(&directory, &setup, &[], false);
    // SAFETY: between fork and exec only `setrlimit`, one syscall, runs.
    unsafe {
        command.pre_exec(move || {
            setrlimit(Resource::RLIMIT_NOFILE, descriptors, descriptors)
                .map_err(std::io::Error::from)
        });
    }
    lifetime::started(command, directory, true)
}

/// One authenticated control connection, or why the daemon did not admit it.
fn open(address: SocketAddr, wait: Duration) -> Result<Connection, ChannelError> {
    let stream = TcpStream::connect_timeout(&address, Duration::from_secs(2)).unwrap();
    stream.set_read_timeout(Some(wait)).unwrap();
    stream.set_write_timeout(Some(wait)).unwrap();
    duplex::initiate(
        stream,
        &CLIENT_PRIVATE,
        duplex::public_key(&lifetime::SERVER_PRIVATE).unwrap(),
    )
}

/// One control call on an open connection, or the channel failure that ended it.
fn call(connection: &mut Connection, request: Request) -> Result<Reply, ChannelError> {
    let call = Call {
        id: NEXT.fetch_add(1, Ordering::Relaxed),
        request,
    };
    connection.send.send(&call.encode().unwrap())?;
    let bytes = connection.receive.receive()?;
    Ok(Answer::decode(bytes).unwrap().reply)
}

fn answer(connection: &mut Connection, request: Request) -> Reply {
    call(connection, request).unwrap()
}

/// An authenticated connection that reached its Hello reply and then holds
/// its slot idle, or why the daemon could not admit it whole.
fn idle(address: SocketAddr) -> Result<Connection, ChannelError> {
    let mut connection = open(address, Duration::from_secs(2))?;
    match call(
        &mut connection,
        Request::Hello(HelloRequest {
            expected_instance: None,
            wait_for_store: false,
        }),
    )? {
        Reply::Hello(status) => assert_eq!(status.phase, DaemonPhase::ControlReady),
        other => panic!("unexpected Hello reply: {other:?}"),
    }
    Ok(connection)
}

/// A fresh authenticated connection once the daemon admits one again.
fn served_again(address: SocketAddr) -> Connection {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match idle(address) {
            Ok(connection) => return connection,
            Err(_) if Instant::now() < deadline => thread::sleep(Duration::from_millis(20)),
            Err(error) => {
                panic!("no control connection was admitted once descriptors were free: {error:?}")
            }
        }
    }
}

/// Binds one Workspace.
fn bound(operator: &mut Connection) -> WorkspaceToken {
    match answer(
        operator,
        Request::Mount {
            workspace: WorkspaceId::from_authority([93; 32]).unwrap(),
            branch: BranchId::from_authority([55; 16]),
        },
    ) {
        Reply::Bound { token, .. } => token,
        other => panic!("unexpected Mount reply: {other:?}"),
    }
}

/// Has the daemon mount the Workspace with the host's own NFS client, then
/// writes a change that is never committed: the mount directory.
#[cfg(target_os = "macos")]
fn mount(operator: &mut Connection, token: WorkspaceToken) -> Option<PathBuf> {
    match answer(operator, Request::Attach(token)) {
        Reply::Ready(ready) => {
            let directory = PathBuf::from(&ready.directory);
            fs::write(directory.join("uncommitted.txt"), UNCOMMITTED).unwrap();
            Some(directory)
        }
        other => panic!("unexpected Attach reply: {other:?}"),
    }
}

#[cfg(not(target_os = "macos"))]
fn mount(_operator: &mut Connection, _token: WorkspaceToken) -> Option<PathBuf> {
    None
}

/// The mount's content after the daemon ran out of descriptors: the committed
/// base and the uncommitted change are whole, and the mount still takes a change.
#[cfg(target_os = "macos")]
fn content_unchanged(directory: &Path) {
    let committed = fs::read(directory.join("file")).expect("committed file through the mount");
    let expected: Vec<u8> = (0..crate::host::FILE_BYTES)
        .map(|n| (n % 251) as u8)
        .collect();
    assert_eq!(committed.len(), expected.len());
    if let Some(at) = committed.iter().zip(&expected).position(|(a, b)| a != b) {
        panic!(
            "committed file differed at byte {at}: got {}, expected {}",
            committed[at], expected[at]
        );
    }
    assert_eq!(
        fs::read_to_string(directory.join("uncommitted.txt")).unwrap(),
        UNCOMMITTED
    );
    fs::write(directory.join("later.txt"), b"written after\n").unwrap();
    assert_eq!(
        fs::read_to_string(directory.join("later.txt")).unwrap(),
        "written after\n"
    );
}

#[cfg(not(target_os = "macos"))]
fn content_unchanged(_directory: &Path) {}

/// The host's forced unmount of a mount whose daemon no longer serves it.
/// Right after its daemon ended, the host's NFS client can keep the unmount
/// waiting for seconds; past the wait the mount stays and is named.
#[cfg(target_os = "macos")]
fn forced(directory: &Path) {
    use std::process::Command;
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut child = Command::new("/sbin/umount")
        .arg("-f")
        .arg(directory)
        .spawn()
        .expect("spawn umount");
    while matches!(child.try_wait(), Ok(None)) && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(20));
    }
    let ended = child.try_wait().unwrap().is_some();
    let _ = child.kill();
    let _ = child.wait();
    if !ended {
        eprintln!(
            "the mount at {} outlived its daemon; remove it with: /sbin/umount -f {}",
            directory.display(),
            directory.display()
        );
    }
}

#[cfg(not(target_os = "macos"))]
fn forced(_directory: &Path) {}

/// One launched daemon, the control connection that drives it and the
/// Workspace it mounted. A mount never outlives its daemon.
struct Session {
    daemon: Launched,
    operator: Connection,
    token: WorkspaceToken,
    mounted: Option<PathBuf>,
}

impl Session {
    /// The daemon's lines about an `accept` failure it passed over.
    fn passed(&self) -> Vec<String> {
        fs::read_to_string(&self.daemon.stderr)
            .unwrap_or_default()
            .lines()
            .filter(|line| line.starts_with(PASSED))
            .map(str::to_owned)
            .collect()
    }

    /// Ends the test with the daemon's log when the daemon ended.
    fn running(&mut self) {
        if let Some(status) = self.daemon.child.try_wait().unwrap() {
            panic!(
                "the daemon ended ({status}) while a connection had no descriptor; log:\n{}",
                fs::read_to_string(&self.daemon.stderr).unwrap_or_default()
            );
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if let Some(directory) = &self.mounted {
            let closed = matches!(
                call(&mut self.operator, Request::RevokeForUnmount(self.token)),
                Ok(Reply::Revoked(token, ticket)) if matches!(
                    call(&mut self.operator, Request::DetachRevoked(token, ticket)),
                    Ok(Reply::ForceUnmounted(_) | Reply::UnmountPending(_, _))
                )
            );
            if !closed {
                forced(directory);
            }
        }
    }
}

/// Runs one daemon out of descriptors while a Workspace is bound, and whether
/// its `accept` failed there.
fn accept_failed(descriptors: u64) -> bool {
    let daemon = limited(descriptors);
    let address = daemon.address.expect("listening");
    let mut operator = idle(address).expect("the first control connection is admitted");
    let token = bound(&mut operator);
    let mounted = mount(&mut operator, token);
    let mut session = Session {
        daemon,
        operator,
        token,
        mounted,
    };

    // Idle control connections, four descriptors each, until the daemon
    // cannot admit a whole one.
    let mut held = Vec::new();
    for _ in 0..CONNECTIONS {
        match idle(address) {
            Ok(connection) => held.push(connection),
            Err(_) => break,
        }
    }
    // A connection that never speaks holds two: the first takes what is
    // left, and the next `accept` has none. (macOS closes a connection its
    // `accept` could not take; Linux keeps it queued for a later one.)
    let mut silent = Vec::new();
    let mut failed = false;
    for _ in 0..3 {
        let connect = TcpStream::connect_timeout(&address, Duration::from_secs(2));
        if connect.is_err() {
            // A daemon that ended is reaped a moment after its last caller
            // saw it go.
            let gone = Instant::now() + Duration::from_secs(2);
            while session.daemon.child.try_wait().unwrap().is_none() && Instant::now() < gone {
                thread::sleep(Duration::from_millis(10));
            }
        }
        session.running();
        silent.push(connect.unwrap());
        let deadline = Instant::now() + Duration::from_millis(300);
        while session.passed().is_empty() && Instant::now() < deadline {
            session.running();
            thread::sleep(Duration::from_millis(10));
        }
        if !session.passed().is_empty() {
            failed = true;
            break;
        }
    }
    if !failed {
        return false;
    }

    // Failures of the same kind in the next ten seconds add no line.
    for _ in 0..3 {
        drop(TcpStream::connect_timeout(&address, Duration::from_secs(2)).unwrap());
    }
    thread::sleep(Duration::from_millis(200));
    session.running();
    let lines = session.passed();
    assert_eq!(
        lines.len(),
        1,
        "{}",
        fs::read_to_string(&session.daemon.stderr).unwrap()
    );
    assert!(
        lines[0].starts_with("layerfs-daemon: accept failed (EMFILE: "),
        "{lines:?}"
    );
    assert!(lines[0].ends_with("); still serving"), "{lines:?}");

    // Descriptors free again: control calls are answered, no slot was lost,
    // and the Workspace is where it was.
    drop(silent);
    drop(held);
    let mut again = served_again(address);
    assert!(matches!(
        answer(&mut again, Request::Status(session.token)),
        Reply::Status(_)
    ));
    // Only `session.operator` and `again` remain open once the dropped
    // workers observe EOF and finish.
    let expected_running = 2;
    let expected_vacant = i64::from(CONNECTIONS) - expected_running;
    let deadline = Instant::now() + Duration::from_secs(5);
    let model = loop {
        let model = match answer(
            &mut again,
            Request::Sdk(SdkCall {
                method: OPERATION.to_owned(),
                args: SdkValue::Null,
            }),
        ) {
            Reply::Sdk(value) => CapacityModel::parse(&value),
            other => panic!("unexpected capacity reply: {other:?}"),
        };
        if (model.admission.pool_running == expected_running
            && model.admission.pool_vacant == expected_vacant
            && model.admission.reserved_running == 0
            && model.admission.reserved_vacant == 1)
            || Instant::now() >= deadline
        {
            break model;
        }
        thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(model.admission.pool_running, expected_running);
    assert_eq!(model.admission.pool_vacant, expected_vacant);
    assert_eq!(model.admission.reserved_running, 0);
    assert_eq!(model.admission.reserved_vacant, 1);
    if let Some(directory) = &session.mounted {
        content_unchanged(directory);
        let Reply::Revoked(token, ticket) = answer(
            &mut session.operator,
            Request::RevokeForUnmount(session.token),
        ) else {
            panic!("revocation failed");
        };
        assert!(matches!(
            answer(&mut session.operator, Request::DetachRevoked(token, ticket)),
            Reply::ForceUnmounted(_) | Reply::UnmountPending(_, _)
        ));
        session.mounted = None;
    }
    true
}

#[test]
fn out_of_descriptors_the_daemon_keeps_serving_and_its_workspace() {
    let failed = [DESCRIPTORS, DESCRIPTORS + 1]
        .into_iter()
        .any(accept_failed);
    assert!(failed, "no `accept` failed in either run");
}

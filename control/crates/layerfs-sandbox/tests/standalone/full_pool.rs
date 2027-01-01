//! A daemon whose ordinary control slots are all taken, as separate caller
//! processes meet it: a call waits its turn, inside its own time limit, and
//! is then served whole; one that gets no turn is refused as not attempted.
//!
//! The daemon keeps one reserved slot beside its ordinary ones. It serves
//! one request of the recovery set and is then closed, so a caller must
//! never take it for an ordinary connection: 16 `workspace commit` at once
//! did, and 1 to 8 of them ended "the request was sent; its outcome is not
//! known" at their second request, with nothing done for them.
//!
//! The daemon is the actual executable with an installed Store. Each `Dial`
//! stands for one caller process.
#![cfg(target_os = "linux")]
#[path = "../support/by_id.rs"]
mod by_id;
#[path = "../support/daemon_binary.rs"]
mod daemon_binary;
#[allow(dead_code)]
#[path = "../../../../../engine/crates/layerfs-daemon/tests/support/install/host.rs"]
mod support;
use by_id::ById as _;
use layerfs_history::{CommitOutcome, WorkspaceId};
use layerfs_protocol::daemon::{HelloRequest, Reply, Request, WorkspaceToken, OPERATION};
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use layerfs_protocol::{
    duplex,
    provision::daemon_setup::{DaemonLimits, DaemonSetup},
    DaemonStore, KernelRoute,
};
use layerfs_sandbox::backend::confined::mounts;
use layerfs_sandbox::internal::{workspace, Control};
use layerfs_sandbox::route::daemon::channel::operator;
use layerfs_sandbox::route::daemon::channel::pool::{Controls, Dial};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read};
use std::net::{SocketAddr, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

/// The daemon's ordinary slots; the reserved one is beside them.
const SLOTS: u16 = 2;
/// How long a caller that is to get its turn may wait for it.
const WAIT: Duration = Duration::from_secs(20);
/// How long a caller that is to get none waits.
const SHORT: Duration = Duration::from_millis(300);

struct Process(Child, Option<PathBuf>);
impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
        // Even a lost Attach reply must not leave the fixture mounted.
        if let Some(home) = &self.1 {
            for mount in mounts().unwrap_or_default().into_iter().rev() {
                if mount.point.starts_with(home) && mount.fs.starts_with("fuse") {
                    let _ = nix::mount::umount2(&mount.point, nix::mount::MntFlags::MNT_DETACH);
                }
            }
        }
    }
}

/// A ready daemon with one Workspace bound and every ordinary slot free.
struct Daemon {
    process: Process,
    fixture: support::Fixture,
    dial: Dial,
    token: WorkspaceToken,
}

impl Daemon {
    fn start(label: &str) -> Self {
        Self::launch(label, SLOTS, KernelRoute::Nfs)
    }

    fn launch(label: &str, slots: u16, route: KernelRoute) -> Self {
        let fixture = support::Fixture::new(label, None);
        fs::set_permissions(&fixture.directory, fs::Permissions::from_mode(0o700)).unwrap();
        let store_path = PathBuf::from(&fixture.project.manifest.locator);
        fs::copy(&fixture.project.store.path, &store_path).unwrap();
        fs::set_permissions(&store_path, fs::Permissions::from_mode(0o600)).unwrap();
        let mut manifest = fixture.project.manifest.clone();
        manifest.daemon_sqlite = Some("3.50.4".to_owned());
        let within = |name: &str| fixture.directory.join(name).to_str().unwrap().to_owned();
        let setup = DaemonSetup {
            listen: "127.0.0.1:0".into(),
            private_key: support::SERVER_PRIVATE,
            control_peer: duplex::public_key(&support::CLIENT_PRIVATE).unwrap(),
            route,
            overlay: within("overlay/overlay.sqlite"),
            mounts: within("mounts"),
            command_uid: 65534,
            command_gid: 65534,
            limits: DaemonLimits {
                connections: slots,
                handshake_ms: 5_000,
                cache_bytes: 1024 * 1024,
                namespaces: if route == KernelRoute::Fuse { 1 } else { 8 },
                pager_kib: 1024,
                serial_low_water: 0,
            },
            store: DaemonStore::Sqlite {
                locator: manifest.locator.clone(),
                install: Some(manifest),
            },
            idle_exit: None,
        };
        let config = fixture.directory.join("daemon.config");
        fs::write(&config, setup.encode().unwrap()).unwrap();
        fs::set_permissions(&config, fs::Permissions::from_mode(0o600)).unwrap();
        let log = File::create(fixture.directory.join("daemon.stderr")).unwrap();
        let mut command = Command::new(daemon_binary::path());
        command
            .arg("--config")
            .arg(&config)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::from(log));
        if route == KernelRoute::Nfs {
            command
                .env("LAYERFS_NFS_MOUNT", "/usr/bin/true")
                .env("LAYERFS_NFS_FORCE", "/usr/bin/true");
        }
        let mut process = Process(
            command.spawn().unwrap(),
            (route == KernelRoute::Fuse).then(|| fixture.directory.join("mounts")),
        );
        let stdout = process.0.stdout.take().unwrap();
        let (send, receive) = mpsc::sync_channel(1);
        thread::spawn(move || {
            let mut line = String::new();
            let read = BufReader::new(stdout.take(256)).read_line(&mut line);
            let _ = send.send(read.map(|_| line));
        });
        let line = receive.recv_timeout(Duration::from_secs(10));
        let endpoint: SocketAddr = (line.unwrap().unwrap())
            .strip_prefix("LAYERFS_DAEMON_LISTEN ")
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let stream = TcpStream::connect_timeout(&endpoint, Duration::from_secs(5)).unwrap();
        let peer = duplex::public_key(&support::SERVER_PRIVATE).unwrap();
        let channel =
            duplex::initiate(support::socket(stream), &support::CLIENT_PRIVATE, peer).unwrap();
        let mut control = Control::new(channel);
        let ready = control.call(Request::Hello(HelloRequest {
            expected_instance: None,
            wait_for_store: false,
        }));
        let Reply::Hello(status) = ready.unwrap() else {
            panic!("no Hello answer");
        };
        let id = WorkspaceId::from_authority([88; 32]).unwrap();
        let bound = workspace(&mut control)
            .bind(id, fixture.project.branch.branch.id)
            .unwrap();
        end(control);
        Self {
            process,
            fixture,
            dial: Dial {
                endpoint,
                secret: support::CLIENT_PRIVATE,
                peer,
                instance: status.instance,
            },
            token: bound.token,
        }
    }

    /// One connection on each ordinary slot, each served once so that it is
    /// known to be an ordinary one.
    fn fill(&self) -> Vec<Control> {
        (0..SLOTS)
            .map(|_| {
                let mut control = self.dial.open_waiting(WAIT).unwrap();
                for _ in 0..2 {
                    workspace(&mut control).status(self.token).unwrap();
                }
                control
            })
            .collect()
    }

    fn stop(self) {
        drop(self.process);
        self.fixture.cleanup();
    }
}

fn end(mut control: Control) {
    assert_eq!(
        control.call(Request::EndSession).unwrap(),
        Reply::SessionEnded
    );
}

/// What one `workspace commit` process asks of the daemon: the status of a
/// Workspace on record, twice, then its Commit.
fn commit(control: &mut Control, token: WorkspaceToken) -> CommitOutcome {
    for _ in 0..2 {
        workspace(control).status(token).unwrap();
    }
    workspace(control).commit(token).unwrap()
}

/// Refused for want of a slot, nothing attempted and a later call safe.
fn not_attempted(refusal: &SdkRefusal) {
    assert_eq!(refusal.code, "Capacity", "{refusal:?}");
    assert!(refusal.detail.get_bool("retryable"), "{refusal:?}");
    assert!(!refusal.detail.get_bool("attempted"), "{refusal:?}");
    let admission = refusal.detail.get_text("admission");
    assert_eq!(admission, Some("no-pool-slot"), "{refusal:?}");
    assert!(
        refusal.message.contains("not admitted"),
        "{}",
        refusal.message
    );
}

#[test]
fn a_caller_waits_for_an_ordinary_slot_and_is_then_served_whole() {
    let daemon = Daemon::start("full-pool-waits");
    let mut held = daemon.fill();
    let (dial, token) = (daemon.dial.clone(), daemon.token);
    let (sent, admitted) = mpsc::channel();
    let caller = thread::spawn(move || {
        let mut control = dial.open_waiting(WAIT).unwrap();
        sent.send(()).unwrap();
        let outcome = commit(&mut control, token);
        end(control);
        outcome
    });
    // its turn has not come while both ordinary slots are taken
    let early = admitted.recv_timeout(SHORT);
    end(held.pop().unwrap());
    let outcome = caller.join().expect("the caller is served whole");
    assert!(matches!(outcome, CommitOutcome::UpToDate { .. }));
    assert_eq!(early, Err(mpsc::RecvTimeoutError::Timeout));
    drop(held);
    daemon.stop();
}

#[test]
#[ignore = "load: tools/run_tests.py load"]
fn many_callers_at_once_are_all_served() {
    let daemon = Daemon::start("full-pool-many");
    let start = std::sync::Arc::new(std::sync::Barrier::new(12));
    let callers: Vec<_> = (0..12)
        .map(|_| {
            let (dial, token, start) = (daemon.dial.clone(), daemon.token, start.clone());
            thread::spawn(move || {
                start.wait();
                let mut control = dial.open_waiting(WAIT).unwrap();
                for _ in 0..8 {
                    workspace(&mut control).status(token).unwrap();
                }
                end(control);
            })
        })
        .collect();
    let failed = (callers.into_iter())
        .filter_map(|caller| caller.join().err())
        .count();
    assert_eq!(failed, 0, "of 12 callers");
    daemon.stop();
}

#[test]
fn a_caller_whose_turn_does_not_come_is_refused_as_not_attempted() {
    let daemon = Daemon::start("full-pool-refused");
    let held = daemon.fill();
    let started = Instant::now();
    let refusal = (daemon.dial.open_waiting(SHORT).err()).expect("no ordinary slot is free");
    not_attempted(&refusal);
    let waited = started.elapsed();
    assert!(waited >= SHORT, "{waited:?}");
    assert!(waited < SHORT + Duration::from_secs(3), "{waited:?}");
    drop(held);
    daemon.stop();
}

/// A process that holds a connection takes turns on it instead of adding
/// the reserved slot's to its pool.
#[test]
fn a_process_that_holds_a_connection_takes_turns_on_it() {
    let daemon = Daemon::start("full-pool-turns");
    let mut held = daemon.fill();
    let controls = Controls::new(held.pop().unwrap(), daemon.dial.clone());
    let mut lent = controls.lend_within(SHORT).unwrap();
    let busy = (controls.lend_within(SHORT).err()).expect("its one connection is lent");
    assert_eq!(busy.code, "Busy", "{busy:?}");
    assert!(busy.message.contains("nothing was attempted"), "{busy:?}");
    commit(&mut lent, daemon.token);
    drop(lent);
    for _ in 0..2 {
        let mut lent = controls.lend_within(SHORT).unwrap();
        commit(&mut lent, daemon.token);
    }
    drop((held, controls));
    daemon.stop();
}

/// The reserved slot still does what it is for: the capacity read, one
/// bounded request, is answered while every ordinary slot is taken.
#[test]
fn the_capacity_read_is_answered_on_the_reserved_slot() {
    let daemon = Daemon::start("full-pool-recovery");
    let held = daemon.fill();
    let (mut control, fence) = daemon.dial.open_within(WAIT).unwrap();
    let model = operator::call(&mut control, OPERATION, SdkValue::Null).unwrap();
    let running = model.get_int("open");
    assert_eq!(running, Some(i64::from(SLOTS)), "{model:?}");
    drop((fence, control, held));
    daemon.stop();
}

/// The daemon dies while a caller waits: refused at once, not at the end of
/// its wait, and as nothing it sent.
#[test]
fn a_daemon_that_dies_ends_the_wait() {
    let mut daemon = Daemon::start("full-pool-dies");
    let held = daemon.fill();
    let dial = daemon.dial.clone();
    let caller = thread::spawn(move || {
        let refusal = dial.open_waiting(WAIT).err().expect("nothing is served");
        (refusal, Instant::now())
    });
    thread::sleep(SHORT);
    let _ = daemon.process.0.kill();
    let _ = daemon.process.0.wait();
    let died = Instant::now();
    let (refusal, ended) = caller.join().unwrap();
    assert!(!refusal.detail.get_bool("attempted"), "{refusal:?}");
    assert!(ended.saturating_duration_since(died) < Duration::from_secs(5));
    drop(held);
    daemon.stop();
}

/// Ends the busy threads of a scope however it is left: a panic too.
struct Ends<'a>(&'a AtomicBool);
impl Drop for Ends<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Relaxed);
    }
}

#[test]
fn recovery_reaches_revocation_while_pool_and_daemon_are_full() {
    saturated_recovery("full-pool-revoke", KernelRoute::Nfs);
}

fn mounted_at(path: &str) -> bool {
    mounts().unwrap().iter().any(|m| m.point == Path::new(path))
}

#[test]
fn recovery_detaches_live_fuse_while_pool_and_daemon_are_full() {
    // The daemon restricts access to its device. Never use the host's.
    if !nix::unistd::Uid::effective().is_root() || !support::private_fuse() {
        eprintln!("NOT_RUN: needs root and a private /dev/fuse: run_tests.py default --mount");
        return;
    }
    support::shared_control();
    saturated_recovery("full-pool-fuse", KernelRoute::Fuse);
}

fn saturated_recovery(label: &str, route: KernelRoute) {
    use layerfs_protocol::daemon::ControlCode;
    use layerfs_sandbox::lifecycle::serve::DAEMON_CONNECTIONS;
    use layerfs_sandbox::route::daemon::channel::pool::CONNECTIONS;

    let daemon = Daemon::launch(label, DAEMON_CONNECTIONS, route);
    let token = daemon.token;
    let controls = Controls::new(None, daemon.dial.clone());
    let directory = (route == KernelRoute::Fuse).then(|| {
        let mut lease = controls.lend().unwrap();
        let ready = workspace(&mut lease)
            .status(token)
            .unwrap()
            .kernel
            .and_then(|k| k.ready)
            .expect("mounted at Mount time");
        assert!(mounted_at(&ready.directory));
        let file = Path::new(&ready.directory).join("dirty.txt");
        fs::write(&file, b"discard me").unwrap();
        assert_eq!(fs::read(file).unwrap(), b"discard me");
        ready.directory
    });
    let mut lent: Vec<_> = (0..CONNECTIONS).map(|_| controls.lend().unwrap()).collect();
    let held: Vec<_> = (CONNECTIONS..usize::from(DAEMON_CONNECTIONS))
        .map(|_| daemon.dial.open_waiting(WAIT).unwrap())
        .collect();
    let busy = controls.lend_within(SHORT).err().unwrap();
    assert_eq!(busy.code, "Busy");

    // A competing recovery caller gets a before-effect refusal.
    let (mut probe, fence) = daemon.dial.open_within(WAIT).unwrap();
    let busy = controls
        .dial()
        .recovery(SHORT, |_| panic!("no reserved slot"))
        .unwrap_err();
    not_attempted(&busy);
    let model = operator::call(&mut probe, OPERATION, SdkValue::Null).unwrap();
    assert_eq!(model.get_int("open"), Some(32));
    assert_eq!(model.get_int("limit"), Some(32));
    // Only the daemon's close says that the slot is free again.
    assert!(probe.call(Request::EndSession).is_err());
    drop((probe, fence));

    if directory.is_none() {
        repeated_dials(&controls, token);
    }
    let ticket = controls
        .dial()
        .recovery(WAIT, |control| workspace(control).revoke_for_unmount(token))
        .unwrap()
        .unwrap();
    let reply = controls
        .dial()
        .recovery(WAIT, |control| {
            control.call(Request::DetachRevoked(token, ticket))
        })
        .unwrap()
        .unwrap();
    if let Some(directory) = directory {
        assert!(
            matches!(&reply, Reply::ForceUnmounted(done)
                if done.token == token && done.cleanup == layerfs_protocol::daemon::ForcedCleanup::Held),
            "{reply:?}"
        );
        assert!(!mounted_at(&directory), "still mounted: {directory}");

        // The reserved slot is reusable while all ordinary slots remain held.
        let deadline = Instant::now() + WAIT;
        loop {
            let status = controls
                .dial()
                .recovery(WAIT, |control| control.call(Request::Status(token)))
                .unwrap()
                .unwrap();
            match status {
                Reply::Refused(r) if r.code == ControlCode::Missing => break,
                Reply::Refused(r) if r.code == ControlCode::Busy => {}
                Reply::Status(s) if s.broken.is_some() => {}
                other => panic!("expected retirement after detach: {other:?}"),
            }
            assert!(Instant::now() < deadline, "cleanup did not finish");
            thread::yield_now();
        }
        // Reuse one client lease and the daemon's sole Workspace slot.
        drop(lent.pop().unwrap());
        let mut lease = controls.lend_within(WAIT).unwrap();
        let mut api = workspace(&mut lease);
        let next = api
            .bind(
                WorkspaceId::from_authority([89; 32]).unwrap(),
                daemon.fixture.project.branch.branch.id,
            )
            .unwrap();
        assert_ne!(next.token.namespace, token.namespace);
        assert_eq!(api.status(next.token).unwrap().token, next.token);
    } else {
        assert!(
            matches!(reply, Reply::ForceUnmounted(ref done) if done.token == token),
            "{reply:?}"
        );
    }
    drop((lent, held));
    daemon.stop();
}

fn repeated_dials(controls: &Controls, token: WorkspaceToken) {
    // An unmount asks for the slot twice, the second time at once. On busy
    // CPUs a daemon that closes first is seen with its slot still taken.
    let dialing = AtomicBool::new(true);
    let refused = thread::scope(|scope| {
        let _ends = Ends(&dialing);
        for _ in 0..thread::available_parallelism().unwrap().get() {
            scope.spawn(|| {
                while dialing.load(Ordering::Relaxed) {
                    std::hint::spin_loop();
                }
            });
        }
        let dial = || (controls.dial()).recovery(WAIT, |c| workspace(c).status(token));
        (0..100)
            .filter(|_| match dial() {
                Ok(status) => status.is_err(),
                Err(refusal) => {
                    not_attempted(&refusal);
                    true
                }
            })
            .count()
    });
    assert_eq!(refused, 0, "of 100 dials, each right after a close");
}

#[test]
fn abandoned_reserved_hello_cannot_hold_recovery_open() {
    let daemon = Daemon::start("full-pool-expire");
    let held = daemon.fill();
    let (mut probe, fence) = daemon.dial.open_within(WAIT).unwrap();
    thread::sleep(Duration::from_secs(6));
    assert!(probe.call(Request::Status(daemon.token)).is_err());
    let status = daemon
        .dial
        .recovery(WAIT, |control| workspace(control).status(daemon.token))
        .unwrap();
    status.unwrap();
    drop((probe, fence, held));
    daemon.stop();
}

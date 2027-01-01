//! Status and forced teardown while READ is parked inside the Store.
//! Staging, hook-free. The Store is composed from the public pieces
//! `open_store` composes, with each read session's pack persistence port
//! behind `support/store_gate.rs` and no object cache, so every base demand
//! reaches the provider. An external python3 process of the command identity
//! opens one base file while the gate is open and reads it when told to,
//! after the test armed the gate: the READ makes its one owner visit, takes
//! one reader and is held in that reader's provider call.
//!
//! Observed: the product's replies and stored custody, control Status, the
//! engine's maintained counts and point states through ordinary owner jobs,
//! the Store's read-admission counters, the gate's call counts, the mount
//! table and the caller's own answers. Nothing is timed. Product
//! expectations are collected and reported after the mount is gone.
#![cfg(target_os = "linux")]
use crate::fusectl;
use crate::installed;
use crate::mounted;
use crate::reclaim::kept;
#[allow(dead_code)]
#[path = "../support/gate/store.rs"]
mod store_gate;
use crate::mounted::MountWork;
use layerfs_daemon::{
    store::{Store, StoreReader},
    OwnerClient,
};
use layerfs_overlay::{KernelMount, KernelMountState, StoredCounts};
use layerfs_persistence::SqliteHandles;
use layerfs_protocol::daemon::{
    AbortDisposition, Activity, ReadyMount, Reply, Request, WorkspaceToken,
};
use layerfs_protocol::sdk::{SdkCall, SdkValue};
use layerfs_storage::{port::PackPersistence, ReservationBlocks, Storage};
use mounted::{mount_entry, Harness, COMMAND};
use std::{
    fmt::Debug,
    fs,
    io::{BufRead, BufReader, Write},
    os::unix::{fs::PermissionsExt, process::CommandExt},
    path::Path,
    process::{Child, ChildStdin, Command as Process, ExitStatus, Stdio},
    sync::{
        mpsc::{self, Receiver},
        Arc,
    },
    thread,
    time::{Duration, Instant},
};
use store_gate::{Gate, Gated};

/// Every bounded readiness or completion observation of the test.
const WAIT: Duration = Duration::from_secs(5);
/// Bounded indexed retirement after a complete drain.
const LONG: Duration = Duration::from_secs(10);
const FILE: &str = "cold/held.bin";
const BYTES: usize = 3000;
/// The errnos Linux gives a caller of an aborted connection.
const ABORTED: [&str; 2] = ["ENOTCONN", "ECONNABORTED"];

/// Opens the file its second argument names (with `O_DIRECT` in mode
/// `direct`), then answers one line for each `read` it is sent: the bytes
/// of one pread of the file's head in hex, or the errno of that call.
const CALLER: &str = r#"
import errno, os, sys
mode, path = sys.argv[1], sys.argv[2]
fd = os.open(path, os.O_RDONLY | (os.O_DIRECT if mode == "direct" else 0))
def say(text):
    os.write(1, (text + "\n").encode())
say("held")
while True:
    word = sys.stdin.readline().strip()
    if word != "read":
        break
    try:
        say("ok " + os.pread(fd, 4096, 0).hex())
    except OSError as error:
        say("errno %d %s" % (error.errno, errno.errorcode.get(error.errno, "?")))
say("bye")
sys.exit(0)
"#;

fn content() -> Vec<u8> {
    (0..BYTES).map(|n| (n * 31 + 7) as u8).collect()
}
fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut text = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        text.push(DIGITS[usize::from(byte >> 4)] as char);
        text.push(DIGITS[usize::from(byte & 15)] as char);
    }
    text
}
fn before(what: &str, wait: Duration, mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + wait;
    while !condition() {
        assert!(
            Instant::now() < deadline,
            "bounded observation expired: {what}"
        );
        thread::sleep(Duration::from_millis(2));
    }
}
fn within(what: &str, condition: impl FnMut() -> bool) {
    before(what, WAIT, condition)
}
/// A bounded description of an original value for an evidence line.
fn brief(value: &impl Debug) -> String {
    let mut text = format!("{value:?}");
    let mut end = text.len().min(700);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
    text
}
/// Product expectations that did not hold. Reported after every process is
/// reaped and every mount is gone, so a deviation leaves its whole evidence.
#[derive(Default)]
struct Checks(Vec<String>);
impl Checks {
    fn that(&mut self, holds: bool, what: impl FnOnce() -> String) {
        if !holds {
            let what = what();
            println!("STORE_READ_DEVIATION {what}");
            self.0.push(what);
        }
    }
    fn done(self, name: &str) {
        assert!(
            self.0.is_empty(),
            "{name}: {} product expectations did not hold: {:#?}",
            self.0.len(),
            self.0
        );
    }
}
/// Never leaves a kernel mount behind: if the test unwinds, one lazy
/// umount(8) launched and reaped by the test detaches what is still there.
struct Mounted(String);
impl Drop for Mounted {
    fn drop(&mut self) {
        if mount_entry(&self.0).is_some() {
            let done = Process::new("umount").arg("-l").arg(&self.0).output();
            println!(
                "STORE_READ_GUARD lazy umount of {} by the test: {:?}",
                self.0,
                done.map(|output| output.status)
            );
        }
    }
}
/// Releases the gate on every path, an unwinding test included, so that no
/// product worker stays held behind a failed assertion.
struct Open(Arc<Gate>);
impl Drop for Open {
    fn drop(&mut self) {
        self.0.release();
    }
}
/// The child's exit status, or `None` if it has not exited within `wait`.
fn exited(child: &mut Child, wait: Duration) -> Option<ExitStatus> {
    let deadline = Instant::now() + wait;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Some(status),
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(2)),
            _ => return None,
        }
    }
}
/// One `CALLER` process. Killed and reaped, bounded, on drop.
struct Caller {
    child: Option<Child>,
    input: Option<ChildStdin>,
    lines: Receiver<String>,
}
impl Caller {
    /// Returns once the descriptor is open.
    fn spawn(mode: &str, file: &Path) -> Self {
        let mut child = Process::new("python3")
            .arg("-c")
            .arg(CALLER)
            .arg(mode)
            .arg(file)
            .uid(COMMAND)
            .gid(COMMAND)
            .current_dir("/")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let input = child.stdin.take();
        let output = child.stdout.take().unwrap();
        let (send, lines) = mpsc::channel();
        // Ends at the pipe's end of file, which the process's exit or the
        // guard's kill brings; it waits for no other thread.
        thread::spawn(move || {
            for line in BufReader::new(output).lines() {
                let Ok(line) = line else { break };
                if send.send(line).is_err() {
                    break;
                }
            }
        });
        let mut caller = Self {
            child: Some(child),
            input,
            lines,
        };
        assert_eq!(caller.line(), "held");
        caller
    }
    fn line(&mut self) -> String {
        self.lines
            .recv_timeout(WAIT)
            .unwrap_or_else(|error| panic!("caller: no answer within {WAIT:?}: {error}"))
    }
    /// Sends `read` and does not wait for the answer.
    fn read(&mut self) {
        writeln!(self.input.as_mut().unwrap(), "read").unwrap();
    }
    fn silent(&self) -> bool {
        matches!(self.lines.try_recv(), Err(mpsc::TryRecvError::Empty))
    }
    /// Told to leave: the status it exited with by itself.
    fn leave(mut self) -> ExitStatus {
        writeln!(self.input.as_mut().unwrap(), "exit").unwrap();
        assert_eq!(self.line(), "bye");
        drop(self.input.take());
        let mut child = self.child.take().unwrap();
        exited(&mut child, WAIT).expect("the caller did not exit when told to")
    }
}
impl Drop for Caller {
    fn drop(&mut self) {
        drop(self.input.take());
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            if exited(&mut child, Duration::from_secs(3)).is_none() {
                println!("STORE_READ_GUARD caller {} is not reaped", child.id());
            }
        }
    }
}

fn job<T>(
    client: &OwnerClient,
    route: Route,
    command: impl FnOnce(
        &layerfs_store_service::OwnerClient,
        layerfs_vfs::Route,
    ) -> Result<T, layerfs_store_service::OwnerError>,
) -> T {
    command(client, route).unwrap_or_else(|error| panic!("{error:?}"))
}
/// The engine's retained kernel mount of this namespace, if one is attached.
fn engine_mount(client: &OwnerClient, route: Route) -> Option<KernelMount> {
    job(
        client,
        route,
        |job_client: &layerfs_store_service::OwnerClient, job_route| {
            job_client.call(
                job_route,
                layerfs_store_service::ServiceClass::General,
                None,
                |db| db.retained_kernel_mount(),
            )
        },
    )
}
fn mount_state(client: &OwnerClient, route: Route, mount: KernelMount) -> KernelMountState {
    job(
        client,
        route,
        |job_client: &layerfs_store_service::OwnerClient, job_route| {
            job_client.call(
                job_route,
                layerfs_store_service::ServiceClass::General,
                None,
                move |db| db.kernel_mount_state(mount),
            )
        },
    )
}
/// True once the namespace's file is gone.
fn cleanup(client: &OwnerClient, token: WorkspaceToken) -> bool {
    // The Workspace's own file can already be gone: the daemon roster
    // answers for the original namespace and incarnation.

    client
        .observe_cleanup(None, token.namespace, token.workspace.to_bytes())
        .unwrap_or_else(|error| panic!("{error:?}"))
}

/// Two consecutive observations with nothing received or admitted and no
/// request completed in between. A readiness wait before one attempt.
fn quiet(harness: &Harness, token: WorkspaceToken) {
    let mut last = None;
    within("connection quiescent", || {
        let now = harness.mount_work(token);
        let settled = now.active == 0 && last == Some(now.completed);
        last = Some(now.completed);
        thread::sleep(Duration::from_millis(10));
        settled
    });
}

/// One mounted Workspace over a gated Store, a helper Workspace bound beside
/// it for the engine's daemon-wide counts, and one caller with the base file
/// open, about to be held inside the Store read of its READ.
struct Staged {
    /// Dropped first: lets every held provider call go on.
    open: Open,
    caller: Caller,
    /// A lazy unmount of what an unwinding test left.
    _guard: Mounted,
    ready: ReadyMount,
    helper: WorkspaceToken,
    route: Route,
    mount: KernelMount,
    /// The unchanged helper Workspace counts.
    empty: StoredCounts,
    /// The same counts with the mount serving and the descriptor open.
    idle: StoredCounts,
    client: OwnerClient,
    gate: Arc<Gate>,
    store: Arc<Store>,
    harness: Harness,
    fixture: installed::Fixture,
}
impl Staged {
    fn new(label: &str, mode: &str) -> Self {
        Self::with_drain_wait(label, mode, mounted::DRAIN_WAIT)
    }
    fn with_drain_wait(label: &str, mode: &str, drain_wait: Duration) -> Self {
        fusectl::mount();
        let fixture = installed::Fixture::built(label, |source| {
            fs::create_dir(source.join("cold")).unwrap();
            fs::set_permissions(source.join("cold"), fs::Permissions::from_mode(0o755)).unwrap();
            fs::write(source.join(FILE), content()).unwrap();
            fs::set_permissions(source.join(FILE), fs::Permissions::from_mode(0o644)).unwrap();
            2
        });
        let config = || fixture.config.clone();
        let writer =
            SqliteHandles::open_writable(config(), installed::BINDING, installed::CURSOR).unwrap();
        let gate = Gate::new();
        let reader_config = fixture.config.clone();
        let reader_gate = gate.clone();
        let factory: layerfs_daemon::store::ReaderFactory = Arc::new(move |_| {
            let read = SqliteHandles::open_read_only(
                reader_config.clone(),
                installed::BINDING,
                installed::CURSOR,
            )
            .unwrap();
            let provider: Arc<dyn PackPersistence> = Arc::new(Gated {
                inner: read.storage,
                gate: reader_gate.clone(),
            });
            Ok(StoreReader::new(
                Storage::new(provider).unwrap(),
                Arc::new(read.history),
            ))
        });
        let control = factory(0).unwrap();
        let store = Arc::new(
            Store::new(
                writer.storage,
                Arc::new(writer.history),
                control,
                factory,
                0,
                ReservationBlocks::default(),
                16,
            )
            .unwrap(),
        );
        let harness = Harness::with_drain_wait(
            store.clone(),
            &fixture.directory,
            fixture.branch,
            drain_wait,
        );
        let client = harness.owner.client();
        let helper = harness.mount(1).token;
        let empty = harness.engine(helper);
        let ready = harness.mount(2);
        let guard = Mounted(ready.directory.clone());
        assert!(ready.receipt.abort_bound, "{:?}", ready.receipt);
        let route = harness
            .service
            .operation(ready.token)
            .unwrap()
            .workspace()
            .route();
        let caller = Caller::spawn(mode, &Path::new(&ready.directory).join(FILE));
        quiet(&harness, ready.token);
        let mount = engine_mount(&client, route).expect("attached engine mount");
        let idle = harness.engine(ready.token);
        assert_eq!(idle.namespaces, empty.namespaces);
        Self {
            open: Open(gate.clone()),
            caller,
            _guard: guard,
            ready,
            helper,
            route,
            mount,
            empty,
            idle,
            client,
            gate,
            store,
            harness,
            fixture,
        }
    }
    fn work(&self) -> MountWork {
        self.harness.mount_work(self.ready.token)
    }
    fn quiet(&self) {
        quiet(&self.harness, self.ready.token);
    }
    /// Arms the gate and has the caller read: returns once the READ is
    /// inside its Store read, holding one reader and nothing in the engine.
    fn hold(&mut self, name: &str, checks: &mut Checks) -> MountWork {
        let grants = self.store.read_work().requests;
        self.gate.arm();
        self.caller.read();
        within("the READ is inside its Store read", || {
            let now = self.work();
            self.gate.observe().holding == 1 && now.active == 1
        });
        let held = self.work();
        let rows = self.harness.engine(self.ready.token);
        let readers = (self.harness.try_local(self.ready.token)).map(|local| local.base_readers);
        println!(
            "{name} held: active={} gate={:?} reader_demands={}->{} engine_rows(idle={:?} held={rows:?}) base_readers={readers:?}",
            held.active,
            self.gate.observe(),
            grants,
            self.store.read_work().requests,
            self.idle
        );
        checks.that(rows == self.idle && readers == Some(0), || {
            format!(
                "{name}: the READ inside its Store read holds engine rows: {:?} -> {rows:?}, base_readers={readers:?}",
                self.idle
            )
        });
        held
    }
    /// The Workspace is neither revoked nor closed.
    fn live(&self) -> bool {
        engine_mount(&self.client, self.route) == Some(self.mount)
            && mount_state(&self.client, self.route, self.mount) == KernelMountState::Live
            && !self.client.state(self.route).unwrap().closed
    }
    fn intent_live(&self) -> bool {
        self.store
            .history()
            .gc_intents(
                layerfs_history::GcScopeKind::Branch,
                self.fixture.branch.as_slice(),
            )
            .unwrap()
            .into_iter()
            .any(|row| row.workspace == Some(self.ready.token.workspace.to_bytes()))
    }

    /// Detached, but the original reader must still prevent compaction and
    /// its generation must still occupy one of the daemon's namespace slots.
    fn retiring(&self, name: &str, checks: &mut Checks) {
        let token = self.ready.token;
        checks.that(self.gate.observe().holding == 1, || {
            format!("{name}: Store read was not held at detach")
        });
        checks.that(mount_entry(&self.ready.directory).is_none(), || {
            format!("{name}: mount row remained after detach")
        });
        checks.that(self.intent_live(), || {
            format!("{name}: mount intent released under a Store reader")
        });
        checks.that(!self.client.state(self.route).unwrap().closed, || {
            format!("{name}: overlay closed under a Store reader")
        });
        let service = &self.harness.service;
        checks.that(service.workspaces() == Some(2), || {
            format!("{name}: retiring generation no longer charged alongside the helper")
        });
        checks.that(service.operation(token).is_err(), || {
            format!("{name}: retiring generation still admitted work")
        });
        for method in [
            "backend.daemon.workspace.get_storage",
            "backend.daemon.workspace.list_changed",
        ] {
            let reply = service
                .execute_control(&Request::Sdk(SdkCall {
                    method: method.into(),
                    args: SdkValue::map([("path", SdkValue::text(self.ready.directory.clone()))]),
                }))
                .unwrap()
                .reply;
            checks.that(matches!(reply, Reply::SdkRefused(_)), || {
                format!("{name}: {method} selected a detached generation")
            });
        }
        checks.that(self.gate.observe().holding == 1, || {
            format!("{name}: Store read ended during retirement checks")
        });
    }

    /// After a complete teardown: the namespace reaches `Gone`, the engine's
    /// counts return to what they were before the Workspace existed, and
    /// every Store read call returned before now, with none made since.
    fn retired(&self, name: &str, checks: &mut Checks) {
        let calls = self.gate.observe();
        checks.that(
            calls.entered == calls.returned && (calls.holding, calls.expired) == (0, 0),
            || format!("{name}: Store read calls after the teardown: {calls:?}"),
        );
        before("cleanup state Gone", LONG, || {
            cleanup(&self.client, self.ready.token)
        });
        before(
            "retiring generation and Store protection released",
            LONG,
            || self.harness.service.workspaces() == Some(1) && !self.intent_live(),
        );
        let mut last = self.harness.engine(self.helper);
        before(
            "sibling Workspace counts remain at their baseline",
            LONG,
            || {
                last = self.harness.engine(self.helper);
                last == self.empty
            },
        );
        checks.that(self.gate.observe() == calls, || {
            format!(
                "{name}: a Store read after the Workspace was closed: {calls:?} -> {:?}",
                self.gate.observe()
            )
        });
    }
    /// Closes the helper and stops the assembly; no mount may remain.
    fn finish(self) {
        let Self {
            open,
            caller,
            _guard: guard,
            helper,
            store,
            harness,
            fixture,
            ..
        } = self;
        drop((open, caller, guard));
        let closed = harness.release(helper).unwrap();
        assert!(matches!(
            closed.reply,
            Reply::ForceUnmounted(ref done) if done.token == helper && done.commit == layerfs_protocol::daemon::CommitKnowledge::Absent
        ));
        drop(closed);
        harness.stop();
        drop(store);
        fixture.cleanup();
    }
}

/// A parked READ remains live and answers exactly before teardown.
#[test]
fn a_held_store_read_answers_before_teardown() {
    let name = "STORE-READ held";
    let mut checks = Checks::default();
    let _kept = kept();
    let mut staged = Staged::new("store-read-busy", "direct");
    let token = staged.ready.token;
    let held = staged.hold(name, &mut checks);

    for round in 0..20 {
        let status = staged.harness.status(token);
        let now = staged.work();
        checks.that(
            status.activity == Activity::Idle
                && staged.harness.mounted(token)
                && (now.active, now.terminal) == (1, held.terminal)
                && staged.gate.observe().holding == 1
                && mount_entry(&staged.ready.directory).is_some()
                && staged.caller.silent(),
            || format!("{name}: status observation {round} had an effect: {status:?} {now:?}"),
        );
    }
    checks.that(staged.live(), || {
        format!("{name}: the Workspace was revoked or closed under the reader")
    });
    staged.gate.release();
    let answer = staged.caller.line();
    checks.that(answer == format!("ok {}", hex(&content())), || {
        format!("{name}: the READ answered {answer:?}")
    });
    println!(
        "{name}: released: read_answer_exact={} bytes={BYTES}",
        answer == format!("ok {}", hex(&content()))
    );
    let exit = std::mem::replace(
        &mut staged.caller,
        Caller {
            child: None,
            input: None,
            lines: mpsc::channel().1,
        },
    )
    .leave();
    assert!(exit.success(), "{name}: the caller ended {exit:?}");
    staged.quiet();
    let done = staged.harness.unmount(&staged.ready);
    drop(done);
    staged.retired(name, &mut checks);
    println!("{name}: Unmounted; cleanup=Gone; engine counts equal the baseline");
    staged.finish();
    checks.done(name);
}

/// Force detaches and returns Held while a Store read is still running.
/// Release of the gate allows worker join, Close and retirement.
#[test]
fn force_beside_a_read_inside_its_store_read_detaches_and_hands_off_cleanup() {
    let name = "STORE-READ force";
    let mut checks = Checks::default();
    let window = Duration::from_millis(400);
    let _kept = kept();
    let mut staged = Staged::with_drain_wait("store-read-force", "direct", window);
    let token = staged.ready.token;
    let _held = staged.hold(name, &mut checks);

    let done = staged
        .harness
        .try_unmount(token)
        .unwrap_or_else(|other| panic!("{name}: {}", brief(&other)));
    let outcome = match &done.reply {
        Reply::ForceUnmounted(closed) if closed.token == token => closed.as_ref().clone(),
        other => panic!("{name}: unexpected force reply: {other:?}"),
    };
    checks.that(
        outcome.abort == AbortDisposition::Written
            && outcome.cleanup == layerfs_protocol::daemon::ForcedCleanup::Held,
        || format!("{name}: unexpected forced outcome: {outcome:?}"),
    );
    staged.retiring(name, &mut checks);
    // The blocked caller got the kernel's answer for an aborted connection.
    let answer = staged.caller.line();
    let errno = answer
        .strip_prefix("errno ")
        .and_then(|rest| rest.split(' ').nth(1));
    checks.that(errno.is_some_and(|errno| ABORTED.contains(&errno)), || {
        format!("{name}: the held READ's caller answered {answer:?}, not one of {ABORTED:?}")
    });
    let exit = std::mem::replace(
        &mut staged.caller,
        Caller {
            child: None,
            input: None,
            lines: mpsc::channel().1,
        },
    )
    .leave();
    assert!(exit.success(), "{name}: the caller ended {exit:?}");

    // Releasing the Store read allows the background cleanup thread to join
    // the worker and close the Workspace's reader pool token cleanly.
    staged.gate.release();
    within("Store read returned after release", || {
        // no longer held is not yet returned
        let calls = staged.gate.observe();
        calls.holding == 0 && calls.returned == calls.entered
    });
    drop(done);
    staged.retired(name, &mut checks);
    staged.finish();
    checks.done(name);
}

use layerfs_vfs::Route;

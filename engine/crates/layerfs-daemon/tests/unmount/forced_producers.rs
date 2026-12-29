//! Real kernel mounts: forced teardown against control producers and the
//! custody they leave (FP-32).
//!
//! Staging, hook-free, at the same public boundaries the R5 failure matrix
//! uses:
//!
//! - A Commit held before Save finish: `Service::execute` with a constructor
//!   closure that blocks on a bounded gate and then returns the bound root.
//! - A Commit held before publication and before its local install: the
//!   product control Commit over `support/history_gate.rs`, which holds the
//!   Commit thread on a chosen side of the real `commit_branch`.
//! - Unknown History custody: `support/history_boundary.rs`
//!   `LostAcknowledgement`, as case F3 of `mounted_commit_failures.rs`.
//!   External catalog boundary scope; not a kernel SQLite I/O failure.
//! - A known publication with an unattempted install: after the real
//!   publication a catalog wrapper reserves every free admission registration
//!   of the local owner and submits nothing, as case F4.
//! - Attempted work past the loops' exit: both Lifecycle credits of the lane
//!   are held by the test through the public owner client
//!   (`support/holds.rs`), so the releases that follow an answered append
//!   and read-back (the descriptor's close, the read sources) cannot be
//!   admitted. The write's reply ticket needs no owner job and is returned.
//!
//! A failed Commit's `Failure` is dropped before any Force: it can hold
//! Lifecycle completions, and the forced Revoke and Close do not wait for a
//! credit. The held-credit case is the one that keeps such a credit on
//! purpose.
//!
//! Every wait is bounded. A held Commit thread proceeds by itself when its
//! limit expires, and its hold is released by a guard on every path. Nothing
//! is timed. Not staged: a cold-read consumer held inside a provider read
//! (no hook-free hold exists), and the held-credit variant in which the
//! credits are returned inside the drain window.
//!
//! The safety rule of `support/fusectl.rs` binds this file: nothing here
//! writes under `/sys/fs/fuse/connections` or reads another connection.
#![cfg(target_os = "linux")]
use crate::fusectl;
#[allow(dead_code)]
#[path = "../support/gate/held_writer.rs"]
mod held_writer;
#[allow(dead_code)]
#[path = "../support/gate/history_boundary.rs"]
pub(super) mod history_boundary;
use crate::history_gate;
use crate::installed;
use crate::model;
use crate::mounted;
use crate::rig;
use history_boundary::{Boundary, ObservedHistory};
use history_gate::Point;
use layerfs_content::{filesystem::FilesystemRootId, ObjectId};
use layerfs_daemon::{
    bootstrap::open_store,
    store::{CommitError, CommitPhase, ReleasedOwner, Store, StoreReader},
    workspace::{Failure, Service, Success},
};
use layerfs_history::{CommitOutcome, HistoryCatalog, HistoryError, WorkspaceId};
use layerfs_overlay::CleanupState;
use layerfs_persistence::{PostgresHandles, PostgresSelection, SqliteHandles, StoreSelection};
use layerfs_protocol::daemon::{
    AbortDisposition, Activity, CommitKnowledge, ControlCode, DetachDisposition, ForcedCleanup,
    ForcedOutcome, MountWork, Reply, Request, TeardownCustody, WorkspaceToken,
};
use layerfs_storage::{port::PackPersistence, ReservationBlocks, Storage};
use model::{assert_same, Flat, Model};
use mounted::{mount_entry, Harness, COMMAND};
use rig::{base_tree, bash_in, host, passed, root};
use std::{
    cell::Cell,
    fmt::Debug,
    fs,
    io::Read,
    os::unix::process::CommandExt,
    path::Path,
    process::{Child, Command as Process, ExitStatus, Stdio},
    sync::{atomic::AtomicBool, Arc, Condvar, Mutex, MutexGuard},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

/// Every bounded readiness or completion observation of the test.
const WAIT: Duration = Duration::from_secs(5);
/// How long a held Commit thread stays held if nothing releases it.
const LIMIT: Duration = Duration::from_secs(20);
/// Ordinary changes of several kinds, run with the mount as the working
/// directory by a process nothing registered.
const CHANGES: &str = r#"
set -euo pipefail
umask 022
mkdir -p made/sub
printf 'created before the Commit\n' > made/new.txt
printf 'appended line\n' >> README.md
mv -T src/main.rs made/sub/main-moved.rs
ln -s ../new.txt made/sub/rel-link
rm -f spare/gone.txt
"#;
/// The file an external process writes while the mount must still serve.
const SERVED: &str = "served-meanwhile.txt";

fn within(what: &str, mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + WAIT;
    while !condition() {
        assert!(
            Instant::now() < deadline,
            "bounded observation expired: {what}"
        );
        thread::sleep(Duration::from_millis(2));
    }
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
/// Product expectations that did not hold. Reported after every hold is
/// released and every mount is gone, so a deviation leaves its whole evidence.
#[derive(Default)]
struct Checks(Vec<String>);
impl Checks {
    fn that(&mut self, holds: bool, what: impl FnOnce() -> String) {
        if !holds {
            let what = what();
            println!("FORCED_DEVIATION {what}");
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
                "FORCED_GUARD lazy umount of {} by the test: {:?}",
                self.0,
                done.map(|output| output.status)
            );
        }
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
/// A process that did not end within its bound: kill, then a bounded reap.
fn reap(child: &mut Child, what: &str) {
    let _ = child.kill();
    if exited(child, Duration::from_secs(3)).is_none() {
        println!(
            "FORCED_GUARD {what} (pid {}) was killed and is not reaped",
            child.id()
        );
    }
}
/// Real `bash -c` of the command identity with the mount as its working
/// directory, launched by plain exec and registered with nothing. Its exit
/// status and standard output, or `None` if it did not end within `WAIT`; it
/// is reaped either way.
fn bash(directory: &Path, script: &str) -> Option<(ExitStatus, Vec<u8>)> {
    let mut child = Process::new("bash")
        .args(["-c", script])
        .uid(COMMAND)
        .gid(COMMAND)
        .current_dir(directory)
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let Some(status) = exited(&mut child, WAIT) else {
        reap(&mut child, "bash");
        return None;
    };
    let mut output = Vec::new();
    child
        .stdout
        .take()
        .unwrap()
        .read_to_end(&mut output)
        .unwrap();
    Some((status, output))
}
/// This mount namespace's whole mount-table row of `directory`.
fn row(directory: &str) -> Option<String> {
    let table = fs::read_to_string("/proc/self/mountinfo").unwrap();
    table
        .lines()
        .rev()
        .find(|line| {
            line.split_once(" - ")
                .is_some_and(|(before, _)| before.split(' ').nth(4) == Some(directory))
        })
        .map(str::to_owned)
}

/// One installed Normal Store, opened once and kept open, and one real
/// kernel serving assembly over it: `Harness::new`, as `rig::Rig` uses it.
struct Fx {
    fixture: installed::Fixture,
    store: Arc<Store>,
    harness: Harness,
    fresh: Cell<u8>,
}
impl Fx {
    fn fixture(label: &str) -> installed::Fixture {
        installed::Fixture::built(label, |source| {
            base_tree(source);
            Model::host(source).1
        })
    }
    fn over(fixture: installed::Fixture, store: Arc<Store>) -> Self {
        let harness = Harness::new(store.clone(), &fixture.directory, fixture.branch);
        Self {
            fixture,
            store,
            harness,
            fresh: Cell::new(128),
        }
    }
    /// The Store as `rig::Rig` opens it.
    fn plain(label: &str) -> Self {
        Self::open_fixture(Self::fixture(label))
    }
    fn open_fixture(fixture: installed::Fixture) -> Self {
        let store = open_store(
            fixture.config.clone(),
            installed::BINDING,
            installed::CURSOR,
            2,
            2 * 1024 * 1024,
            ReservationBlocks::default(),
        )
        .unwrap();
        Self::over(fixture, store)
    }
    /// The same public pieces `open_store` composes, with the History port
    /// chosen by the caller around the real catalog: one writable session,
    /// two read-only sessions, one Store.
    fn wrapped(
        label: &str,
        history: impl FnOnce(Arc<SqliteHandles>, &Path) -> Arc<dyn HistoryCatalog>,
    ) -> Self {
        Self::wrapped_fixture(Self::fixture(label), history)
    }
    fn wrapped_fixture(
        fixture: installed::Fixture,
        history: impl FnOnce(Arc<SqliteHandles>, &Path) -> Arc<dyn HistoryCatalog>,
    ) -> Self {
        let config = || fixture.config.clone();
        let handles = Arc::new(
            SqliteHandles::open_writable(config(), installed::BINDING, installed::CURSOR).unwrap(),
        );
        let writer: Arc<dyn PackPersistence> = handles.storage.clone();
        let history = history(handles, &fixture.config.path);
        let reader_config = fixture.config.clone();
        let factory: layerfs_daemon::store::ReaderFactory = Arc::new(move |_| {
            let read = SqliteHandles::open_read_only(
                reader_config.clone(),
                installed::BINDING,
                installed::CURSOR,
            )
            .unwrap();
            Ok(StoreReader::new(
                Storage::new(read.storage).unwrap(),
                Arc::new(read.history),
            ))
        });
        let control = factory(0).unwrap();
        let store = Arc::new(
            Store::new(
                writer,
                history,
                control,
                factory,
                2 * 1024 * 1024,
                ReservationBlocks::default(),
                16,
            )
            .unwrap(),
        );
        Self::over(fixture, store)
    }
    fn status_work(&self, token: WorkspaceToken) -> MountWork {
        self.harness.status(token).kernel.unwrap().work.unwrap()
    }
    /// Two consecutive observations with nothing received or admitted and no
    /// request completed in between. A readiness wait before one attempt.
    fn quiet(&self, token: WorkspaceToken) {
        let mut last = None;
        within("connection quiescent", || {
            let now = self.status_work(token);
            let settled = now.active == 0 && last == Some(now.completed);
            last = Some(now.completed);
            thread::sleep(Duration::from_millis(10));
            settled
        });
    }
    /// The Branch's current root, which must be `root`, walked completely
    /// through a fresh bind of a new Workspace that is closed again. Reads
    /// the Store only: no mount and no Workspace of the test is consulted.
    fn published(&self, root: ObjectId) -> Flat {
        let tag = self.fresh.get();
        self.fresh.set(tag.checked_add(1).expect("fresh bind tags"));
        let bound = self
            .harness
            .service
            .execute_control(&Request::Mount {
                workspace: WorkspaceId::from_authority([tag; 32]).unwrap(),
                branch: self.harness.branch,
            })
            .unwrap();
        let token = match &bound.reply {
            Reply::Bound { token, binding } => {
                assert_eq!(
                    binding.effective_root, root,
                    "a fresh bind selects the published root"
                );
                *token
            }
            other => panic!("{other:?}"),
        };
        drop(bound);
        let operation = self.harness.service.operation(token).unwrap();
        let flat = model::canonical(operation.client(), root);
        assert!(operation.ports().failure().unwrap().is_none());
        drop(operation);
        let closed = self.harness.release(token).unwrap();
        assert_eq!(closed.reply, Reply::Unmounted(token));
        flat
    }
    /// `clean`: no mount and no retained session remains, so the serving
    /// assembly is stopped with its checks. Otherwise the registry still owns
    /// a retained session that nothing can settle; the kernel mount was
    /// detached by the test and the assembly is dropped with that custody.
    fn finish(self, clean: bool) {
        let Self {
            fixture,
            store,
            harness,
            ..
        } = self;
        if clean {
            harness.stop();
        } else {
            let Harness {
                owner,
                serving,
                service,
                ..
            } = harness;
            drop(service);
            drop(serving);
            owner.stop().unwrap();
        }
        println!(
            "FORCED_RIG store_opened=1 sealed=0 reopened=0 profile=Normal clean_stop={clean} handles_after_stop={}",
            Arc::strong_count(&store)
        );
        drop(store);
        fixture.cleanup();
    }
}
/// One read and one write by an ordinary external process: the base file's
/// bytes come back and the new file is served to this process too.
fn serves(mount: &Path, readme: &[u8], what: &str) -> Result<(), String> {
    let script = format!("set -eu; cat README.md; printf '{what}\\n' > {SERVED}");
    match bash(mount, &script) {
        Some((status, output)) if status.success() && output == readme => {}
        other => return Err(format!("read and write: {other:?}")),
    }
    match fs::read(mount.join(SERVED)) {
        Ok(bytes) if bytes == format!("{what}\n").as_bytes() => Ok(()),
        other => Err(format!("{SERVED}: {other:?}")),
    }
}
/// What one forced unmount ended as.
enum Ended {
    Unmounted(Box<ForcedOutcome>, Box<Success>),
    /// Stopped after an effect; the registry keeps the exact owner.
    Retained(Box<TeardownCustody>),
}
/// One forced terminal unmount, attempted once.
fn force(harness: &Harness, token: WorkspaceToken) -> Ended {
    let revoked = harness
        .service
        .execute_control(&Request::RevokeForUnmount(token))
        .unwrap();
    let Reply::Revoked(generation, ticket) = revoked.reply else {
        panic!("expected revocation");
    };
    assert_eq!(generation, token);
    match harness
        .service
        .execute_control(&Request::DetachRevoked(token, ticket))
    {
        Ok(done) => match &done.reply {
            Reply::ForceUnmounted(closed) => {
                assert_eq!(closed.token, token);
                Ended::Unmounted(Box::new(closed.outcome.clone()), Box::new(done))
            }
            other => panic!("forced unmount replied {other:?}"),
        },
        Err(Failure::Retained(custody)) => Ended::Retained(custody),
        Err(other) => panic!("forced unmount: {}", brief(&other)),
    }
}
/// A forced unmount that must complete; its receipt is printed.
fn forced(name: &str, harness: &Harness, token: WorkspaceToken) -> (ForcedOutcome, Box<Success>) {
    match force(harness, token) {
        Ended::Unmounted(outcome, done) => {
            println!("{name} outcome={outcome:?}");

            (*outcome, done)
        }
        Ended::Retained(custody) => panic!("{name}: the forced unmount stopped: {custody:?}"),
    }
}
/// The abort was written, the one detach succeeded and the drain is whole.
fn completed(outcome: &ForcedOutcome, done: &Success) -> bool {
    let work = outcome.work;
    outcome.facts.abort == AbortDisposition::Written
        && outcome.facts.detach == DetachDisposition::Detached
        && outcome.cleanup != ForcedCleanup::Unobserved
        && done.observation_failure.is_none()
        && (work.active, work.retained) == (0, 0)
        && work.loops_joined == work.loops_configured
}
/// Independent kernel observations of a completed teardown, and routing.
fn departed(
    harness: &Harness,
    directory: &str,
    connection: &fusectl::Connection,
    token: WorkspaceToken,
) {
    assert!(mount_entry(directory).is_none());
    assert!(!Path::new(directory).exists());
    within("own connection directory removed", || !connection.exists());
    for request in [Request::RevokeForUnmount(token), Request::Status(token)] {
        assert!(
            matches!(
                harness.service.execute_control(&request),
                Err(Failure::Rejected(ControlCode::Missing, _))
            ),
            "{request:?}"
        );
    }
}

#[derive(Default)]
struct GateState {
    entered: bool,
    released: bool,
    expired: bool,
}
/// One bounded hold of a constructor closure.
#[derive(Default)]
struct Gate {
    state: Mutex<GateState>,
    changed: Condvar,
}
impl Gate {
    fn lock(&self) -> MutexGuard<'_, GateState> {
        self.state.lock().unwrap_or_else(|error| error.into_inner())
    }
    /// Blocks the calling Commit thread until release or its own limit.
    fn hold(&self) {
        let mut state = self.lock();
        state.entered = true;
        self.changed.notify_all();
        let deadline = Instant::now() + LIMIT;
        while !state.released {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                state.expired = true;
                break;
            }
            state = self
                .changed
                .wait_timeout(state, remaining)
                .unwrap_or_else(|error| error.into_inner())
                .0;
        }
    }
    fn entered(&self, wait: Duration) -> bool {
        let deadline = Instant::now() + wait;
        let mut state = self.lock();
        while !state.entered {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return false;
            }
            state = self
                .changed
                .wait_timeout(state, remaining)
                .unwrap_or_else(|error| error.into_inner())
                .0;
        }
        true
    }
    fn release(&self) {
        self.lock().released = true;
        self.changed.notify_all();
    }
}
/// The test's side of a held Commit. Dropping it releases the Commit thread.
enum Hold {
    Constructor(Arc<Gate>),
    History(history_gate::Hold),
}
impl Hold {
    fn entered(&self) -> bool {
        match self {
            Self::Constructor(gate) => gate.entered(WAIT),
            Self::History(hold) => hold.entered(WAIT),
        }
    }
    fn release(&self) {
        match self {
            Self::Constructor(gate) => gate.release(),
            Self::History(hold) => hold.release(),
        }
    }
    /// True if the Commit thread left by its own limit, not by a release.
    fn expired(&self) -> bool {
        match self {
            Self::Constructor(gate) => gate.lock().expired,
            Self::History(hold) => hold.expired(),
        }
    }
}
impl Drop for Hold {
    fn drop(&mut self) {
        self.release();
    }
}
/// What a Commit thread reports: plain values, the original receipts dropped
/// on that thread.
struct Finished {
    /// The Commit's own reply, or its failure.
    outcome: Result<CommitOutcome, String>,
    /// The product constructor's receipt: reader, then owner, both released
    /// and nothing retained. Absent when a caller's constructor ran.
    released: Option<bool>,
}
/// One Commit on its own thread, attempted once. With a gate it runs a
/// caller constructor that is held before the Save finishes and then returns
/// the bound root; otherwise it is the product control Commit.
fn commit(
    service: Arc<Service>,
    token: WorkspaceToken,
    gate: Option<Arc<Gate>>,
) -> JoinHandle<Finished> {
    thread::spawn(move || {
        let request = Request::Commit(layerfs_protocol::daemon::CommitControl {
            caller: None,
            token,
            force: false,
            message: None,
            expected: None,
        });
        let result = match gate {
            Some(gate) => service.execute(&request, move |_, _, snapshot| {
                gate.hold();
                Ok(FilesystemRootId(snapshot.effective_root))
            }),
            None => service.execute_control(&request),
        };
        match result {
            Ok(done) => Finished {
                outcome: match &done.reply {
                    Reply::Committed(outcome) => Ok(outcome.clone()),
                    other => Err(format!("{other:?}")),
                },
                released: done
                    .commit
                    .as_ref()
                    .and_then(|commit| commit.namespace.as_ref())
                    .map(|namespace| {
                        !namespace.retained()
                            && namespace.released
                                == [ReleasedOwner::Reader, ReleasedOwner::Operation]
                            && namespace.release_error.is_none()
                            && namespace.release_error.is_none()
                            && namespace.custody.is_none()
                    }),
            },
            Err(failure) => Finished {
                outcome: Err(brief(&failure)),
                released: None,
            },
        }
    })
}

/// An admitted Commit keeps its capture, never its mount. The History
/// gates are inside an authorized dispatch, so either may publish late.
fn detach_while_a_commit_is_held(name: &'static str, label: &str, point: Option<Point>) {
    fusectl::mount();
    let (fx, hold, gate) = match point {
        None => {
            let gate = Arc::new(Gate::default());
            (
                Fx::plain(label),
                Hold::Constructor(gate.clone()),
                Some(gate),
            )
        }
        Some(point) => {
            let mut side = None;
            let fx = Fx::wrapped(label, |handles, _| {
                let (catalog, hold) = history_gate::gated(handles, point, LIMIT);
                side = Some(hold);
                Arc::new(catalog)
            });
            (fx, Hold::History(side.expect("gate")), None)
        }
    };
    check_detach(name, point, fx, hold, gate, None);
}

fn check_detach(
    name: &str,
    point: Option<Point>,
    fx: Fx,
    hold: Hold,
    gate: Option<Arc<Gate>>,
    postgres: Option<&PostgresSelection>,
) {
    let ready = fx.harness.mount(1);
    let _guard = Mounted(ready.directory.clone());
    let token = ready.token;
    assert!(ready.receipt.abort_bound, "{:?}", ready.receipt);
    let connection = fusectl::own(&ready);
    let mount = root(&ready).to_path_buf();
    // The product constructor commits real changes; the caller constructor
    // returns the bound root, so its mount is left unchanged before it.
    let tree = point.map(|_| {
        passed(
            &bash_in(COMMAND, &mount, CHANGES),
            "changes by externally launched bash",
        );
        host(&mount)
    });
    let readme = fs::read(mount.join("README.md")).unwrap();
    // An unchanged mount is answered before capture (#352 c04). Rewriting a
    // file with its own bytes gives the caller constructor a capture to hold.
    if point.is_none() {
        fs::write(mount.join("README.md"), &readme).unwrap();
    }
    fx.quiet(token);
    let bound = fx.harness.status(token);
    assert_eq!(bound.activity, Activity::Idle);
    assert!(row(&ready.directory).is_some());
    let running = commit(fx.harness.service.clone(), token, gate);
    assert!(hold.entered(), "{name}: the Commit did not reach its hold");
    let during = fx.harness.status(token);
    assert_eq!(during.activity, Activity::Committing);
    serves(&mount, &readme, "during the hold").unwrap();
    let (outcome, done) = forced(name, &fx.harness, token);
    assert_eq!(fx.harness.service.workspaces(), Some(1));
    assert!(!hold.expired() && !running.is_finished());
    assert!(completed(&outcome, &done));
    assert_eq!(outcome.cleanup, ForcedCleanup::Held);
    assert_eq!(outcome.facts.commit, CommitKnowledge::Unknown);
    assert!(row(&ready.directory).is_none());
    assert!(fx.harness.service.operation(token).is_err());
    drop(done);
    hold.release();
    within("the Commit ended after its release", || {
        running.is_finished()
    });
    let ended = running.join().expect("the Commit thread");
    println!(
        "{name} commit_after_release: outcome={} constructor_owners_released={:?}",
        brief(&ended.outcome),
        ended.released
    );
    departed(&fx.harness, &ready.directory, &connection, token);
    let observed = match postgres {
        Some(selection) => {
            PostgresHandles::open_read_only(selection, installed::BINDING, installed::CURSOR)
                .unwrap()
                .history
                .branch_snapshot(fx.harness.branch)
        }
        None => SqliteHandles::open_read_only(
            fx.fixture.config.clone(),
            installed::BINDING,
            installed::CURSOR,
        )
        .unwrap()
        .history
        .branch_snapshot(fx.harness.branch),
    }
    .unwrap()
    .unwrap();
    if let Some(tree) = tree {
        let published = fx.published(observed.effective_root);
        assert_same(&tree, &published, name);
        assert!(!published.contains_key(SERVED.as_bytes()));
        if let Ok(CommitOutcome::Committed { record, .. }) = ended.outcome {
            assert_eq!(record.root, observed.effective_root);
            assert_eq!(record.parent, bound.binding.branch.head_commit);
        }
    } else {
        assert_eq!(
            observed.branch.head_commit,
            bound.binding.branch.head_commit
        );
    }
    drop(hold);
    fx.finish(true);
}

#[test]
fn fp32_force_detaches_while_a_commit_is_held_before_save_finish() {
    detach_while_a_commit_is_held("FP-32 before Save finish", "fp32-construct", None);
}

#[test]
fn fp32_force_detaches_while_a_commit_is_held_before_publication() {
    detach_while_a_commit_is_held(
        "FP-32 before publication",
        "fp32-publication",
        Some(Point::BeforePublication),
    );
}

#[test]
fn fp32_force_detaches_while_a_commit_is_held_before_its_local_install() {
    detach_while_a_commit_is_held(
        "FP-32 before install",
        "fp32-install",
        Some(Point::BeforeInstall),
    );
}

/// Crash the process that owns the Store, overlay and FUSE service. The
/// parent never opens the child's overlay or resumes its Workspace.
#[test]
fn daemon_death_after_detach_preserves_only_published_changes() {
    check_detached_death(None);
}

fn check_detached_death(postgres_url: Option<&str>) {
    use layerfs_persistence::CompactRequest;
    use std::os::unix::process::ExitStatusExt;

    const CHILD: &str = "LAYERFS_TEST_DETACHED_COMMIT_POINT";
    if let Ok(stage) = std::env::var(CHILD) {
        let point = match stage.as_str() {
            "before" => Point::BeforePublication,
            "after" => Point::BeforeInstall,
            _ => panic!("unexpected stage"),
        };
        let (fx, hold) = if let Some(url) = postgres_url {
            let schema = std::env::var("LAYERFS_TEST_DEATH_SCHEMA").unwrap();
            let selection = PostgresSelection::new(url, &schema);
            let handles =
                PostgresHandles::open_writable(&selection, installed::BINDING, installed::CURSOR)
                    .unwrap();
            let fixture = installed::Fixture::new(0, "pg-death-child");
            postgres::gated_fixture(fixture, &selection, handles, point)
        } else {
            let mut fixture = Fx::fixture("death-child");
            fixture.config.path = std::env::temp_dir().join("store/store.sqlite");
            let mut side = None;
            let fx = Fx::wrapped_fixture(fixture, |handles, _| {
                let (catalog, hold) = history_gate::gated(handles, point, LIMIT);
                side = Some(hold);
                Arc::new(catalog)
            });
            (fx, side.unwrap())
        };
        let (case, _guard) = Custody::start(fx);
        let harness = &case.fx.harness;
        let running = commit(harness.service.clone(), case.token, None);
        assert!(hold.entered(WAIT));
        let (outcome, done) = forced(&stage, harness, case.token);
        assert!(completed(&outcome, &done));
        assert_eq!(outcome.facts.commit, CommitKnowledge::Unknown);
        assert!(row(&case.directory).is_none());
        assert!(!running.is_finished() && !hold.expired());
        fs::write(std::env::temp_dir().join("detached"), []).unwrap();
        thread::sleep(WAIT);
        panic!("parent did not kill the detached service");
    }

    for stage in ["before", "after"] {
        let mut command = Process::new(std::env::current_exe().unwrap());
        let (fixture, pg) = if let Some(url) = postgres_url {
            let (fixture, selection, handles) =
                postgres::pg_fixture(url, &format!("death_{stage}"));
            drop(handles);
            command.env("LAYERFS_TEST_DEATH_SCHEMA", &selection.schema);
            (fixture, Some(selection))
        } else {
            (Fx::fixture("death-parent"), None)
        };
        let mut child = command
            .args([
                "--exact",
                std::thread::current().name().unwrap(),
                "--nocapture",
            ])
            .env(CHILD, stage)
            .env("TMPDIR", &fixture.directory)
            .spawn()
            .unwrap();
        let marker = fixture.directory.join("detached");
        within("service detached with Commit held", || {
            assert!(child.try_wait().unwrap().is_none());
            marker.exists()
        });
        let compact = |op| {
            SqliteHandles::open_writable(
                fixture.config.clone(),
                installed::BINDING,
                installed::CURSOR,
            )
            .unwrap()
            .compact(&CompactRequest {
                op_id: [op; 16],
                ..CompactRequest::default()
            })
        };
        // SQLite must refuse a swap while the old file is still open.
        // A PostgreSQL session fences the swap only during publication.
        let live = pg.is_none().then(|| compact(50));
        child.kill().unwrap();
        assert_eq!(child.wait().unwrap().signal(), Some(9));
        let fx = if let Some(selection) = pg {
            let handles =
                PostgresHandles::open_writable(&selection, installed::BINDING, installed::CURSOR)
                    .unwrap();
            let result = handles.compact(&CompactRequest {
                op_id: [51; 16],
                ..CompactRequest::default()
            });
            handles.close();
            result.unwrap();
            let store = open_store(
                StoreSelection::Postgres(selection),
                installed::BINDING,
                installed::CURSOR,
                2,
                2 * 1024 * 1024,
                ReservationBlocks::default(),
            )
            .unwrap();
            Fx::over(fixture, store)
        } else {
            let live = live.unwrap();
            assert!(
                matches!(
                    live,
                    Err(HistoryError::Busy
                        | HistoryError::Conflict("Store sidecar remains after seal"))
                ),
                "{live:?}"
            );
            compact(51).unwrap();
            Fx::open_fixture(fixture)
        };
        let ready = fx.harness.mount(2);
        let guard = Mounted(ready.directory.clone());
        let mount = root(&ready);
        let model = fx.fixture.directory.join("expected");
        fs::create_dir(&model).unwrap();
        base_tree(&model);
        if stage == "after" {
            let changed = Process::new("bash")
                .current_dir(&model)
                .args(["-c", CHANGES])
                .output()
                .unwrap();
            passed(&changed, "published tree");
        }
        let mut expected = host(&model);
        let mut actual = host(mount);
        // Independent model construction and kernel writes use different clocks.
        for node in expected.values_mut().chain(actual.values_mut()) {
            node.mtime = (0, 0);
        }
        assert_same(&expected, &actual, stage);
        fx.harness.unmount(&ready);
        drop(guard);
        fx.finish(true);
    }
}

/// What a custody case has when its Commit is about to be attempted.
struct Custody {
    fx: Fx,
    token: WorkspaceToken,
    directory: String,
    connection: fusectl::Connection,
}
impl Custody {
    /// The mount's guard is returned second so that it is dropped first.
    fn start(fx: Fx) -> (Self, Mounted) {
        let ready = fx.harness.mount(1);
        let guard = Mounted(ready.directory.clone());
        assert!(ready.receipt.abort_bound, "{:?}", ready.receipt);
        let connection = fusectl::own(&ready);
        let mount = root(&ready);
        passed(
            &bash_in(COMMAND, mount, CHANGES),
            "changes by externally launched bash",
        );
        fx.quiet(ready.token);
        assert_eq!(fx.harness.status(ready.token).activity, Activity::Idle);
        (
            Self {
                fx,
                token: ready.token,
                directory: ready.directory,
                connection,
            },
            guard,
        )
    }
    /// The closed namespace's cleanup state, asked of the engine by the test.
    fn cleanup(&self) -> String {
        let client = self.fx.harness.owner.client();
        let state = client
            .observe_cleanup(None, self.token.namespace, self.token.workspace.to_bytes())
            .unwrap();
        format!("{state:?}")
    }
}

#[test]
fn publication_before_retry_revoke_survives_fuse_detach() {
    published_retry(false);
}

#[test]
fn publication_between_retry_exchanges_survives_fuse_detach() {
    published_retry(true);
}

fn published_retry(stage_first: bool) {
    use std::os::unix::fs::PermissionsExt;

    struct RestorePath(String);
    impl Drop for RestorePath {
        fn drop(&mut self) {
            std::env::set_var("PATH", &self.0);
        }
    }

    let fixture = Fx::fixture(if stage_first {
        "late-retry-staged"
    } else {
        "late-retry-before"
    });
    let handles = Arc::new(
        SqliteHandles::open_writable(
            fixture.config.clone(),
            installed::BINDING,
            installed::CURSOR,
        )
        .unwrap(),
    );
    let writer: Arc<dyn PackPersistence> = handles.storage.clone();
    let (catalog, hold) = history_gate::gated(handles, Point::BeforeInstall, LIMIT);
    let history: Arc<dyn HistoryCatalog> = Arc::new(catalog);
    let reader_config = fixture.config.clone();
    let factory: layerfs_daemon::store::ReaderFactory = Arc::new(move |_| {
        let read = SqliteHandles::open_read_only(
            reader_config.clone(),
            installed::BINDING,
            installed::CURSOR,
        )
        .unwrap();
        Ok(StoreReader::new(
            Storage::new(read.storage).unwrap(),
            Arc::new(read.history),
        ))
    });
    let control = factory(0).unwrap();
    let store = Arc::new(
        Store::new(
            writer,
            history,
            control,
            factory,
            2 * 1024 * 1024,
            ReservationBlocks::default(),
            16,
        )
        .unwrap(),
    );

    let bin_dir = fixture.directory.join("helper-bin");
    fs::create_dir(&bin_dir).unwrap();
    let marker = fixture.directory.join("fail-detach.flag");
    let helper = bin_dir.join("fusermount3");
    let script = format!(
        "#!/bin/sh\nif [ -e \"{}\" ]; then\n  for a in \"$@\"; do\n    if [ \"$a\" = \"-uz\" ] || [ \"$a\" = \"-u\" ]; then\n      echo \"fusermount3: simulated detach failure\" >&2\n      exit 1\n    fi\n  done\nfi\nexec /usr/bin/fusermount3 \"$@\"\n",
        marker.display()
    );
    fs::write(&helper, script).unwrap();
    fs::set_permissions(&helper, fs::Permissions::from_mode(0o755)).unwrap();

    let restore_path = RestorePath(std::env::var("PATH").unwrap_or_default());
    std::env::set_var("PATH", format!("{}:{}", bin_dir.display(), restore_path.0));

    let harness = Harness::with_mounting(
        store.clone(),
        &fixture.directory,
        fixture.branch,
        (
            nix::unistd::Uid::effective().as_raw(),
            nix::unistd::Gid::effective().as_raw(),
        ),
        layerfs_fuse::mount::Mounting::User,
    );
    let ready = harness.mount(1);
    let _guard = Mounted(ready.directory.clone());
    let token = ready.token;
    fs::write(root(&ready).join("retry-publish.txt"), b"published").unwrap();
    fs::write(&marker, b"1").unwrap();

    let hold = Hold::History(hold);
    let running = commit(harness.service.clone(), token, None);
    assert!(hold.entered());

    let call = |req| harness.service.execute_control(&req).unwrap().reply;
    assert_eq!(
        call(Request::RevokeForUnmount(token)),
        Reply::Revoked(token, 1)
    );
    let first = harness
        .service
        .execute_control(&Request::DetachRevoked(token, 1));
    fs::remove_file(&marker).unwrap();
    assert!(
        matches!(
            &first,
            Err(Failure::Kernel(k))
                if k.code == ControlCode::Failed && k.phase == "unmount:still_mounted"
        ),
        "expected unmount:still_mounted on first detach, got {first:?}"
    );
    assert_eq!(
        harness.status(token).broken.as_deref(),
        Some(layerfs_protocol::daemon::DETACH_RETRYABLE)
    );

    let revoke = || {
        assert_eq!(
            call(Request::RevokeForUnmount(token)),
            Reply::Revoked(token, 2)
        )
    };
    if stage_first {
        revoke();
    }
    assert!(!hold.expired() && !running.is_finished());
    hold.release();
    running.join().unwrap();
    let published = harness.status(token).published.expect("known publication");
    if !stage_first {
        revoke();
    }
    let Reply::ForceUnmounted(done) = call(Request::DetachRevoked(token, 2)) else {
        panic!("expected a detached receipt");
    };
    assert_eq!(done.outcome.facts.detach, DetachDisposition::Detached);
    within("retry cleanup", || harness.service.workspaces() == Some(0));
    assert!(mount_entry(&ready.directory).is_none());
    assert!(!Path::new(&ready.directory).exists());
    assert!(matches!(
        harness.service.execute_control(&Request::Status(token)),
        Err(Failure::Rejected(ControlCode::Missing, _))
    ));
    drop(restore_path);
    harness.stop();
    drop(store);
    fixture.cleanup();
    assert_eq!(
        done.outcome.facts.commit,
        CommitKnowledge::Published(Box::new(published))
    );
}

/// The broken mount can be forced without changing an unknown result.
#[test]
fn fp32_force_of_a_broken_mount_preserves_unknown_publication() {
    let name = "FP-32 unknown custody";
    fusectl::mount();
    let (case, _guard) = Custody::start(Fx::wrapped("fp32-unknown", |handles, database| {
        Arc::new(ObservedHistory {
            handles,
            database: database.to_path_buf(),
            boundary: Boundary::LostAcknowledgement,
            once: AtomicBool::new(true),
        })
    }));
    let (fx, token) = (&case.fx, case.token);
    let mut checks = Checks::default();
    let bound = fx.harness.status(token);
    let failure = match fx.harness.try_commit(token) {
        Err(Failure::Commit(failure)) => failure,
        other => panic!("{name}: staging: {}", brief(&other)),
    };
    println!(
        "{name} staged: phase={:?} error={} published={:?} locally_settled={}",
        failure.phase,
        brief(&failure.error),
        failure.published,
        failure.locally_settled
    );
    assert!(
        matches!(
            failure.error,
            CommitError::History(HistoryError::UnknownOutcome)
        ) && failure.phase == CommitPhase::Publish
            && failure.published.is_none()
            && !failure.locally_settled,
        "{name}: staging"
    );
    let candidate = failure.intent.as_ref().map(|intent| intent.candidate_root);
    // Dropped before any Force: a kept failure can hold Lifecycle credits.
    drop(failure);
    fx.quiet(token);
    let kept = fx.harness.status(token);
    assert_eq!(kept.activity, Activity::Uncertain);
    assert!(kept.published.is_none());
    assert!(kept.broken.is_some());
    let (outcome, done) = forced(name, &fx.harness, token);
    checks.that(
        completed(&outcome, &done)
            && outcome.facts.commit == CommitKnowledge::Unknown
            && outcome.cleanup == ForcedCleanup::Held,
        || format!("{name}: Force on broken mount: {outcome:?}"),
    );
    drop(done);
    let backing = fx
        .fixture
        .directory
        .join(format!("{}.sqlite", token.namespace));
    within(
        "closed namespace released after unknown publication",
        || fx.harness.service.workspaces() == Some(0) && !backing.try_exists().unwrap(),
    );
    departed(&fx.harness, &case.directory, &case.connection, token);
    // The Force reply above observed the closed namespace Held while its
    // connection was open. After relinquishment the closed backing is disposed;
    // the original unknown Commit result remains retained independently.
    let engine = case.cleanup();
    checks.that(engine == format!("{:?}", CleanupState::Gone), || {
        format!("{name}: the engine reports the closed namespace {engine}")
    });
    // The receipt is not settled by a read: an independent session of the
    // Store sees the candidate published, and the receipt still says Unknown.
    let observer = SqliteHandles::open_read_only(
        fx.fixture.config.clone(),
        installed::BINDING,
        installed::CURSOR,
    )
    .unwrap();
    let observed = observer
        .history
        .branch_snapshot(fx.harness.branch)
        .unwrap()
        .unwrap();
    drop(observer);
    assert!(
        Some(observed.effective_root) == candidate
            && observed.effective_root != bound.binding.effective_root,
        "{name}: staging: the lost acknowledgement's publication happened"
    );
    println!(
        "{name} broken: force=ForceUnmounted abort={:?} detach={:?} commit={:?} cleanup={:?} fenced={} engine_cleanup_state={engine} independent_session_root=candidate receipt_settled_by_read=false mount_row=None token=Missing deviations={}",
        outcome.facts.abort,
        outcome.facts.detach,
        outcome.facts.commit,
        outcome.cleanup,
        outcome.facts.fenced,
        checks.0.len()
    );
    case.fx.finish(true);
    checks.done(name);
}

#[path = "forced_postgres.rs"]
mod postgres;

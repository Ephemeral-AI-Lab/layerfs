//! A Workspace Commit answers before the overlay reclamation its releases
//! ready (owner approval, 2026-11-07): the captured generation's retired
//! rows stay queued after `commit_captured`, `BoundWorkspace::reclaim` (the
//! daemon calls it after the answer) or the next job of the Workspace hands
//! them to the overlay's reclaim thread, and close deletes what is still
//! queued with the file. No call pays for that queue: the thread drains it,
//! and a mutation helps only once the thread has fallen far behind.
//! Counted from the owner's maintenance totals; nothing is timed.
use crate::live;
use crate::support;

use layerfs_content::filesystem::PathName;
use layerfs_history::{BranchId, CommitOutcome, HistoryName, LayerStackId, WorkspaceId};
use layerfs_overlay::OverlayError;
use layerfs_protocol::sdk::SdkValue;
use layerfs_store_service::store::{
    BindRequest, BoundWorkspace, CommitError, CommitFailure, CommitOptions, CommitPhase,
};
use layerfs_store_service::{MaintenanceHold, OwnerError, OwnerWork, ServiceClass};
use layerfs_vfs::{Operation, Outcome, Position, Time, ViewStat};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

const WRITE: usize = 128 * 1024;
/// Eight writes: 32 dense rows of 32 KiB in the captured generation.
const SMALL: usize = 8;
/// 1,024 such rows, and one maintenance step drops one of them.
const LARGE: usize = 256;
/// Dense rows one write fills.
const ROWS: u64 = 4;

/// Bounded wait for something the reclaim thread does.
fn until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while !done() {
        assert!(Instant::now() < deadline, "{what}");
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// Binds Workspace `id` on the lane.
fn bound(fixture: &support::Fixture, id: u8) -> BoundWorkspace {
    fixture
        .service
        .store
        .bind(
            fixture.owner.client(),
            BindRequest {
                workspace: WorkspaceId::from_authority([id; 32]).unwrap(),
                branch: BranchId::named(
                    LayerStackId::from_authority([23; 16]),
                    &HistoryName::new("lane").unwrap(),
                ),
            },
        )
        .unwrap()
        .workspace
}

/// One base source and view for `change`, released after it; each mutation's
/// reply is recorded as the daemon's kernel route records it.
fn mutate(
    workspace: &BoundWorkspace,
    request: u64,
    change: impl FnOnce(u64, &dyn Fn(Operation) -> Option<ViewStat>),
) {
    let operation = workspace.operation().unwrap();
    let route = operation.workspace().route();
    let source = operation
        .overlay()
        .acquire_base_source(route, request)
        .unwrap();
    let view = operation.workspace().view_for_source(source).unwrap();
    let apply = |op: Operation| {
        let applied = operation
            .workspace()
            .mutate(
                operation.overlay(),
                operation.ports(),
                &view,
                op,
                Time {
                    seconds: 123,
                    nanoseconds: 0,
                },
            )
            .unwrap();
        let Outcome::Applied { publication, stat } = applied else {
            panic!("Workspace mutation: {applied:?}");
        };
        operation.overlay().reply_attempted(publication).unwrap();
        stat
    };
    change(view.root_serial(), &apply);
    drop(view);
    operation
        .overlay()
        .release_base_source(route, source)
        .unwrap();
}

/// Creates `name` in the root and returns its serial.
fn create(apply: &dyn Fn(Operation) -> Option<ViewStat>, parent: u64, name: &str) -> u64 {
    apply(Operation::Create {
        parent,
        name: PathName::new(name).unwrap(),
        mode: 0o644,
    })
    .expect("created")
    .serial
}

/// Binds Workspace `id` on the lane, writes a new file `new<id>.bin` of
/// `writes` windows and commits it. Returns the bound Workspace and the
/// file's bytes.
fn committed_of(fixture: &support::Fixture, id: u8, writes: usize) -> (BoundWorkspace, Vec<u8>) {
    let workspace = bound(fixture, id);
    // Text lines of eight bytes, so a read can check them by line number.
    let bytes = (0..writes * WRITE / 8)
        .flat_map(|line| format!("{line:07}\n").into_bytes())
        .collect::<Vec<_>>();
    mutate(&workspace, 9001, |root, apply| {
        let serial = create(apply, root, &format!("new{id}.bin"));
        for (index, piece) in bytes.chunks(WRITE).enumerate() {
            apply(Operation::Write {
                serial,
                position: Position::At((index * WRITE) as u64),
                data: piece.to_vec().into(),
            });
        }
    });
    let committed = workspace
        .commit_captured(&CommitOptions {
            caller: None,
            force: false,
            message: Some("new file".into()),
            expected: None,
            writeback: false,
        })
        .unwrap_or_else(|failure| panic!("Workspace Commit: {failure:?}"));
    assert!(matches!(
        committed.history,
        Some(CommitOutcome::Committed { .. })
    ));
    let held = committed.namespace.as_ref().expect("captured construction");
    assert!(!held.retained(), "reader and operation owner released");
    (workspace, bytes)
}

fn committed(fixture: &support::Fixture, id: u8) -> (BoundWorkspace, Vec<u8>) {
    committed_of(fixture, id, SMALL)
}

fn fixture(label: &str) -> support::Fixture {
    let fixture = support::Fixture::new(label, |source| {
        std::fs::write(source.join("keep.txt"), b"kept").unwrap();
        1
    });
    fixture.fork("lane");
    fixture
}

/// The owner's counters: no job, so reading them hands nothing over.
fn work(fixture: &support::Fixture) -> OwnerWork {
    fixture.owner.client().diagnostics().unwrap()
}

/// (maintenance jobs, maintenance rows) of every Workspace of the owner.
fn maintenance(fixture: &support::Fixture) -> (u64, u64) {
    let work = work(fixture);
    (work.maintenance_jobs, work.maintenance_rows)
}

/// Waits until the reclaim thread has nothing queued for the Workspace. The
/// observation is itself a job, so it would hand a queue over: call it only
/// where something already did.
fn drained(workspace: &BoundWorkspace) {
    let operation = workspace.operation().unwrap();
    until("the queue drains", || {
        operation
            .overlay()
            .resources()
            .unwrap()
            .counts
            .maintenance_targets
            == 0
    });
}

/// The reclaim thread held on another Workspace: a job of `other` keeps that
/// lock, and `other` is handed to the thread first, so it waits there and
/// serves no one else. Released, or dropped by a failing test.
///
/// A Commit's own jobs hand its Workspace over too, and the thread may still
/// have that turn ahead of it, or be about to run it. It would then take a
/// step the test counts as the next call's. So `other` first gets a queue of
/// several steps: the thread serves the Workspaces in turn, one step each, and
/// has passed all such turns once that queue is empty. They queue nothing
/// again: a Commit leaves its queue for the next job.
struct Pin {
    release: mpsc::Sender<()>,
    job: std::thread::JoinHandle<()>,
}

impl Pin {
    fn hold(fixture: &support::Fixture, other: &BoundWorkspace) -> Self {
        static PINS: AtomicU64 = AtomicU64::new(0);
        let pin = PINS.fetch_add(1, Ordering::Relaxed);
        churn(other, 9600 + pin, &format!("pin{pin}.bin"));
        drained(other);
        let (entered, inside) = mpsc::channel();
        let (release, released) = mpsc::channel::<()>();
        let client = fixture.owner.client();
        let route = other.route();
        let job = std::thread::spawn(move || {
            client
                .call(route, ServiceClass::General, None, move |_| {
                    entered.send(()).ok();
                    released.recv_timeout(Duration::from_secs(90)).ok();
                    Ok(())
                })
                .unwrap()
        });
        inside
            .recv_timeout(Duration::from_secs(30))
            .expect("the other Workspace's lock is held");
        other.reclaim().unwrap();
        Self { release, job }
    }

    fn release(self) {
        self.release.send(()).unwrap();
        self.job.join().unwrap();
    }
}

/// One Workspace's own totals: an observation, which waits on no other lock
/// and hands nothing over.
fn own(fixture: &support::Fixture, workspace: &BoundWorkspace) -> OwnerWork {
    fixture
        .owner
        .client()
        .workspace_client(workspace.route())
        .unwrap()
        .diagnostics()
        .unwrap()
}

/// Writes new file `name` of eight 128 KiB windows and truncates it: 32 rows
/// left for maintenance.
fn churn(workspace: &BoundWorkspace, request: u64, name: &str) {
    mutate(workspace, request, |root, apply| {
        let serial = create(apply, root, name);
        for index in 0..SMALL {
            apply(Operation::Write {
                serial,
                position: Position::At((index * WRITE) as u64),
                data: vec![3; WRITE].into(),
            });
        }
        apply(Operation::SetAttributes {
            serial,
            mode: None,
            mtime: None,
            size: Some(0),
        });
    });
}

#[test]
fn a_commit_answers_before_its_reclamation_and_the_idle_thread_drains_it_once() {
    std::env::set_var("TMPDIR", env!("CARGO_TARGET_TMPDIR"));
    let fixture = fixture("commit-reclaim");
    let before = maintenance(&fixture);
    let (workspace, bytes) = committed(&fixture, 71);
    let answered = maintenance(&fixture);
    // The 32 retired data rows are not dropped before the answer.
    assert!(
        answered.1 - before.1 < 32,
        "rows reclaimed before the answer: {}",
        answered.1 - before.1
    );
    // As the daemon does after the answer; no job follows, so the drain is
    // the reclaim thread's alone, with the Workspace idle.
    workspace.reclaim().unwrap();
    until("the idle drain", || {
        maintenance(&fixture).1 - answered.1 >= 32
    });
    drained(&workspace);
    assert_eq!(work(&fixture).maintenance_caller_jobs, 0);
    // Nothing is left queued: a second handover reclaims nothing. The thread
    // may still owe the one empty turn that tells it so.
    let reclaimed = maintenance(&fixture);
    workspace.reclaim().unwrap();
    std::thread::sleep(Duration::from_millis(20));
    let again = maintenance(&fixture);
    assert_eq!(again.1, reclaimed.1);
    assert!(again.0 <= reclaimed.0 + 1, "{again:?} after {reclaimed:?}");
    assert!(fixture
        .owner
        .client()
        .maintenance_failure()
        .unwrap()
        .is_none());
    // The committed file reads back after its overlay rows are gone: its
    // size, and lines deep inside it (line n holds n - 1).
    let read = fixture.call(
        "file.read",
        vec![
            ("branch", SdkValue::text("lane")),
            ("path", SdkValue::text("/new71.bin")),
            ("startLine", SdkValue::Int(100_000)),
            ("endLine", SdkValue::Int(100_002)),
        ],
    );
    assert_eq!(read.get_int("size"), Some(bytes.len() as i64));
    assert_eq!(read.get_text("text"), Some("0099999\n0100000\n0100001\n"));
    workspace.close().unwrap();
    fixture.cleanup();
}

/// The release of the captured reader is what frees a Commit's retired rows,
/// and it often changes memory only. The thread, handed the Workspace by the
/// install before it, still leaves them for later. The order is fixed: the
/// thread is held elsewhere until the release is done, then takes its turn
/// here before the one `other` asks for last.
#[test]
fn releasing_the_captured_reader_leaves_the_rows_it_frees_for_later() {
    std::env::set_var("TMPDIR", env!("CARGO_TARGET_TMPDIR"));
    let fixture = fixture("commit-release-reader");
    let other = bound(&fixture, 90);
    let workspace = bound(&fixture, 91);
    mutate(&workspace, 9700, |root, apply| {
        let serial = create(apply, root, "retired.bin");
        for index in 0..SMALL {
            apply(Operation::Write {
                serial,
                position: Position::At((index * WRITE) as u64),
                data: vec![5; WRITE].into(),
            });
        }
    });
    let (client, route) = (fixture.owner.client(), workspace.route());
    let capture = client.capture(route).unwrap();
    let reader = client
        .acquire_captured_reader(route, capture, 9701)
        .unwrap();
    let pin = Pin::hold(&fixture, &other);
    client
        .call(route, ServiceClass::General, None, move |db| {
            db.install(capture, capture.base_root)
        })
        .unwrap();
    client.release_captured_reader(route, reader).unwrap();
    let released = own(&fixture, &workspace).maintenance_rows;
    pin.release();
    churn(&other, 9702, "last.bin");
    drained(&other);
    assert_eq!(own(&fixture, &workspace).maintenance_rows, released);
    // As the daemon does after the answer. Observing the Workspace before the
    // thread gets there does not take that back.
    let pin = Pin::hold(&fixture, &other);
    workspace.reclaim().unwrap();
    client.observe_state(route).unwrap();
    pin.release();
    until("the rows go", || {
        own(&fixture, &workspace).maintenance_rows - released >= SMALL as u64 * ROWS
    });
    drained(&workspace);
    workspace.close().unwrap();
    other.close().unwrap();
    fixture.cleanup();
}

#[test]
fn the_next_job_hands_over_what_a_commit_left_queued_and_close_deletes_the_rest() {
    std::env::set_var("TMPDIR", env!("CARGO_TARGET_TMPDIR"));
    let fixture = fixture("commit-next-job");
    let (workspace, _) = committed(&fixture, 72);
    let answered = maintenance(&fixture);
    // Any later job of the Workspace hands the queue over at its end.
    let operation = workspace.operation().unwrap();
    operation
        .overlay()
        .state(operation.workspace().route())
        .unwrap();
    drop(operation);
    until("the handed-over drain", || {
        maintenance(&fixture).1 - answered.1 >= 32
    });
    drained(&workspace);
    workspace.close().unwrap();
    // A Workspace closed with its reclamation still queued: the file goes
    // as a whole, with no step run for it.
    let (queued, _) = committed(&fixture, 73);
    let left = maintenance(&fixture);
    let route = queued.route();
    let client = fixture.owner.client();
    let hold = client.hold_maintenance(route).unwrap();
    let owner = client.acquire_operation(route, 911).unwrap();
    let source = client.acquire_base_source(route, 912).unwrap();
    queued.revoke_publication();
    drop(hold);
    assert!(client.acquire_operation(route, 913).is_err());
    assert!(client.acquire_base_source(route, 914).is_err());
    let mutation = client.call(route, ServiceClass::Mutation, None, |_| Ok(()));
    assert!(matches!(mutation, Err(OwnerError::Unattempted { .. })));
    client.release_base_source(route, source).unwrap();
    client.release_operation(route, owner).unwrap();
    queued.reclaim().unwrap();
    queued.close().unwrap();
    assert_eq!(maintenance(&fixture), left);
    assert!(fixture
        .owner
        .client()
        .maintenance_failure()
        .unwrap()
        .is_none());
    fixture.cleanup();
}

/// The first create after a Commit pays for none of the queue that Commit
/// left, whatever its size. With the reclaim thread held elsewhere, nothing
/// at all is reclaimed by the time the create returns. Before the fix the
/// first job ran the whole queue, one step per row.
#[test]
fn the_first_create_after_a_large_commit_runs_none_of_its_backlog() {
    std::env::set_var("TMPDIR", env!("CARGO_TARGET_TMPDIR"));
    let fixture = fixture("commit-first-create");
    let other = bound(&fixture, 73);
    for (id, writes) in [(74, SMALL), (75, LARGE)] {
        let (workspace, _) = committed_of(&fixture, id, writes);
        let backlog = writes as u64 * ROWS;
        let pin = Pin::hold(&fixture, &other);
        let before = own(&fixture, &workspace);
        mutate(&workspace, 9002, |root, apply| {
            create(apply, root, "first.txt");
        });
        let created = own(&fixture, &workspace);
        assert_eq!(
            (created.maintenance_jobs, created.maintenance_rows),
            (before.maintenance_jobs, before.maintenance_rows),
            "(steps, rows) by the create's return, backlog of {backlog} rows"
        );
        pin.release();
        until("the backlog was that large", || {
            own(&fixture, &workspace).maintenance_rows - before.maintenance_rows >= backlog
        });
        drained(&workspace);
        workspace.close().unwrap();
    }
    other.close().unwrap();
    fixture.cleanup();
}

/// Sustained rewriting with the reclaim thread pinned on another Workspace:
/// the writes themselves keep the queue bounded, and the thread drains what
/// is left once it is free, with no further job.
#[test]
fn rewriting_while_the_reclaim_thread_is_held_elsewhere_keeps_the_queue_bounded() {
    std::env::set_var("TMPDIR", env!("CARGO_TARGET_TMPDIR"));
    let fixture = fixture("commit-bounded");
    let (other, _) = committed(&fixture, 76);
    let writer = bound(&fixture, 77);
    let pin = Pin::hold(&fixture, &other);
    // The writer's own counters: the owner's totals would wait on `other`.
    // Each cycle writes a new 1 MiB file and truncates it: 32 rows left for
    // maintenance. 32 cycles are four times what may stay unmatched (8 MiB,
    // 256 rows).
    let mut most = 0;
    for cycle in 0..32 {
        churn(&writer, 9100 + cycle, &format!("cycle{cycle}.bin"));
        let operation = writer.operation().unwrap();
        let rows = operation
            .overlay()
            .resources()
            .unwrap()
            .counts
            .payload_cells;
        most = most.max(rows);
    }
    let helped = own(&fixture, &writer);
    assert!(helped.maintenance_caller_jobs > 0, "no write helped");
    assert_eq!(
        helped.maintenance_caller_jobs, helped.maintenance_jobs,
        "the held thread ran no step of this Workspace"
    );
    // The limit and a cycle beyond it, not the 1,024 rows written. The
    // committed rows of no other Workspace count here.
    assert!(most <= 256 + 2 * 32, "{most} rows queued at once");
    pin.release();
    // Handed back by nothing but the writer's earlier jobs: the freed thread
    // drains it while it is idle.
    until("the drain after the load", || {
        own(&fixture, &writer).maintenance_rows >= 32 * 32
    });
    drained(&writer);
    assert_eq!(
        writer
            .operation()
            .unwrap()
            .overlay()
            .resources()
            .unwrap()
            .counts
            .payload_cells,
        0
    );
    writer.close().unwrap();
    other.close().unwrap();
    assert!(fixture
        .owner
        .client()
        .maintenance_failure()
        .unwrap()
        .is_none());
    fixture.cleanup();
}

/// Truncating or unlinking a large uncommitted file returns without its
/// rows, and so does the create after it. With the reclaim thread held
/// elsewhere nothing is reclaimed by then. Before the fix the truncate or
/// unlink job itself ran one step per row.
#[test]
fn truncating_or_unlinking_a_large_file_runs_none_of_its_reclamation() {
    std::env::set_var("TMPDIR", env!("CARGO_TARGET_TMPDIR"));
    let fixture = fixture("commit-large-truncate");
    let other = bound(&fixture, 81);
    for (id, unlink) in [(82, false), (83, true)] {
        let workspace = bound(&fixture, id);
        let (mut parent, mut serial) = (0, 0);
        mutate(&workspace, 9004, |root, apply| {
            parent = root;
            serial = create(apply, root, "large.bin");
            for index in 0..LARGE {
                apply(Operation::Write {
                    serial,
                    position: Position::At((index * WRITE) as u64),
                    data: vec![7; WRITE].into(),
                });
            }
        });
        let backlog = LARGE as u64 * ROWS;
        let pin = Pin::hold(&fixture, &other);
        let before = own(&fixture, &workspace);
        mutate(&workspace, 9005, |root, apply| {
            if unlink {
                apply(Operation::Unlink {
                    parent,
                    name: PathName::new("large.bin").unwrap(),
                });
            } else {
                apply(Operation::SetAttributes {
                    serial,
                    mode: None,
                    mtime: None,
                    size: Some(0),
                });
            }
            create(apply, root, "after.txt");
        });
        let after = own(&fixture, &workspace);
        assert_eq!(
            (after.maintenance_jobs, after.maintenance_rows),
            (before.maintenance_jobs, before.maintenance_rows),
            "(steps, rows) by the calls' return, unlink={unlink}"
        );
        pin.release();
        until("the rows go", || {
            own(&fixture, &workspace).maintenance_rows - before.maintenance_rows >= backlog
        });
        drained(&workspace);
        workspace.close().unwrap();
    }
    other.close().unwrap();
    fixture.cleanup();
}

/// The reclaim thread and a write's own help meet on one Workspace. The
/// thread stands aside for the write, so the write must hand the Workspace
/// back: with no further job and no reply attempt, the queue still drains.
/// Whether the two collide in a round is up to the scheduler.
#[test]
fn the_thread_and_a_helping_write_on_one_workspace_leave_nothing_parked() {
    std::env::set_var("TMPDIR", env!("CARGO_TARGET_TMPDIR"));
    let fixture = fixture("commit-meet");
    let other = bound(&fixture, 85);
    let writer = bound(&fixture, 86);
    let mut serial = 0;
    mutate(&writer, 9200, |root, apply| {
        serial = create(apply, root, "met.bin");
    });
    for round in 0..8 {
        let pin = Pin::hold(&fixture, &other);
        // Past the unmatched limit, with the queue left to the writes.
        for cycle in 0..12 {
            let request = 9300 + round * 16 + cycle;
            churn(&writer, request, &format!("r{round}c{cycle}.bin"));
        }
        let operation = writer.operation().unwrap();
        let route = operation.workspace().route();
        let source = operation
            .overlay()
            .acquire_base_source(route, 9900 + round)
            .unwrap();
        let view = operation.workspace().view_for_source(source).unwrap();
        let queued = own(&fixture, &writer);
        pin.release();
        // The thread turns to the writer as this one write runs.
        let applied = operation
            .workspace()
            .mutate(
                operation.overlay(),
                operation.ports(),
                &view,
                Operation::Write {
                    serial,
                    position: Position::At(0),
                    data: vec![round as u8; 2 * WRITE].into(),
                },
                Time {
                    seconds: 123,
                    nanoseconds: 0,
                },
            )
            .unwrap();
        let Outcome::Applied { publication, .. } = applied else {
            panic!("Workspace mutation: {applied:?}");
        };
        // Only observations from here: nothing hands the Workspace back.
        let mut last = queued.maintenance_rows;
        let mut since = Instant::now();
        until("the thread stops", || {
            let now = own(&fixture, &writer).maintenance_rows;
            if now != last {
                (last, since) = (now, Instant::now());
            }
            since.elapsed() >= Duration::from_millis(500)
        });
        let left = operation
            .overlay()
            .resources()
            .unwrap()
            .counts
            .maintenance_targets;
        assert_eq!(left, 0, "round {round}: the queue was left parked");
        operation.overlay().reply_attempted(publication).unwrap();
        drop(view);
        operation
            .overlay()
            .release_base_source(route, source)
            .unwrap();
    }
    writer.close().unwrap();
    other.close().unwrap();
    fixture.cleanup();
}

/// A truncate leaves its pages queued. On a file with no room to grow, the
/// next write runs the queue first and reuses them: before the queue moved
/// off the caller's path the truncate had already freed them.
#[test]
fn a_write_on_a_full_file_reuses_what_a_truncate_left_queued() {
    std::env::set_var("TMPDIR", env!("CARGO_TARGET_TMPDIR"));
    // 10 MiB of pages: one 6 MiB file fits, two do not.
    let fixture = support::Fixture::with_quota("commit-quota", 2_600, |source| {
        std::fs::write(source.join("keep.txt"), b"kept").unwrap();
        1
    });
    fixture.fork("lane");
    let other = bound(&fixture, 87);
    let writer = bound(&fixture, 88);
    let mut serial = 0;
    mutate(&writer, 9400, |root, apply| {
        serial = create(apply, root, "big.bin");
        for index in 0..48 {
            apply(Operation::Write {
                serial,
                position: Position::At((index * WRITE) as u64),
                data: vec![1; WRITE].into(),
            });
        }
    });
    let pin = Pin::hold(&fixture, &other);
    mutate(&writer, 9401, |root, apply| {
        apply(Operation::SetAttributes {
            serial,
            mode: None,
            mtime: None,
            size: Some(0),
        });
        let copy = create(apply, root, "copy.bin");
        for index in 0..48 {
            apply(Operation::Write {
                serial: copy,
                position: Position::At((index * WRITE) as u64),
                data: vec![2; WRITE].into(),
            });
        }
    });
    assert!(own(&fixture, &writer).maintenance_caller_jobs > 0);
    pin.release();
    drained(&writer);
    writer.close().unwrap();
    other.close().unwrap();
    assert!(fixture
        .owner
        .client()
        .maintenance_failure()
        .unwrap()
        .is_none());
    fixture.cleanup();
}

/// Workspaces closed and retired, and the owner stopped, while the reclaim
/// thread works through their queues.
#[test]
fn closing_and_stopping_while_the_reclaim_thread_drains_is_clean() {
    std::env::set_var("TMPDIR", env!("CARGO_TARGET_TMPDIR"));
    let fixture = fixture("commit-close-draining");
    let held = (78..81)
        .map(|id| committed_of(&fixture, id, LARGE / 4).0)
        .collect::<Vec<_>>();
    for workspace in &held {
        workspace.reclaim().unwrap();
    }
    let mut held = held.into_iter();
    // One is retired as an unmount retires it, with the thread at work.
    let first = held.next().unwrap();
    first.close().unwrap();
    let namespace = first.route().namespace();
    drop(first);
    fixture.owner.client().retire_namespace(namespace).unwrap();
    assert!(!fixture
        .host
        .directory
        .join(format!("{namespace}.sqlite"))
        .exists());
    assert!(fixture
        .owner
        .client()
        .maintenance_failure()
        .unwrap()
        .is_none());
    // The rest are retired by the owner's stop, which joins the thread.
    drop(held);
    fixture.cleanup();
}

/// Starts a Commit whose capture is the thing under test; its constructor is
/// never reached.
fn commit_elsewhere(
    workspace: &Arc<BoundWorkspace>,
) -> mpsc::Receiver<Result<(), Box<CommitFailure>>> {
    let (done, answered) = mpsc::channel();
    let workspace = workspace.clone();
    std::thread::spawn(move || {
        let committed = workspace.commit(|_, _, _| Err(CommitError::Context("constructed")));
        // The answer lets the test retire the Workspace, and its file goes
        // with the last holder.
        drop(workspace);
        let _ = done.send(committed.map(drop));
    });
    answered
}

/// The answer of [`commit_elsewhere`], within a bound. A Commit still waiting
/// is released by revoking the Workspace, so its thread ends either way.
fn answer(
    workspace: &BoundWorkspace,
    answered: &mpsc::Receiver<Result<(), Box<CommitFailure>>>,
) -> Box<CommitFailure> {
    match answered.recv_timeout(Duration::from_secs(20)) {
        Ok(committed) => committed.expect_err("the Commit cannot capture"),
        Err(_) => {
            workspace.revoke_publication();
            let released = answered.recv_timeout(Duration::from_secs(20));
            panic!("the Commit waits for a fold no step will run; after close: {released:?}");
        }
    }
}

/// A Workspace whose failed Commit still has to fold back in a full overlay.
struct Folding {
    workspace: Arc<BoundWorkspace>,
    /// Keeps the fold from its first step.
    hold: MaintenanceHold,
    /// Changed after the capture. Emptying one frees its pages at once.
    room: Vec<u64>,
    /// Every file with content that was accepted, whichever side of the
    /// capture it is on.
    files: Vec<(String, Vec<u8>)>,
}

fn folding_in_a_full_overlay(fixture: &support::Fixture, id: u8) -> Folding {
    let workspace = Arc::new(bound(fixture, id));
    let route = workspace.route();
    let mut files = Vec::new();
    mutate(&workspace, 9500, |root, apply| {
        for index in 0..200 {
            let name = format!("captured-{index:03}");
            let serial = create(apply, root, &name);
            let data = format!("content of {name}\n").into_bytes();
            apply(Operation::Write {
                serial,
                position: Position::At(0),
                data: data.clone().into(),
            });
            files.push((format!("/{name}"), data));
        }
    });
    let hold = fixture.owner.client().hold_maintenance(route).unwrap();
    let mut room = Vec::new();
    // A definite failure: the overlay fills while the capture is built, and
    // the capture is left to fold back.
    let failure = workspace
        .commit(|_, _, _| {
            mutate(&workspace, 9501, |root, apply| {
                for index in 0..8 {
                    let serial = create(apply, root, &format!("room-{index}"));
                    apply(Operation::Write {
                        serial,
                        position: Position::At(0),
                        data: vec![2; 64 << 10].into(),
                    });
                    room.push(serial);
                }
            });
            // Content until a write is refused, then names until one is.
            let mut made = 0;
            for size in [64 << 10, 4 << 10] {
                let bytes = vec![1u8; size];
                let mut refused = Ok(());
                while refused.is_ok() {
                    let path = format!("/filler-{made}");
                    refused = live::try_change(&workspace, support::Change::Create(&path, &bytes));
                    if refused.is_ok() {
                        files.push((path, bytes.clone()));
                    }
                    made += 1;
                    assert!(made < 4_000, "the quota fills the overlay");
                }
            }
            let mut refused = Ok(());
            while refused.is_ok() {
                refused = live::try_change(
                    &workspace,
                    support::Change::Mkdir(&format!("/filled-{made}")),
                );
                made += 1;
                assert!(made < 8_000, "the quota fills the overlay");
            }
            Err(CommitError::Context("injected construction failure"))
        })
        .expect_err("the constructor failed");
    assert!(failure.locally_settled, "{failure:?}");
    Folding {
        workspace,
        hold,
        room,
        files,
    }
}

/// The retained failure of the owner's maintenance, once there is one.
fn stopped(fixture: &support::Fixture) -> Arc<OverlayError> {
    let failure = || fixture.owner.client().maintenance_failure().unwrap();
    until("the fold step fails", || failure().is_some());
    failure().unwrap()
}

/// The first failure that broke the Workspace, once there is one.
fn broken(fixture: &support::Fixture) -> Arc<OwnerError> {
    let failure = || match fixture.owner.client().maintenance_failure() {
        Err(OwnerError::Retained(cause)) => Some(cause),
        _ => None,
    };
    until("the Workspace breaks", || failure().is_some());
    failure().unwrap()
}

/// Asserts that a Commit was refused before it captured anything, because the
/// fold it waits for met a full overlay.
fn refused_for_space(refused: &CommitFailure) {
    assert_eq!(refused.phase, CommitPhase::Capture, "{refused:?}");
    assert!(refused.capture.is_none(), "{refused:?}");
    assert!(refused.locally_settled, "{refused:?}");
    let CommitError::Owner(OwnerError::Unattempted { cause, .. }) = &refused.error else {
        panic!("{refused:?}");
    };
    assert!(
        matches!(cause.as_ref(), OwnerError::MaintenanceStopped(kept) if kept.is_no_space()),
        "{cause:?}"
    );
}

fn quota_fixture(label: &str) -> support::Fixture {
    std::env::set_var("TMPDIR", env!("CARGO_TARGET_TMPDIR"));
    let fixture = support::Fixture::with_quota(label, 600, |source| {
        std::fs::write(source.join("keep.txt"), b"kept").unwrap();
        1
    });
    fixture.fork("lane");
    fixture
}

/// A full overlay stops the fold-back of a failed Commit. A capture waiting
/// for the fold, and every later one while there is no room, ends with the
/// retained cause; the fold stays unfinished, the view stays, and close still
/// ends the Workspace.
#[test]
fn a_capture_ends_when_the_fold_it_waits_for_has_failed() {
    let fixture = quota_fixture("commit-fold-full");
    let Folding {
        workspace, hold, ..
    } = folding_in_a_full_overlay(&fixture, 89);
    let route = workspace.route();
    // A capture waits while the fold can still run.
    let waiting = commit_elsewhere(&workspace);
    assert!(waiting.recv_timeout(Duration::from_millis(300)).is_err());
    assert!(fixture
        .owner
        .client()
        .maintenance_failure()
        .unwrap()
        .is_none());
    drop(hold);
    let cause = stopped(&fixture);
    assert!(cause.is_no_space(), "{cause:?}");
    // The capture that was waiting, then one that arrives afterwards. The
    // later one starts only once the first has answered: started while the
    // first still holds the Workspace's Commit admission (a slow wake under
    // a loaded run), it is refused `InFlight` at admission, not at capture.
    refused_for_space(&answer(&workspace, &waiting));
    refused_for_space(&answer(&workspace, &commit_elsewhere(&workspace)));
    // While an unmount holds the queue no step can run, so a capture is not
    // left waiting for one.
    let held = fixture.owner.client().hold_maintenance(route).unwrap();
    refused_for_space(&answer(&workspace, &commit_elsewhere(&workspace)));
    drop(held);
    // The fold is still unfinished and the view still holds its changes.
    let operation = workspace.operation().unwrap();
    assert!(operation
        .overlay()
        .state(route)
        .unwrap()
        .consolidating
        .is_some());
    drop(operation);
    assert!(live::live(&workspace, "/captured-000").is_ok());
    // What an unmount that discards does: one close, then the retirement.
    workspace.close().unwrap();
    drop(workspace);
    let namespace = route.namespace();
    fixture.owner.client().retire_namespace(namespace).unwrap();
    assert!(!fixture
        .host
        .directory
        .join(format!("{namespace}.sqlite"))
        .exists());
    fixture.cleanup();
}

/// The same stop, and then there is room again: the next Commit has the
/// refused step tried once more and goes on, with every byte of both sides of
/// the failed capture. While there is no room, a Commit costs one step
/// at most.
#[test]
fn a_commit_goes_on_with_a_fold_that_a_full_overlay_stopped() {
    let fixture = quota_fixture("commit-fold-room");
    let Folding {
        workspace,
        hold,
        room,
        files,
    } = folding_in_a_full_overlay(&fixture, 90);
    drop(hold);
    assert!(stopped(&fixture).is_no_space());
    for _ in 0..3 {
        let before = maintenance(&fixture).0;
        refused_for_space(&answer(&workspace, &commit_elsewhere(&workspace)));
        assert!(stopped(&fixture).is_no_space());
        // Nothing but a Commit tries the step again: no thread comes back
        // to it by itself, and no other request does.
        assert!(live::live(&workspace, "/captured-000").is_ok());
        std::thread::sleep(Duration::from_millis(20));
        let steps = maintenance(&fixture).0 - before;
        assert!(steps <= 1, "{steps} steps for one Commit");
    }
    mutate(&workspace, 9502, |_, apply| {
        for serial in &room {
            apply(Operation::SetAttributes {
                serial: *serial,
                mode: None,
                mtime: None,
                size: Some(0),
            });
        }
    });
    let committed = workspace
        .commit_captured(&CommitOptions::default())
        .unwrap_or_else(|failure| panic!("a Commit with room again: {failure:?}"));
    assert!(matches!(
        committed.history,
        Some(CommitOutcome::Committed { .. })
    ));
    assert!(fixture
        .owner
        .client()
        .maintenance_failure()
        .unwrap()
        .is_none());
    workspace.reclaim().unwrap();
    drained(&workspace);
    // The Workspace over its new base, then one that has only the Store's.
    let fresh = bound(&fixture, 91);
    for workspace in [&*workspace, &fresh] {
        for (path, bytes) in &files {
            let read = live::live(workspace, path);
            assert!(
                read.as_ref() == Ok(bytes),
                "{path}: {:?}",
                read.map(|b| b.len())
            );
        }
        for index in 0..room.len() {
            let read = live::live(workspace, &format!("/room-{index}"));
            assert_eq!(read, Ok(Vec::new()), "room-{index}");
        }
    }
    fresh.close().unwrap();
    workspace.close().unwrap();
    fixture.cleanup();
}

/// A step refused for lack of space whose rollback cannot be established (the
/// overlay file is not the one it was) has an outcome nobody knows: it breaks
/// the Workspace, and so does the failed observation that closes an engine
/// whose known refusal waits for a capture. The first cause stays, and no
/// Commit has a step tried again (#469).
#[test]
fn a_commit_never_tries_a_step_of_a_closed_engine_again() {
    for known_first in [false, true] {
        let fixture = quota_fixture(&format!("commit-fold-unknown-{known_first}"));
        let Folding {
            workspace, hold, ..
        } = folding_in_a_full_overlay(&fixture, 92);
        let route = workspace.route();
        let file = fixture
            .host
            .directory
            .join(format!("{}.sqlite", route.namespace()));
        let other = file.with_extension("other-name");
        if known_first {
            drop(hold);
            assert!(stopped(&fixture).is_no_space());
            std::fs::hard_link(&file, &other).unwrap();
            fixture
                .owner
                .client()
                .call(route, ServiceClass::General, None, |db| db.allocation())
                .expect_err("the file has a second name");
        } else {
            std::fs::hard_link(&file, &other).unwrap();
            drop(hold);
        }
        let kept = broken(&fixture);
        assert!(
            matches!(kept.as_ref(), OwnerError::Overlay(cause) if !cause.is_no_space()),
            "{kept:?}"
        );
        std::fs::remove_file(&other).unwrap();
        let steps = maintenance(&fixture).0;
        for _ in 0..2 {
            let refused = answer(&workspace, &commit_elsewhere(&workspace));
            assert!(refused.capture.is_none(), "{refused:?}");
            // The Commit is refused before its capture; the capture itself.
            let client = fixture.owner.client();
            client.capture(route).expect_err("the engine is closed");
            assert!(Arc::ptr_eq(&kept, &broken(&fixture)), "{kept:?}");
        }
        assert_eq!(maintenance(&fixture).0, steps, "a step ran");
        drop(workspace);
        fixture.cleanup();
    }
}

#[test]
fn terminal_revocation_ends_a_capture_without_running_the_failed_fold() {
    let fixture = quota_fixture("revoke-fold");
    let Folding {
        workspace, hold, ..
    } = folding_in_a_full_overlay(&fixture, 95);
    let before = maintenance(&fixture);
    let route = workspace.route();
    let waiting = commit_elsewhere(&workspace);
    assert!(waiting.recv_timeout(Duration::from_millis(300)).is_err());
    workspace.revoke_publication();
    let refused = answer(&workspace, &waiting);
    assert!(refused.capture.is_none(), "{refused:?}");
    drop((refused, hold));
    workspace.close().unwrap();
    drop(workspace);
    let namespace = route.namespace();
    fixture.owner.client().retire_namespace(namespace).unwrap();
    assert_eq!(maintenance(&fixture), before);
    assert!(!fixture
        .host
        .directory
        .join(format!("{namespace}.sqlite"))
        .exists());
    fixture.cleanup();
}

#[test]
fn retiring_a_held_connection_leaves_other_routes_available() {
    std::env::set_var("TMPDIR", env!("CARGO_TARGET_TMPDIR"));
    let fixture = fixture("retire-held");
    let old = bound(&fixture, 96);
    let other = bound(&fixture, 97);
    let route = old.route();
    let pin = Pin::hold(&fixture, &old);
    old.revoke_publication();
    assert!(old.cleanup_may_block());
    pin.release();
    old.close().unwrap();
    let (entered, inside) = mpsc::channel();
    let (release, released) = mpsc::channel();
    let client = fixture.owner.client();
    let job = std::thread::spawn(move || {
        client
            .call(route, ServiceClass::General, None, move |_| {
                entered.send(()).unwrap();
                released.recv_timeout(Duration::from_secs(20)).unwrap();
                Ok(())
            })
            .unwrap();
    });
    inside.recv_timeout(Duration::from_secs(10)).unwrap();
    let client = fixture.owner.client();
    let retire = std::thread::spawn(move || client.retire_namespace(route.namespace()));
    let roster = fixture.owner.client();
    until("old route left the roster", || {
        roster.workspace_client(route).is_err()
    });
    assert!(!retire.is_finished());
    roster.state(other.route()).unwrap();
    release.send(()).unwrap();
    job.join().unwrap();
    retire.join().unwrap().unwrap();
    drop(old);
    other.close().unwrap();
    fixture.cleanup();
}

/// The (steps, rows) of one Workspace's maintenance: an observation, which
/// hands nothing over.
fn steps(fixture: &support::Fixture, workspace: &BoundWorkspace) -> (u64, u64) {
    let work = own(fixture, workspace);
    (work.maintenance_jobs, work.maintenance_rows)
}

/// A Commit with a sweep queued ahead of it, whose constructor hands the
/// queue over the ways the daemon can (a terminal hold ends, `reclaim`)
/// and, with `revoke`, revokes the mount as a forced unmount does before it
/// detaches. Returns the steps seen before the constructor, inside it once
/// the reclaim thread had time for its turns, and the Commit's failure.
fn swept_during_commit(
    fixture: &support::Fixture,
    workspace: &BoundWorkspace,
    revoke: bool,
) -> ((u64, u64), (u64, u64), Box<CommitFailure>) {
    let route = workspace.route();
    let hold = fixture.owner.client().hold_maintenance(route).unwrap();
    churn(workspace, 9800, "swept.bin");
    let before = steps(fixture, workspace);
    let mut inside = None;
    let failure = workspace
        .commit(|_, _, _| {
            if revoke {
                workspace.revoke_publication();
            }
            drop(hold);
            workspace.reclaim().unwrap();
            std::thread::sleep(Duration::from_millis(100));
            inside = Some(steps(fixture, workspace));
            Err(CommitError::Context("held"))
        })
        .expect_err("the constructor failed");
    (before, inside.expect("constructed"), failure)
}

/// From its capture to its answer a Commit holds the Workspace's queued
/// maintenance: no step runs, not even one that would find nothing to do,
/// though the queue is handed over meanwhile. After the answer it drains.
#[test]
fn a_commit_holds_every_maintenance_step_from_its_capture_to_its_answer() {
    std::env::set_var("TMPDIR", env!("CARGO_TARGET_TMPDIR"));
    let fixture = fixture("commit-sweep-hold");
    let workspace = bound(&fixture, 74);
    let (before, inside, failure) = swept_during_commit(&fixture, &workspace, false);
    assert!(failure.locally_settled, "{failure:?}");
    assert_eq!(inside, before, "a step ran while the Commit was out");
    workspace.reclaim().unwrap();
    until("the sweep runs after the Commit", || {
        steps(&fixture, &workspace).1 - before.1 >= SMALL as u64 * ROWS
    });
    drained(&workspace);
    assert!(fixture
        .owner
        .client()
        .maintenance_failure()
        .unwrap()
        .is_none());
    workspace.close().unwrap();
    fixture.cleanup();
}

/// A forced unmount revokes the mount while the Commit runs, before it
/// detaches: that ends nothing the Commit holds. No step runs while it is
/// out, nor after its answer on the revoked mount, and close deletes the
/// queue with the file.
#[test]
fn a_forced_revocation_during_a_commit_runs_no_step_of_its_queue() {
    std::env::set_var("TMPDIR", env!("CARGO_TARGET_TMPDIR"));
    let fixture = fixture("commit-sweep-revoked");
    let workspace = bound(&fixture, 75);
    let (before, inside, failure) = swept_during_commit(&fixture, &workspace, true);
    assert!(!failure.locally_settled, "{failure:?}");
    assert_eq!(inside, before, "a step ran while the Commit was out");
    let _ = workspace.reclaim();
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(steps(&fixture, &workspace), before);
    let _ = workspace.close();
    drop(workspace);
    assert_eq!(maintenance(&fixture).1, before.1);
    fixture.cleanup();
}

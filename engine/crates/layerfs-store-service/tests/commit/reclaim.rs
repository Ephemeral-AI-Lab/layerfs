//! A Workspace Commit answers before the overlay reclamation its releases
//! ready (owner approval, 2026-11-07): the captured generation's retired
//! rows stay queued after `commit_captured`, `BoundWorkspace::reclaim` (the
//! daemon calls it after the answer) or the next job of the Workspace hands
//! them to the overlay's reclaim thread, and close deletes what is still
//! queued with the file. No call pays for that queue: the thread drains it,
//! and a mutation helps only once the thread has fallen far behind.
//! Counted from the owner's maintenance totals; nothing is timed.
use crate::support;

use layerfs_content::filesystem::PathName;
use layerfs_history::{BranchId, CommitOutcome, HistoryName, LayerStackId, WorkspaceId};
use layerfs_protocol::sdk::SdkValue;
use layerfs_store_service::store::{BindRequest, BoundWorkspace, CommitOptions};
use layerfs_store_service::{OwnerWork, ServiceClass};
use layerfs_vfs::{Operation, Outcome, Position, Time, ViewStat};
use std::sync::mpsc;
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
            force: false,
            message: Some("new file".into()),
            expected: None,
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
    // Nothing is left queued: a second handover runs no step.
    let reclaimed = maintenance(&fixture);
    workspace.reclaim().unwrap();
    std::thread::sleep(Duration::from_millis(20));
    assert_eq!(maintenance(&fixture), reclaimed);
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
/// left, whatever its size. Before the fix the first job ran all of it, one
/// step per row, before it returned.
#[test]
fn the_first_create_after_a_large_commit_runs_none_of_its_backlog() {
    std::env::set_var("TMPDIR", env!("CARGO_TARGET_TMPDIR"));
    let fixture = fixture("commit-first-create");
    for (id, writes) in [(74, SMALL), (75, LARGE)] {
        let (workspace, _) = committed_of(&fixture, id, writes);
        let backlog = writes as u64 * ROWS;
        let before = work(&fixture);
        mutate(&workspace, 9002, |root, apply| {
            create(apply, root, "first.txt");
        });
        let created = work(&fixture);
        assert_eq!(
            created.maintenance_caller_jobs - before.maintenance_caller_jobs,
            0,
            "steps the create ran itself, backlog of {backlog} rows"
        );
        // The large queue is still mostly there when the create returns: the
        // reclaim thread had only the time between the create's few jobs.
        if writes == LARGE {
            let dropped = created.maintenance_rows - before.maintenance_rows;
            assert!(
                dropped < backlog / 2,
                "{dropped} of {backlog} rows dropped before the create returned"
            );
        }
        until("the backlog was that large", || {
            maintenance(&fixture).1 - before.maintenance_rows >= backlog
        });
        drained(&workspace);
        workspace.close().unwrap();
    }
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
    // A job of `other` keeps its lock until told to end; the thread, handed
    // that Workspace first, waits for the lock and serves no one else.
    let (entered, inside) = mpsc::channel();
    let (release, released) = mpsc::channel::<()>();
    let client = fixture.owner.client();
    let route = other.route();
    let pin = std::thread::spawn(move || {
        client.call(route, ServiceClass::General, None, move |_| {
            entered.send(()).ok();
            released.recv_timeout(Duration::from_secs(90)).ok();
            Ok(())
        })
    });
    inside
        .recv_timeout(Duration::from_secs(30))
        .expect("the other Workspace's lock is held");
    other.reclaim().unwrap();
    // The writer's own counters: the owner's totals would wait on `other`.
    let own = fixture
        .owner
        .client()
        .workspace_client(writer.route())
        .unwrap();
    // Each cycle writes a new 1 MiB file and truncates it: 32 rows left for
    // maintenance. 32 cycles are four times what may stay unmatched (8 MiB,
    // 256 rows).
    let mut most = 0;
    for cycle in 0..32 {
        mutate(&writer, 9100 + cycle, |root, apply| {
            let serial = create(apply, root, &format!("cycle{cycle}.bin"));
            for index in 0..SMALL {
                apply(Operation::Write {
                    serial,
                    position: Position::At((index * WRITE) as u64),
                    data: vec![cycle as u8; WRITE].into(),
                });
            }
            apply(Operation::SetAttributes {
                serial,
                mode: None,
                mtime: None,
                size: Some(0),
            });
        });
        let operation = writer.operation().unwrap();
        let rows = operation
            .overlay()
            .resources()
            .unwrap()
            .counts
            .payload_cells;
        most = most.max(rows);
    }
    let helped = own.diagnostics().unwrap();
    assert!(helped.maintenance_caller_jobs > 0, "no write helped");
    assert_eq!(
        helped.maintenance_caller_jobs, helped.maintenance_jobs,
        "the held thread ran no step of this Workspace"
    );
    // The limit and a cycle beyond it, not the 1,024 rows written. The
    // committed rows of no other Workspace count here.
    assert!(most <= 256 + 2 * 32, "{most} rows queued at once");
    release.send(()).unwrap();
    pin.join().unwrap().unwrap();
    // Handed back by nothing but the writer's earlier jobs: the freed thread
    // drains both Workspaces while they are idle.
    until("the drain after the load", || {
        let now = own.diagnostics().unwrap();
        now.maintenance_rows >= 32 * 32
    });
    drained(&writer);
    drained(&other);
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
/// rows, and so does the create after it. Before the fix the truncate or
/// unlink job itself ran one step per row before it returned.
#[test]
fn truncating_or_unlinking_a_large_file_runs_none_of_its_reclamation() {
    std::env::set_var("TMPDIR", env!("CARGO_TARGET_TMPDIR"));
    let fixture = fixture("commit-large-truncate");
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
        let before = work(&fixture);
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
        let after = work(&fixture);
        assert_eq!(
            after.maintenance_caller_jobs - before.maintenance_caller_jobs,
            0,
            "steps the calls ran themselves, unlink={unlink}"
        );
        let dropped = after.maintenance_rows - before.maintenance_rows;
        assert!(
            dropped < backlog / 2,
            "{dropped} of {backlog} rows dropped before the calls returned, unlink={unlink}"
        );
        until("the rows go", || {
            maintenance(&fixture).1 - before.maintenance_rows >= backlog
        });
        drained(&workspace);
        workspace.close().unwrap();
    }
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

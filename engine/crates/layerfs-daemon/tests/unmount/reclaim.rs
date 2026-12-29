//! A terminal unmount does not run the reclamation a Commit left queued
//! (#679): those rows live in the Workspace's own overlay file, which close
//! deletes as a whole. Before that fix the Sandbox's Status probe, or else the
//! unmount's dirty check, was the first job after the Commit and drained the
//! whole queue before answering. A maintenance hold that ends gives the queue
//! back to the overlay's reclaim thread, which an unmount also stops while it
//! is at work.
//! Counted from the owner's maintenance totals; nothing is timed.
#[path = "../../../layerfs-store-service/tests/support/installed_store.rs"]
#[allow(dead_code)]
mod installed;
#[path = "../../../layerfs-store-service/tests/support/sdk.rs"]
#[allow(dead_code)]
mod support;

use layerfs_content::filesystem::PathName;
use layerfs_daemon::workspace::Service;
use layerfs_history::{BranchId, HistoryName, LayerStackId, WorkspaceId};
use layerfs_protocol::daemon::{CommitControl, Reply, Request, UnmountControl, WorkspaceToken};
use layerfs_vfs::{Operation, Outcome, Position, Time};
use std::time::{Duration, Instant};

const LANE: &str = "lane";
const WRITE: usize = 128 * 1024;
/// Eight writes: 32 dense rows of 32 KiB that the Commit retires.
const SIZE: usize = 8 * WRITE;

/// Bounded wait for something the reclaim thread does.
fn until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while !done() {
        assert!(Instant::now() < deadline, "{what}");
        std::thread::sleep(Duration::from_millis(2));
    }
}

struct Fixture {
    sdk: support::Fixture,
    service: Service,
}
impl Fixture {
    fn cleanup(self) {
        drop(self.service);
        self.sdk.cleanup();
    }
    /// (maintenance jobs, maintenance rows) of every Workspace of the owner.
    fn maintenance(&self) -> (u64, u64) {
        let work = self.sdk.owner.client().diagnostics().unwrap();
        (work.maintenance_jobs, work.maintenance_rows)
    }
}

fn fixture(label: &str) -> Fixture {
    std::env::set_var("TMPDIR", env!("CARGO_TARGET_TMPDIR"));
    let sdk = support::Fixture::new(label, |source| {
        std::fs::write(source.join("seed.txt"), b"seed\n").unwrap();
        1
    });
    sdk.fork(LANE);
    let service = Service::new(sdk.service.store.clone(), &sdk.owner);
    Fixture { sdk, service }
}

/// Mounts Workspace `id` on the lane and writes a new `SIZE`-byte file
/// `/new<id>.bin` through the daemon's operation, without committing.
fn written(fixture: &Fixture, id: u8) -> WorkspaceToken {
    written_of(fixture, id, SIZE / WRITE)
}

/// `written` with a file of `writes` windows.
fn written_of(fixture: &Fixture, id: u8, writes: usize) -> WorkspaceToken {
    workload(fixture, id, writes, 1)
}

#[test]
fn failed_attach_release_never_returns_pending() {
    let fixture = fixture("release-unattached");
    let token = workload(&fixture, 1, 1, 1);
    let reply = fixture
        .service
        .execute_control(&Request::ReleaseUnattached(token))
        .unwrap();
    assert_eq!(reply.reply, Reply::Unmounted(token));
    assert!(fixture.service.operation(token).is_err());
}

fn workload(fixture: &Fixture, id: u8, writes: usize, files: usize) -> WorkspaceToken {
    let bound = fixture
        .service
        .execute_control(&Request::Mount {
            workspace: WorkspaceId::from_authority([id; 32]).unwrap(),
            branch: BranchId::named(
                LayerStackId::from_authority([23; 16]),
                &HistoryName::new(LANE).unwrap(),
            ),
        })
        .unwrap();
    let Reply::Bound { token, .. } = bound.reply else {
        panic!("binding: {:?}", bound.reply);
    };
    write_overlay(fixture, token, id, writes, files);
    token
}

fn write_file(fixture: &Fixture, token: WorkspaceToken, id: u8, writes: usize) {
    write_overlay(fixture, token, id, writes, 1);
}

fn write_overlay(fixture: &Fixture, token: WorkspaceToken, id: u8, writes: usize, files: usize) {
    {
        let operation = fixture.service.operation(token).unwrap();
        let route = operation.workspace().route();
        let source = operation
            .overlay()
            .acquire_base_source(route, 9000 + u64::from(id))
            .unwrap();
        let view = operation.workspace().view_for_source(source).unwrap();
        let now = Time {
            seconds: 123,
            nanoseconds: 0,
        };
        let apply = |op| {
            let outcome = operation
                .workspace()
                .mutate(operation.overlay(), operation.ports(), &view, op, now)
                .unwrap();
            let Outcome::Applied { publication, stat } = outcome else {
                panic!("mutation: {outcome:?}");
            };
            operation.overlay().reply_attempted(publication).unwrap();
            stat
        };
        for n in 1..files {
            apply(Operation::Create {
                parent: view.root_serial(),
                name: PathName::new(&format!("sibling-{id}-{n}")).unwrap(),
                mode: 0o644,
            });
        }
        let serial = apply(Operation::Create {
            parent: view.root_serial(),
            name: PathName::new(&format!("new{id}.bin")).unwrap(),
            mode: 0o644,
        })
        .expect("created inode")
        .serial;
        for index in 0..writes {
            apply(Operation::Write {
                serial,
                position: Position::At((index * WRITE) as u64),
                data: vec![id; WRITE].into(),
            });
        }
        drop(view);
        operation
            .overlay()
            .release_base_source(route, source)
            .unwrap();
    }
}

/// `written`, then committed through control.
fn committed(fixture: &Fixture, id: u8) -> WorkspaceToken {
    committed_of(fixture, id, SIZE / WRITE)
}

fn committed_of(fixture: &Fixture, id: u8, writes: usize) -> WorkspaceToken {
    let token = written_of(fixture, id, writes);
    let done = fixture
        .service
        .execute_control(&Request::Commit(CommitControl {
            caller: None,
            token,
            force: false,
            message: None,
            expected: None,
        }))
        .unwrap_or_else(|failure| panic!("Commit: {failure:?}"));
    assert!(
        matches!(done.reply, Reply::Committed(_)),
        "{:?}",
        done.reply
    );
    token
}

#[test]
fn an_unmount_after_a_commit_runs_none_of_its_reclamation() {
    let fixture = fixture("unmount-reclaim");
    let token = committed(&fixture, 81);
    let answered = fixture.maintenance();
    // A Sandbox probes every Workspace's Status before it sends the unmount:
    // an observation, which leaves the queue to `reclaim`.
    let status = fixture
        .service
        .execute_control(&Request::Status(token))
        .unwrap();
    assert!(
        matches!(status.reply, Reply::Status(_)),
        "{:?}",
        status.reply
    );
    assert!(status.observation_failure.is_none());
    drop(status);
    assert_eq!(
        fixture.maintenance(),
        answered,
        "the Status probe ran queued reclamation (jobs, rows)"
    );
    // The checked unmount: its dirty check is the first job after the Commit.
    let closed = fixture
        .service
        .execute_control(&Request::Unmount(UnmountControl {
            token,
            discard: false,
        }))
        .unwrap();
    assert_eq!(closed.reply, Reply::Unmounted(token));
    drop(closed);
    assert_eq!(
        fixture.maintenance(),
        answered,
        "the unmount ran queued reclamation (jobs, rows)"
    );
    assert!(fixture
        .sdk
        .owner
        .client()
        .maintenance_failure()
        .unwrap()
        .is_none());
    fixture.cleanup();
}

#[test]
fn a_released_hold_hands_the_queue_to_the_reclaim_thread() {
    let fixture = fixture("unmount-hold");
    let token = committed(&fixture, 82);
    let answered = fixture.maintenance();
    let operation = fixture.service.operation(token).unwrap();
    let route = operation.workspace().route();
    let roster = fixture.sdk.owner.client();
    // Holds nest: while either lives, jobs and `reclaim` run no step.
    let first = roster.hold_maintenance(route).unwrap();
    let second = roster.hold_maintenance(route).unwrap();
    operation.overlay().state(route).unwrap();
    drop(first);
    operation.overlay().reclaim(route).unwrap();
    std::thread::sleep(Duration::from_millis(20));
    assert_eq!(fixture.maintenance(), answered, "held (jobs, rows)");
    drop(second);
    // Released: the reclaim thread drains the queue, with no further job.
    until("the released queue drains", || {
        fixture.maintenance().1 - answered.1 >= 32
    });
    drop(operation);
    let closed = fixture
        .service
        .execute_control(&Request::Unmount(UnmountControl {
            token,
            discard: false,
        }))
        .unwrap();
    assert_eq!(closed.reply, Reply::Unmounted(token));
    drop(closed);
    fixture.cleanup();
}

fn unmount(fixture: &Fixture, token: WorkspaceToken, discard: bool) -> Reply {
    fixture
        .service
        .execute_control(&Request::Unmount(UnmountControl { token, discard }))
        .unwrap()
        .reply
}

#[test]
fn unmount_names_captured_and_later_paths_and_says_the_list_may_be_short() {
    let fixture = fixture("unmount-captured");
    let token = written_of(&fixture, 85, 1);
    let operation = fixture.service.operation(token).unwrap();
    let route = operation.workspace().route();
    let capture = operation.overlay().capture(route).unwrap();

    let Reply::Dirty(report) = unmount(&fixture, token, false) else {
        panic!("an in-flight capture was closed as clean");
    };
    assert_eq!(report.paths, vec!["/new85.bin".to_owned()], "{report:?}");
    assert!(report.truncated, "{report:?}");

    write_file(&fixture, token, 86, 1);
    let Reply::Dirty(report) = unmount(&fixture, token, false) else {
        panic!("changes after capture were closed as clean");
    };
    assert_eq!(
        report.paths,
        vec!["/new85.bin".to_owned(), "/new86.bin".to_owned()]
    );
    assert!(report.truncated, "{report:?}");

    operation.overlay().resolve_failed(route, capture).unwrap();
    drop(operation);
    assert_eq!(unmount(&fixture, token, true), Reply::Unmounted(token));
    fixture.cleanup();
}

/// A Commit that failed while an unmount held the Workspace leaves its capture
/// folding back (`consolidating`) with the fold queued: the active counts are
/// 0, yet the changes are there. The checked unmount refuses it, and the
/// refusal hands the queue to the reclaim thread, so the fold does not wait
/// for a later job.
#[test]
fn a_failed_commits_folding_capture_refuses_and_the_refusal_folds_it() {
    let fixture = fixture("unmount-folding");
    let token = written(&fixture, 83);
    let operation = fixture.service.operation(token).unwrap();
    let route = operation.workspace().route();
    let roster = fixture.sdk.owner.client();
    // The interleaving behind the review finding: another unmount's hold is
    // live while the failed Commit resolves its capture.
    let other = roster.hold_maintenance(route).unwrap();
    let capture = operation.overlay().capture(route).unwrap();
    operation.overlay().resolve_failed(route, capture).unwrap();
    let state = operation.overlay().state(route).unwrap();
    assert!(state.consolidating.is_some(), "{state:?}");
    assert_eq!((state.dirty_inodes, state.dirty_directory_entries), (0, 0));
    let held = fixture.maintenance();
    let Reply::Dirty(report) = unmount(&fixture, token, false) else {
        panic!("a folding capture was closed as clean");
    };
    assert!(report.truncated, "{report:?}");
    assert_eq!(fixture.maintenance(), held, "held (jobs, rows)");
    // Observations hand nothing over, so only the ending hold folds it.
    let folded = || {
        operation
            .overlay()
            .observe_state(route)
            .unwrap()
            .consolidating
            .is_none()
    };
    drop(other);
    until("the released hold's fold", folded);
    // The refusal alone: a fold queued and not handed over is refused, and
    // the refusal's own hold, ending, hands it over.
    let capture = operation.overlay().capture(route).unwrap();
    operation
        .overlay()
        .call_deferred(route, move |db| db.resolve_failed_capture(capture))
        .unwrap();
    std::thread::sleep(Duration::from_millis(20));
    assert!(!folded(), "a deferred job's fold ran");
    let before = fixture.maintenance();
    assert!(matches!(unmount(&fixture, token, false), Reply::Dirty(_)));
    until("the refusal's fold", folded);
    assert!(
        fixture.maintenance().0 > before.0,
        "the refusal ran no step"
    );
    let state = operation.overlay().state(route).unwrap();
    assert!(state.dirty_inodes > 0, "{state:?}");
    // Folded: the report names the path again.
    let Reply::Dirty(report) = unmount(&fixture, token, false) else {
        panic!("the folded change was closed as clean");
    };
    assert_eq!(report.paths, vec!["/new83.bin".to_owned()]);
    assert!(!report.truncated, "{report:?}");
    drop(operation);
    assert_eq!(unmount(&fixture, token, true), Reply::Unmounted(token));
    fixture.cleanup();
}

/// An unmount that arrives while the reclaim thread works through a Commit's
/// queue stops it, deletes the file and leaves the owner without a failure.
#[test]
fn an_unmount_while_the_reclaim_thread_drains_is_clean() {
    let fixture = fixture("unmount-draining");
    // 1,024 rows of 32 KiB, and one step drops one of them.
    let token = committed_of(&fixture, 84, 256);
    let answered = fixture.maintenance();
    let route = fixture
        .service
        .operation(token)
        .unwrap()
        .workspace()
        .route();
    // As the daemon does after the answer.
    fixture.service.reclaim_after_commit(token);
    until("the thread is at work", || {
        fixture.maintenance().0 > answered.0
    });
    assert_eq!(unmount(&fixture, token, false), Reply::Unmounted(token));
    let roster = fixture.sdk.owner.client();
    let gone = || {
        roster
            .observe_cleanup(None, route.namespace(), token.workspace.to_bytes())
            .unwrap()
            == layerfs_overlay::CleanupState::Gone
    };
    assert!(gone(), "the file outlived the unmount");
    let stopped = fixture.maintenance();
    std::thread::sleep(Duration::from_millis(20));
    assert_eq!(fixture.maintenance(), stopped, "a step ran after unmount");
    assert!(roster.maintenance_failure().unwrap().is_none());
    fixture.cleanup();
}

#[test]
#[ignore = "paired release measurement, run alone on Linux"]
#[cfg(target_os = "linux")]
fn terminal_overlay_cost() {
    fn kib(field: &str) -> u64 {
        std::fs::read_to_string("/proc/self/status")
            .unwrap()
            .lines()
            .find_map(|line| line.strip_prefix(field))
            .unwrap()
            .split_whitespace()
            .next()
            .unwrap()
            .parse()
            .unwrap()
    }
    let fixture = fixture("terminal-cost");
    let fds = || std::fs::read_dir("/proc/self/fd").unwrap().count();
    let writes = std::env::var("LAYERFS_BENCH_WRITES")
        .map(|s| s.parse().unwrap())
        .unwrap_or(8);
    let cycles = std::env::var("LAYERFS_BENCH_CYCLES")
        .map(|s| s.parse().unwrap())
        .unwrap_or(24_u8);
    let files = std::env::var("LAYERFS_BENCH_FILES")
        .map(|s| s.parse().unwrap())
        .unwrap_or(1);
    for id in 1..=cycles {
        let token = workload(&fixture, id, writes, files);
        let backing = fixture
            .sdk
            .host
            .directory
            .join(format!("{}.sqlite", token.namespace));
        assert!(backing.is_file());
        let start = Instant::now();
        if id % 2 == 0 {
            let done = fixture
                .service
                .execute_control(&Request::Commit(CommitControl {
                    caller: None,
                    token,
                    force: false,
                    message: None,
                    expected: None,
                }))
                .unwrap();
            assert!(matches!(done.reply, Reply::Committed(_)));
        }
        let commit = start.elapsed().as_micros();
        let before = fixture.maintenance();
        let start = Instant::now();
        let ack = fixture
            .service
            .execute_control(&Request::RevokeForUnmount(token))
            .unwrap();
        let Reply::Revoked(revoked, ticket) = ack.reply else {
            panic!("not revoked")
        };
        assert_eq!(revoked, token);
        let result = fixture
            .service
            .execute_control(&Request::DetachRevoked(token, ticket))
            .unwrap();
        assert!(matches!(
            result.reply,
            Reply::Unmounted(t) | Reply::UnmountPending(t, _) if t == token
        ));
        drop(result);
        let elapsed = start.elapsed().as_micros();
        let deadline = start + Duration::from_secs(10);
        while fixture.service.workspaces() != Some(0) {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_micros(50));
        }
        while fixture
            .sdk
            .owner
            .client()
            .observe_cleanup(None, token.namespace, token.workspace.to_bytes())
            .unwrap()
            != layerfs_overlay::CleanupState::Gone
        {
            assert!(Instant::now() < deadline, "backing held after departure");
            std::thread::sleep(Duration::from_micros(50));
        }
        assert!(!backing.try_exists().unwrap());
        let drained = start.elapsed().as_micros();
        assert_eq!(before, fixture.maintenance());
        assert!(fixture.service.operation(token).is_err());
        eprintln!(
            "COST {id} {commit} {elapsed} {} {} {} {drained}",
            kib("VmRSS:"),
            kib("VmHWM:"),
            fds()
        );
    }
    fixture.cleanup();
}

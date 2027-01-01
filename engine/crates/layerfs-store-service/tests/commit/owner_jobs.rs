//! The jobs of one Workspace connection: a caller that sleeps for a later
//! job is woken by it, and what a job did is counted once, in the totals and
//! in the receipt of the call that asks for one.
use crate::{live, support};
use layerfs_overlay::{DatabaseWork, OverlayError, Publication, PAGE_ROWS};
use layerfs_store_service::{store::BoundWorkspace, OwnerClient, OwnerError, ServiceClass};
use layerfs_vfs::{Operation, Outcome, OverlayCapturedNamespace, Route, Time};
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// Turns a lost wake-up into a failure: no step of these tests waits so long.
const GUARD: Duration = Duration::from_secs(30);

fn one_file(source: &std::path::Path) -> usize {
    std::fs::write(source.join("a"), "a\n").unwrap();
    1
}
/// A chmod of the root whose reply is still owed.
fn unanswered(workspace: &BoundWorkspace) -> Publication {
    let operation = workspace.operation().unwrap();
    let route = operation.workspace().route();
    let source = operation
        .overlay()
        .acquire_base_source(route, 9301)
        .unwrap();
    let view = operation.workspace().view_for_source(source).unwrap();
    let applied = operation
        .workspace()
        .mutate(
            operation.overlay(),
            operation.ports(),
            &view,
            Operation::SetAttributes {
                serial: view.root_serial(),
                mode: Some(0o700),
                mtime: None,
                size: None,
            },
            Time {
                seconds: 123,
                nanoseconds: 0,
            },
        )
        .unwrap();
    let Outcome::Applied { publication, .. } = applied else {
        panic!("{applied:?}");
    };
    drop(view);
    operation
        .overlay()
        .release_base_source(route, source)
        .unwrap();
    publication
}
fn general_jobs(client: &OwnerClient) -> u64 {
    client.diagnostics().unwrap().jobs[ServiceClass::General as usize]
}
fn foreground(client: &OwnerClient) -> DatabaseWork {
    client.diagnostics().unwrap().sql_foreground
}
/// A job that runs statements and changes nothing.
fn count_rows(client: &OwnerClient, route: Route) {
    client
        .call(route, ServiceClass::General, None, |db| db.resources())
        .unwrap();
}

/// A capture waits for the reply of every earlier mutation. It checks once,
/// sleeps with the lock released, and the reply attempt wakes it.
#[test]
fn a_capture_asleep_behind_a_reply_runs_once_the_reply_is_attempted() {
    let fixture = support::Fixture::new("jobs-capture", one_file);
    fixture.fork("lane");
    let workspace = live::bind(&fixture, 93, "lane");
    let route = workspace.route();
    let client = fixture.owner.client();
    let publication = unanswered(&workspace);
    let before = general_jobs(&client);
    let (captured, capture) = mpsc::channel();
    let waiting = client.clone();
    // Not scoped: a capture nobody wakes fails this test and does not hang it.
    std::thread::spawn(move || captured.send(waiting.capture(route)));
    // The check is counted under the hold that puts the capture to sleep.
    let started = Instant::now();
    while general_jobs(&client) == before {
        assert!(started.elapsed() < GUARD, "the capture made no check");
        std::thread::yield_now();
    }
    assert!(capture.try_recv().is_err(), "the reply is still owed");
    client
        .workspace_client(route)
        .unwrap()
        .reply_attempted(publication)
        .unwrap();
    let capture = capture
        .recv_timeout(GUARD)
        .expect("the reply attempt wakes the capture")
        .unwrap();
    client.resolve_failed(route, capture).unwrap();
    workspace.close().unwrap();
    fixture.cleanup();
}

/// Every job adds what it ran to the totals once, whether or not its caller
/// asked for a receipt, and a receipt holds that job's statements alone.
#[test]
fn a_job_is_counted_once_and_a_receipt_holds_that_job_alone() {
    let fixture = support::Fixture::new("jobs-count", one_file);
    fixture.fork("lane");
    let workspace = live::bind(&fixture, 94, "lane");
    let route = workspace.route();
    let client = fixture.owner.client();
    let plain: Vec<u64> = (0..3)
        .map(|_| {
            let before = foreground(&client);
            count_rows(&client, route);
            foreground(&client).since(&before).total().executions
        })
        .collect();
    assert_ne!(plain[0], 0);
    assert_eq!(plain, [plain[0]; 3]);

    let lane = client.workspace_client(route).unwrap();
    let before = client.diagnostics().unwrap();
    let (_, receipt) = lane.resources_observed().unwrap();
    let after = client.diagnostics().unwrap();
    assert_eq!(receipt.jobs, 1);
    assert_eq!(receipt.sql.total().executions, plain[0]);
    assert_eq!(
        after.sql_foreground.since(&before.sql_foreground),
        receipt.sql
    );
    let general = ServiceClass::General as usize;
    assert_eq!(after.jobs[general], before.jobs[general] + 1);
    assert_eq!(
        after.hold_ns[general] - before.hold_ns[general],
        receipt.hold_ns
    );
    workspace.close().unwrap();
    fixture.cleanup();
}

/// A captured page is read in short jobs, so that whoever waits for the
/// Workspace comes in between them. It has the rows that one job would read.
#[test]
fn a_captured_page_is_read_in_short_jobs() {
    const FILES: usize = 600;
    let fixture = support::Fixture::new("jobs-pages", one_file);
    fixture.fork("lane");
    let workspace = live::bind(&fixture, 97, "lane");
    live::change(&workspace, &[support::Change::Mkdir("/new")]);
    for file in 0..FILES {
        let path = format!("/new/n{file:04}");
        live::change(&workspace, &[support::Change::Create(&path, b"x")]);
    }
    let route = workspace.route();
    let client = fixture.owner.client();
    let capture = client.capture(route).unwrap();
    let reader = client.acquire_captured_reader(route, capture, 97).unwrap();
    let port = client.workspace_client(route).unwrap();
    let jobs = |read: &mut dyn FnMut()| {
        let before = general_jobs(&client);
        read();
        general_jobs(&client) - before
    };
    // The files, their directory and the root; three jobs of at most 256.
    let all = client.reader_inodes(route, reader, 0, PAGE_ROWS).unwrap();
    assert_eq!(all.len(), FILES + 2);
    let read = jobs(&mut || assert_eq!(port.captured_inode_page(reader, 0).unwrap(), all));
    assert_eq!(read, 3);
    let after = all[FILES].serial;
    let read = jobs(&mut || assert_eq!(port.captured_inode_page(reader, after).unwrap().len(), 1));
    assert_eq!(read, 1, "a page of few rows is one job");

    let all = client.reader_directory_entries(route, reader, None, PAGE_ROWS);
    let all = all.unwrap();
    assert_eq!(all.len(), FILES + 1);
    for (limit, expected) in [(PAGE_ROWS, 3), (512, 2), (128, 1)] {
        let read = jobs(&mut || {
            let page = port.captured_directory_entry_page(reader, None, limit);
            assert_eq!(page.unwrap(), all[..limit.min(all.len())]);
        });
        assert_eq!(read, expected, "{limit}");
    }
    let new = all
        .iter()
        .find_map(|name| name.serial.filter(|_| name.name == b"new"));
    let new = new.unwrap();
    let names: Vec<_> = all
        .iter()
        .filter(|name| name.parent == new)
        .cloned()
        .collect();
    assert_eq!(names.len(), FILES);
    let read = jobs(&mut || {
        let page = port.captured_directory_entries(reader, new, None);
        assert_eq!(page.unwrap(), names);
        let page = port.captured_directory_entries(reader, new, Some(names[599].name.clone()));
        assert!(page.unwrap().is_empty());
    });
    assert_eq!(read, 3 + 1);
    client.release_captured_reader(route, reader).unwrap();
    client.resolve_failed(route, capture).unwrap();
    workspace.close().unwrap();
    fixture.cleanup();
}

/// A failed job keeps what it ran in its failure, though nobody asked for a
/// receipt, and the totals count it as any other.
#[test]
fn a_failed_job_keeps_its_receipt() {
    let fixture = support::Fixture::new("jobs-failed", one_file);
    fixture.fork("lane");
    let workspace = live::bind(&fixture, 95, "lane");
    let route = workspace.route();
    let client = fixture.owner.client();
    let before = foreground(&client);
    let failed = client
        .call::<(), _>(route, ServiceClass::General, None, |db| {
            db.resources()?;
            Err(OverlayError::Stale)
        })
        .unwrap_err();
    let ran = foreground(&client).since(&before);
    let OwnerError::Attempted(failure) = failed else {
        panic!("{failed:?}");
    };
    assert!(
        matches!(*failure.cause, OwnerError::Overlay(OverlayError::Stale)),
        "{failure:?}"
    );
    assert_eq!(failure.work.jobs, 1);
    assert_ne!(ran.total().executions, 0);
    assert_eq!(failure.work.sql, ran);
    // The next job starts from nothing.
    let before = foreground(&client);
    count_rows(&client, route);
    assert_eq!(
        foreground(&client).since(&before).total().executions,
        ran.total().executions
    );
    workspace.close().unwrap();
    fixture.cleanup();
}

/// A job that finds the lock free waited for nothing; one that finds it held
/// reports how long it waited.
#[test]
fn only_a_job_that_waits_for_the_lock_reports_a_wait() {
    let fixture = support::Fixture::new("jobs-wait", one_file);
    fixture.fork("lane");
    let workspace = live::bind(&fixture, 96, "lane");
    let route = workspace.route();
    let client = fixture.owner.client();
    let waited =
        |client: &OwnerClient| -> u64 { client.diagnostics().unwrap().lock_wait_ns.iter().sum() };
    let before = waited(&client);
    client.state(route).unwrap();
    assert_eq!(waited(&client), before, "the lock was free");

    let started = Instant::now();
    while waited(&client) == before {
        assert!(started.elapsed() < GUARD, "no job reported its wait");
        std::thread::scope(|scope| {
            let (entered, inside) = mpsc::channel();
            let holder = client.clone();
            scope.spawn(move || {
                holder.call(route, ServiceClass::General, None, move |_| {
                    entered.send(()).unwrap();
                    std::thread::sleep(Duration::from_millis(20));
                    Ok(())
                })
            });
            inside.recv_timeout(GUARD).unwrap();
            client.state(route).unwrap();
        });
    }
    workspace.close().unwrap();
    fixture.cleanup();
}

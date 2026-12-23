//! A file unlinked and forgotten by the kernel after a Commit sealed its
//! capture and before construction acquired its reader. The sealed rows are
//! the Commit's input whoever holds them: the Commit publishes the file as it
//! was at the capture, and the next Commit publishes its removal.
use crate::live;
use crate::support;

use layerfs_content::filesystem::PathName;
use layerfs_history::CommitOutcome;
use layerfs_overlay::KernelMount;
use layerfs_store_service::store::{BoundWorkspace, CommitFailure, CommitOptions, CommitSuccess};
use layerfs_store_service::telemetry::{mark_phases, Recording};
use layerfs_vfs::{KernelReadDecision, KernelReadOperation, VisitFacts};
use std::{cell::Cell, rc::Rc, sync::Arc, sync::Once, time::Duration};
use support::{Change, Fixture};

fn tmp() {
    static SET: Once = Once::new();
    SET.call_once(|| std::env::set_var("TMPDIR", env!("CARGO_TARGET_TMPDIR")));
}

fn base(source: &std::path::Path) -> usize {
    std::fs::write(source.join("old.txt"), b"committed before\n").unwrap();
    std::fs::write(source.join("other.txt"), b"other\n").unwrap();
    2
}

fn options() -> CommitOptions {
    CommitOptions {
        caller: None,
        force: false,
        message: Some("sealed unlink".into()),
        expected: None,
        writeback: false,
    }
}

/// The file at `/name` as the kernel looks it up: one reference on `mount`.
fn look_up(workspace: &BoundWorkspace, mount: KernelMount, name: &str) -> u64 {
    let operation = workspace.operation().unwrap();
    let root = mount.root_serial();
    let mut facts = Arc::new(VisitFacts::default());
    loop {
        let visit = operation
            .workspace()
            .kernel_read_visit(
                operation.resident(),
                mount,
                root,
                None,
                KernelReadOperation::Lookup {
                    parent: root,
                    name: PathName::new(name).unwrap(),
                    held: None,
                },
                facts.clone(),
            )
            .unwrap();
        let seen = operation
            .overlay()
            .kernel_observe_visit(operation.workspace().route(), Box::new(visit))
            .unwrap();
        match &seen.decision {
            Some(KernelReadDecision::Value(found)) => return found.inode.serial,
            Some(KernelReadDecision::Needs(needs)) => Arc::make_mut(&mut facts)
                .supply(&operation.workspace().base().unwrap(), needs, None)
                .unwrap(),
            other => panic!("lookup of {name}: {other:?}"),
        }
    }
}

/// Commits, and runs `during` when the capture is sealed and nothing has
/// acquired it yet.
fn commit_with(
    workspace: &BoundWorkspace,
    during: impl FnOnce() + 'static,
) -> Result<CommitSuccess, Box<CommitFailure>> {
    let pending = Rc::new(Cell::new(Some(Box::new(during) as Box<dyn FnOnce()>)));
    let take = pending.clone();
    let recording = Recording::start();
    mark_phases(Some(Box::new(move |name, end| {
        if name == "capture" && end {
            if let Some(during) = take.take() {
                during();
            }
        }
    })));
    let result = workspace.commit_captured(&options());
    mark_phases(None);
    drop(recording);
    assert!(pending.take().is_none(), "the capture was reached");
    result
}

/// Commits `/name`, changed by `change`, while it is removed by `remove` and
/// forgotten in the window; the sealed content is `sealed`.
fn case(id: u8, name: &'static str, change: Change<'_>, remove: Change<'static>, sealed: &str) {
    tmp();
    let fixture = Fixture::new(&format!("sealed-unlink-{id}"), base);
    fixture.fork("lane");
    let workspace = Rc::new(live::bind(&fixture, id, "lane"));
    let mount = {
        let operation = workspace.operation().unwrap();
        let route = operation.workspace().route();
        operation.overlay().kernel_mount(route, 1).unwrap()
    };
    live::change(&workspace, &[change]);
    let serial = look_up(&workspace, mount, name);
    let window = workspace.clone();
    let committed = commit_with(&workspace, move || {
        live::change(&window, &[remove]);
        let operation = window.operation().unwrap();
        operation
            .overlay()
            .kernel_forget(operation.workspace().route(), mount, serial, 1)
            .unwrap();
        // Time for the reclaim thread to take what the release left ready:
        // it makes the loss larger where there is one.
        std::thread::sleep(Duration::from_millis(100));
    })
    .unwrap_or_else(|failure| panic!("{name}: {failure:?}"));
    assert!(
        matches!(committed.history, Some(CommitOutcome::Committed { .. })),
        "{name}: {:?}",
        committed.history
    );
    // Read by a second Workspace, bound at the new head.
    let path = format!("/{name}");
    let reader = live::bind(&fixture, id + 100, "lane");
    let held = live::live(&reader, &path).unwrap();
    let lost = held.iter().zip(sealed.as_bytes()).filter(|(a, b)| a != b);
    assert_eq!(
        (held.len(), lost.count()),
        (sealed.len(), 0),
        "{name}: length and lost bytes of the Commit's file"
    );
    reader.close().unwrap();
    // The change made in the window is the next Commit's.
    let expected = live::live(&workspace, &path)
        .ok()
        .map(|bytes| String::from_utf8(bytes).unwrap());
    let next = workspace.commit_captured(&options()).unwrap();
    assert!(
        matches!(next.history, Some(CommitOutcome::Committed { .. })),
        "{name}: {:?}",
        next.history
    );
    assert_eq!(live::committed(&fixture, "lane", &path), expected);
    let operation = workspace.operation().unwrap();
    let route = operation.workspace().route();
    operation.overlay().kernel_revoke(route, mount).unwrap();
    drop(operation);
    Rc::into_inner(workspace).unwrap().close().unwrap();
    fixture.cleanup();
}

#[test]
fn a_new_file_removed_after_the_capture_is_committed() {
    case(
        61,
        "new.txt",
        Change::Create("/new.txt", b"new\n"),
        Change::Unlink("/new.txt"),
        "new\n",
    );
}

/// Its payload is several maintenance steps: none of it may go.
#[test]
fn a_large_new_file_removed_after_the_capture_is_committed_whole() {
    let text = "0123456789abcde\n".repeat(32 * 1024);
    case(
        62,
        "other.txt",
        Change::SaveOver("/other.txt", text.as_bytes()),
        Change::Unlink("/other.txt"),
        &text,
    );
}

/// The base has this file, so a lost row is no refusal: the Commit would
/// publish the base's content as if nothing had been written.
#[test]
fn an_edited_file_saved_over_after_the_capture_is_committed_as_edited() {
    case(
        63,
        "old.txt",
        Change::Write("/old.txt", b"edited, then sealed\n"),
        Change::SaveOver("/old.txt", b"a later save\n"),
        "edited, then sealed\n",
    );
}

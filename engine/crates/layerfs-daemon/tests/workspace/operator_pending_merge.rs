//! `sandbox.list_workspaces` gives each bound Workspace its `pendingMerge`:
//! `false` for a clean Workspace, `true` for one whose Commit conflicted, on
//! every concurrent poll too, and `false` again once the conflicts are
//! resolved and a Commit publishes. Both halves of the call answer alike: the
//! Workspaces alone (`history: false`) and the whole read model. Over the
//! control-only Service: the Workspaces are bound, changed and committed with
//! no kernel mount.
use crate::fixture;
use layerfs_content::filesystem::PathName;
use layerfs_daemon::workspace::{Failure, Service};
use layerfs_history::{BranchId, ForkRequest, ForkSource, HistoryName, LayerStackId, WorkspaceId};
use layerfs_protocol::daemon::{
    CommitControl, CommitKnowledge, ControlCode, Reply, Request, WorkspaceToken,
};
use layerfs_protocol::sdk::{SdkCall, SdkValue};
use layerfs_vfs::{Operation, Outcome, Position, Time};
use std::{
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

/// Paths to conflict on.
const PATHS: usize = 100;
/// Polls of the Workspace list per thread.
const POLLS: usize = 500;
/// Threads polling the Workspace list at once.
const POLLERS: usize = 4;

fn mount(service: &Service, branch: BranchId, tag: u8) -> WorkspaceToken {
    match service
        .execute_control(&Request::Mount {
            workspace: WorkspaceId::from_authority([tag; 32]).unwrap(),
            target: layerfs_protocol::daemon::BindTarget::Id(branch),
            place: layerfs_protocol::daemon::MountPlace::default(),
            options: layerfs_protocol::daemon::MountOptions::default(),
        })
        .unwrap()
        .reply
    {
        Reply::Mounted { token, .. } => token,
        other => panic!("{other:?}"),
    }
}

/// A new installed Store whose Branch `lane` has two Workspaces bound on the
/// control-only Service: `tag`'s, the one that will conflict, and the one
/// whose Commit moves the head under it.
fn bound(label: &str, tag: u8) -> (fixture::Fixture, [WorkspaceToken; 2]) {
    let f = fixture::Fixture::new(label);
    let store = &f.installed.opened.store;
    let stack = LayerStackId::from_authority([54; 16]);
    let base = store
        .history()
        .layer_stack(stack)
        .unwrap()
        .unwrap()
        .head_layer;
    let branch = BranchId::from_authority([tag; 16]);
    store
        .history()
        .fork(&ForkRequest {
            stack,
            branch,
            name: HistoryName::new("lane").unwrap(),
            source: ForkSource::Layer(base),
        })
        .unwrap();
    let tokens = [tag, tag + 1].map(|tag| mount(&f.service, branch, tag));
    (f, tokens)
}

/// Unmounts both Workspaces, then closes the Service and the Store.
fn released(f: fixture::Fixture, [ours, theirs]: [WorkspaceToken; 2]) {
    for token in [ours, theirs] {
        let closed = f.service.unmount(token).unwrap();
        if closed.reply == Reply::UnmountPending(token, CommitKnowledge::Absent) {
            // The reclaim thread is on what a Commit left: the close goes on.
            let deadline = Instant::now() + Duration::from_secs(30);
            while !matches!(
                f.service.execute_control(&Request::Status(token)),
                Err(Failure::Rejected(ControlCode::Missing, _))
            ) {
                assert!(Instant::now() < deadline, "the pending close ends");
                std::thread::sleep(Duration::from_millis(2));
            }
        } else {
            assert_eq!(
                closed.reply,
                Reply::Unmounted(token, CommitKnowledge::Absent)
            );
        }
    }
    f.cleanup();
}

/// `count` paths to conflict on, in path order.
fn paths(count: usize) -> Vec<String> {
    (0..count)
        .map(|n| format!("/conflict-{n:04}.txt"))
        .collect()
}

/// Gives each path in `paths` the bytes of `side` in the Workspace `token`
/// names: created when `create`, else re-saved the way an editor saves, the
/// bytes going to a new sibling that is renamed over the path.
fn write(service: &Service, token: WorkspaceToken, paths: &[String], side: &str, create: bool) {
    static NEXT: AtomicU64 = AtomicU64::new(100);
    let scope = service.operation(token).unwrap();
    let route = scope.workspace().route();
    let source = scope
        .overlay()
        .acquire_base_source(route, NEXT.fetch_add(1, Ordering::Relaxed))
        .unwrap();
    let view = scope.workspace().view_for_source(source).unwrap();
    let apply = |change: Operation| {
        let applied = scope
            .workspace()
            .mutate(scope.overlay(), scope.ports(), &view, change, now())
            .unwrap();
        let Outcome::Applied { publication, stat } = applied else {
            panic!("{applied:?}")
        };
        scope.overlay().reply_attempted(publication).unwrap();
        stat.map(|stat| stat.serial)
    };
    let root = view.root_serial();
    for (n, path) in paths.iter().enumerate() {
        let (_, name) = path.rsplit_once('/').unwrap();
        let name = PathName::new(name).unwrap();
        let bytes = || format!("{side} change {n}\n").into_bytes().into();
        let (created, saved) = match create {
            true => (name.clone(), None),
            false => (
                PathName::new(&format!("{}.save", name.as_str())).unwrap(),
                Some(name),
            ),
        };
        let serial = apply(Operation::Create {
            parent: root,
            name: created.clone(),
            mode: 0o644,
        })
        .expect("the file is created");
        apply(Operation::Write {
            serial,
            position: Position::At(0),
            data: bytes(),
        });
        if let Some(name) = saved {
            apply(Operation::Rename {
                parent: root,
                name: created,
                new_parent: root,
                new_name: name,
                replace: true,
                destination_path: None,
            });
        }
    }
    drop(view);
    scope.overlay().release_base_source(route, source).unwrap();
}

/// The time of a change: now.
fn now() -> Time {
    let since = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    Time {
        seconds: since.as_secs() as i64,
        nanoseconds: since.subsec_nanos(),
    }
}

/// One product Commit of the Workspace `token` names: its reply.
fn commit(service: &Service, token: WorkspaceToken) -> Reply {
    service
        .execute_control(&Request::Commit(
            CommitControl {
                caller: None,
                token,
                force: false,
                message: None,
                expected: None,
            },
            None,
        ))
        .unwrap()
        .reply
}

/// The answer of `sandbox.list_workspaces`, with the history or without it.
fn listed(service: &Service, history: bool) -> SdkValue {
    match service
        .execute_control(&Request::Sdk(SdkCall {
            method: "sandbox.list_workspaces".into(),
            args: SdkValue::map([
                ("project", SdkValue::text("project")),
                ("history", SdkValue::Bool(history)),
            ]),
        }))
        .unwrap()
        .reply
    {
        Reply::Sdk(answer) => answer,
        other => panic!("{other:?}"),
    }
}

/// `pendingMerge` of the Workspace `token` names: the boolean `answer` lists.
fn pending_merge(answer: &SdkValue, token: WorkspaceToken) -> bool {
    let Some(SdkValue::List(workspaces)) = answer.get("workspaces") else {
        panic!("no Workspaces in the answer: {answer:?}")
    };
    let view = workspaces
        .iter()
        .find(|view| view.get_int("namespace") == Some(token.namespace))
        .expect("the Workspace is listed");
    match view.get("pendingMerge") {
        Some(SdkValue::Bool(pending)) => *pending,
        Some(other) => panic!("`pendingMerge` is not a boolean: {other:?}"),
        None => panic!("`pendingMerge` is not listed: {view:?}"),
    }
}

/// `ours` and `theirs` create the same files, `theirs` publishes, and `ours`
/// commits over that head: every path conflicts and nothing is published.
fn conflict(service: &Service, [ours, theirs]: [WorkspaceToken; 2], paths: &[String]) {
    write(service, ours, paths, "ours", true);
    write(service, theirs, paths, "theirs", true);
    assert!(matches!(
        commit(service, theirs),
        Reply::Committed {
            merged: None,
            folded: false,
            ..
        }
    ));
    let Reply::Conflict(report) = commit(service, ours) else {
        panic!("the Commit did not conflict")
    };
    let conflicted: Vec<&str> = report.conflicts.iter().map(|c| c.path.as_str()).collect();
    assert_eq!(conflicted, paths);
}

#[test]
fn pending_merge_is_false_then_true_then_false_with_and_without_history() {
    let (f, [ours, theirs]) = bound("pending-merge-inspect", 71);
    let service = &f.service;
    let paths = paths(PATHS);

    // Clean Workspaces: no merge is pending in either half of the answer.
    for history in [false, true] {
        let answer = listed(service, history);
        assert!(!pending_merge(&answer, ours));
        assert!(!pending_merge(&answer, theirs));
    }

    conflict(service, [ours, theirs], &paths);
    for history in [false, true] {
        let answer = listed(service, history);
        assert!(pending_merge(&answer, ours));
        assert!(!pending_merge(&answer, theirs));
    }

    // `ours` resolves every file and publishes: no merge is pending any more.
    write(service, ours, &paths, "resolved", false);
    assert!(matches!(
        commit(service, ours),
        Reply::Committed {
            merged: None,
            folded: false,
            ..
        }
    ));
    for history in [false, true] {
        let answer = listed(service, history);
        assert!(!pending_merge(&answer, ours));
        assert!(!pending_merge(&answer, theirs));
    }

    released(f, [ours, theirs]);
}

#[test]
fn concurrent_polls_of_a_conflicted_workspace_list_it_pending() {
    let (f, tokens @ [ours, _]) = bound("pending-merge-polls", 81);
    let service = &f.service;
    conflict(service, tokens, &paths(PATHS));

    // Every poll of every thread lists the conflicted Workspace as pending.
    std::thread::scope(|scope| {
        for _ in 0..POLLERS {
            scope.spawn(|| {
                for _ in 0..POLLS {
                    assert!(pending_merge(&listed(service, false), ours));
                }
            });
        }
    });
    assert!(pending_merge(&listed(service, true), ours));

    released(f, tokens);
}

//! Authenticated control over an actually installed Store and one real owner.
#[path = "../support/by_id.rs"]
mod by_id;
#[path = "../../../../../engine/crates/layerfs-daemon/tests/support/install/control_fixture.rs"]
mod fixture;
#[path = "../../../../../engine/crates/layerfs-daemon/tests/support/gate/held_writer.rs"]
mod held_writer;
#[allow(dead_code)]
#[path = "../support/serve.rs"]
mod serve;
#[allow(dead_code)]
#[path = "../../../../../engine/crates/layerfs-daemon/tests/support/install/host.rs"]
mod support;
use by_id::ById as _;
use layerfs_daemon::workspace::Service;
use layerfs_history::{BranchId, CommitOutcome, WorkspaceId};
use layerfs_protocol::daemon::{Activity, ControlCode, Reply, Request, WorkspaceToken};
use layerfs_sandbox::internal::Control;
use layerfs_sandbox::OperationCause;
use std::sync::{
    atomic::{AtomicU8, Ordering},
    mpsc, Arc,
};
use std::time::Duration;
fn destroy_unknown(client: &mut Control, token: WorkspaceToken) {
    let Reply::Revoked(closed, ticket) = client.call(Request::RevokeForUnmount(token)).unwrap()
    else {
        panic!("expected destructive revocation");
    };
    assert_eq!(closed, token);
    assert_eq!(
        client.call(Request::DetachRevoked(token, ticket)).unwrap(),
        Reply::UnmountPending(token, layerfs_protocol::daemon::CommitKnowledge::Unknown)
    );
}

/// The first byte of the Workspace's file `file`, as it is now.
fn first_byte(service: &Service, token: WorkspaceToken) -> Vec<u8> {
    let op = service.operation(token).unwrap();
    let route = op.workspace().route();
    let source = op.overlay().acquire_base_source(route, 1).unwrap();
    let view = op.workspace().view_for_source(source).unwrap();
    let name = layerfs_content::filesystem::PathName::new("file").unwrap();
    let file = view
        .lookup(op.overlay(), view.root_serial(), &name)
        .unwrap();
    let mut bytes = Vec::new();
    view.read(op.overlay(), file.serial, 0, 1, &mut bytes)
        .unwrap();
    drop(view);
    op.overlay().release_base_source(route, source).unwrap();
    bytes
}

fn identity(tag: u8) -> WorkspaceId {
    WorkspaceId::from_authority([tag; 32]).unwrap()
}
fn mount(
    client: &mut Control,
    workspace: WorkspaceId,
    branch: BranchId,
) -> (WorkspaceToken, layerfs_history::BranchSnapshot) {
    let bound = layerfs_sandbox::internal::workspace(client)
        .bind(workspace, branch)
        .unwrap();
    (bound.token, bound.binding)
}
fn committed(client: &mut Control, token: WorkspaceToken) -> layerfs_history::CommitRecord {
    match layerfs_sandbox::internal::workspace(client)
        .commit(token)
        .unwrap()
    {
        CommitOutcome::Committed { record: value, .. } => *value,
        other => panic!("{other:?}"),
    }
}
fn status(
    client: &mut Control,
    token: WorkspaceToken,
) -> layerfs_protocol::daemon::WorkspaceStatus {
    layerfs_sandbox::internal::workspace(client)
        .status(token)
        .unwrap()
}
fn close(client: &mut Control, token: WorkspaceToken) {
    let ticket = layerfs_sandbox::internal::workspace(client)
        .revoke_for_unmount(token)
        .unwrap();
    layerfs_sandbox::internal::workspace(client)
        .detach_revoked(token, ticket)
        .unwrap();
}

fn serve(
    service: Arc<Service>,
    tag: Arc<AtomicU8>,
    last: WorkspaceId,
    policy: layerfs_content::ConstructionPolicy,
) -> (Control, support::Worker<usize>) {
    let (channel, worker) = support::pair(move |connection| {
        let mut count = 0;
        loop {
            let served = serve::serve_one(&service, connection, |save, _, snapshot| {
                fixture::construct(save, snapshot, tag.load(Ordering::Acquire), policy)
            })
            .unwrap();
            count += 1;
            if let Ok(success) = &served.outcome {
                if let Some(commit) = &success.commit {
                    println!(
                        "CONTROL_COMMIT writes={} initial={} refills={} publication={} history=1",
                        commit.storage.reserve + commit.storage.publish + 1,
                        commit.storage.initial_reservations,
                        commit.storage.reservation_refills,
                        commit.storage.publish
                    );
                }
            }
            let done = matches!(served.call.request, Request::DetachRevoked(token, _) if token.workspace == last)
                && served.outcome.is_ok();
            drop(served);
            if done {
                return count;
            }
        }
    });
    (Control::new(channel), worker)
}
#[test]
fn control_busy_keeps_the_channel_healthy_for_a_later_explicit_call() {
    let f = fixture::Fixture::new("control-busy");
    let branch = f.host.project.branch.branch.id;
    let last = identity(81);
    let tag = Arc::new(AtomicU8::new(b'Q'));
    let (mut client, worker) = serve(
        f.service.clone(),
        tag,
        last,
        f.installed.opened.store.policy().construction(),
    );
    let (token, _) = mount(&mut client, last, branch);
    fixture::write(&f.service, token, b'Q');
    let writer =
        held_writer::HeldWriter::acquire(&std::path::PathBuf::from(&f.installed.manifest.locator));
    assert!(
        matches!(layerfs_sandbox::internal::workspace(&mut client).commit(token).unwrap_err().cause, OperationCause::Remote(value) if value.code==ControlCode::Busy)
    );
    writer.release();
    let observed = status(&mut client, token);
    assert_eq!(observed.activity, Activity::Idle);
    // The status may count no change yet: the reclaim thread can give them back
    // after the answer. A read finds what was written at any time.
    assert_eq!(first_byte(&f.service, token), b"Q");
    committed(&mut client, token);
    close(&mut client, token);
    assert_eq!(worker.join(), 6);
    f.cleanup();
}
#[test]
fn original_lost_control_reply_is_not_replayed_or_settled_by_an_observer() {
    let f = fixture::Fixture::new("control-lost");
    let branch = f.host.project.branch.branch.id;
    let last = identity(85);
    let service = f.service.clone();
    let (send_entered, entered) = mpsc::sync_channel(1);
    let (send_release, release) = mpsc::sync_channel(1);
    let (send_fence, fence) = mpsc::sync_channel(1);
    let policy = f.installed.opened.store.policy().construction();
    let (channel, worker) = support::pair(move |connection| {
        send_fence.send(connection.close_handle().unwrap()).unwrap();
        let mounted = serve::serve_one(&service, connection, |_, _, _| unreachable!()).unwrap();
        assert!(mounted.outcome.is_ok());
        drop(mounted);
        serve::serve_one(&service, connection, |save, _, snapshot| {
            send_entered.send(()).unwrap();
            release.recv_timeout(Duration::from_secs(3)).unwrap();
            fixture::construct(save, snapshot, b'L', policy)
        })
    });
    let mut client = Control::new(channel);
    let (token, _) = mount(&mut client, last, branch);
    fixture::write(&f.service, token, b'L');
    let server_fence = fence.recv_timeout(Duration::from_secs(3)).unwrap();
    let calling =
        std::thread::spawn(move || layerfs_sandbox::internal::workspace(&mut client).commit(token));
    entered.recv_timeout(Duration::from_secs(3)).unwrap();
    server_fence.close().unwrap();
    send_release.send(()).unwrap();
    let failure = calling.join().unwrap().unwrap_err();
    assert_eq!(
        failure.request,
        Request::Commit(
            layerfs_protocol::daemon::CommitControl {
                caller: None,
                token,
                force: false,
                message: None,
                expected: None,
            },
            None
        )
    );
    let OperationCause::Exchange(original) = &failure.cause else {
        panic!("expected original exchange custody: {failure:?}");
    };
    assert_eq!(original.call.request, failure.request);
    assert!(original.attempted && original.received.is_none());
    let delivery = worker.join().unwrap_err();
    let served = delivery.original.as_ref().unwrap();
    let success = served.outcome.as_ref().unwrap();
    let published = success.commit.as_ref().unwrap();
    assert!(matches!(
        published.history,
        Some(CommitOutcome::Committed { .. })
    ));
    let observer = f
        .installed
        .opened
        .store
        .history()
        .branch_snapshot(branch)
        .unwrap()
        .unwrap();
    assert_eq!(
        observer.effective_root,
        match &published.history {
            Some(CommitOutcome::Committed { record, .. }) => record.root,
            _ => unreachable!(),
        }
    );
    assert!(
        original.received.is_none(),
        "observer cannot settle original lost reply"
    );
    println!(
        "CONTROL_LOST_ORIGINAL client={original:?} daemon_reply={:?} capture={:?}",
        success.reply, published.capture
    );
    println!("CONTROL_LOST_REPLY client_original_unknown=true daemon_original_known_commit=true replay=false observer_does_not_settle=true");
    drop((delivery, failure));
    f.cleanup();
}

#[test]
fn another_channel_observes_running_commit_and_refuses_release_before_effect() {
    let f = fixture::Fixture::new("control-concurrent");
    let branch = f.host.project.branch.branch.id;
    let service = f.service.clone();
    let policy = f.installed.opened.store.policy().construction();
    let (send_entered, entered) = mpsc::sync_channel(1);
    let (send_release, release) = mpsc::sync_channel(1);
    let (channel, worker) = support::pair(move |connection| {
        let mounted = serve::serve_one(&service, connection, |_, _, _| unreachable!()).unwrap();
        drop(mounted);
        serve::serve_one(&service, connection, |save, _, snapshot| {
            send_entered.send(()).unwrap();
            release.recv_timeout(Duration::from_secs(3)).unwrap();
            fixture::construct(save, snapshot, b'R', policy)
        })
    });
    let mut client = Control::new(channel);
    let (token, original) = mount(&mut client, identity(88), branch);
    fixture::write(&f.service, token, b'R');
    let calling = std::thread::spawn(move || {
        client.call(Request::Commit(
            layerfs_protocol::daemon::CommitControl {
                caller: None,
                token,
                force: false,
                message: None,
                expected: None,
            },
            None,
        ))
    });
    entered.recv_timeout(Duration::from_secs(3)).unwrap();
    let service = f.service.clone();
    let (channel, observing) = support::pair(move |connection| {
        for _ in 0..2 {
            let served = serve::serve_one(&service, connection, |_, _, _| unreachable!()).unwrap();
            drop(served);
        }
    });
    let mut observer = Control::new(channel);
    let sql = f.statements();
    let observed = status(&mut observer, token);
    assert_eq!(observed.activity, Activity::Committing);
    assert_eq!(observed.binding, original);
    assert!(observed.local.is_some());
    assert_eq!(f.statements(), sql);
    // The control Status no longer carries the capture: the Workspace's own
    // engine row, observed on its owner, proves the running Commit holds it.
    let route = f.service.operation(token).unwrap().workspace().route();
    let local = f.owner.client().observe_state(route).unwrap();
    assert!(local.captured.is_some(), "{local:?}");
    assert!(
        matches!(observer.call(Request::Commit(layerfs_protocol::daemon::CommitControl { caller: None, token, force: false, message: None, expected: None }, None)).unwrap(), Reply::Refused(value) if value.code == ControlCode::Busy)
    );
    observing.join();
    send_release.send(()).unwrap();
    assert!(matches!(
        calling.join().unwrap().unwrap(),
        Reply::Committed {
            outcome: CommitOutcome::Committed { .. },
            merged: None,
            folded: false
        }
    ));
    let completed = worker.join().unwrap();
    assert!(completed.outcome.is_ok());
    drop(completed);
    println!("CONTROL_CONCURRENT status_while_constructing=true Store_SQL_for_status=0 release=Busy_before_effect later_commit=Committed");
    f.cleanup();
}

/// An original local uncertainty (the overlay's outcome unknown) keeps the
/// capture. Only destructive unmount may take the broken Workspace.
#[test]
fn an_original_local_unknown_blocks_another_commit_but_allows_unmount() {
    let f = fixture::Fixture::new("control-unknown");
    let branch = f.host.project.branch.branch.id;
    let service = f.service.clone();
    let (channel, worker) = support::pair(move |connection| {
        drop(serve::serve_one(&service, connection, |_, _, _| unreachable!()).unwrap());
        let original = serve::serve_one(&service, connection, |_, _, _| {
            Err(layerfs_store_service::store::CommitError::Workspace(
                layerfs_vfs::WorkspaceError::Overlay(layerfs_overlay::OverlayError::Uncertain {
                    cause: Box::new(layerfs_overlay::OverlayError::Broken),
                    completion: None,
                }),
            ))
        })
        .unwrap();
        // Status, refused Commit, revocation and detach.
        for _ in 0..4 {
            drop(
                serve::serve_one(&service, connection, |_, _, _| {
                    unreachable!("unresolved constructor cannot enter")
                })
                .unwrap(),
            );
        }
        original
    });
    let mut client = Control::new(channel);
    let (token, binding) = mount(&mut client, identity(89), branch);
    fixture::write(&f.service, token, b'U');
    assert!(
        matches!(client.call(Request::Commit(layerfs_protocol::daemon::CommitControl { caller: None, token, force: false, message: None, expected: None }, None)).unwrap(),Reply::Refused(value) if value.code==ControlCode::Unknown)
    );
    let observed = status(&mut client, token);
    assert_eq!(observed.activity, Activity::Uncertain);
    assert_eq!(observed.binding, binding);
    assert!(observed.published.is_none());
    assert!(observed.local.is_none());
    assert!(observed.broken.is_some());
    assert!(
        matches!(client.call(Request::Commit(layerfs_protocol::daemon::CommitControl { caller: None, token, force: false, message: None, expected: None }, None)).unwrap(),Reply::Refused(value) if value.code == ControlCode::Failed && value.phase == "workspace:broken")
    );
    destroy_unknown(&mut client, token);
    let retained = worker.join();
    assert!(retained.outcome.is_err());
    println!("CONTROL_UNKNOWN producer_original_retained=true unmount=pending/unknown another_commit=broken no_reentry=true");
    drop(retained);
    f.cleanup();
}

/// Finding #4: an unknown Store outcome during construction, before the
/// Publish phase, cannot have published. The capture folds back, the reply
/// is `Failed`, the Workspace stays `Idle`, the change is kept, and a later
/// Commit and release of the unattached binding are admitted.
#[test]
fn a_store_unknown_before_publication_folds_back_and_admits_a_commit() {
    let f = fixture::Fixture::new("control-unknown-folds");
    let branch = f.host.project.branch.branch.id;
    let service = f.service.clone();
    let policy = f.installed.opened.store.policy().construction();
    let (channel, worker) = support::pair(move |connection| {
        drop(serve::serve_one(&service, connection, |_, _, _| unreachable!()).unwrap());
        let original = serve::serve_one(&service, connection, |_, _, _| {
            Err(layerfs_store_service::store::CommitError::Storage(
                layerfs_storage::StorageError::UnknownOutcome {
                    original: Box::new(layerfs_storage::StorageError::Integrity(
                        "original producer uncertainty",
                    )),
                },
            ))
        })
        .unwrap();
        drop(serve::serve_one(&service, connection, |_, _, _| unreachable!()).unwrap());
        drop(
            serve::serve_one(&service, connection, |save, _, snapshot| {
                fixture::construct(save, snapshot, b'U', policy)
            })
            .unwrap(),
        );
        drop(serve::serve_one(&service, connection, |_, _, _| unreachable!()).unwrap());
        drop(serve::serve_one(&service, connection, |_, _, _| unreachable!()).unwrap());
        original
    });
    let mut client = Control::new(channel);
    let (token, binding) = mount(&mut client, identity(90), branch);
    fixture::write(&f.service, token, b'U');
    let reply = client
        .call(Request::Commit(
            layerfs_protocol::daemon::CommitControl {
                caller: None,
                token,
                force: false,
                message: None,
                expected: None,
            },
            None,
        ))
        .unwrap();
    assert!(
        matches!(&reply, Reply::Refused(value) if value.code == ControlCode::Failed),
        "{reply:?}"
    );
    let observed = status(&mut client, token);
    assert_eq!(observed.activity, Activity::Idle);
    assert_eq!(observed.binding, binding);
    assert!(observed.published.is_none());
    let record = committed(&mut client, token);
    assert_eq!(record.parent, binding.branch.head_commit);
    close(&mut client, token);
    let original = worker.join();
    let failed = match &original.outcome {
        Err(layerfs_daemon::workspace::Failure::Commit(failed)) => failed,
        other => panic!("{:?}", other.as_ref().err()),
    };
    assert!(failed.locally_settled && !failed.uncertain());
    println!("CONTROL_UNKNOWN_FOLDS producer_unknown_before_publish=Failed capture=folded_back later_commit=Committed release=allowed");
    drop(original);
    f.cleanup();
}
#[test]
fn owner_loss_before_dispatch_prevents_publication() {
    let f = fixture::Fixture::new("control-local-failure");
    let branch = f.host.project.branch.branch.id;
    let service = f.service.clone();
    let policy = f.installed.opened.store.policy().construction();
    let (send_entered, entered) = mpsc::sync_channel(1);
    let (send_release, release) = mpsc::sync_channel(1);
    let (channel, worker) = support::pair(move |connection| {
        drop(serve::serve_one(&service, connection, |_, _, _| unreachable!()).unwrap());
        let original = serve::serve_one(&service, connection, |save, _, snapshot| {
            let root = fixture::construct(save, snapshot, b'V', policy)?;
            send_entered.send(()).unwrap();
            release.recv_timeout(Duration::from_secs(3)).unwrap();
            Ok(root)
        })
        .unwrap();
        let status = serve::serve_one(&service, connection, |_, _, _| unreachable!()).unwrap();
        assert!(status
            .outcome
            .as_ref()
            .unwrap()
            .observation_failure
            .is_some());
        drop(status);
        drop(serve::serve_one(&service, connection, |_, _, _| unreachable!()).unwrap());
        drop(serve::serve_one(&service, connection, |_, _, _| unreachable!()).unwrap());
        original
    });
    let mut client = Control::new(channel);
    let (token, binding) = mount(&mut client, identity(90), branch);
    fixture::write(&f.service, token, b'V');
    let calling = std::thread::spawn(move || {
        let reply = client.call(Request::Commit(
            layerfs_protocol::daemon::CommitControl {
                caller: None,
                token,
                force: false,
                message: None,
                expected: None,
            },
            None,
        ));
        (client, reply)
    });
    entered.recv_timeout(Duration::from_secs(3)).unwrap();
    f.owner.stop().unwrap();
    send_release.send(()).unwrap();
    let (mut client, reply) = calling.join().unwrap();
    let Reply::Refused(refusal) = reply.unwrap() else {
        panic!("owner loss must fence publication");
    };
    assert!(refusal.published.is_none());
    assert_eq!(refusal.code, ControlCode::Unknown);
    let before = f.installed.opened.diagnostics().unwrap().writer.statements;
    let observed = status(&mut client, token);
    assert_eq!(observed.activity, Activity::Uncertain);
    assert_eq!(observed.binding, binding);
    assert!(observed.published.is_none());
    assert!(observed.local.is_none());
    assert_eq!(
        f.installed.opened.diagnostics().unwrap().writer.statements,
        before
    );
    destroy_unknown(&mut client, token);
    let original = worker.join();
    assert!(original.outcome.is_err());
    println!("CONTROL_LOCAL_FAILURE publication=fenced engine=unavailable Store_SQL_for_status=0 unmount=pending/unknown");
    drop((original, f.service, f.installed));
    f.host.cleanup();
}

#[test]
fn product_control_commit_captures_the_frontier_releases_its_owners_and_is_then_up_to_date() {
    let f = fixture::Fixture::new("product-producer");
    let branch = f.host.project.branch.branch.id;
    let success = f
        .service
        .execute_control(&Request::Mount {
            workspace: identity(87),
            target: layerfs_protocol::daemon::BindTarget::Id(branch),
            place: layerfs_protocol::daemon::MountPlace::default(),
            options: layerfs_protocol::daemon::MountOptions::default(),
        })
        .unwrap();
    let (token, bound) = match &success.reply {
        Reply::Mounted { token, binding, .. } => (*token, binding.clone()),
        other => panic!("{other:?}"),
    };
    drop(success);
    fixture::write(&f.service, token, b'Q');
    let status = |token| match f
        .service
        .execute_control(&Request::Status(token))
        .unwrap()
        .reply
    {
        Reply::Status(v) => v,
        other => panic!("{other:?}"),
    };
    let before = status(token);
    // A stale namespace is refused before admission, capture or Save.
    let sql = f.statements();
    assert!(matches!(
        f.service.execute_control(&Request::Commit(
            layerfs_protocol::daemon::CommitControl {
                caller: None,
                token: WorkspaceToken {
                    namespace: token.namespace + 1,
                    ..token
                },
                force: false,
                message: None,
                expected: None,
            },
            None
        )),
        Err(layerfs_daemon::workspace::Failure::Rejected(
            ControlCode::Invalid,
            _
        ))
    ));
    assert_eq!(status(token), before, "no epoch, capture or install effect");
    assert_eq!(f.statements(), sql, "no Store SQL for a refused token");
    // The product route: no caller constructor exists on this path.
    let done = f
        .service
        .execute_control(&Request::Commit(
            layerfs_protocol::daemon::CommitControl {
                caller: None,
                token,
                force: false,
                message: None,
                expected: None,
            },
            None,
        ))
        .unwrap();
    let record = match &done.reply {
        Reply::Committed {
            outcome: CommitOutcome::Committed { record, .. },
            merged: None,
            folded: false,
        } => record.clone(),
        other => panic!("{other:?}"),
    };
    assert_ne!(record.root, bound.effective_root);
    assert_eq!(record.parent, bound.branch.head_commit);
    let commit = done.commit.as_ref().expect("original Commit receipt");
    let namespace = commit.namespace.as_ref().expect("product constructor ran");
    assert!(!namespace.retained(), "{namespace:?}");
    assert_eq!(namespace.released.len(), 2, "reader, then operation owner");
    assert!(namespace.release_error.is_none() && namespace.custody.is_none());
    let work = namespace.work.expect("producer work");
    assert!(
        work.inode_rows > 0 && work.files_constructed > 0,
        "{work:?}"
    );
    assert!(namespace.counters.is_some());
    println!(
        "PRODUCT_COMMIT inode_rows={} entry_rows={} files={} record_jobs={} released=2",
        work.inode_rows, work.entry_rows, work.files_constructed, work.record_jobs
    );
    drop(done);
    let after = status(token);
    assert_eq!(after.activity, Activity::Idle);
    assert_eq!(after.binding.effective_root, record.root);
    assert_eq!(after.binding.branch.head_commit, Some(record.id));
    // Unchanged: the same head and root, no new Commit record.
    let again = f
        .service
        .execute_control(&Request::Commit(
            layerfs_protocol::daemon::CommitControl {
                caller: None,
                token,
                force: false,
                message: None,
                expected: None,
            },
            None,
        ))
        .unwrap();
    assert!(
        matches!(&again.reply, Reply::Committed { outcome: CommitOutcome::UpToDate { head: Some(head), root }, merged: None, folded: false } if *head == record.id && *root == record.root),
        "{:?}",
        again.reply
    );
    // Answered before capture (#352 c04): no constructor, owner or Save.
    let unchanged = again.commit.as_ref().unwrap();
    assert!(unchanged.namespace.is_none() && unchanged.capture.is_none());
    assert_eq!(unchanged.saved, Default::default());
    drop(again);
    // A new Workspace binds the published root. Only the root identity is
    // compared here; the committed bytes are read back in product_commit.
    let other = match f
        .service
        .execute_control(&Request::Mount {
            workspace: identity(88),
            target: layerfs_protocol::daemon::BindTarget::Id(branch),
            place: layerfs_protocol::daemon::MountPlace::default(),
            options: layerfs_protocol::daemon::MountOptions::default(),
        })
        .unwrap()
        .reply
    {
        Reply::Mounted { token, binding, .. } => {
            assert_eq!(binding.effective_root, record.root);
            token
        }
        other => panic!("{other:?}"),
    };
    f.service.unmount(other).unwrap();
    f.service.unmount(token).unwrap();
    f.cleanup();
}
#[test]
fn revocation_checks_tokens_and_detach_reports_pending_cleanup() {
    use layerfs_daemon::workspace::Failure;
    let f = fixture::Fixture::new("control-force-unattached");
    let branch = f.host.project.branch.branch.id;
    let last = identity(91);
    let (mut client, worker) = serve(
        f.service.clone(),
        Arc::new(AtomicU8::new(b'F')),
        identity(93),
        f.installed.opened.store.policy().construction(),
    );
    let (token, binding) = mount(&mut client, last, branch);
    let before = status(&mut client, token);
    // The token refusals come first and leave the binding alone: a stale
    // namespace, then an absent Workspace.
    let revoke = |token| f.service.execute_control(&Request::RevokeForUnmount(token));
    assert!(matches!(
        revoke(WorkspaceToken {
            namespace: token.namespace + 1,
            ..token
        }),
        Err(Failure::Rejected(ControlCode::Invalid, _))
    ));
    assert!(matches!(
        revoke(WorkspaceToken {
            workspace: identity(92),
            ..token
        }),
        Err(Failure::Rejected(ControlCode::Missing, _))
    ));
    // No effect: the same idle binding and retained publication.
    let after = status(&mut client, token);
    assert_eq!(after.activity, Activity::Idle);
    assert_eq!(
        (&after.binding, &after.published, &after.broken),
        (&before.binding, &before.published, &before.broken)
    );
    assert_eq!(after.binding, binding);
    let mut api = layerfs_sandbox::internal::workspace(&mut client);
    let ticket = api.revoke_for_unmount(token).unwrap();
    assert_eq!(
        api.detach_revoked(token, ticket).unwrap(),
        layerfs_sandbox::Unmounted::Pending(layerfs_protocol::daemon::CommitKnowledge::Absent)
    );
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    loop {
        match client.call(Request::Status(token)).unwrap() {
            Reply::Status(_) if std::time::Instant::now() < deadline => std::thread::yield_now(),
            // the last request may still hold the Workspace's files
            Reply::Refused(value)
                if value.code == ControlCode::Busy && std::time::Instant::now() < deadline =>
            {
                std::thread::yield_now()
            }
            Reply::Refused(value) => {
                assert_eq!(value.code, ControlCode::Missing, "{value:?}");
                assert_eq!(value.phase, "admission");
                break;
            }
            other => panic!("{other:?}"),
        }
    }
    // A distinct final binding ends the worker loop.
    let (final_token, _snapshot) = mount(&mut client, identity(93), branch);
    close(&mut client, final_token);
    let served = worker.join();
    println!(
        "CONTROL_FORCE_UNATTACHED reply=UnmountPending reused_status=Missing stale_namespace=Invalid absent=Missing refusals_unchanged={} activity={:?} served={served}",
        (after.activity, &after.published) == (before.activity, &before.published),
        after.activity
    );
    f.cleanup();
}
#[test]
fn a_definite_commit_failure_whose_capture_is_not_resolved_answers_unknown() {
    use {
        layerfs_daemon::workspace::Failure,
        layerfs_store_service::store::{CommitError, CommitPhase},
    };
    let f = fixture::Fixture::new("control-unresolved");
    let branch = f.host.project.branch.branch.id;
    let service = f.service.clone();
    let (send_entered, entered) = mpsc::sync_channel(1);
    let (send_release, release) = mpsc::sync_channel(1);
    let (channel, worker) = support::pair(move |connection| {
        drop(serve::serve_one(&service, connection, |_, _, _| unreachable!()).unwrap());
        // A definite refusal by itself: it maps to Busy. The engine is gone
        // when the driver makes its one local resolution of the capture.
        let original = serve::serve_one(&service, connection, |_, _, _| {
            send_entered.send(()).unwrap();
            release.recv_timeout(Duration::from_secs(3)).unwrap();
            Err(CommitError::Storage(layerfs_storage::StorageError::Busy))
        })
        .unwrap();
        // Status, revoke and detach cannot re-enter the constructor.
        for _ in 0..3 {
            drop(
                serve::serve_one(&service, connection, |_, _, _| {
                    unreachable!("unresolved constructor cannot enter")
                })
                .unwrap(),
            );
        }
        original
    });
    let mut client = Control::new(channel);
    let (token, binding) = mount(&mut client, identity(93), branch);
    fixture::write(&f.service, token, b'W');
    let calling = std::thread::spawn(move || {
        let reply = client.call(Request::Commit(
            layerfs_protocol::daemon::CommitControl {
                caller: None,
                token,
                force: false,
                message: None,
                expected: None,
            },
            None,
        ));
        (client, reply)
    });
    entered.recv_timeout(Duration::from_secs(3)).unwrap();
    f.owner.stop().unwrap();
    send_release.send(()).unwrap();
    let (mut client, reply) = calling.join().unwrap();
    let refusal = match reply.unwrap() {
        Reply::Refused(value) => value,
        other => panic!("{other:?}"),
    };
    assert_eq!(refusal.code, ControlCode::Unknown, "{refusal:?}");
    assert!(refusal.published.is_none() && refusal.moved.is_none());
    assert_eq!(refusal.phase, "Commit Construct");
    // The registry recorded the same thing the reply now says.
    let observed = status(&mut client, token);
    assert_eq!(observed.activity, Activity::Uncertain);
    assert_eq!(observed.binding, binding);
    assert!(observed.published.is_none());
    destroy_unknown(&mut client, token);
    let original = worker.join();
    let failed = match &original.outcome {
        Err(Failure::Commit(failed)) => failed,
        other => panic!("{other:?}"),
    };
    assert!(matches!(
        failed.error,
        CommitError::Storage(layerfs_storage::StorageError::Busy)
    ));
    assert_eq!(failed.phase, CommitPhase::Construct);
    assert!(!failed.locally_settled && failed.published.is_none());
    assert!(failed.capture.is_some() && failed.namespace.is_none());
    println!(
        "CONTROL_UNRESOLVED original_error={:?} locally_settled={} local_done={} local_error={:?} published=None reply_code={:?} reply_phase={} registry={:?} unmount=pending/unknown",
        failed.error,
        failed.locally_settled,
        failed.locally_settled,
        failed.local_error,
        refusal.code,
        refusal.phase,
        observed.activity
    );
    drop((original, f.service, f.installed));
    f.host.cleanup();
}

/// The same unresolved capture after a moved-head answer: the reply is
/// rewritten to `Unknown`, so it must not carry the moved state a moved-head
/// answer alone may carry. The moved state stays in the detail text.
#[test]
fn an_unresolved_moved_head_failure_is_answered_and_not_dropped() {
    use layerfs_history::{error::MovedState, HistoryError};
    use {layerfs_daemon::workspace::Failure, layerfs_store_service::store::CommitError};
    let f = fixture::Fixture::new("control-unresolved-moved");
    let record = f.host.project.branch.branch.clone();
    let branch = record.id;
    let moved = MovedState {
        expected_head: record.head_commit,
        actual_head: record.head_commit,
        expected_base: record.base_layer,
        actual_base: record.base_layer,
    };
    let service = f.service.clone();
    let (send_entered, entered) = mpsc::sync_channel(1);
    let (send_release, release) = mpsc::sync_channel(1);
    let (channel, worker) = support::pair(move |connection| {
        drop(serve::serve_one(&service, connection, |_, _, _| unreachable!()).unwrap());
        // A definite moved-head refusal by itself: it maps to HeadMoved with
        // its state. The engine is gone when the capture is resolved.
        let original = serve::serve_one(&service, connection, |_, _, _| {
            send_entered.send(()).unwrap();
            release.recv_timeout(Duration::from_secs(3)).unwrap();
            Err(CommitError::History(HistoryError::HeadMoved(Box::new(
                moved,
            ))))
        })
        .unwrap();
        drop(
            serve::serve_one(&service, connection, |_, _, _| {
                unreachable!("unresolved constructor cannot enter")
            })
            .unwrap(),
        );
        original
    });
    let mut client = Control::new(channel);
    let (token, _) = mount(&mut client, identity(94), branch);
    fixture::write(&f.service, token, b'W');
    let calling = std::thread::spawn(move || {
        let reply = client.call(Request::Commit(
            layerfs_protocol::daemon::CommitControl {
                caller: None,
                token,
                force: false,
                message: None,
                expected: None,
            },
            None,
        ));
        (client, reply)
    });
    entered.recv_timeout(Duration::from_secs(3)).unwrap();
    f.owner.stop().unwrap();
    send_release.send(()).unwrap();
    let (mut client, reply) = calling.join().unwrap();
    let refusal = match reply.unwrap() {
        Reply::Refused(value) => value,
        other => panic!("{other:?}"),
    };
    assert_eq!(refusal.code, ControlCode::Unknown, "{refusal:?}");
    assert!(refusal.moved.is_none() && refusal.published.is_none());
    assert!(refusal.detail.contains("head moved"), "{refusal:?}");
    // The connection is still answered: the registry says the same thing.
    assert_eq!(status(&mut client, token).activity, Activity::Uncertain);
    let original = worker.join();
    let failed = match &original.outcome {
        Err(Failure::Commit(failed)) => failed,
        other => panic!("{other:?}"),
    };
    assert!(matches!(
        &failed.error,
        CommitError::History(HistoryError::HeadMoved(state)) if **state == moved
    ));
    assert!(!failed.locally_settled && failed.published.is_none());
    println!(
        "CONTROL_UNRESOLVED_MOVED original_error={:?} locally_settled={} reply_code={:?} reply_moved=None reply_phase={} detail_keeps_moved_state=true registry=Uncertain",
        failed.error, failed.locally_settled, refusal.code, refusal.phase
    );
    drop((original, f.service, f.installed));
    f.host.cleanup();
}

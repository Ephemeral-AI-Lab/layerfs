//! Destructive teardown preserves generation identity and Commit uncertainty.
use crate::{
    installed,
    store_gate::{Gate, Gated},
};
use layerfs_content::filesystem::PathName;
use layerfs_daemon::{
    store::{Store, StoreReader},
    workspace::Service,
};
use layerfs_history::WorkspaceId;
use layerfs_persistence::SqliteHandles;
use layerfs_protocol::daemon::{CommitControl, Reply, Request, WorkspaceToken};
use layerfs_storage::{ReservationBlocks, Storage};
use layerfs_store_service::{Owner, OwnerConfig};
use layerfs_vfs::{Operation, Outcome, Position, Time};
use std::sync::Arc;

const FILE: &str = "file-000000";

/// The Store over `fixture`, its control reader behind `gate`.
fn gated_store(fixture: &installed::Fixture, gate: &Arc<Gate>) -> Arc<Store> {
    store_with_history(fixture, gate, |writer| Arc::new(writer.history))
}

fn store_with_history(
    fixture: &installed::Fixture,
    gate: &Arc<Gate>,
    history: impl FnOnce(SqliteHandles) -> Arc<dyn layerfs_history::HistoryCatalog>,
) -> Arc<Store> {
    let config = fixture.config.clone();
    let read = move || {
        SqliteHandles::open_read_only(config.clone(), installed::BINDING, installed::CURSOR)
            .unwrap()
    };
    let control = read();
    let control = StoreReader::new(
        Storage::new(Arc::new(Gated {
            inner: control.storage,
            gate: gate.clone(),
        }))
        .unwrap(),
        Arc::new(control.history),
    );
    let writer = SqliteHandles::open_writable(
        fixture.config.clone(),
        installed::BINDING,
        installed::CURSOR,
    )
    .unwrap();
    Arc::new(
        Store::new(
            writer.storage.clone(),
            history(writer),
            control,
            Arc::new(move |_| {
                let read = read();
                Ok(StoreReader::new(
                    Storage::new(read.storage).unwrap(),
                    Arc::new(read.history),
                ))
            }),
            0,
            ReservationBlocks::default(),
            16,
        )
        .unwrap(),
    )
}

/// Resolve the path again for each read and write on the selected generation.
fn with_file(
    service: &Service,
    token: WorkspaceToken,
    request: u64,
    run: impl FnOnce(&layerfs_store_service::store::StoreOperation, &layerfs_vfs::SourceView, u64),
) {
    let operation = service.operation(token).unwrap();
    let route = operation.workspace().route();
    let source = operation
        .overlay()
        .acquire_base_source(route, request)
        .unwrap();
    let view = operation.workspace().view_for_source(source).unwrap();
    let serial = view
        .lookup(
            operation.overlay(),
            view.root_serial(),
            &PathName::new(FILE).unwrap(),
        )
        .unwrap()
        .serial;
    run(&operation, &view, serial);
    drop(view);
    operation
        .overlay()
        .release_base_source(route, source)
        .unwrap();
}

/// Overwrites the first bytes of the base file [`FILE`]: a changed inode and
/// no changed name.
fn edit(service: &Service, token: WorkspaceToken, request: u64, byte: u8) {
    with_file(service, token, request, |operation, view, serial| {
        let outcome = operation
            .workspace()
            .mutate(
                operation.overlay(),
                operation.ports(),
                view,
                Operation::Write {
                    serial,
                    position: Position::At(0),
                    data: vec![byte; 8].into(),
                },
                Time {
                    seconds: 123,
                    nanoseconds: 0,
                },
            )
            .unwrap();
        let Outcome::Applied { publication, .. } = outcome else {
            panic!("edit: {outcome:?}");
        };
        operation.overlay().reply_attempted(publication).unwrap();
    });
}

#[test]
fn stale_terminal_requests_cannot_discard_the_replacement_generation() {
    use layerfs_daemon::workspace::Failure;
    use layerfs_protocol::daemon::ControlCode;

    let fixture = installed::Fixture::new(1, "stale-terminal");
    let store = gated_store(&fixture, &Gate::new());
    let owner = Owner::start(
        &fixture.directory.join("overlay.sqlite"),
        layerfs_overlay::ProfileConfig::default(),
        OwnerConfig::default(),
    )
    .unwrap();
    let service = Service::new(store.clone(), &owner);
    let bind = || {
        let done = service
            .execute_control(&Request::Mount {
                workspace: WorkspaceId::from_authority([91; 32]).unwrap(),
                target: layerfs_protocol::daemon::BindTarget::Id(fixture.branch),
                place: layerfs_protocol::daemon::MountPlace::default(),
                options: layerfs_protocol::daemon::MountOptions::default(),
            })
            .unwrap();
        let Reply::Mounted { token, .. } = done.reply else {
            panic!("unexpected binding: {:?}", done.reply);
        };
        token
    };
    let old = bind();
    edit(&service, old, 1, b'a');
    service.unmount(old).unwrap();
    let new = bind();
    assert_eq!(new.workspace, old.workspace);
    assert_ne!(new.namespace, old.namespace);
    edit(&service, new, 2, b'b');
    let stale_commit = Request::Commit(
        CommitControl {
            caller: None,
            token: old,
            force: true,
            message: None,
            expected: None,
        },
        None,
    );
    for stale in [
        Request::RevokeForUnmount(old),
        Request::Drain(old),
        stale_commit,
    ] {
        assert!(matches!(
            service.execute_control(&stale),
            Err(Failure::Rejected(ControlCode::Invalid, _))
        ));
        let Reply::Status(status) = service
            .execute_control(&Request::Status(new))
            .unwrap()
            .reply
        else {
            panic!("replacement missing");
        };
        assert!(status.local.unwrap().dirty_inodes > 0);
        with_file(&service, new, 3, |operation, view, serial| {
            let mut bytes = Vec::new();
            view.read(operation.overlay(), serial, 0, 8, &mut bytes)
                .unwrap();
            assert_eq!(bytes, [b'b'; 8], "{FILE} after {stale:?}");
        });
    }
    service.unmount(new).unwrap();
    drop(service);
    owner.stop().unwrap();
    drop(store);
    fixture.cleanup();
}

/// A lost request and a lost reply look identical to this daemon. Observe
/// the Store independently after the refused Commit and after discard.
#[cfg(target_os = "linux")]
#[test]
fn unknown_commit_cannot_be_repaired_by_another_control_call() {
    use crate::forced_producers::history_boundary::{Boundary, ObservedHistory};
    use layerfs_daemon::workspace::Failure;
    use layerfs_history::HistoryCatalog;
    use layerfs_protocol::daemon::Activity;
    for (boundary, landed) in [
        (Boundary::LostRequest, false),
        (Boundary::LostAcknowledgement, true),
    ] {
        let fixture = installed::Fixture::new(1, "unknown-terminal");
        let store = store_with_history(&fixture, &Gate::new(), |writer| {
            Arc::new(ObservedHistory {
                handles: Arc::new(writer),
                database: fixture.config.path.clone(),
                boundary,
                once: true.into(),
            })
        });
        let owner = Owner::start(
            &fixture.directory.join("overlay.sqlite"),
            layerfs_overlay::ProfileConfig::default(),
            OwnerConfig::default(),
        )
        .unwrap();
        let service = Service::new(store.clone(), &owner);
        let mounted = service
            .execute_control(&Request::Mount {
                workspace: WorkspaceId::from_authority([92; 32]).unwrap(),
                target: layerfs_protocol::daemon::BindTarget::Id(fixture.branch),
                place: layerfs_protocol::daemon::MountPlace::default(),
                options: layerfs_protocol::daemon::MountOptions::default(),
            })
            .unwrap();
        let Reply::Mounted { token, binding, .. } = mounted.reply else {
            panic!("bind failed");
        };
        edit(&service, token, 1, b'x');
        let commit = Request::Commit(
            CommitControl {
                caller: None,
                token,
                force: false,
                message: None,
                expected: None,
            },
            None,
        );
        let Err(Failure::Commit(failed)) = service.execute_control(&commit) else {
            panic!("expected lost outcome");
        };
        assert!(failed.uncertain() && failed.published.is_none());
        let candidate = failed.intent.as_ref().unwrap().candidate_root;
        drop(failed);
        let status = || {
            let Reply::Status(value) = service
                .execute_control(&Request::Status(token))
                .unwrap()
                .reply
            else {
                panic!("no status");
            };
            value
        };
        let before = status();
        assert_eq!(before.activity, Activity::Uncertain);
        assert!(before.broken.is_some() && before.published.is_none());
        assert!(matches!(
            service.execute_control(&commit),
            Err(Failure::Kernel(k)) if k.phase == "workspace:broken"
        ));
        let after = status();
        assert_eq!(
            (
                after.activity,
                &after.binding,
                &after.published,
                &after.broken
            ),
            (
                before.activity,
                &before.binding,
                &before.published,
                &before.broken
            )
        );
        let done = service.unmount(token).unwrap();
        assert!(matches!(done.reply,
            Reply::Unmounted(t, layerfs_protocol::daemon::CommitKnowledge::Unknown)
            | Reply::UnmountPending(t, layerfs_protocol::daemon::CommitKnowledge::Unknown) if t == token
        ));
        let observer = SqliteHandles::open_read_only(
            fixture.config.clone(),
            installed::BINDING,
            installed::CURSOR,
        )
        .unwrap();
        let head = observer
            .history
            .branch_snapshot(fixture.branch)
            .unwrap()
            .unwrap();
        assert_ne!(candidate, binding.effective_root);
        assert_eq!(
            head.effective_root,
            if landed {
                candidate
            } else {
                binding.effective_root
            }
        );
        drop(observer);
        drop(service);
        owner.stop().unwrap();
        drop(store);
        fixture.cleanup();
    }
}

/// A completed helper refusal leaves the export in the entry. The real Store
/// answers the Commit after that refusal, before a fresh detach ticket.
#[cfg(target_os = "linux")]
#[test]
fn publication_before_retry_revoke_survives_nfs_detach() {
    use crate::history_gate::{gated, Point};
    use layerfs_daemon::workspace::{ExportServing, ExportServingConfig, Helper, Mounter};
    use layerfs_protocol::daemon::{CommitKnowledge, ControlCode};
    use std::time::{Duration, Instant};

    let fixture = installed::Fixture::new(1, "nfs-retry");
    let mut side = None;
    let store = store_with_history(&fixture, &Gate::new(), |writer| {
        let (catalog, hold) = gated(
            Arc::new(writer),
            Point::BeforeInstall,
            Duration::from_secs(20),
        );
        side = Some(hold);
        Arc::new(catalog)
    });
    let hold = side.unwrap();
    let owner = Owner::start(
        &fixture.directory.join("overlay.sqlite"),
        layerfs_overlay::ProfileConfig::default(),
        OwnerConfig::default(),
    )
    .unwrap();
    let mounts = fixture.directory.join("mounts");
    std::fs::create_dir(&mounts).unwrap();
    let mounter = Mounter {
        mount: Helper(vec!["true".into()]),
        force: Helper(vec![
            "sh".into(),
            "-c".into(),
            r#"if test ! -f "$1"; then touch "$1"; echo busy >&2; exit 1; fi"#.into(),
            "force".into(),
            fixture.directory.join("once").display().to_string(),
        ]),
        flush: Some(Helper(vec!["true".into()])),
    };
    let export = Arc::new(ExportServing::start(ExportServingConfig::new(
        mounts, 501, 20, mounter,
    )));
    let service = Service::with_export(store, &owner, export);
    let call = |request| service.execute_control(&request).unwrap().reply;
    let Reply::Mounted { token, .. } = call(Request::Mount {
        workspace: WorkspaceId::from_authority([94; 32]).unwrap(),
        target: layerfs_protocol::daemon::BindTarget::Id(fixture.branch),
        place: layerfs_protocol::daemon::MountPlace::default(),
        options: layerfs_protocol::daemon::MountOptions::default(),
    }) else {
        panic!("bind failed")
    };
    edit(&service, token, 1, b'x');
    std::thread::scope(|scope| {
        let worker = scope.spawn(|| {
            drop(service.execute_control(&Request::Commit(
                CommitControl {
                    caller: None,
                    token,
                    force: false,
                    message: None,
                    expected: None,
                },
                None,
            )));
        });
        assert!(hold.entered(Duration::from_secs(5)));
        let Err(refused) = service.unmount(token) else {
            panic!("expected a refused first detach");
        };
        let refused = refused.wire();
        assert_eq!(refused.phase, "unmount:still_mounted", "{refused:?}");
        assert_eq!(refused.code, ControlCode::Failed, "{refused:?}");
        assert!(!hold.expired() && !worker.is_finished());
        hold.release();
        worker.join().unwrap();
    });
    let Reply::Status(state) = call(Request::Status(token)) else {
        panic!("missing status")
    };
    let published = state.published.expect("known publication");
    let Reply::ForceUnmounted(done) = service.unmount(token).unwrap().reply else {
        panic!("expected a detached receipt");
    };
    let end = Instant::now() + Duration::from_secs(5);
    while service.workspaces() != Some(0) {
        assert!(Instant::now() < end);
        std::thread::sleep(Duration::from_millis(5));
    }
    drop(service);
    owner.stop().unwrap();
    fixture.cleanup();
    assert_eq!(done.commit, CommitKnowledge::Published(Box::new(published)));
}

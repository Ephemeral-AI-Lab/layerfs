//! A Commit that starts while a checked unmount reads the changes, and fails.
//!
//! The dirty check reads the Workspace's state, then its changed rows, then a
//! Store object, then more rows, each on its own. A Commit in between seals
//! the changes, so the later reads find none; refused, it gives them back.
//! They are uncommitted all along, and the unmount must not close over them.
//!
//! The Store's control reader, which only the check reads through here, stops
//! at `support/gate/store.rs` while the Commit runs from start to refusal, so
//! the order is the same in every run. Nothing is timed.
use crate::{
    installed,
    store_gate::{Gate, Gated},
};
use layerfs_content::filesystem::PathName;
use layerfs_daemon::{
    store::{Store, StoreReader},
    workspace::Service,
};
use layerfs_history::{NodeId, WorkspaceId};
use layerfs_persistence::SqliteHandles;
use layerfs_protocol::daemon::{CommitControl, Reply, Request, UnmountControl, WorkspaceToken};
use layerfs_storage::{ReservationBlocks, Storage};
use layerfs_store_service::{Owner, OwnerConfig};
use layerfs_vfs::{Operation, Outcome, Position, Time};
use std::sync::Arc;
use std::time::{Duration, Instant};

const FILE: &str = "file-000000";

fn until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !done() {
        assert!(Instant::now() < deadline, "{what}");
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// The Store over `fixture`, its control reader behind `gate`.
fn gated_store(fixture: &installed::Fixture, gate: &Arc<Gate>) -> Arc<Store> {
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
            writer.storage,
            Arc::new(writer.history),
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

/// Overwrites the first bytes of the base file [`FILE`]: a changed inode and
/// no changed name.
fn edit(service: &Service, token: WorkspaceToken, request: u64, byte: u8) {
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
    let outcome = operation
        .workspace()
        .mutate(
            operation.overlay(),
            operation.ports(),
            &view,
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
    drop(view);
    operation
        .overlay()
        .release_base_source(route, source)
        .unwrap();
}

#[test]
fn a_commit_refused_during_the_dirty_check_keeps_its_changes_mounted() {
    let fixture = installed::Fixture::new(1, "commit-during-check");
    let gate = Gate::new();
    let store = gated_store(&fixture, &gate);
    let owner = Owner::start(
        &fixture.directory.join("overlay.sqlite"),
        layerfs_overlay::ProfileConfig::default(),
        OwnerConfig::default(),
    )
    .unwrap();
    let service = Service::new(store.clone(), &owner);
    let mounted = service
        .execute_control(&Request::Mount {
            workspace: WorkspaceId::from_authority([91; 32]).unwrap(),
            branch: fixture.branch,
        })
        .unwrap();
    let Reply::Bound { token, binding } = mounted.reply else {
        panic!("binding: {:?}", mounted.reply);
    };
    let commit = |expected| {
        service.execute_control(&Request::Commit(CommitControl {
            caller: None,
            token,
            force: false,
            message: None,
            expected,
        }))
    };
    let unmount = |discard| {
        service
            .execute_control(&Request::Unmount(UnmountControl { token, discard }))
            .map(|done| done.reply)
    };
    // The Branch moves past its base Layer, so a Commit expected over that
    // Layer is refused once it has captured.
    edit(&service, token, 9001, b'a');
    commit(None).unwrap();
    edit(&service, token, 9002, b'b');

    gate.arm();
    let answer = std::thread::scope(|scope| {
        let check = scope.spawn(|| unmount(false));
        until("the check reads the Store", || gate.observe().holding == 1);
        let refused = commit(Some(NodeId::Layer(binding.branch.base_layer)));
        gate.release();
        let failure = refused.expect_err("a Commit over a stale head");
        assert!(format!("{failure:?}").contains("HeadMoved"), "{failure:?}");
        check.join().unwrap()
    });
    assert_eq!(gate.observe().expired, 0);
    match answer {
        Ok(Reply::Dirty(report)) => assert!(report.truncated, "{report:?}"),
        other => panic!("the edit is uncommitted, yet the unmount answered {other:?}"),
    }
    // The refused Commit's changes fold back, and the check names them again.
    until("the edit is listed again", || {
        let Ok(Reply::Dirty(report)) = unmount(false) else {
            panic!("the edit was closed as clean");
        };
        !report.truncated && report.paths == [format!("/{FILE}")]
    });
    assert_eq!(unmount(true).unwrap(), Reply::Unmounted(token));
    drop(service);
    owner.stop().unwrap();
    drop(store);
    fixture.cleanup();
}

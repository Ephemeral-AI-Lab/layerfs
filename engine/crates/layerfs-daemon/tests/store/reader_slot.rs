//! A Workspace whose reader opening had an unknown outcome kept its read
//! slot for the daemon's life (#1250): the mount was refused and nothing
//! gave the slot back, so each such failure took one mount away until the
//! daemon restarted. The failed mount now frees its slot; the identity
//! still never opens again. Mounts go through the daemon's control path,
//! as a mount call does. The Store has one Workspace read slot and opens
//! real readers for its control session; every Workspace reader's opening
//! fails with an unknown outcome.
use crate::sdk::{installed, support};

use layerfs_daemon::{
    store::{ReaderFactory, Store, StoreReader},
    workspace::Service,
};
use layerfs_history::{BranchId, HistoryName, LayerStackId, WorkspaceId};
use layerfs_persistence::SqliteHandles;
use layerfs_protocol::daemon::Request;
use layerfs_storage::{ReservationBlocks, Storage, StorageError};
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};

const LANE: &str = "lane";

#[test]
fn unknown_reader_opening_frees_its_slot_and_never_reopens() {
    let sdk = support::Fixture::new("reader-slot", |source| {
        std::fs::write(source.join("seed.txt"), b"seed\n").unwrap();
        1
    });
    sdk.fork(LANE);
    let config = sdk.host.config.clone();
    let handles =
        SqliteHandles::open_writable(config.clone(), installed::BINDING, installed::CURSOR)
            .unwrap();
    let opened = Arc::new(AtomicUsize::new(0));
    let workspace_openings = opened.clone();
    let factory: ReaderFactory = Arc::new(move |index| {
        if index != 0 {
            workspace_openings.fetch_add(1, Ordering::SeqCst);
            return Err(StorageError::UnknownOutcome {
                original: Box::new(StorageError::Aborted),
            });
        }
        let read =
            SqliteHandles::open_read_only(config.clone(), installed::BINDING, installed::CURSOR)?;
        Ok(StoreReader::new(
            Storage::new(read.storage)?,
            Arc::new(read.history),
        ))
    });
    let control = factory(0).unwrap();
    // One Workspace reader slot.
    let store = Arc::new(
        Store::new(
            handles.storage,
            Arc::new(handles.history),
            control,
            factory,
            2 * 1024 * 1024,
            ReservationBlocks::default(),
            1,
        )
        .unwrap(),
    );
    let service = Service::new(store.clone(), &sdk.owner);
    let mount = |id: u8| {
        service.execute_control(&Request::Mount {
            workspace: WorkspaceId::from_authority([id; 32]).unwrap(),
            branch: BranchId::named(
                LayerStackId::from_authority([23; 16]),
                &HistoryName::new(LANE).unwrap(),
            ),
        })
    };
    // A refusal's kind, read from its report.
    let refused = |answer: &Result<_, _>, kind: &str| {
        let report = format!("{answer:?}");
        assert!(
            report.starts_with("Err(") && report.contains(kind),
            "{report}"
        );
    };
    let first = mount(1);
    refused(&first, "UnknownOutcome");
    assert_eq!(opened.load(Ordering::SeqCst), 1);
    // The one slot is free again: the next Workspace's reader opens.
    let next = mount(2);
    refused(&next, "UnknownOutcome");
    assert_eq!(
        opened.load(Ordering::SeqCst),
        2,
        "slot kept after the failed mount: {next:?}"
    );
    // The first identity is refused before any opening.
    let again = mount(1);
    refused(&again, "ReadAdmission(Stopped)");
    assert_eq!(opened.load(Ordering::SeqCst), 2, "reopened: {again:?}");
    let work = store.read_work();
    assert_eq!(work.opening_failures, 2);
    // The control reader alone holds a session.
    assert_eq!(work.readers, 1);
    drop(service);
    drop(store);
    sdk.cleanup();
}

//! Pool reader rule (#394, moving #1250's custody from Workspace to pool): an
//! unknown-outcome pool opening is never retried and permanently keeps one of
//! the `POOL_CAP` pool slots until daemon exit. Once all 8 pool slots are held
//! by unknown-outcome openings with no usable reader left, further mounts are
//! refused `ReadAdmission(NoReaders)` without calling the reader factory.
//! Mounts go through the daemon's control path, as a mount call does. The
//! Store opens a real control session; every pool reader opening fails with
//! an unknown outcome.
use crate::sdk::{installed, support};

use layerfs_daemon::{
    store::{ReaderFactory, Store, StoreReader, POOL_CAP},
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
fn pool_unknown_openings_take_all_pool_slots_and_refuse_without_opening() {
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
    let pool_openings = opened.clone();
    let factory: ReaderFactory = Arc::new(move |index| {
        if index != 0 {
            pool_openings.fetch_add(1, Ordering::SeqCst);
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
    let store = Arc::new(
        Store::new(
            handles.storage,
            Arc::new(handles.history),
            control,
            factory,
            2 * 1024 * 1024,
            ReservationBlocks::default(),
            POOL_CAP + 8,
        )
        .unwrap(),
    );
    let service = Service::new(store.clone(), &sdk.owner);
    let mount = |id: u8| {
        service.execute_control(&Request::Mount {
            workspace: WorkspaceId::from_authority([id; 32]).unwrap(),
            target: layerfs_protocol::daemon::BindTarget::Id(BranchId::named(
                LayerStackId::from_authority([23; 16]),
                &HistoryName::new(LANE).unwrap(),
            )),
            place: layerfs_protocol::daemon::MountPlace::default(),
            options: layerfs_protocol::daemon::MountOptions::default(),
        })
    };
    let refused = |answer: &Result<_, _>, kind: &str| {
        let report = format!("{answer:?}");
        assert!(
            report.starts_with("Err(") && report.contains(kind),
            "{report}"
        );
    };

    for slot in 1..=POOL_CAP {
        let answer = mount(slot as u8);
        refused(&answer, "UnknownOutcome");
        assert_eq!(opened.load(Ordering::SeqCst), slot);
    }
    // All `POOL_CAP` pool slots belong to unknown-outcome openings: the 9th
    // mount is refused `NoReaders` before the factory is called.
    let ninth = mount((POOL_CAP + 1) as u8);
    refused(&ninth, "NoReaders");
    assert_eq!(opened.load(Ordering::SeqCst), POOL_CAP);
    let work = store.read_work();
    assert_eq!(work.opening_failures, POOL_CAP);
    assert_eq!(work.lent, 0);
    assert_eq!(work.quarantined, 0);
    assert_eq!(store.reader_failures().len(), POOL_CAP);
    // The control reader alone holds a live session.
    assert_eq!(work.readers, 1);
    drop(service);
    drop(store);
    sdk.cleanup();
}

//! A Commit that holds a SQLite Store's publication lane opens no reader:
//! a connection opens under that same lane, so the Commit would wait for
//! itself, and every other writer of the Store with it. The pool has to open
//! one whenever its idle readers are lent, which is seldom. Here a pooled
//! reader serves one demand only, so each demand opens the next; and opening
//! one in the lane is refused instead of waited for, so a Commit that does
//! fails.
use crate::{installed, live, support};
use layerfs_history::{BranchId, CommitOutcome, HistoryName, LayerStackId, WorkspaceId};
use layerfs_persistence::SqliteHandles;
use layerfs_storage::{ReservationBlocks, Storage, StorageError};
use layerfs_store_service::{
    store::{BindRequest, CommitOptions, ReaderFactory, Store, StoreReader},
    telemetry::{mark_phases, Recording},
    Owner, OwnerConfig,
};
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};
use support::Change;

thread_local! {
    /// Set while a Commit of this thread holds the lane.
    static IN_LANE: Cell<bool> = const { Cell::new(false) };
}

fn options() -> CommitOptions {
    CommitOptions {
        caller: None,
        force: false,
        message: Some("lane reads".into()),
        expected: None,
        writeback: false,
    }
}

/// The head moves before the Commit and again as it takes the lane, so the
/// merge's last step and the validation of its result run in the lane.
#[test]
fn a_commit_that_holds_the_lane_opens_no_reader() {
    let seed = support::Fixture::new("lane-reads", |source| {
        std::fs::write(source.join("base.txt"), b"base\n").unwrap();
        1
    });
    seed.fork("lane");
    let host = seed.close();
    let handles =
        SqliteHandles::open_writable(host.config.clone(), installed::BINDING, installed::CURSOR)
            .unwrap();
    let config = host.config.clone();
    let open = move || -> StoreReader {
        let read =
            SqliteHandles::open_read_only(config.clone(), installed::BINDING, installed::CURSOR)
                .unwrap();
        StoreReader::new(Storage::new(read.storage).unwrap(), Arc::new(read.history))
    };
    let control = open();
    let opened = Arc::new(AtomicUsize::new(0));
    let count = opened.clone();
    let factory: ReaderFactory = Arc::new(move |_| {
        if IN_LANE.get() {
            return Err(StorageError::Integrity("a reader opened in the lane"));
        }
        count.fetch_add(1, Ordering::SeqCst);
        Ok(open().with_usable(|| false))
    });
    let config = OwnerConfig::default();
    let store = Arc::new(
        Store::new(
            handles.storage,
            Arc::new(handles.history),
            control,
            factory,
            64 * 1024,
            ReservationBlocks::default(),
            config.namespaces,
        )
        .unwrap(),
    );
    store.set_merge_scratch(layerfs_persistence::MergeScratch::local(
        host.directory.clone(),
    ));
    let owner = Owner::start(
        &host.directory.join("overlay-lane-reads.sqlite"),
        layerfs_overlay::ProfileConfig::default(),
        config,
    )
    .unwrap();
    let bind = |id: u8| {
        let branch = BranchId::named(
            LayerStackId::from_authority([23; 16]),
            &HistoryName::new("lane").unwrap(),
        );
        let workspace = WorkspaceId::from_authority([id; 32]).unwrap();
        let request = BindRequest { workspace, branch };
        store.bind(owner.client(), request).unwrap().workspace
    };
    let (ours, theirs) = (bind(71), bind(72));
    live::change(&ours, &[Change::Create("/ours.txt", b"ours\n")]);
    live::change(&theirs, &[Change::Create("/first.txt", b"first\n")]);
    theirs.commit_captured(&options()).unwrap();
    live::change(&theirs, &[Change::Create("/second.txt", b"second\n")]);

    let phases = Rc::new(RefCell::new(Vec::new()));
    let (seen, second) = (phases.clone(), Cell::new(Some(theirs)));
    let recording = Recording::start();
    mark_phases(Some(Box::new(move |name, end| match (name, end) {
        ("lane", false) => {
            if let Some(theirs) = second.take() {
                theirs.commit_captured(&options()).unwrap();
                theirs.close().unwrap();
                seen.borrow_mut().clear();
            }
        }
        ("lane", true) => IN_LANE.set(true),
        ("install", false) => IN_LANE.set(false),
        (name, true) => seen.borrow_mut().push(name),
        _ => {}
    })));
    let before = opened.load(Ordering::SeqCst);
    let committed = ours.commit_captured(&options());
    mark_phases(None);
    drop(recording);
    IN_LANE.set(false);

    let committed = committed.unwrap_or_else(|failure| panic!("{failure:?}"));
    assert!(
        matches!(committed.history, Some(CommitOutcome::Committed { .. })),
        "{:?}",
        committed.history
    );
    for phase in ["merge.lane", "validate.lane"] {
        assert!(phases.borrow().contains(&phase), "{phase}: {phases:?}");
    }
    assert!(
        opened.load(Ordering::SeqCst) > before,
        "the Commit's other demands open readers"
    );
    ours.close().unwrap();
    let after = bind(73);
    for (path, bytes) in [
        ("/base.txt", "base\n"),
        ("/first.txt", "first\n"),
        ("/ours.txt", "ours\n"),
        ("/second.txt", "second\n"),
    ] {
        assert_eq!(
            live::live(&after, path).unwrap(),
            bytes.as_bytes(),
            "{path}"
        );
    }
    after.close().unwrap();
    drop((owner, store));
    host.cleanup();
}

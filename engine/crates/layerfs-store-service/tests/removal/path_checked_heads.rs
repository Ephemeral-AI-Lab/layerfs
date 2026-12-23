//! #263: the heads `project.hide_path` checks its path against are the heads
//! its marker is written for. A head that moves, or a merged Branch that
//! appears, between the check and the marker's write refuses the call
//! `Conflict` and writes nothing; the caller's next call checks the trees as
//! they are then and goes through.
use crate::admission::fault::forward;
use crate::installed;
use crate::support::{write, Fixture};
use layerfs_history::records::{GcIntent, PathRemovalOutcome, PathRemovalRequest};
use layerfs_history::*;
use layerfs_persistence::SqliteHandles;
use layerfs_protocol::sdk::{SdkCall, SdkRefusal, SdkValue};
use layerfs_store_service::store::open::open_store_observed;
use layerfs_store_service::store::{ReaderFactory, Store, StoreReader};
use layerfs_store_service::{Owner, OwnerConfig, StoreService};
use std::fs;
use std::sync::{Arc, Mutex};

/// What runs once, before the Store's writer writes a path marker.
type BeforeMarker = Arc<Mutex<Option<Box<dyn FnOnce() + Send>>>>;

/// A writer's catalog over `inner` that runs `before_marker` once, before it
/// writes a path marker: a head moves between the caller's check of the
/// project's Branches and the marker's write.
struct Moving {
    inner: Arc<dyn HistoryCatalog>,
    before_marker: BeforeMarker,
}

impl HistoryCatalog for Moving {
    forward! {
        catalog_id() -> CatalogId;
        incarnation() -> u64;
        layer_stack(id: LayerStackId) -> HistoryResult<Option<LayerStackRecord>>;
        layer_stacks(page: &Page) -> HistoryResult<PageResult<LayerStackRecord>>;
        branch(id: BranchId) -> HistoryResult<Option<BranchRecord>>;
        branch_named(stack: LayerStackId, name: &HistoryName) -> HistoryResult<Option<BranchRecord>>;
        branch_snapshot(id: BranchId) -> HistoryResult<Option<BranchSnapshot>>;
        branches(stack: LayerStackId, page: &Page) -> HistoryResult<PageResult<BranchRecord>>;
        commit(id: CommitId) -> HistoryResult<Option<CommitRecord>>;
        layer(id: LayerId) -> HistoryResult<Option<LayerRecord>>;
        commit_history(request: &CommitHistoryRequest) -> HistoryResult<PageResult<CommitRecord>>;
        layer_history(request: &LayerHistoryRequest) -> HistoryResult<PageResult<LayerRecord>>;
        initialize_layerstack(request: &StackInitialization) -> HistoryResult<LayerStackRecord>;
        fork(request: &ForkRequest) -> HistoryResult<BranchSnapshot>;
        merge_base(left: NodeId, right: NodeId) -> HistoryResult<Option<NodeId>>;
        is_ancestor(ancestor: NodeId, descendant: NodeId) -> HistoryResult<bool>;
        commit_branch(request: &CommitRequest) -> HistoryResult<CommitOutcome>;
        add_layer(request: &AddLayerRequest) -> HistoryResult<AddLayerOutcome>;
        merge_branch(request: &BranchMergeRequest) -> HistoryResult<BranchSnapshot>;
        reserve_inodes(request: &ReserveRequest) -> HistoryResult<Reservation>;
        gc_register(intent: &GcIntent) -> HistoryResult<()>;
        gc_release(op_id: &[u8; 16]) -> HistoryResult<()>;
    }

    fn gc_remove_path(
        &self,
        request: &PathRemovalRequest,
        checked: &[NodeId],
        intent: &GcIntent,
    ) -> HistoryResult<PathRemovalOutcome> {
        if let Some(move_it) = self.before_marker.lock().unwrap().take() {
            move_it();
        }
        self.inner.gc_remove_path(request, checked, intent)
    }
}

/// A second service over `host`'s Store file: the handle another caller
/// publishes through while the first call runs.
fn publisher(host: &installed::Fixture) -> (Arc<StoreService>, Owner) {
    let config = OwnerConfig::default();
    let opened = open_store_observed(
        host.config.clone(),
        installed::BINDING,
        installed::CURSOR,
        config.namespaces,
        64 * 1024,
        layerfs_storage::ReservationBlocks::default(),
    )
    .unwrap();
    let owner = Owner::start(
        &host.directory.join("publisher-overlay.sqlite"),
        layerfs_overlay::ProfileConfig::default(),
        config,
    )
    .unwrap();
    (Arc::new(StoreService::new(opened, &owner)), owner)
}

/// `host`'s Store with its writer's catalog wrapped in [`Moving`].
fn moved_store(host: &installed::Fixture, before_marker: &BeforeMarker) -> Arc<Store> {
    store_over(host, |inner| {
        Arc::new(Moving {
            inner,
            before_marker: before_marker.clone(),
        })
    })
}

/// `host`'s Store with its writer's catalog wrapped by `wrap`; its readers
/// are the plain catalogs.
pub(crate) fn store_over(
    host: &installed::Fixture,
    wrap: impl FnOnce(Arc<dyn HistoryCatalog>) -> Arc<dyn HistoryCatalog>,
) -> Arc<Store> {
    let writer =
        SqliteHandles::open_writable(host.config.clone(), installed::BINDING, installed::CURSOR)
            .unwrap();
    let config = host.config.clone();
    let factory: ReaderFactory = Arc::new(move |_| {
        let read =
            SqliteHandles::open_read_only(config.clone(), installed::BINDING, installed::CURSOR)?;
        Ok(StoreReader::new(
            layerfs_storage::Storage::new(read.storage)?,
            Arc::new(read.history),
        ))
    });
    let control = factory(0).unwrap();
    Arc::new(
        Store::new(
            writer.storage,
            wrap(Arc::new(writer.history)),
            control,
            factory,
            0,
            layerfs_storage::ReservationBlocks::default(),
            2,
        )
        .unwrap(),
    )
}

fn text(value: &str) -> SdkValue {
    SdkValue::text(value)
}

fn read(fixture: &Fixture, branch: &str, path: &str) -> Result<SdkValue, SdkRefusal> {
    fixture.try_call(
        "file.read",
        vec![("branch", text(branch)), ("path", text(path))],
    )
}

/// #1408: a merge that runs from start to end between the check and the
/// marker's write leaves no live operation for the removal to meet, only a
/// Branch at a head the check did not see.
#[test]
fn a_branch_merged_after_the_check_refuses_the_marker() {
    let mut fixture = Fixture::new("sdk-path-merged-heads", |source| {
        fs::create_dir(source.join("d")).unwrap();
        fs::write(source.join("d/f"), "f\n").unwrap();
        2
    });
    for side in ["left", "right"] {
        fixture.fork(side);
        fixture.apply(side, vec![write(&format!("/{side}"), "s\n")]);
    }
    let (publisher, publisher_owner) = publisher(&fixture.host);
    let before_marker: BeforeMarker = Arc::default();
    let plain = fixture.service.store.clone();
    fixture.service.store = moved_store(&fixture.host, &before_marker);
    let merge = SdkCall {
        method: "branch.merge".into(),
        args: SdkValue::map([
            ("project", text("installed")),
            ("branch", text("left")),
            ("with", text("right")),
            ("name", text("merged")),
        ]),
    };
    *before_marker.lock().unwrap() = Some(Box::new(move || {
        layerfs_store_service::families::call(&publisher, &merge)
            .expect("the other caller's merge");
    }));

    let refusal = fixture
        .try_call("project.hide_path", vec![("path", text("/d/f"))])
        .expect_err("a Branch was merged after the check");
    assert_eq!(refusal.code, "Conflict", "{refusal:?}");
    assert!(refusal.message.contains("project heads"), "{refusal:?}");
    // Nothing was written: the path still reads on every Branch, the merged
    // one included.
    let branches = ["main", "left", "right", "merged"];
    for branch in branches {
        let read = read(&fixture, branch, "/d/f").expect("no marker was written");
        assert_eq!(read.get_text("text"), Some("f\n"), "{branch}");
    }

    // The caller's next call checks the merged tree too.
    let removed = fixture.call("project.hide_path", vec![("path", text("/d/f"))]);
    assert_eq!(removed.get_text("kind"), Some("Removed"), "{removed:?}");
    for branch in branches {
        let refusal = read(&fixture, branch, "/d/f").expect_err("hidden");
        assert_eq!(refusal.code, "Removed", "{branch}: {refusal:?}");
    }

    fixture.service.store = plain;
    publisher_owner.stop().unwrap();
    fixture.cleanup();
}

#[test]
fn a_head_that_moves_after_the_check_refuses_the_marker() {
    let mut fixture = Fixture::new("sdk-path-checked-heads", |source| {
        fs::create_dir(source.join("d")).unwrap();
        fs::write(source.join("d/f"), "f\n").unwrap();
        2
    });
    fixture.fork("work");
    fixture.fork("late");
    let (publisher, publisher_owner) = publisher(&fixture.host);
    // The service now serves over the Store whose writer runs the move.
    let before_marker: BeforeMarker = Arc::default();
    let plain = fixture.service.store.clone();
    fixture.service.store = moved_store(&fixture.host, &before_marker);
    // After the check and before the marker's write, another caller
    // publishes a Commit on `late`: a head the check did not see.
    let commit = SdkCall {
        method: "file.apply".into(),
        args: SdkValue::Map(
            [
                ("branch".to_owned(), text("late")),
                (
                    "changes".to_owned(),
                    SdkValue::List(vec![write("/d/g", "g\n")]),
                ),
                ("project".to_owned(), text("installed")),
            ]
            .into_iter()
            .collect(),
        ),
    };
    *before_marker.lock().unwrap() = Some(Box::new(move || {
        layerfs_store_service::families::call(&publisher, &commit)
            .expect("the other caller's Commit");
    }));

    let refusal = fixture
        .try_call("project.hide_path", vec![("path", text("/d/f"))])
        .expect_err("a head moved after the check");
    assert_eq!(refusal.code, "Conflict", "{refusal:?}");
    // Nothing was written: the path still reads on every Branch, the one
    // whose head moved included.
    for branch in ["main", "work", "late"] {
        let read = read(&fixture, branch, "/d/f").expect("no marker was written");
        assert_eq!(read.get_text("text"), Some("f\n"), "{branch}");
    }

    // The caller's next call checks the trees as they are now.
    let removed = fixture.call("project.hide_path", vec![("path", text("/d/f"))]);
    assert_eq!(removed.get_text("kind"), Some("Removed"), "{removed:?}");
    for branch in ["main", "work", "late"] {
        let refusal = read(&fixture, branch, "/d/f").expect_err("hidden");
        assert_eq!(refusal.code, "Removed", "{branch}: {refusal:?}");
    }

    fixture.service.store = plain;
    publisher_owner.stop().unwrap();
    fixture.cleanup();
}

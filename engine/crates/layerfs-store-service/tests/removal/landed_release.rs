//! #1415: a call that published its change answers it when only the release of
//! its own admission is refused. Another connection holds SQLite's write lock
//! while the call releases, so the release meets a real `Busy`; the row it
//! leaves behind holds nothing past this Store's next write.
use crate::admission::fault::forward;
use crate::path_checked_heads::store_over;
use crate::support::{write, Fixture};
use layerfs_history::records::{GcIntent, PathRemovalOutcome, PathRemovalRequest};
use layerfs_history::*;
use layerfs_protocol::sdk::SdkValue;
use layerfs_store_service::OwnerConfig;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

/// A writer's catalog over `inner` whose next `refuse` admission clean-ups
/// (a release, or the mark after a refused one) run while another connection
/// holds the Store's write lock.
struct Locked {
    inner: Arc<dyn HistoryCatalog>,
    path: PathBuf,
    refuse: Arc<AtomicUsize>,
}

impl Locked {
    fn locked<T>(&self, call: impl FnOnce() -> T) -> T {
        let take = |left: usize| left.checked_sub(1);
        if (self.refuse)
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, take)
            .is_err()
        {
            return call();
        }
        let other = rusqlite::Connection::open(&self.path).unwrap();
        other.busy_timeout(Duration::from_secs(5)).unwrap();
        other.execute_batch("BEGIN IMMEDIATE").unwrap();
        let answer = call();
        other.execute_batch("ROLLBACK").unwrap();
        answer
    }
}

impl HistoryCatalog for Locked {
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
        add_layer_with_root(request: &AddLayerRequest, root: layerfs_content::ObjectId) -> HistoryResult<AddLayerOutcome>;
        published_layer(branch: BranchId, commit: CommitId) -> HistoryResult<Option<LayerId>>;
        overwritten(layer: LayerId, position: u64, limit: u16) -> HistoryResult<Vec<LayerId>>;
        merge_branch(request: &BranchMergeRequest) -> HistoryResult<BranchSnapshot>;
        reserve_inodes(request: &ReserveRequest) -> HistoryResult<Reservation>;
        path_removals(stack: LayerStackId) -> HistoryResult<Vec<PathRemovalRecord>>;
        node_history_serial(node: NodeId) -> HistoryResult<Option<u64>>;
        gc_register(intent: &GcIntent) -> HistoryResult<()>;
        gc_remove_branch(branch: BranchId, removed_ms: i64, intent: &GcIntent) -> HistoryResult<()>;
        gc_remove_path(request: &PathRemovalRequest, checked: &[NodeId], intent: &GcIntent) -> HistoryResult<PathRemovalOutcome>;
    }

    fn gc_release(&self, op_id: &[u8; 16]) -> HistoryResult<()> {
        self.locked(|| self.inner.gc_release(op_id))
    }

    fn gc_mark_uncertain(&self, op_id: &[u8; 16]) -> HistoryResult<bool> {
        self.locked(|| self.inner.gc_mark_uncertain(op_id))
    }
}

fn text(value: &str) -> SdkValue {
    SdkValue::text(value)
}

/// A project of `files` files `/a0`, `/a1`, … with Branches `left` and
/// `right` that each added a file of their own name, served over [`Locked`].
fn locked_fixture(label: &str, files: usize) -> (Fixture, Arc<AtomicUsize>) {
    let mut fixture = Fixture::new(label, |source| {
        for n in 0..files {
            std::fs::write(source.join(format!("a{n}")), "a\n").unwrap();
        }
        files
    });
    for side in ["left", "right"] {
        fixture.fork(side);
        fixture.apply(side, vec![write(&format!("/{side}"), "s\n")]);
    }
    let refuse = Arc::new(AtomicUsize::new(0));
    let path = fixture.host.config.path.clone();
    let counter = refuse.clone();
    fixture.service.store = store_over(&fixture.host, |inner| {
        Arc::new(Locked {
            inner,
            path,
            refuse: counter,
        })
    });
    (fixture, refuse)
}

/// Each publishing call, with both its release and the mark after it refused:
/// the answer is the change, the change reads back, and the project's next
/// removal meets no holder.
#[test]
fn a_landed_change_is_answered_when_its_release_is_refused() {
    let (fixture, refuse) = locked_fixture("landed-release", 4);
    let reads = |branch: &str, path: &str| {
        fixture
            .try_call(
                "file.read",
                vec![("branch", text(branch)), ("path", text(path))],
            )
            .is_ok()
    };
    let calls = [
        (
            "file.apply",
            vec![
                ("branch", text("left")),
                ("changes", SdkValue::List(vec![write("/new", "new\n")])),
            ],
            "Committed",
        ),
        (
            "branch.merge",
            vec![
                ("branch", text("left")),
                ("with", text("right")),
                ("name", text("merged")),
            ],
            "Merged",
        ),
        ("branch.publish", vec![("branch", text("merged"))], "Added"),
        ("branch.remove", vec![("branch", text("right"))], "Removed"),
    ];
    for (n, (method, fields, kind)) in calls.into_iter().enumerate() {
        refuse.store(2, Ordering::SeqCst);
        let answer = fixture
            .try_call(method, fields)
            .unwrap_or_else(|refusal| panic!("{method} landed, answered {refusal:?}"));
        assert_eq!(answer.get_text("kind"), Some(kind), "{method}: {answer:?}");
        assert_eq!(refuse.load(Ordering::SeqCst), 0, "{method} met no refusal");
        fixture
            .try_call("project.hide_path", vec![("path", text(&format!("/a{n}")))])
            .unwrap_or_else(|refusal| panic!("after {method}: {refusal:?}"));
    }
    assert!(reads("left", "/new"));
    assert!(reads("merged", "/new") && reads("merged", "/right"));
    assert!(reads("main", "/new"));
    assert!(!reads("right", "/right"));
    fixture.cleanup();
}

/// A refused release still closes the call's Workspace, so its slot and its
/// overlay namespace are free: more such calls than there are slots all land.
#[test]
fn a_refused_release_keeps_no_call_slot() {
    let (fixture, refuse) = locked_fixture("landed-release-slots", 1);
    for n in 0..=OwnerConfig::default().namespaces {
        refuse.store(1, Ordering::SeqCst);
        fixture.apply("left", vec![write("/n", format!("{n}\n"))]);
    }
    fixture.cleanup();
}

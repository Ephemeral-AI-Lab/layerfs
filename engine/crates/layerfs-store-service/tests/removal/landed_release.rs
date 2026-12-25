//! #1415: a call that published its change answers it when only the release of
//! its own admission is refused. Another connection holds SQLite's write lock
//! while the call releases, so the release meets a real `Busy`; the row it
//! leaves behind holds nothing past this Store's next write. A call refused
//! `Busy` before its change is stored answers `Busy` and keeps nothing.
use crate::admission::fault::forward;
use crate::path_checked_heads::store_over;
use crate::support::{write, Fixture};
use layerfs_history::records::{GcIntent, PathRemovalOutcome, PathRemovalRequest};
use layerfs_history::*;
use layerfs_protocol::sdk::{SdkCall, SdkRefusal, SdkValue};
use layerfs_store_service::telemetry::{mark_phases, Recording};
use layerfs_store_service::OwnerConfig;
use std::cell::RefCell;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc};
use std::time::Duration;

/// A writer's catalog over `inner` whose next `refuse` admission clean-ups
/// (a release, or the mark after a refused one) run while another connection
/// holds the Store's write lock.
struct Locked {
    inner: Arc<dyn HistoryCatalog>,
    path: PathBuf,
    refuse: Arc<AtomicUsize>,
    /// As `refuse`, for serial reservations.
    refuse_reserve: Arc<AtomicUsize>,
}

impl Locked {
    fn locked<T>(&self, refuse: &AtomicUsize, call: impl FnOnce() -> T) -> T {
        let take = |left: usize| left.checked_sub(1);
        if refuse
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
        path_removals(stack: LayerStackId) -> HistoryResult<Vec<PathRemovalRecord>>;
        node_history_serial(node: NodeId) -> HistoryResult<Option<u64>>;
        gc_register(intent: &GcIntent) -> HistoryResult<()>;
        gc_remove_branch(branch: BranchId, removed_ms: i64, intent: &GcIntent) -> HistoryResult<()>;
        gc_remove_path(request: &PathRemovalRequest, checked: &[NodeId], intent: &GcIntent) -> HistoryResult<PathRemovalOutcome>;
    }

    fn reserve_inodes(&self, request: &ReserveRequest) -> HistoryResult<Reservation> {
        self.locked(&self.refuse_reserve, || self.inner.reserve_inodes(request))
    }

    fn gc_release(&self, op_id: &[u8; 16]) -> HistoryResult<()> {
        self.locked(&self.refuse, || self.inner.gc_release(op_id))
    }

    fn gc_mark_uncertain(&self, op_id: &[u8; 16]) -> HistoryResult<bool> {
        self.locked(&self.refuse, || self.inner.gc_mark_uncertain(op_id))
    }
}

fn text(value: &str) -> SdkValue {
    SdkValue::text(value)
}

/// A project of `files` files `/a0`, `/a1`, … with Branches `left` and
/// `right` that each added a file of their own name, served over [`Locked`],
/// with its counts of releases and of serial reservations to refuse.
fn locked_fixture(label: &str, files: usize) -> (Fixture, Arc<AtomicUsize>, Arc<AtomicUsize>) {
    let fixture = Fixture::new(label, |source| {
        for n in 0..files {
            std::fs::write(source.join(format!("a{n}")), "a\n").unwrap();
        }
        files
    });
    for side in ["left", "right"] {
        fixture.fork(side);
        fixture.apply(side, vec![write(&format!("/{side}"), "s\n")]);
    }
    locked(fixture)
}

/// `fixture` served over [`Locked`], with its counts of releases and of
/// serial reservations to refuse.
fn locked(mut fixture: Fixture) -> (Fixture, Arc<AtomicUsize>, Arc<AtomicUsize>) {
    let refuse = Arc::new(AtomicUsize::new(0));
    let path = fixture.host.config.path.clone();
    let refuse_reserve = Arc::new(AtomicUsize::new(0));
    let (counter, reserve) = (refuse.clone(), refuse_reserve.clone());
    fixture.service.store = store_over(&fixture.host, |inner| {
        Arc::new(Locked {
            inner,
            path,
            refuse: counter,
            refuse_reserve: reserve,
        })
    });
    (fixture, refuse, refuse_reserve)
}

/// Each publishing call, with both its release and the mark after it refused:
/// the answer is the change, the change reads back, and the project's next
/// removal meets no holder.
#[test]
fn a_landed_change_is_answered_when_its_release_is_refused() {
    let (fixture, refuse, _) = locked_fixture("landed-release", 4);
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
    let (fixture, refuse, _) = locked_fixture("landed-release-slots", 1);
    for n in 0..=OwnerConfig::default().namespaces {
        refuse.store(1, Ordering::SeqCst);
        fixture.apply("left", vec![write("/n", format!("{n}\n"))]);
    }
    fixture.cleanup();
}

/// A file write whose serial reservation meets a busy Store changed nothing:
/// it answers `Busy`, not `Unknown`, and keeps neither its Workspace nor its
/// admission row. More such calls than there are slots leave a slot for the
/// next write, and the project's next removal meets no holder.
#[test]
fn a_write_refused_at_its_reservation_is_busy_and_keeps_nothing() {
    let (fixture, _, reserve) = locked_fixture("busy-reservation", 1);
    for n in 0..=OwnerConfig::default().namespaces {
        reserve.store(1, Ordering::SeqCst);
        let refused = fixture
            .try_call(
                "file.apply",
                vec![
                    ("branch", text("left")),
                    ("changes", SdkValue::List(vec![write("/n", "n\n")])),
                ],
            )
            .expect_err("the reservation met a held write lock");
        assert_eq!(reserve.load(Ordering::SeqCst), 0, "call {n} reserved");
        assert_eq!(refused.code, "Busy", "call {n}: {refused:?}");
    }
    fixture
        .try_call("project.hide_path", vec![("path", text("/a0"))])
        .unwrap_or_else(|refusal| panic!("after the refusals: {refusal:?}"));
    fixture.apply("left", vec![write("/n", "n\n")]);
    fixture.cleanup();
}

/// Runs `file.apply` of `changes` on `left` with `mark` told each phase of
/// its Commit.
fn apply_marked(
    fixture: &Fixture,
    changes: Vec<SdkValue>,
    mark: impl Fn(&'static str, bool) + 'static,
) -> SdkRefusal {
    let recording = Recording::start();
    mark_phases(Some(Box::new(mark)));
    let answer = fixture.try_call(
        "file.apply",
        vec![
            ("branch", text("left")),
            ("changes", SdkValue::List(changes)),
        ],
    );
    mark_phases(None);
    drop(recording);
    answer.expect_err("a write of this call met a held write lock")
}

/// The refused call let its Workspace and admission row go: a removal of the
/// project's path meets no holder, and the next write lands.
fn kept_nothing(fixture: Fixture) {
    fixture
        .try_call("project.hide_path", vec![("path", text("/a0"))])
        .unwrap_or_else(|refusal| panic!("after the refusal: {refusal:?}"));
    fixture.apply("left", vec![write("/next", "n\n")]);
    fixture.cleanup();
}

/// A file write whose Save meets a busy Store.
#[test]
fn a_write_refused_at_its_save_is_busy_and_keeps_nothing() {
    let (fixture, _, _) = locked_fixture("busy-save", 1);
    let path = fixture.host.config.path.clone();
    let held = RefCell::new(None);
    let refused = apply_marked(&fixture, vec![write("/n", "n\n")], move |name, end| match (
        name, end,
    ) {
        ("producer", false) => {
            let other = rusqlite::Connection::open(&path).unwrap();
            other.execute_batch("BEGIN IMMEDIATE").unwrap();
            held.replace(Some(other));
        }
        ("begin", true) => drop(held.take()),
        _ => {}
    });
    assert_eq!(refused.code, "Busy", "{refused:?}");
    assert!(refused.message.contains("Storage(Busy)"), "{refused:?}");
    kept_nothing(fixture);
}

/// A file write whose Branch moved merges, and the merge needs a serial of
/// its own: this call edits a file with two names, and the call that landed
/// first replaced both. That reservation meets a busy Store.
#[test]
fn a_write_refused_at_its_merges_reservation_is_busy_and_keeps_nothing() {
    let lines = |first: &str, last: &str| format!("{first}\n2\n3\n4\n5\n6\n7\n8\n{last}\n");
    let fixture = Fixture::new("busy-merge", |source| {
        std::fs::write(source.join("a0"), "a\n").unwrap();
        std::fs::write(source.join("one"), lines("1", "9")).unwrap();
        std::fs::hard_link(source.join("one"), source.join("two")).unwrap();
        3
    });
    fixture.fork("left");
    let (fixture, _, reserve) = locked(fixture);
    let scratch = layerfs_persistence::MergeScratch::local(fixture.host.directory.clone());
    fixture.service.store.set_merge_scratch(scratch);
    let rm = |path: &str| SdkValue::map([("op", text("rm")), ("path", text(path))]);
    let theirs = SdkCall {
        method: "file.apply".into(),
        args: SdkValue::map([
            ("project", text("installed")),
            ("branch", text("left")),
            (
                "changes",
                SdkValue::List(vec![
                    rm("/one"),
                    rm("/two"),
                    write("/one", lines("1", "theirs")),
                ]),
            ),
        ]),
    };
    let armed = reserve.clone();
    let refused = std::thread::scope(|scope| {
        let (go, asked) = mpsc::channel::<()>();
        let (landed, seen) = mpsc::channel::<()>();
        let (service, theirs) = (&fixture.service, &theirs);
        scope.spawn(move || {
            asked.recv_timeout(Duration::from_secs(30)).unwrap();
            layerfs_store_service::families::call(service, theirs).unwrap();
            landed.send(()).unwrap();
        });
        let ours = vec![write("/one", lines("ours", "9"))];
        apply_marked(&fixture, ours, move |name, end| match (name, end) {
            ("capture", false) => {
                go.send(()).unwrap();
                seen.recv_timeout(Duration::from_secs(30)).unwrap();
            }
            ("merge", false) => armed.store(1, Ordering::SeqCst),
            _ => {}
        })
    });
    assert_eq!(reserve.load(Ordering::SeqCst), 0, "the merge reserved");
    assert_eq!(refused.code, "Busy", "{refused:?}");
    kept_nothing(fixture);
}

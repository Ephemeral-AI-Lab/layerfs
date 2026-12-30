//! A competing SQLite writer can refuse a file change before publication
//! (#1521) or refuse only the release after a change landed (#1415).
use crate::admission::fault::forward;
use crate::path_checked_heads::store_over;
use crate::support::{write, Fixture};
use layerfs_history::records::{GcIntent, GcScopeKind, PathRemovalOutcome, PathRemovalRequest};
use layerfs_history::*;
use layerfs_protocol::sdk::{SdkCall, SdkRefusal, SdkValue};
use layerfs_store_service::telemetry::{mark_phases, Recording};
use layerfs_store_service::{lookup, OwnerConfig};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

enum LockAt {
    Release,
    // The first refused release meets a held lock and waits its second for it;
    // the later ones answer as it did, at once.
    Released(Mutex<Option<HistoryError>>),
    Reservation,
    // Hold the lock from a successful reservation until the call closes.
    Save(Mutex<Option<rusqlite::Connection>>),
}

struct Locked {
    inner: Arc<dyn HistoryCatalog>,
    path: PathBuf,
    at: LockAt,
    refuse: Arc<AtomicUsize>,
}

impl Locked {
    /// Whether this call is one to refuse.
    fn refuses(&self) -> bool {
        let take = |left: usize| left.checked_sub(1);
        (self.refuse)
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, take)
            .is_ok()
    }

    fn lock(&self) -> Option<rusqlite::Connection> {
        self.refuses().then(|| self.held())
    }

    fn held(&self) -> rusqlite::Connection {
        let other = rusqlite::Connection::open(&self.path).unwrap();
        other.busy_timeout(Duration::from_secs(5)).unwrap();
        other.execute_batch("BEGIN IMMEDIATE").unwrap();
        other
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
        initialize_layerstack(request: &StackInitialization) -> HistoryResult<LayerStackRecord>;
        fork(request: &ForkRequest) -> HistoryResult<BranchSnapshot>;
        merge_base(left: NodeId, right: NodeId) -> HistoryResult<Option<NodeId>>;
        is_ancestor(ancestor: NodeId, descendant: NodeId) -> HistoryResult<bool>;
        commit_branch(request: &CommitRequest) -> HistoryResult<CommitOutcome>;
        commit_branch_held(request: &CommitRequest, holder: [u8; 16]) -> HistoryResult<CommitOutcome>;
        add_layer(request: &AddLayerRequest) -> HistoryResult<AddLayerOutcome>;
        add_layer_with_root(request: &AddLayerRequest, root: layerfs_content::ObjectId) -> HistoryResult<AddLayerOutcome>;
        published_layer(branch: BranchId, commit: CommitId) -> HistoryResult<Option<LayerId>>;
        overwritten(layer: LayerId, position: u64, limit: u16) -> HistoryResult<Vec<LayerId>>;
        merge_branch(request: &BranchMergeRequest) -> HistoryResult<BranchSnapshot>;
        merge_held(request: &BranchMergeRequest, existing: bool, holder: [u8; 16]) -> HistoryResult<BranchSnapshot>;
        add_layer_held(request: &AddLayerRequest, root: layerfs_content::ObjectId, holder: [u8; 16]) -> HistoryResult<AddLayerOutcome>;
        gc_remove_branch_held(branch: BranchId, removed_ms: i64, intent: &GcIntent) -> HistoryResult<()>;
        gc_intents(scope_kind: GcScopeKind, scope_id: &[u8]) -> HistoryResult<Vec<GcIntent>>;
        path_removals(stack: LayerStackId) -> HistoryResult<Vec<PathRemovalRecord>>;
        node_history_serial(node: NodeId) -> HistoryResult<Option<u64>>;
        gc_register(intent: &GcIntent) -> HistoryResult<()>;
        gc_remove_branch(branch: BranchId, removed_ms: i64, intent: &GcIntent) -> HistoryResult<()>;
        gc_remove_path(request: &PathRemovalRequest, checked: &[NodeId], intent: &GcIntent) -> HistoryResult<PathRemovalOutcome>;
    }

    fn reserve_inodes(&self, request: &ReserveRequest) -> HistoryResult<Reservation> {
        let _lock = matches!(self.at, LockAt::Reservation).then(|| self.lock());
        let reservation = self.inner.reserve_inodes(request)?;
        if let LockAt::Save(lock) = &self.at {
            *lock.lock().unwrap() = self.lock();
        }
        Ok(reservation)
    }

    fn gc_release(&self, op_id: &[u8; 16]) -> HistoryResult<()> {
        if let LockAt::Save(lock) = &self.at {
            lock.lock().unwrap().take();
        }
        if let LockAt::Released(answer) = &self.at {
            if self.refuses() {
                let real = || {
                    let _lock = self.held();
                    (self.inner.gc_release(op_id)).expect_err("the write lock was held")
                };
                return Err(answer.lock().unwrap().get_or_insert_with(real).clone());
            }
        }
        let _lock = matches!(self.at, LockAt::Release).then(|| self.lock());
        self.inner.gc_release(op_id)
    }

    fn gc_mark_uncertain(&self, op_id: &[u8; 16]) -> HistoryResult<bool> {
        let _lock = matches!(self.at, LockAt::Release).then(|| self.lock());
        self.inner.gc_mark_uncertain(op_id)
    }
}

fn text(value: &str) -> SdkValue {
    SdkValue::text(value)
}

/// A project of `files` files `/a0`, `/a1`, … with Branches `left` and
/// `right` that each added a file of their own name, served over [`Locked`].
fn locked_fixture(label: &str, files: usize, at: LockAt) -> (Fixture, Arc<AtomicUsize>) {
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
    locked(fixture, at)
}

/// `fixture` served over [`Locked`], with its count of calls to refuse.
fn locked(mut fixture: Fixture, at: LockAt) -> (Fixture, Arc<AtomicUsize>) {
    let refuse = Arc::new(AtomicUsize::new(0));
    let path = fixture.host.config.path.clone();
    let counter = refuse.clone();
    fixture.service.store = store_over(&fixture.host, |inner| {
        Arc::new(Locked {
            inner,
            path,
            at,
            refuse: counter,
        })
    });
    (fixture, refuse)
}

fn refused_write(label: &str, at: LockAt) -> SdkRefusal {
    let (fixture, refuse) = locked_fixture(label, 1, at);
    let store = &fixture.service.store;
    let stack = lookup::project(store, "installed").unwrap();
    let branch = || lookup::branch(store, &stack, "left").unwrap();
    let before = branch();
    refuse.store(1, Ordering::SeqCst);
    let refusal = fixture
        .try_call(
            "file.apply",
            vec![
                ("branch", text("left")),
                ("changes", SdkValue::List(vec![write("/n", "new")])),
            ],
        )
        .unwrap_err();
    assert_eq!(refuse.load(Ordering::SeqCst), 0);
    assert_eq!(refusal.code, "Busy", "{refusal:?}");
    assert_eq!(branch().head_commit, before.head_commit);
    assert!(store
        .history()
        .gc_intents(GcScopeKind::Branch, before.id.as_slice())
        .unwrap()
        .is_empty());
    let retry = fixture.apply("left", vec![write("/n", "new")]);
    assert_eq!(retry.get_text("kind"), Some("Committed"));
    fixture.cleanup();
    refusal
}

#[test]
fn a_write_refused_at_its_reservation_is_busy_and_keeps_nothing() {
    let detail = refused_write("busy-reservation", LockAt::Reservation).detail;
    assert_eq!(detail.get_int("index"), Some(0));
    assert_eq!(detail.get_text("op"), Some("write"));
    assert_eq!(detail.get_text("path"), Some("/n"));
}

#[test]
fn a_write_refused_at_save_is_busy_and_keeps_nothing() {
    let refusal = refused_write("busy-save", LockAt::Save(Mutex::new(None)));
    assert!(refusal.message.contains("Storage(Busy)"), "{refusal:?}");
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

/// A file write whose Branch moved merges, and the merge needs a serial of
/// its own: this call edits a file with two names, and the call that landed
/// first replaced both. That reservation meets a busy Store.
#[test]
fn a_write_refused_at_its_merges_reservation_is_busy_and_keeps_nothing() {
    let lines = |first: &str, last: &str| format!("{first}\n2\n3\n4\n5\n6\n7\n8\n{last}\n");
    let fixture = Fixture::new("busy-merge", |source| {
        std::fs::write(source.join("one"), lines("1", "9")).unwrap();
        std::fs::hard_link(source.join("one"), source.join("two")).unwrap();
        2
    });
    fixture.fork("left");
    let (fixture, reserve) = locked(fixture, LockAt::Reservation);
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
    let store = &fixture.service.store;
    let stack = lookup::project(store, "installed").unwrap();
    let left = lookup::branch(store, &stack, "left").unwrap();
    assert!(store
        .history()
        .gc_intents(GcScopeKind::Branch, left.id.as_slice())
        .unwrap()
        .is_empty());
    let retry = fixture.apply("left", vec![write("/n", "new")]);
    assert_eq!(retry.get_text("kind"), Some("Committed"));
    fixture.cleanup();
}

/// Each publishing call, with both its release and the mark after it refused:
/// the answer is the change, the change reads back, and the project's next
/// removal meets no holder.
#[test]
fn a_landed_change_is_answered_when_its_release_is_refused() {
    let (fixture, refuse) = locked_fixture("landed-release", 4, LockAt::Release);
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
/// The slot is the service's, which sees the release's answer alone.
#[test]
fn a_refused_release_keeps_no_call_slot() {
    let at = LockAt::Released(Mutex::new(None));
    let (fixture, refuse) = locked_fixture("landed-release-slots", 1, at);
    for n in 0..=OwnerConfig::default().namespaces {
        refuse.store(1, Ordering::SeqCst);
        fixture.apply("left", vec![write("/n", format!("{n}\n"))]);
    }
    fixture.cleanup();
}

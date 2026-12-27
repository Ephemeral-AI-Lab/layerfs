//! A file call that fails before its Commit published nothing, so it closes
//! its private Workspace: the call's slot is free again and its row in the
//! Store no longer holds the Branch. Here the control reader's reads fail,
//! which a call meets after its bind.
use crate::admission::fault::forward;
use crate::installed;
use crate::support::{write, Fixture};
use layerfs_content::ObjectId;
use layerfs_history::records::GcScopeKind;
use layerfs_history::*;
use layerfs_persistence::SqliteHandles;
use layerfs_protocol::sdk::SdkValue;
use layerfs_storage::location::{InodeValueRow, LocatedObject, SignatureRow};
use layerfs_storage::port::{
    AcquiredPackRead, PackPersistence, PackReadPlan, PersistedPack, PersistedPackRead,
    PersistenceError, Publication, Published, Reserve, Reserved,
};
use layerfs_storage::{ReservationBlocks, Storage, StoragePolicy};
use layerfs_store_service::history::whiteout::KEPT_REMOVAL_BYTES;
use layerfs_store_service::store::{ReaderFactory, Store, StoreReader};
use layerfs_store_service::{lookup, OwnerConfig};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

type Answer<T> = Result<T, PersistenceError>;

/// A reader's objects, each locate refused `Busy` while `fail` is set.
struct Failing {
    inner: Arc<dyn PackPersistence>,
    fail: Arc<AtomicBool>,
}

impl PackPersistence for Failing {
    fn policy(&self) -> Answer<StoragePolicy> {
        self.inner.policy()
    }
    fn locate(&self, ids: &[ObjectId], out: &mut Vec<LocatedObject>) -> Answer<()> {
        if self.fail.load(Ordering::SeqCst) {
            return Err(PersistenceError::Busy);
        }
        self.inner.locate(ids, out)
    }
    fn read_packs(&self, ids: &[i64], out: &mut Vec<PersistedPack>) -> Answer<()> {
        self.inner.read_packs(ids, out)
    }
    fn read_pack_selection(
        &self,
        id: i64,
        plan: &mut dyn PackReadPlan,
    ) -> Answer<PersistedPackRead> {
        self.inner.read_pack_selection(id, plan)
    }
    fn read_scoped_pack(&self, id: i64, plan: &mut dyn PackReadPlan) -> Answer<AcquiredPackRead> {
        self.inner.read_scoped_pack(id, plan)
    }
    fn inode_values(&self, ordinals: &[u32], out: &mut Vec<InodeValueRow>) -> Answer<()> {
        self.inner.inode_values(ordinals, out)
    }
    fn signatures(&self, out: &mut Vec<SignatureRow>) -> Answer<()> {
        self.inner.signatures(out)
    }
    fn reserve(&self, request: Reserve) -> Answer<Reserved> {
        self.inner.reserve(request)
    }
    fn publish(&self, batch: &Publication) -> Answer<Published> {
        self.inner.publish(batch)
    }
}

/// A reader's history, whose read of a project's path markers is refused
/// `Busy` while `fail` is set. The markers a bind reads are another read.
struct FailingHistory {
    inner: Arc<dyn HistoryCatalog>,
    fail: Arc<AtomicBool>,
}

impl HistoryCatalog for FailingHistory {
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
        node_history_serial(node: NodeId) -> HistoryResult<Option<u64>>;
        node_path_removals(stack: LayerStackId, node: NodeId) -> HistoryResult<Option<(u64, Vec<PathRemovalRecord>)>>;
    }

    fn path_removals(&self, stack: LayerStackId) -> HistoryResult<Vec<PathRemovalRecord>> {
        if self.fail.load(Ordering::SeqCst) {
            return Err(HistoryError::Busy);
        }
        self.inner.path_removals(stack)
    }
}

/// A project of one file `/a` with Branch `left`, whose control reader
/// (session 0) fails while the flag is set. The readers Workspaces borrow
/// stay whole.
fn fixture(label: &str) -> (Fixture, Arc<AtomicBool>) {
    let mut fixture = Fixture::new(label, |source| {
        std::fs::write(source.join("a"), "a\n").unwrap();
        1
    });
    fixture.fork("left");
    let fail = Arc::new(AtomicBool::new(false));
    let (config, flag) = (fixture.host.config.clone(), fail.clone());
    let writer =
        SqliteHandles::open_writable(config.clone(), installed::BINDING, installed::CURSOR)
            .unwrap();
    let factory: ReaderFactory = Arc::new(move |session| {
        let read =
            SqliteHandles::open_read_only(config.clone(), installed::BINDING, installed::CURSOR)?;
        let history = Arc::new(read.history);
        if session != 0 {
            return Ok(StoreReader::new(Storage::new(read.storage)?, history));
        }
        let storage = Storage::new(Arc::new(Failing {
            inner: read.storage,
            fail: flag.clone(),
        }))?;
        let history = Arc::new(FailingHistory {
            inner: history,
            fail: flag.clone(),
        });
        Ok(StoreReader::new(storage, history))
    });
    let control = factory(0).unwrap();
    fixture.service.store = Arc::new(
        Store::new(
            writer.storage,
            Arc::new(writer.history),
            control,
            factory,
            0,
            ReservationBlocks::default(),
            // more mounts than call slots: the slots run out first
            2 * OwnerConfig::default().namespaces,
        )
        .unwrap(),
    );
    (fixture, fail)
}

/// Runs `method` with `fields` on `left` once more than there are call slots,
/// each refused `code` by its failed read. Afterwards no call holds the
/// Branch, and a write commits.
fn refused(
    fixture: Fixture,
    fail: &AtomicBool,
    (method, code): (&str, &str),
    fields: &[(&str, SdkValue)],
) {
    let store = &fixture.service.store;
    let stack = lookup::project(store, "installed").unwrap();
    let left = lookup::branch(store, &stack, "left").unwrap();
    let mut codes = Vec::new();
    for _ in 0..=OwnerConfig::default().namespaces {
        fail.store(true, Ordering::SeqCst);
        let mut args = vec![("branch", SdkValue::text("left"))];
        args.extend(fields.iter().cloned());
        let refusal = fixture.try_call(method, args).unwrap_err();
        fail.store(false, Ordering::SeqCst);
        codes.push((refusal.code, refusal.message));
    }
    let held = store
        .history()
        .gc_intents(GcScopeKind::Branch, left.id.as_slice())
        .unwrap()
        .len();
    let next = fixture.try_call(
        "file.apply",
        vec![
            ("branch", SdkValue::text("left")),
            ("changes", SdkValue::List(vec![write("/n", "new")])),
        ],
    );
    let next = next
        .map(|answer| answer.get_text("kind").map(str::to_owned))
        .map_err(|refusal| (refusal.code, refusal.message));
    assert_eq!(
        (held, next),
        (0, Ok(Some("Committed".to_owned()))),
        "{method}: rows that hold the Branch, and the next write, after {codes:?}"
    );
    assert!(codes.iter().all(|(met, _)| met == code), "{codes:?}");
    fixture.cleanup();
}

/// Changes past the space their overlay may use: a large write, and copies
/// of a folder of hard links, in the Workspace and from another Branch. The
/// reader is whole here.
#[test]
fn a_change_with_no_space_for_its_overlay_is_capacity() {
    let fixture = Fixture::with_quota("refused-full", 200, |source| {
        std::fs::create_dir(source.join("many")).unwrap();
        for n in 0..1_500 {
            let name = |link: &str| source.join(format!("many/{n:0>200}{link}"));
            std::fs::write(name("a"), n.to_string()).unwrap();
            std::fs::hard_link(name("a"), name("b")).unwrap();
        }
        3_001
    });
    fixture.fork("left");
    let noise: Vec<u8> = (0..4_000_000u32)
        .map(|n| (n.wrapping_mul(0x9e37_79b9) >> 24) as u8)
        .collect();
    let write = |bytes: Vec<u8>| {
        let fields = vec![
            ("branch", SdkValue::text("left")),
            ("path", SdkValue::text("/n")),
            ("bytes", SdkValue::Bytes(bytes)),
        ];
        fixture.try_call("file.write", fields)
    };
    let copy = |at: Option<&str>| {
        let mut fields = vec![
            ("branch", SdkValue::text("left")),
            ("from", SdkValue::text("/many")),
            ("to", SdkValue::text("/copy")),
        ];
        fields.extend(at.map(|at| ("at", SdkValue::text(at))));
        fixture.try_call("file.cp", fields)
    };
    for refused in [write(noise), copy(None), copy(Some("main"))] {
        let refusal = refused.unwrap_err();
        assert_eq!(refusal.code, "Capacity", "{refusal:?}");
        assert!(
            refusal.message.contains("Nothing was changed"),
            "{refusal:?}"
        );
    }
    let next = write(b"new".to_vec()).unwrap();
    assert_eq!(next.get_text("kind"), Some("Committed"));
    fixture.cleanup();
}

/// An edit of a path the overlay does not hold asks the base tree whether the
/// path is hidden.
#[test]
fn an_edit_whose_hidden_path_check_fails_gives_its_slot_back() {
    let (fixture, fail) = fixture("refused-edit");
    let fields = [
        ("path", SdkValue::text("/missing")),
        ("oldText", SdkValue::text("a")),
        ("newText", SdkValue::text("b")),
    ];
    refused(fixture, &fail, ("file.edit", "Failed"), &fields);
}

/// A copy of a path as another Branch holds it reads that Branch's tree.
#[test]
fn a_copy_whose_source_tree_fails_gives_its_slot_back() {
    let (fixture, fail) = fixture("refused-copy");
    let fields = [
        ("from", SdkValue::text("/a")),
        ("to", SdkValue::text("/b")),
        ("at", SdkValue::text("main")),
    ];
    refused(fixture, &fail, ("file.cp", "Failed"), &fields);
}

/// With more path markers than a bind keeps, every call reads them before its
/// first change.
#[test]
fn a_write_whose_path_markers_fail_gives_its_slot_back() {
    let (fixture, fail) = fixture("refused-markers");
    // 16 names, 4,000 bytes
    let tail = format!("/{}", "y".repeat(249)).repeat(15);
    for n in 0..=KEPT_REMOVAL_BYTES / 4_000 {
        let path = format!("/f{n:03}{}{tail}", "x".repeat(246));
        fixture.call("project.hide_path", vec![("path", SdkValue::text(path))]);
    }
    let fields = [
        ("path", SdkValue::text("/n")),
        ("bytes", SdkValue::Bytes(b"new".to_vec())),
    ];
    refused(fixture, &fail, ("file.write", "Busy"), &fields);
}

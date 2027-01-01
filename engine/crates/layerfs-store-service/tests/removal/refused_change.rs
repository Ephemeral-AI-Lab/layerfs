//! A file call that fails before its Commit published nothing, so it closes
//! its private Workspace: the call's slot is free again and its row in the
//! Store no longer holds the Branch. Here the control reader's reads fail,
//! which a call meets after its bind.
use crate::admission::fault::forward;
use crate::installed;
use crate::support::{write, Fixture};
use layerfs_content::ObjectId;
use layerfs_history::records::{GcIntent, GcScopeKind};
use layerfs_history::*;
use layerfs_persistence::SqliteHandles;
use layerfs_protocol::sdk::{SdkCall, SdkRefusal, SdkValue};
use layerfs_storage::location::{InodeValueRow, LocatedObject, SignatureRow};
use layerfs_storage::port::{
    AcquiredPackRead, PackPersistence, PackReadPlan, PersistedPack, PersistedPackRead,
    PersistenceError, Publication, Published, Reserve, Reserved,
};
use layerfs_storage::{ReservationBlocks, Storage, StoragePolicy};
use layerfs_store_service::families::{call_streamed, Source};
use layerfs_store_service::history::whiteout::KEPT_REMOVAL_BYTES;
use layerfs_store_service::store::{ReaderFactory, Store, StoreReader};
use layerfs_store_service::telemetry::{mark_phases, Recording};
use layerfs_store_service::{lookup, Owner, OwnerConfig, OwnerError};
use nix::sys::resource::{getrlimit, setrlimit, Resource};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

type Answer<T> = Result<T, PersistenceError>;

/// Objects whose calls of one kind are refused.
struct Failing {
    inner: Arc<dyn PackPersistence>,
    fault: Fault,
}

type RefuseChunk = Arc<dyn Fn() -> bool + Send + Sync>;

enum Fault {
    /// On each chunk lookup ask whether to refuse the read.
    Chunk(RefuseChunk),
    /// Each locate is refused `Busy` while the flag is set.
    BusyWhile(Arc<AtomicBool>),
    /// The call with this number is refused `Busy`; the counter goes on.
    BusyAt(usize, Arc<AtomicUsize>),
    /// Each locate is refused.
    Lookup(PersistenceError),
    /// Each write of objects is refused.
    Write(PersistenceError),
}

impl Failing {
    /// Counts one call, and refuses it if it is the one.
    fn count(&self) -> Answer<()> {
        match &self.fault {
            Fault::BusyAt(at, met) if met.fetch_add(1, Ordering::SeqCst) == *at => {
                Err(PersistenceError::Busy)
            }
            _ => Ok(()),
        }
    }
}

impl PackPersistence for Failing {
    fn policy(&self) -> Answer<StoragePolicy> {
        self.inner.policy()
    }
    fn locate(&self, ids: &[ObjectId], out: &mut Vec<LocatedObject>) -> Answer<()> {
        self.count()?;
        match &self.fault {
            Fault::BusyWhile(fail) if fail.load(Ordering::SeqCst) => {
                return Err(PersistenceError::Busy)
            }
            Fault::Lookup(error) => return Err(error.clone()),
            _ => {}
        }
        let start = out.len();
        self.inner.locate(ids, out)?;
        if let Fault::Chunk(refuse) = &self.fault {
            let payload = out[start..]
                .iter()
                .any(|row| row.location.role == layerfs_content::ObjectRole::Chunk);
            if payload && refuse() {
                out.truncate(start);
                return Err(PersistenceError::Busy);
            }
        }
        Ok(())
    }
    fn read_packs(&self, ids: &[i64], out: &mut Vec<PersistedPack>) -> Answer<()> {
        self.count()?;
        self.inner.read_packs(ids, out)
    }
    fn read_pack_selection(
        &self,
        id: i64,
        plan: &mut dyn PackReadPlan,
    ) -> Answer<PersistedPackRead> {
        self.count()?;
        self.inner.read_pack_selection(id, plan)
    }
    fn read_scoped_pack(&self, id: i64, plan: &mut dyn PackReadPlan) -> Answer<AcquiredPackRead> {
        self.count()?;
        self.inner.read_scoped_pack(id, plan)
    }
    fn inode_values(&self, ordinals: &[u32], out: &mut Vec<InodeValueRow>) -> Answer<()> {
        self.count()?;
        self.inner.inode_values(ordinals, out)
    }
    fn signatures(&self, out: &mut Vec<SignatureRow>) -> Answer<()> {
        self.count()?;
        self.inner.signatures(out)
    }
    fn reserve(&self, request: Reserve) -> Answer<Reserved> {
        self.count()?;
        self.inner.reserve(request)
    }
    fn publish(&self, batch: &Publication) -> Answer<Published> {
        self.count()?;
        if let Fault::Write(error) = &self.fault {
            return Err(error.clone());
        }
        self.inner.publish(batch)
    }
}

/// A reader's history, whose read of a project's path markers is refused
/// `Busy` while `fail` is set, and whose read of the markers a bind needs is
/// refused while `bind` is. A writer's moves of a head land, and with
/// `lost` their reply is lost.
struct FailingHistory {
    inner: Arc<dyn HistoryCatalog>,
    fail: Arc<AtomicBool>,
    bind: Arc<AtomicBool>,
    lost: bool,
}

impl FailingHistory {
    fn moved<T>(&self, answer: HistoryResult<T>) -> HistoryResult<T> {
        match self.lost {
            true => answer.and(Err(HistoryError::UnknownOutcome)),
            false => answer,
        }
    }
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
        initialize_layerstack(request: &StackInitialization) -> HistoryResult<LayerStackRecord>;
        fork(request: &ForkRequest) -> HistoryResult<BranchSnapshot>;
        merge_base(left: NodeId, right: NodeId) -> HistoryResult<Option<NodeId>>;
        is_ancestor(ancestor: NodeId, descendant: NodeId) -> HistoryResult<bool>;
        commit_branch(request: &CommitRequest) -> HistoryResult<CommitOutcome>;
        add_layer(request: &AddLayerRequest) -> HistoryResult<AddLayerOutcome>;
        published_layer(branch: BranchId, commit: CommitId) -> HistoryResult<Option<LayerId>>;
        reserve_inodes(request: &ReserveRequest) -> HistoryResult<Reservation>;
        node_history_serial(node: NodeId) -> HistoryResult<Option<u64>>;
    }

    fn merge_branch(&self, request: &BranchMergeRequest) -> HistoryResult<BranchSnapshot> {
        self.moved(self.inner.merge_branch(request))
    }

    fn merge_into_branch(&self, request: &BranchMergeRequest) -> HistoryResult<BranchSnapshot> {
        self.moved(self.inner.merge_into_branch(request))
    }

    fn add_layer_with_root(
        &self,
        request: &AddLayerRequest,
        root: ObjectId,
    ) -> HistoryResult<AddLayerOutcome> {
        self.moved(self.inner.add_layer_with_root(request, root))
    }

    fn node_path_removals(
        &self,
        stack: LayerStackId,
        node: NodeId,
    ) -> HistoryResult<Option<(u64, Vec<PathRemovalRecord>)>> {
        if self.bind.load(Ordering::SeqCst) {
            return Err(HistoryError::Busy);
        }
        self.inner.node_path_removals(stack, node)
    }

    fn path_removals(&self, stack: LayerStackId) -> HistoryResult<Vec<PathRemovalRecord>> {
        if self.fail.load(Ordering::SeqCst) {
            return Err(HistoryError::Busy);
        }
        self.inner.path_removals(stack)
    }
}

/// Which call of a Store's history is refused, counted from now, and how.
#[derive(Default)]
struct Nth(Mutex<Option<(usize, HistoryError)>>);

impl Nth {
    fn set(&self, at: usize, error: HistoryError) {
        *self.0.lock().unwrap() = Some((at, error));
    }

    /// Refuses the call whose turn it is.
    fn meet(&self) -> HistoryResult<()> {
        let mut next = self.0.lock().unwrap();
        match next.take() {
            Some((0, error)) => return Err(error),
            Some((left, error)) => *next = Some((left - 1, error)),
            None => {}
        }
        Ok(())
    }

    /// Whether the call was made. Refuses none from here on.
    fn met(&self) -> bool {
        self.0.lock().unwrap().take().is_none()
    }
}

/// A history whose reads and serial reservations count for `nth`. The rows of
/// the calls' own admission and the moves of a head do not.
struct Counted {
    inner: Arc<dyn HistoryCatalog>,
    nth: Arc<Nth>,
}

macro_rules! counted {
    ($($name:ident($($arg:ident: $ty:ty),*) -> $out:ty;)*) => {$(
        fn $name(&self, $($arg: $ty),*) -> HistoryResult<$out> {
            self.nth.meet()?;
            self.inner.$name($($arg),*)
        }
    )*};
}

impl HistoryCatalog for Counted {
    forward! {
        catalog_id() -> CatalogId;
        incarnation() -> u64;
        initialize_layerstack(request: &StackInitialization) -> HistoryResult<LayerStackRecord>;
        fork(request: &ForkRequest) -> HistoryResult<BranchSnapshot>;
        commit_branch(request: &CommitRequest) -> HistoryResult<CommitOutcome>;
        add_layer(request: &AddLayerRequest) -> HistoryResult<AddLayerOutcome>;
        add_layer_with_root(request: &AddLayerRequest, root: ObjectId) -> HistoryResult<AddLayerOutcome>;
        merge_branch(request: &BranchMergeRequest) -> HistoryResult<BranchSnapshot>;
        merge_into_branch(request: &BranchMergeRequest) -> HistoryResult<BranchSnapshot>;
        gc_register(intent: &GcIntent) -> HistoryResult<()>;
        held(holder: [u8; 16]) -> HistoryResult<Box<dyn HistoryCatalog>>;
        gc_release(op_id: &[u8; 16]) -> HistoryResult<()>;
        gc_release_lost(op_id: &[u8; 16]) -> HistoryResult<()>;
        gc_mark_uncertain(op_id: &[u8; 16]) -> HistoryResult<bool>;
        gc_intents(kind: GcScopeKind, id: &[u8]) -> HistoryResult<Vec<GcIntent>>;
    }
    counted! {
        layer_stack(id: LayerStackId) -> Option<LayerStackRecord>;
        layer_stacks(page: &Page) -> PageResult<LayerStackRecord>;
        branch(id: BranchId) -> Option<BranchRecord>;
        branch_named(stack: LayerStackId, name: &HistoryName) -> Option<BranchRecord>;
        branch_snapshot(id: BranchId) -> Option<BranchSnapshot>;
        branches(stack: LayerStackId, page: &Page) -> PageResult<BranchRecord>;
        nodes_between(stack: LayerStackId, low: &[u8; 33], high: &[u8; 33]) -> (Option<NodeId>, u64);
        commit(id: CommitId) -> Option<CommitRecord>;
        layer(id: LayerId) -> Option<LayerRecord>;
        commit_history(request: &CommitHistoryRequest) -> PageResult<CommitRecord>;
        merge_base(left: NodeId, right: NodeId) -> Option<NodeId>;
        is_ancestor(ancestor: NodeId, descendant: NodeId) -> bool;
        overwritten(layer: LayerId, position: u64, limit: u16) -> Vec<LayerId>;
        published_layer(branch: BranchId, commit: CommitId) -> Option<LayerId>;
        reserve_inodes(request: &ReserveRequest) -> Reservation;
        path_removals(stack: LayerStackId) -> Vec<PathRemovalRecord>;
        node_history_serial(node: NodeId) -> Option<u64>;
        node_path_removals(stack: LayerStackId, node: NodeId) -> Option<(u64, Vec<PathRemovalRecord>)>;
    }
}

/// Opens the Store of `fixture` again with no reader open yet. Each reader
/// that opens is refused with the error of `closed`, while there is one; the
/// history's calls count for the answered [`Nth`].
fn open_counted(fixture: &mut Fixture, closed: Arc<Mutex<Option<PersistenceError>>>) -> Arc<Nth> {
    let nth = Arc::new(Nth::default());
    let (config, met) = (fixture.host.config.clone(), nth.clone());
    let writer =
        SqliteHandles::open_writable(config.clone(), installed::BINDING, installed::CURSOR)
            .unwrap();
    let factory: ReaderFactory = Arc::new(move |_| {
        if let Some(error) = closed.lock().unwrap().clone() {
            return Err(error.into());
        }
        let read =
            SqliteHandles::open_read_only(config.clone(), installed::BINDING, installed::CURSOR)?;
        let history = Counted {
            inner: Arc::new(read.history),
            nth: met.clone(),
        };
        let storage = Storage::new(read.storage)?;
        // A lost reply fails its own read only, as on PostgreSQL.
        Ok(StoreReader::new(storage, Arc::new(history)).reopening())
    });
    let history = Counted {
        inner: Arc::new(writer.history),
        nth: nth.clone(),
    };
    let store = Store::with_shared_readers(
        writer.storage,
        Arc::new(history),
        factory,
        0,
        ReservationBlocks::default(),
        OwnerConfig::default().namespaces,
    );
    fixture.service.store = Arc::new(store.unwrap());
    nth
}

/// A project of one file `/a` with Branch `left`, whose control reader
/// (session 0) fails while the first flag is set. The readers Workspaces
/// borrow fail only their bind's markers, while the second is.
fn fixture(label: &str) -> (Fixture, Arc<AtomicBool>, Arc<AtomicBool>) {
    let mut fixture = Fixture::new(label, |source| {
        std::fs::write(source.join("a"), "a\n").unwrap();
        1
    });
    fixture.fork("left");
    let (fail, bind) = reopen(&mut fixture, false);
    (fixture, fail, bind)
}

/// Opens the Store of `fixture` again with the flags of [`fixture`]. With
/// `lost`, each move of a head loses its reply.
fn reopen(fixture: &mut Fixture, lost: bool) -> (Arc<AtomicBool>, Arc<AtomicBool>) {
    reopen_with_chunk(fixture, lost, None)
}

fn reopen_with_chunk(
    fixture: &mut Fixture,
    lost: bool,
    content: Option<RefuseChunk>,
) -> (Arc<AtomicBool>, Arc<AtomicBool>) {
    let fail = Arc::new(AtomicBool::new(false));
    let bind = Arc::new(AtomicBool::new(false));
    let (config, flag, bind_flag) = (fixture.host.config.clone(), fail.clone(), bind.clone());
    let writer =
        SqliteHandles::open_writable(config.clone(), installed::BINDING, installed::CURSOR)
            .unwrap();
    let factory: ReaderFactory = Arc::new(move |session| {
        let read =
            SqliteHandles::open_read_only(config.clone(), installed::BINDING, installed::CURSOR)?;
        let history = Arc::new(FailingHistory {
            inner: Arc::new(read.history),
            fail: if session == 0 {
                flag.clone()
            } else {
                Arc::default()
            },
            bind: bind_flag.clone(),
            lost: false,
        });
        let fault = match &content {
            Some(refuse) => Fault::Chunk(refuse.clone()),
            None if session == 0 => Fault::BusyWhile(flag.clone()),
            None => return Ok(StoreReader::new(Storage::new(read.storage)?, history)),
        };
        let storage = Storage::new(Arc::new(Failing {
            inner: read.storage,
            fault,
        }))?;
        Ok(StoreReader::new(storage, history))
    });
    let control = factory(0).unwrap();
    let mut history: Arc<dyn HistoryCatalog> = Arc::new(writer.history);
    if lost {
        history = Arc::new(FailingHistory {
            inner: history,
            fail: Arc::default(),
            bind: Arc::default(),
            lost,
        });
    }
    fixture.service.store = Arc::new(
        Store::new(
            writer.storage,
            history,
            control,
            factory,
            0,
            ReservationBlocks::default(),
            // more mounts than call slots: the slots run out first
            2 * OwnerConfig::default().namespaces,
        )
        .unwrap(),
    );
    (fail, bind)
}

fn preview_fixture(label: &str, count: Arc<AtomicUsize>, break_on_read: bool) -> Fixture {
    let mut fixture = Fixture::new(label, |source| {
        std::fs::write(source.join("a"), preview_file()).unwrap();
        1
    });
    fixture.fork("left");
    let owner = fixture.owner.client();
    let dir = fixture.host.directory.clone();
    let refuse = Arc::new(move || {
        if count.fetch_add(1, Ordering::SeqCst) != 0 {
            return false;
        }
        if break_on_read {
            // As in workspace_broken_and_nospace: fail an allocation
            // observation in this call's only open overlay. Its source
            // release will now fail too, after the edit was refused.
            let (ns, file) = std::fs::read_dir(&dir)
                .unwrap()
                .find_map(|e| {
                    let path = e.unwrap().path();
                    let ns = path
                        .file_name()?
                        .to_str()?
                        .strip_suffix(".sqlite")?
                        .parse::<i64>()
                        .ok()?;
                    Some((ns, path))
                })
                .unwrap();
            let lookup = layerfs_vfs::Route::new(ns, 1, [1; 32]).unwrap();
            let client = owner.workspace_client(lookup).unwrap();
            let route = client.bound_route().unwrap();
            let link = file.with_extension("second-name");
            std::fs::hard_link(&file, &link).unwrap();
            let broken = client.call(
                route,
                layerfs_store_service::ServiceClass::General,
                None,
                |db| db.allocation(),
            );
            std::fs::remove_file(link).unwrap();
            assert!(broken.is_err() && client.broken(route).is_some());
        }
        true
    });
    reopen_with_chunk(&mut fixture, false, Some(refuse));
    fixture
}

// The first chunked length also fits one preview window. Path resolution
// reads the length from the manifest, leaving the chunks for the edit.
fn preview_file() -> String {
    format!("a\n{}", "x".repeat(layerfs_overlay::READ_WINDOW - 2))
}

/// Fail only the first chunk lookup. Store ports retain this refusal for
/// the operation. An edit must return it and publish none of the batch.
#[test]
fn preview_stops_at_the_first_content_failure() {
    let t = SdkValue::text;
    for (method, index, broken) in [
        ("file.edit", 0, false),
        ("file.apply", 1, false),
        ("file.apply", 1, true),
    ] {
        let count = Arc::new(AtomicUsize::new(0));
        let fixture = preview_fixture(method, count.clone(), broken);
        let store = &fixture.service.store;
        let stack = lookup::project(store, "installed").unwrap();
        let branch = lookup::branch(store, &stack, "left").unwrap();
        let head = || store.history().branch_snapshot(branch.id).unwrap().unwrap();
        let before = head();
        let edit = SdkValue::map([
            ("op", t("edit")),
            ("path", t("/a")),
            ("oldText", t("a")),
            ("newText", t("b")),
        ]);
        let (name, changes) = if index == 0 {
            ("edits", vec![edit])
        } else {
            ("changes", vec![write("/first", "x"), edit])
        };
        let fields = vec![
            ("branch", t("left")),
            ("showChanges", SdkValue::Bool(true)),
            (name, SdkValue::List(changes)),
        ];
        let answer = fixture.try_call(method, fields);
        assert_eq!(count.load(Ordering::SeqCst), 1, "{method}: {answer:?}");
        let refusal = answer.expect_err("the first content read was refused");
        assert_eq!(refusal.code, "Failed", "{refusal:?}");
        assert_eq!(refusal.detail.get_int("index"), Some(index), "{refusal:?}");
        assert_eq!(refusal.detail.get_text("op"), Some("edit"));
        assert_eq!(refusal.detail.get_text("path"), Some("/a"));
        assert_eq!(head(), before);
        let check = fixture.call("file.write", put("left", "/a", preview_file().as_bytes()));
        assert_eq!(check.get_text("kind"), Some("UpToDate"));
        fixture.cleanup();
    }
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

/// Set in the children of [`under_file_limit`].
const LIMITED: &str = "LAYERFS_TEST_LIMITED_OVERLAY";

/// Runs the test `name` of this file, with `value` in [`LIMITED`], in a child
/// process whose files end at `blocks` blocks of 512 bytes. An ignored SIGXFSZ
/// stays ignored after exec: a write past the limit fails with an error, as on
/// a failing disk.
fn under_file_limit(name: &str, value: &std::ffi::OsStr, blocks: u32) {
    let child = std::process::Command::new("sh")
        .arg("-c")
        .arg(format!(
            "ulimit -f {blocks} && trap '' XFSZ && exec \"$0\" \"$@\""
        ))
        .arg(std::env::current_exe().unwrap())
        .args(["--exact", &format!("refused_change::{name}"), "--nocapture"])
        .env(LIMITED, value)
        .output()
        .unwrap();
    let output = [child.stdout, child.stderr].concat();
    let output = String::from_utf8_lossy(&output);
    assert!(
        child.status.success() && output.contains("CHILD DONE"),
        "{output}"
    );
}

/// The input of a streamed write that runs `during` before its last piece.
struct During<F> {
    pieces: u32,
    during: F,
}

impl<F: FnMut()> Source for During<F> {
    fn next(&mut self) -> Result<Option<SdkValue>, SdkRefusal> {
        Ok(None)
    }
    fn piece(&mut self) -> Result<Option<&[u8]>, SdkRefusal> {
        self.pieces += 1;
        match self.pieces {
            1 => Ok(Some(b"one ")),
            2 => {
                (self.during)();
                Ok(Some(b"two"))
            }
            _ => Ok(None),
        }
    }
}

/// Nothing is left of the calls that ended: no overlay file, no Workspace
/// kept with its Commit, and no row that holds a Branch.
fn nothing_left(fixture: &Fixture) {
    let overlays: Vec<String> = std::fs::read_dir(&fixture.host.directory)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .filter(|name| name.ends_with(".sqlite") && name != "overlay.sqlite")
        .collect();
    assert_eq!(overlays, Vec::<String>::new());
    assert_eq!(fixture.service.retained(), 0);
    let store = &fixture.service.store;
    let stack = lookup::project(store, "installed").unwrap();
    for name in ["left", "held"] {
        let branch = lookup::branch(store, &stack, name).unwrap();
        let held = (store.history())
            .gc_intents(GcScopeKind::Branch, branch.id.as_slice())
            .unwrap();
        assert_eq!(held.len(), 0, "{name}");
    }
}

/// The fields of a `file.write` of `bytes` to `path` of `branch`.
fn put(branch: &str, path: &str, bytes: &[u8]) -> Vec<(&'static str, SdkValue)> {
    vec![
        ("branch", SdkValue::text(branch)),
        ("path", SdkValue::text(path)),
        ("bytes", SdkValue::Bytes(bytes.to_vec())),
    ]
}

/// A project of one file `/a` with Branches `left` and `held`.
fn two_branches(label: &str) -> Fixture {
    let fixture = Fixture::new(label, |source| {
        std::fs::write(source.join("a"), "a\n").unwrap();
        1
    });
    fixture.fork("left");
    fixture.fork("held");
    fixture
}

/// A project whose Branches `left` and `held` changed files of the folder `/d`
/// each, and no file both.
fn to_merge(label: &str) -> Fixture {
    let fixture = Fixture::new(label, |source| {
        std::fs::write(source.join("a"), "a\n").unwrap();
        std::fs::create_dir(source.join("d")).unwrap();
        std::fs::write(source.join("d/x"), "x\n").unwrap();
        3
    });
    for (name, path) in [("left", "/d/x"), ("held", "/d/y")] {
        fixture.fork(name);
        fixture.apply(name, vec![write(path, name)]);
    }
    fixture
}

type Call = (&'static str, Vec<(&'static str, SdkValue)>);

/// Calls on [`to_merge`] that each save a tree and then move a head: a merge
/// into a new Branch with a unit both sides changed, a publication, and a
/// merge into its own Branch.
fn saving_calls() -> [Call; 3] {
    let text = SdkValue::text;
    let branch = ("branch", text("left"));
    let with = ("with", text("held"));
    let units = ("units", SdkValue::List(vec![text("d")]));
    let into = vec![branch.clone(), with.clone(), units, ("name", text("both"))];
    [
        ("branch.merge", into),
        ("branch.publish", vec![branch.clone()]),
        ("branch.merge", vec![branch, with]),
    ]
}

/// The heads the calls of [`saving_calls`] move.
fn heads(fixture: &Fixture) -> (LayerId, [Option<CommitId>; 2]) {
    let store = &fixture.service.store;
    let stack = lookup::project(store, "installed").unwrap();
    let head = |name| lookup::branch(store, &stack, name).ok()?.head_commit;
    (stack.head_layer, ["left", "both"].map(head))
}

/// A Save's handle whose objects meet `fault`. The Store's history and its
/// readers stay well.
fn producer(fixture: &Fixture, fault: Fault) -> Storage {
    let config = fixture.host.config.clone();
    let opened =
        SqliteHandles::open_writable(config, installed::BINDING, installed::CURSOR).unwrap();
    let inner = opened.storage;
    Storage::new(Arc::new(Failing { inner, fault })).unwrap()
}

/// What a Store may answer, the code of the call it ends before the head
/// moved, and words of the call's message.
fn causes() -> [(PersistenceError, &'static str, &'static str); 4] {
    let refused = |status: &str| PersistenceError::Refused {
        status: status.to_owned(),
    };
    [
        (PersistenceError::Busy, "Busy", "Store busy before effect"),
        (refused("Capacity"), "Capacity", "\"Capacity\""),
        (refused("Denied"), "Failed", "\"Denied\""),
        (PersistenceError::Uncertain, "Failed", "Uncertain"),
    ]
}

/// #1825: a merge and a publication answer why the Store refused their Save,
/// while they build the tree (a lookup) and while they finish it (a write).
/// No head moved, so a lost reply is `Failed` too, and the same call goes
/// through once the Store is well.
#[test]
fn a_merge_or_publication_answers_why_its_save_failed() {
    let fixture = to_merge("save-cause");
    let before = heads(&fixture);
    let mut wrong = Vec::new();
    for (method, fields) in saving_calls() {
        for (error, code, cause) in &causes() {
            for fault in [Fault::Lookup(error.clone()), Fault::Write(error.clone())] {
                let building = matches!(fault, Fault::Lookup(_));
                let step = if building { "building" } else { "finishing" };
                fixture
                    .service
                    .store
                    .set_producer(producer(&fixture, fault));
                let refusal = fixture.try_call(method, fields.clone()).unwrap_err();
                if refusal.code != *code || !refusal.message.contains(cause) {
                    let met = format!("{}: {}", refusal.code, refusal.message);
                    wrong.push(format!("{method}, {error:?} while {step}: {met}"));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
    assert_eq!(heads(&fixture), before);
    for (method, fields) in saving_calls() {
        let well = Fault::BusyWhile(Arc::default());
        fixture.service.store.set_producer(producer(&fixture, well));
        let before = heads(&fixture);
        fixture.call(method, fields);
        assert_ne!(heads(&fixture), before, "{method}");
    }
    fixture.cleanup();
}

/// #1825: whichever call of the Save the Store refuses, the answer is `Busy`.
/// The Save also writes the trees without the hidden `/a`, and a merge reads
/// the finished tree once more, to count it and to record its names.
#[test]
fn a_merge_or_publication_is_busy_at_each_store_call_of_its_save() {
    let fixture = to_merge("save-calls");
    fixture.call("project.hide_path", vec![("path", SdkValue::text("/a"))]);
    for (method, fields) in saving_calls() {
        let before = heads(&fixture);
        let mut wrong = Vec::new();
        for at in 0.. {
            let met = Arc::new(AtomicUsize::new(0));
            let fault = Fault::BusyAt(at, met.clone());
            fixture
                .service
                .store
                .set_producer(producer(&fixture, fault));
            let Err(refusal) = fixture.try_call(method, fields.clone()) else {
                assert_eq!(met.load(Ordering::SeqCst), at, "{method}");
                assert!(at > 0, "{method}");
                break;
            };
            if refusal.code != "Busy" {
                wrong.push(format!("{method}, call {at}: {refusal:?}"));
            }
            assert_eq!(heads(&fixture), before, "{method}, call {at}");
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }
    fixture.cleanup();
}

/// #1825: the trees a merge or a publication starts from lose their hidden
/// paths first. A busy read of the markers, or of a tree, is `Busy`.
#[test]
fn a_merge_or_publication_is_busy_when_a_hidden_path_read_is() {
    let mut fixture = to_merge("save-hidden");
    fixture.call("project.hide_path", vec![("path", SdkValue::text("/a"))]);
    let mut wrong = Vec::new();
    for (method, fields) in saving_calls() {
        // A fresh reader holds no tree yet.
        let (tree, markers) = reopen(&mut fixture, false);
        let before = heads(&fixture);
        for (read, fail) in [("markers", &markers), ("tree", &tree)] {
            fail.store(true, Ordering::SeqCst);
            let refusal = fixture.try_call(method, fields.clone()).unwrap_err();
            fail.store(false, Ordering::SeqCst);
            if refusal.code != "Busy" {
                wrong.push(format!("{method}, {read}: {refusal:?}"));
            }
        }
        assert_eq!(heads(&fixture), before, "{method}");
        fixture.call(method, fields);
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
    fixture.cleanup();
}

/// #1825: a merge and a publication open the reader of the Store with their
/// first lookup. A Store that is busy or full then is their answer too.
#[test]
fn a_merge_or_publication_answers_why_no_reader_opened() {
    let mut fixture = to_merge("save-open");
    let before = heads(&fixture);
    let closed = Arc::new(Mutex::new(None));
    open_counted(&mut fixture, closed.clone());
    let mut wrong = Vec::new();
    for (method, fields) in saving_calls() {
        for (error, code, cause) in causes() {
            *closed.lock().unwrap() = Some(error.clone());
            let refusal = fixture.try_call(method, fields.clone()).unwrap_err();
            if refusal.code != code || !refusal.message.contains(cause) {
                wrong.push(format!("{method}, {error:?}: {refusal:?}"));
            }
        }
    }
    *closed.lock().unwrap() = None;
    assert_eq!(heads(&fixture), before);
    assert!(wrong.is_empty(), "{wrong:#?}");
    for (method, fields) in saving_calls() {
        fixture.call(method, fields);
    }
    fixture.cleanup();
}

/// #1825: whichever read of the Store's history is refused, or loses its
/// reply, a merge and a publication name that cause, and never `Unknown`,
/// before the head moved. Once it moved, no failed read is the answer.
#[test]
fn a_merge_or_publication_answers_why_a_history_read_failed() {
    let text = SdkValue::text;
    let mut wrong = Vec::new();
    for (error, code) in [
        (HistoryError::Busy, "Busy"),
        (HistoryError::Capacity("full"), "Capacity"),
        (HistoryError::UnknownOutcome, "Failed"),
    ] {
        let mut fixture = Fixture::new("save-reads", |source| {
            std::fs::create_dir_all(source.join("d/sub")).unwrap();
            std::fs::write(source.join("d/sub/f"), "f\n").unwrap();
            std::fs::write(source.join("d/x"), "x\n").unwrap();
            4
        });
        // `left` moves a folder out of the unit it loses. The unit gets the
        // folder back under a new serial, which the merge has to reserve.
        fixture.fork("left");
        fixture.fork("held");
        let moved = vec![("from", text("/d/sub")), ("to", text("/sub"))];
        fixture.call("file.mv", [vec![("branch", text("left"))], moved].concat());
        fixture.apply("held", vec![write("/d/y", "held")]);
        let nth = open_counted(&mut fixture, Arc::default());
        let prefix = |node| SdkValue::text(&lookup::node_text(node)[..12]);
        let (main, [left, _]) = heads(&fixture);
        let (main, left) = (
            prefix(NodeId::Layer(main)),
            prefix(NodeId::Commit(left.unwrap())),
        );
        let mut sweep = |what: &str, method: &str, fields: Vec<(&str, SdkValue)>| {
            for at in 0.. {
                let before = heads(&fixture);
                nth.set(at, error.clone());
                let answer = fixture.try_call(method, fields.clone());
                if !nth.met() {
                    assert!(at > 0, "{what}");
                    answer.unwrap_or_else(|refusal| panic!("{what}: {refusal:?}"));
                    break;
                }
                let Err(refusal) = answer else { continue };
                if refusal.code != code {
                    wrong.push(format!("{what}, read {at}: {refusal:?}"));
                }
                if heads(&fixture) != before {
                    wrong.push(format!("{what}, read {at}: moved, but {refusal:?}"));
                }
            }
        };
        let branch = |name| ("branch", text(name));
        let units = ("units", SdkValue::List(vec![text("d")]));
        sweep(
            "a merge",
            "branch.merge",
            vec![
                branch("left"),
                ("with", text("held")),
                ("name", text("both")),
                ("expected", left.clone()),
                units,
            ],
        );
        sweep(
            "a publication",
            "branch.publish",
            vec![branch("left"), ("at", left), ("expected", main)],
        );
        fixture.apply("left", vec![write("/n", "n")]);
        sweep("the next one", "branch.publish", vec![branch("left")]);
        sweep(
            "a forced one",
            "branch.publish",
            vec![branch("held"), ("force", SdkValue::Bool(true))],
        );
        sweep("an old one", "branch.publish", vec![branch("left")]);
        fixture.cleanup();
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// #1825: main moved, and then the read of the Layers it no longer builds on
/// is refused. The answer is the publication's, and says that there are more
/// Layers than the none it lists.
#[test]
fn a_forced_publication_whose_overwritten_layers_are_unread_is_published() {
    let mut fixture = to_merge("save-forced");
    fixture.call("branch.publish", vec![("branch", SdkValue::text("left"))]);
    let (first, _) = heads(&fixture);
    let nth = open_counted(&mut fixture, Arc::default());
    let force = ("force", SdkValue::Bool(true));
    let fields = vec![("branch", SdkValue::text("held")), force];
    // Refused reads change nothing until the one after the move.
    let answer = (0..).find_map(|at| {
        nth.set(at, HistoryError::Busy);
        let answer = fixture.try_call("branch.publish", fields.clone());
        assert!(nth.met(), "no read after the move: {answer:?}");
        answer.ok()
    });
    let answer = answer.unwrap();
    let (main, _) = heads(&fixture);
    let layer = answer.get("publishedLayer").unwrap();
    assert_eq!(answer.get_text("kind"), Some("Added"));
    assert_eq!(layer.get_text("id"), Some(&*lookup::hex(main.as_slice())));
    assert_eq!(answer.get_int("overwroteCount"), Some(1));
    assert_eq!(answer.get("overwrote"), Some(&SdkValue::List(Vec::new())));
    assert!(answer.get_bool("overwroteHasMore"));
    let history = fixture.service.store.history();
    assert_eq!(history.overwritten(main, 0, 10).unwrap(), [first]);
    fixture.cleanup();
}

/// The write that moves a head may have happened when its reply is lost.
/// This was right before #1825 and guards that it stays so.
#[test]
fn a_merge_or_publication_whose_head_move_loses_its_reply_is_unknown() {
    let mut fixture = to_merge("save-lost-move");
    reopen(&mut fixture, true);
    for (method, fields) in saving_calls() {
        let before = heads(&fixture);
        let refusal = fixture.try_call(method, fields).unwrap_err();
        assert_eq!(refusal.code, "Unknown", "{method}: {refusal:?}");
        assert_ne!(heads(&fixture), before, "{method}");
    }
    fixture.cleanup();
}

/// #1825: a Commit whose hidden-path step meets a busy Store in its Save
/// keeps that cause.
#[test]
fn a_hidden_path_step_keeps_why_its_save_failed() {
    use layerfs_content::file::mapping::encode_chunk_object;
    use layerfs_content::{filesystem::FilesystemRootId, FinalizedObject, ObjectRole};
    use layerfs_storage::{policy::BATCH_OBJECT_LIMIT, StorageError};
    use layerfs_store_service::{history::whiteout, store::CommitError};

    let fixture = to_merge("save-whiteout");
    fixture.call("project.hide_path", vec![("path", SdkValue::text("/a"))]);
    let store = &fixture.service.store;
    let stack = lookup::project(store, "installed").unwrap();
    let node = NodeId::Layer(stack.head_layer);
    let root = FilesystemRootId(lookup::root(store, node).unwrap());
    let storage = producer(&fixture, Fault::Lookup(PersistenceError::Busy));
    let save = storage.begin_save().unwrap();
    // A full batch: the first object the step makes sends it to the Store.
    for index in 0..BATCH_OBJECT_LIMIT {
        let chunk = encode_chunk_object(&index.to_le_bytes()).unwrap();
        save.accept(FinalizedObject::new(ObjectRole::Chunk, chunk).unwrap())
            .unwrap();
    }
    let reader = store.ports(stack.scope);
    let error = whiteout::derive_root(store, stack.id, &*reader, &save, node, root).unwrap_err();
    let error = whiteout::commit_error(error);
    assert!(
        matches!(error, CommitError::Storage(StorageError::Busy)),
        "{error:?}"
    );
    drop((save, reader));
    drop(storage);
    fixture.cleanup();
}

/// A project with more folder pages than a Save keeps: 500 folders, each a
/// page of long names. `left` added a file to one and `held` to all others.
fn many_pages(label: &str) -> Fixture {
    let mut seed = 7u64;
    let mut name = || {
        let mut name = String::new();
        while name.len() < 240 {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            name.push_str(&format!("{seed:016x}"));
        }
        name
    };
    let fixture = Fixture::new(label, |source| {
        for folder in 0..500 {
            let folder = source.join(format!("d{folder}"));
            std::fs::create_dir(&folder).unwrap();
            for _ in 0..30 {
                std::fs::write(folder.join(name()), "").unwrap();
            }
        }
        500 * 31
    });
    for (branch, folders) in [("left", 0..1), ("held", 1..500)] {
        fixture.fork(branch);
        let changes = folders.map(|n| write(&format!("/d{n}/new"), branch));
        fixture.apply(branch, changes.collect());
    }
    fixture
}

/// Runs `method` with the Store busy at each call of its Save from `at` on,
/// until it goes through. Each refusal is `Busy`.
fn busy_from(fixture: &Fixture, at: usize, method: &str, fields: Vec<(&str, SdkValue)>) {
    let mut wrong = Vec::new();
    for call in at.. {
        let fault = Fault::BusyAt(call, Arc::default());
        fixture.service.store.set_producer(producer(fixture, fault));
        let Err(refusal) = fixture.try_call(method, fields.clone()) else {
            assert!(call > at, "{method}");
            break;
        };
        if refusal.code != "Busy" {
            wrong.push(format!("{method}, call {call}: {refusal:?}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// #1825: a merge records the names it brought in with its last reads. It has
/// to read pages again when they are more than the Save keeps, and a busy
/// Store is its answer there too.
#[test]
fn a_merge_of_many_pages_is_busy_when_its_last_reads_are() {
    let fixture = many_pages("save-pages");
    let into = |name| {
        let mut fields = saving_calls()[2].1.clone();
        fields.push(("name", SdkValue::text(name)));
        fields
    };
    let met = Arc::new(AtomicUsize::new(0));
    let well = Fault::BusyAt(usize::MAX, met.clone());
    fixture.service.store.set_producer(producer(&fixture, well));
    fixture.call("branch.merge", into("counted"));
    let calls = met.load(Ordering::SeqCst);
    busy_from(&fixture, calls - 10, "branch.merge", into("both"));
    fixture.cleanup();
}

/// #1825: a file call whose Commit takes a hidden path out of its tree is
/// `Busy` whichever call of its Save is. The path's folder is a large one, of
/// which that step has a page to read.
#[test]
fn a_file_call_that_drops_a_hidden_path_is_busy_when_its_save_is() {
    let name = |n: usize| format!("e/{n:0>200}");
    let fixture = Fixture::new("save-commit", |source| {
        std::fs::create_dir(source.join("e")).unwrap();
        for n in 0..3_000 {
            std::fs::write(source.join(name(n)), "").unwrap();
        }
        3_001
    });
    fixture.fork("left");
    let hidden = SdkValue::text(format!("/{}", name(1_500)));
    fixture.call("project.hide_path", vec![("path", hidden)]);
    busy_from(&fixture, 0, "file.write", put("left", "/n", b"new"));
    fixture.cleanup();
}

/// A child of [`a_broken_overlay_ends_with_its_own_write`].
#[test]
fn broken_overlay_child() {
    if std::env::var_os(LIMITED).is_none() {
        return;
    }
    let fixture = two_branches("refused-broken");
    // Writes whose overlay breaks, then a write that has room.
    let break_and_write = |times: usize, next: &str| {
        for _ in 0..times {
            let refusal = fixture
                .try_call("file.write", put("left", "/big", &[7; 3 << 20]))
                .unwrap_err();
            assert_eq!(refusal.code, "Failed", "{refusal:?}");
            assert!(refusal.message.contains("Nothing was changed"));
        }
        let next = fixture.call("file.write", put("left", next, b"new"));
        assert_eq!(next.get_text("kind"), Some("Committed"));
    };
    // one more than there are call slots
    break_and_write(OwnerConfig::default().namespaces + 1, "/n");
    // The same while another write is on its way.
    let mut source = During {
        pieces: 0,
        during: || break_and_write(1, "/m"),
    };
    let held = SdkCall {
        method: "file.write".to_owned(),
        args: SdkValue::map([
            ("project", SdkValue::text("installed")),
            ("branch", SdkValue::text("held")),
            ("path", SdkValue::text("/held")),
            ("streamed", SdkValue::Bool(true)),
        ]),
    };
    let held = call_streamed(&fixture.service, &held, &mut source).unwrap();
    assert_eq!(held.get_text("kind"), Some("Committed"));
    let big = fixture.try_call("file.stat", put("left", "/big", b"")[..2].to_vec());
    assert_eq!(big.unwrap_err().code, "NoSuchPath");
    nothing_left(&fixture);
    fixture.cleanup();
    println!("CHILD DONE");
}

/// A child of [`a_broken_overlay_ends_with_its_own_write`]. Of many small
/// files the last changes fit, and the overlay breaks when the Commit writes
/// its own records there. Nothing was published yet.
#[test]
fn broken_in_commit_child() {
    if std::env::var_os(LIMITED).is_none() {
        return;
    }
    let fixture = two_branches("refused-in-commit");
    let mut in_commit = false;
    for count in (1_800..3_000).step_by(200) {
        let changes = (0..count)
            .map(|n| write(&format!("/f{n}"), format!("{count}")))
            .collect();
        let fields = vec![
            ("branch", SdkValue::text("left")),
            ("changes", SdkValue::List(changes)),
        ];
        if let Err(refusal) = fixture.try_call("file.apply", fields) {
            assert_eq!(refusal.code, "Failed", "{count}: {refusal:?}");
            let of_commit = "the call failed in its Commit. Nothing was committed";
            in_commit = refusal.message.starts_with(of_commit);
        }
        if in_commit {
            break;
        }
    }
    assert!(in_commit, "no overlay broke in a Commit");
    let next = fixture.call("file.write", put("left", "/last", b"new"));
    assert_eq!(next.get_text("kind"), Some("Committed"));
    nothing_left(&fixture);
    fixture.cleanup();
    println!("CHILD DONE");
}

/// A child of [`a_broken_overlay_ends_with_its_own_write`]. The overlay breaks
/// when the published Commit is installed there. The outcome is known, so the
/// Workspace is not kept, and while the call still holds its broken overlay a
/// write that starts commits.
#[test]
fn broken_in_install_child() {
    if std::env::var_os(LIMITED).is_none() {
        return;
    }
    let fixture = Arc::new(two_branches("refused-in-install"));
    let (other, others) = (fixture.clone(), AtomicUsize::new(0));
    let recording = Recording::start();
    mark_phases(Some(Box::new(move |phase, end| {
        if phase != "install" {
            return;
        }
        let (_, most) = getrlimit(Resource::RLIMIT_FSIZE).unwrap();
        let bytes = if end { most } else { 4096 };
        setrlimit(Resource::RLIMIT_FSIZE, bytes, most).unwrap();
        if end {
            let broken = other.owner.client().maintenance_failure();
            assert!(!matches!(broken, Ok(None)), "no overlay is broken");
            let path = format!("/o{}", others.fetch_add(1, Ordering::SeqCst));
            let write = || other.call("file.write", put("held", &path, b"new"));
            let next = std::thread::scope(|scope| scope.spawn(write).join().unwrap());
            assert_eq!(next.get_text("kind"), Some("Committed"));
        }
    })));
    for n in 0..=OwnerConfig::default().namespaces {
        let refusal = fixture
            .try_call("file.write", put("left", &format!("/n{n}"), b"new"))
            .unwrap_err();
        let published = refusal.detail.get("published");
        assert!(
            refusal.code == "Unknown" && matches!(published, Some(SdkValue::Bool(true))),
            "{refusal:?}"
        );
        let first = "the change is on the Branch; do not call again";
        assert!(refusal.message.starts_with(first), "{refusal:?}");
    }
    mark_phases(None);
    drop(recording);
    let next = fixture.call("file.write", put("left", "/last", b"new"));
    assert_eq!(next.get_text("kind"), Some("Committed"));
    nothing_left(&fixture);
    Arc::into_inner(fixture).unwrap().cleanup();
    println!("CHILD DONE");
}

/// A disk error breaks the overlay of one write. That write fails with its
/// own error and leaves nothing behind; the next write, and one that was on
/// its way, commit.
#[test]
fn a_broken_overlay_ends_with_its_own_write() {
    under_file_limit("broken_overlay_child", "1".as_ref(), 4096);
    under_file_limit("broken_in_commit_child", "1".as_ref(), 2048);
    under_file_limit("broken_in_install_child", "1".as_ref(), 1 << 20);
}

/// More overlays than there are call slots fail to open, because the template
/// they are copied from reads as no database; once it does, a write commits.
#[test]
fn an_overlay_that_fails_to_open_gives_its_slot_back() {
    let fixture = two_branches("refused-open");
    let template = fixture.host.directory.join("overlay.sqlite");
    let whole = std::fs::read(&template).unwrap();
    std::fs::write(&template, vec![7; whole.len()]).unwrap();
    for _ in 0..=OwnerConfig::default().namespaces {
        let refusal = fixture
            .try_call("file.write", put("left", "/n", b"new"))
            .unwrap_err();
        assert_eq!(refusal.code, "Failed", "{refusal:?}");
    }
    std::fs::write(&template, whole).unwrap();
    let next = fixture.call("file.write", put("left", "/n", b"new"));
    assert_eq!(next.get_text("kind"), Some("Committed"));
    nothing_left(&fixture);
    fixture.cleanup();
}

/// The child of [`a_failed_start_deletes_only_its_own_template`].
#[test]
fn failed_start_child() {
    let Some(template) = std::env::var_os(LIMITED) else {
        return;
    };
    assert!(start(template.as_ref()).is_err());
    println!("CHILD DONE");
}

fn start(template: &std::path::Path) -> Result<(), OwnerError> {
    let profile = layerfs_overlay::ProfileConfig::default();
    Owner::start(template, profile, OwnerConfig::default())?.stop()
}

/// A template that cannot be written whole goes with the failed start, so the
/// next start is not refused for finding it. A file that was there before a
/// refused start stays.
#[test]
fn a_failed_start_deletes_only_its_own_template() {
    let host = installed::Fixture::new(1, "refused-start");
    let template = host.directory.join("overlay.sqlite");
    under_file_limit("failed_start_child", template.as_os_str(), 128);
    start(&template).unwrap();
    let there = host.directory.join("there.sqlite");
    std::fs::write(&there, "there").unwrap();
    assert!(start(&there).is_err());
    assert_eq!(std::fs::read_to_string(&there).unwrap(), "there");
    host.cleanup();
}

/// A bind reads the project's path markers after its overlay is open.
#[test]
fn a_bind_whose_path_markers_fail_gives_its_slot_back() {
    let (fixture, _, bind) = fixture("refused-bind");
    let fields = [
        ("path", SdkValue::text("/n")),
        ("bytes", SdkValue::Bytes(b"new".to_vec())),
    ];
    refused(fixture, &bind, ("file.write", "Failed"), &fields);
}

/// An edit of a path the overlay does not hold asks the base tree whether the
/// path is hidden.
#[test]
fn an_edit_whose_hidden_path_check_fails_gives_its_slot_back() {
    let (fixture, fail, _) = fixture("refused-edit");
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
    let (fixture, fail, _) = fixture("refused-copy");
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
    let (fixture, fail, _) = fixture("refused-markers");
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

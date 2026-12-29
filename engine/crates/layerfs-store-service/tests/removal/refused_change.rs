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
use std::sync::Arc;

type Answer<T> = Result<T, PersistenceError>;

/// A reader's objects, each locate refused `Busy` while `fail` is set.
struct Failing {
    inner: Arc<dyn PackPersistence>,
    fail: Arc<AtomicBool>,
    content: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
}

impl PackPersistence for Failing {
    fn policy(&self) -> Answer<StoragePolicy> {
        self.inner.policy()
    }
    fn locate(&self, ids: &[ObjectId], out: &mut Vec<LocatedObject>) -> Answer<()> {
        if self.fail.load(Ordering::SeqCst) {
            return Err(PersistenceError::Busy);
        }
        let start = out.len();
        self.inner.locate(ids, out)?;
        if let Some(refuse) = &self.content {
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
/// `Busy` while `fail` is set, and whose read of the markers a bind needs is
/// refused while `bind` is.
struct FailingHistory {
    inner: Arc<dyn HistoryCatalog>,
    fail: Arc<AtomicBool>,
    bind: Arc<AtomicBool>,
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
        merge_branch(request: &BranchMergeRequest) -> HistoryResult<BranchSnapshot>;
        reserve_inodes(request: &ReserveRequest) -> HistoryResult<Reservation>;
        node_history_serial(node: NodeId) -> HistoryResult<Option<u64>>;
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

/// A project of one file `/a` with Branch `left`, whose control reader
/// (session 0) fails while the first flag is set. The readers Workspaces
/// borrow fail only their bind's markers, while the second is.
fn fixture(label: &str) -> (Fixture, Arc<AtomicBool>, Arc<AtomicBool>) {
    with_reader(label, None, false)
}

fn with_reader(
    label: &str,
    content: Option<Arc<AtomicUsize>>,
    break_on_read: bool,
) -> (Fixture, Arc<AtomicBool>, Arc<AtomicBool>) {
    let mut fixture = Fixture::new(label, |source| {
        let body = if content.is_some() {
            preview_file()
        } else {
            "a\n".to_owned()
        };
        std::fs::write(source.join("a"), body).unwrap();
        1
    });
    fixture.fork("left");
    let fail = Arc::new(AtomicBool::new(false));
    let bind = Arc::new(AtomicBool::new(false));
    let content = content.map(|count| {
        let owner = fixture.owner.client();
        let dir = fixture.host.directory.clone();
        Arc::new(move || {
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
        }) as Arc<dyn Fn() -> bool + Send + Sync>
    });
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
        });
        if session != 0 && content.is_none() {
            return Ok(StoreReader::new(Storage::new(read.storage)?, history));
        }
        let storage = Storage::new(Arc::new(Failing {
            inner: read.storage,
            fail: flag.clone(),
            content: content.clone(),
        }))?;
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
    (fixture, fail, bind)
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
        let (fixture, _, _) = with_reader(method, Some(count.clone()), broken);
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

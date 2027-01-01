//! #41 T8: the §7 SQLite rebuild. A compaction takes the writer lane, runs the
//! mark, chooses `none`/`rebuild` from the wholly dead packs, builds and
//! verifies a per-run `.lfs-rebuild-*.db` file, installs it at `G → G+1`, and leaves no
//! artifact; a recorded leftover is judged by the generation and removed by
//! the next `store.compact`.
#![cfg(any(target_os = "macos", target_os = "linux"))]
use crate::support;

use crate::artifacts;
use layerfs_content::{encode_whole_file_payload, FinalizedObject, ObjectId, ObjectRole};
use layerfs_history::{
    AddLayerOutcome, AddLayerRequest, BranchId, CommitId, CommitMeta, CommitOutcome, CommitRequest,
    CommitVia, ForkRequest, ForkSource, GcIntentKind, GcScopeKind, HistoryCatalog,
    HistoryCatalogConfig, HistoryError, LayerStackId, LayerStackRecord, StackInitialization,
};
use layerfs_persistence::{
    compact_op_status, CompactFailpoint, CompactPath, CompactRequest, PersistenceConfig,
    SqliteAcquisitionSchema, SqliteHandles, SqlitePackLayout, SqlitePersistenceProfile,
};
use layerfs_storage::{port::PackPersistence, Storage, StoragePolicy};
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use support::Temp;

const BINDING: &[u8] = b"sqlite-compact-test-binding";

pub(super) fn create_store() -> (Temp, SqliteHandles, PathBuf) {
    let temp = Temp::new("sqlite-compact");
    let path = temp.join("store.sqlite");
    let handles = SqliteHandles::create(
        PersistenceConfig::sqlite(path.clone())
            .with_sqlite_profile(SqlitePersistenceProfile::Normal),
        StoragePolicy::frozen_default(),
        &HistoryCatalogConfig {
            binding_key: BINDING.to_vec(),
            cursor_key: [71; 32],
            incarnation: 7,
        },
    )
    .unwrap();
    (temp, handles, path)
}

pub(super) fn reopen(path: &Path) -> SqliteHandles {
    SqliteHandles::open_writable(
        PersistenceConfig::sqlite(path.to_path_buf())
            .with_sqlite_profile(SqlitePersistenceProfile::Normal),
        BINDING,
        [71; 32],
    )
    .unwrap()
}

#[cfg(target_os = "linux")]
fn beside(store: &Path, suffix: &str) -> PathBuf {
    let mut name = store.as_os_str().to_os_string();
    name.push(suffix);
    PathBuf::from(name)
}

pub(super) fn request(op: u8) -> CompactRequest {
    CompactRequest {
        op_id: [op; 16],
        ..CompactRequest::default()
    }
}

fn request_at(op: u8, failpoint: CompactFailpoint) -> CompactRequest {
    CompactRequest {
        op_id: [op; 16],
        failpoint: Some(failpoint),
        ..CompactRequest::default()
    }
}

fn compact_path(store: &Path) -> PathBuf {
    let mut name = store.as_os_str().to_os_string();
    name.push(".compact");
    PathBuf::from(name)
}

pub(super) fn op_path(store: &Path) -> PathBuf {
    let mut name = store.as_os_str().to_os_string();
    name.push(".compact-op");
    PathBuf::from(name)
}

fn visited_path(store: &Path) -> PathBuf {
    let mut name = store.as_os_str().to_os_string();
    name.push(".compact-visited");
    PathBuf::from(name)
}

pub(super) fn whole_file(handles: &SqliteHandles, bytes: &[u8]) -> ObjectId {
    let object = FinalizedObject::new(
        ObjectRole::WholeFile,
        encode_whole_file_payload(bytes).unwrap(),
    )
    .unwrap();
    save_objects(handles, &[object])
}

fn save_objects(handles: &SqliteHandles, objects: &[FinalizedObject]) -> ObjectId {
    let storage = Storage::new(handles.storage.clone()).unwrap();
    let save = storage.begin_save().unwrap();
    let mut last = None;
    for object in objects {
        last = Some(object.id());
        save.accept(object.clone()).unwrap();
    }
    save.finish().unwrap();
    last.expect("at least one object")
}

pub(super) fn filesystem_root(handles: &SqliteHandles, seed: u8) -> ObjectId {
    use layerfs_content::{
        filesystem::{
            root::profile_id,
            scope_for_seed,
            tree::{
                attribute::PortableMetadata,
                directory::{encode_directory_page, DirectoryPage},
                inode::{encode_inode_page, InodePage},
            },
            FilesystemRoot,
        },
        inode_leaf::{InodeKind, InodeMetadata, InodeValue},
    };
    let directory = FinalizedObject::new(
        ObjectRole::DirectoryLeaf,
        encode_directory_page(&DirectoryPage::Leaf {
            entries: Vec::new(),
        })
        .unwrap(),
    )
    .unwrap();
    let directory_id = directory.id();
    let inode = FinalizedObject::new(
        ObjectRole::InodeLeaf,
        encode_inode_page(&InodePage::Leaf {
            entries: vec![(
                1,
                InodeValue {
                    kind: InodeKind::Directory,
                    namespace_ref_count: 0,
                    content_root: directory_id,
                    metadata_root: InodeMetadata::Inline(PortableMetadata {
                        mode: 0o755,
                        mtime_seconds: i64::from(seed),
                        mtime_nanoseconds: 0,
                    }),
                },
            )],
        })
        .unwrap(),
    )
    .unwrap()
    .with_references(vec![directory_id]);
    let inode_id = inode.id();
    let root = FilesystemRoot::new(profile_id(), scope_for_seed([1; 32]), 1, inode_id).unwrap();
    let object = FinalizedObject::new(ObjectRole::FilesystemRoot, root.encode().unwrap())
        .unwrap()
        .with_references(vec![inode_id]);
    save_objects(handles, &[directory, inode, object])
}

/// A filesystem root whose one directory entry is a regular file of `bytes`.
/// Returns the root and the file's object.
fn file_root(handles: &SqliteHandles, bytes: &[u8]) -> (ObjectId, ObjectId) {
    use layerfs_content::{
        filesystem::{
            root::profile_id,
            scope_for_seed,
            tree::{
                attribute::PortableMetadata,
                directory::{encode_directory_page, DirectoryPage},
                inode::{encode_inode_page, InodePage},
            },
            FilesystemRoot, PathName,
        },
        inode_leaf::{InodeKind, InodeMetadata, InodeValue},
    };
    let file = FinalizedObject::new(
        ObjectRole::WholeFile,
        encode_whole_file_payload(bytes).unwrap(),
    )
    .unwrap();
    let file_id = file.id();
    let directory = FinalizedObject::new(
        ObjectRole::DirectoryLeaf,
        encode_directory_page(&DirectoryPage::Leaf {
            entries: vec![(PathName::new("file").unwrap(), 2)],
        })
        .unwrap(),
    )
    .unwrap();
    let directory_id = directory.id();
    let metadata = |mode| {
        InodeMetadata::Inline(PortableMetadata {
            mode,
            mtime_seconds: 1,
            mtime_nanoseconds: 0,
        })
    };
    let inode = FinalizedObject::new(
        ObjectRole::InodeLeaf,
        encode_inode_page(&InodePage::Leaf {
            entries: vec![
                (
                    1,
                    InodeValue {
                        kind: InodeKind::Directory,
                        namespace_ref_count: 0,
                        content_root: directory_id,
                        metadata_root: metadata(0o755),
                    },
                ),
                (
                    2,
                    InodeValue {
                        kind: InodeKind::RegularFile,
                        namespace_ref_count: 1,
                        content_root: file_id,
                        metadata_root: metadata(0o644),
                    },
                ),
            ],
        })
        .unwrap(),
    )
    .unwrap()
    .with_references(vec![directory_id, file_id]);
    let inode_id = inode.id();
    let root = FilesystemRoot::new(profile_id(), scope_for_seed([1; 32]), 1, inode_id).unwrap();
    let object = FinalizedObject::new(ObjectRole::FilesystemRoot, root.encode().unwrap())
        .unwrap()
        .with_references(vec![inode_id]);
    (
        save_objects(handles, &[file, directory, inode, object]),
        file_id,
    )
}

pub(super) fn initialize(handles: &SqliteHandles, tag: u8, genesis: ObjectId) -> LayerStackRecord {
    handles
        .history
        .initialize_layerstack(&StackInitialization {
            logical: 10,
            stack: support::stack(tag),
            name: support::name(&format!("project-{tag}")),
            scope: layerfs_content::filesystem::scope_for_seed([1; 32]).object(),
            profile: layerfs_content::filesystem::root::profile_id(),
            genesis_root: genesis,
        })
        .unwrap()
}

fn fork(handles: &SqliteHandles, stack: LayerStackId, branch: BranchId, tag: u8) {
    let record = handles.history.layer_stack(stack).unwrap().unwrap();
    handles
        .history
        .fork(&ForkRequest {
            stack,
            branch,
            name: support::name(&format!("branch-{tag}")),
            source: ForkSource::Layer(record.head_layer),
        })
        .unwrap();
}

fn commit(handles: &SqliteHandles, branch: BranchId, candidate_root: ObjectId) -> CommitId {
    let snapshot = handles.history.branch(branch).unwrap().unwrap();
    let expected_root = match snapshot.head_commit {
        Some(head) => handles.history.commit(head).unwrap().unwrap().root,
        None => {
            handles
                .history
                .layer(snapshot.base_layer)
                .unwrap()
                .unwrap()
                .root
        }
    };
    match handles
        .history
        .commit_branch(&CommitRequest {
            branch,
            expected_head: snapshot.head_commit,
            expected_base: snapshot.base_layer,
            expected_root,
            candidate_root,
            profile: layerfs_content::filesystem::root::profile_id(),
            scope: layerfs_content::filesystem::scope_for_seed([1; 32]).object(),
            second_parent: None,
            meta: CommitMeta::new(CommitVia::Files),
            force: false,
            required_head: None,
        })
        .unwrap()
    {
        CommitOutcome::Committed { record, .. } => record.id,
        other => panic!("commit: {other:?}"),
    }
}

fn publish(handles: &SqliteHandles, stack: LayerStackId, branch: BranchId) {
    let branch_record = handles.history.branch(branch).unwrap().unwrap();
    let stack_record = handles.history.layer_stack(stack).unwrap().unwrap();
    match handles
        .history
        .add_layer(&AddLayerRequest {
            stack,
            branch,
            commit: branch_record.head_commit.expect("a committed Branch"),
            expected_stack_head: stack_record.head_layer,
            expected_branch_base: branch_record.base_layer,
        })
        .unwrap()
    {
        AddLayerOutcome::Added { .. } => {}
        other => panic!("publish: {other:?}"),
    }
}

pub(super) fn generation(handles: &SqliteHandles) -> u64 {
    handles.history.incarnation()
}

pub(super) fn located(handles: &SqliteHandles, id: ObjectId) -> bool {
    let mut found = Vec::new();
    handles.storage.locate(&[id], &mut found).unwrap();
    !found.is_empty()
}

fn clean(handles: &SqliteHandles) {
    let mut out = Vec::new();
    handles
        .diagnose(
            layerfs_persistence::diagnostic::Options::default(),
            &mut |observation| out.push(observation),
        )
        .unwrap();
    assert!(
        !out.iter().any(|observation| matches!(
            observation.outcome,
            layerfs_persistence::diagnostic::Outcome::Fail
                | layerfs_persistence::diagnostic::Outcome::Unknown
        )),
        "{out:?}"
    );
}

#[test]
fn an_empty_store_takes_the_none_path() {
    let _gate = crate::FORK_GATE.read().unwrap_or_else(|e| e.into_inner());
    let (_temp, handles, path) = create_store();
    let before = generation(&handles);
    let receipt = handles.compact(&request(1)).unwrap();
    assert_eq!(receipt.path, CompactPath::None);
    assert_eq!(receipt.generation_before, before);
    assert_eq!(receipt.generation_after, before);
    assert_eq!(receipt.dead_bytes_bound, 0);
    assert!(receipt
        .zero_reasons
        .iter()
        .any(|zero| zero.field == "deadBytesBound" && zero.reason == "empty-store"));
    assert!(!compact_path(&path).exists());
    assert!(!visited_path(&path).exists());
    assert!(!op_path(&path).exists());
    let reopened = reopen(&path);
    assert_eq!(generation(&reopened), before);
    reopened.history.mark().unwrap();
}

#[test]
fn a_long_store_basename_leaves_space_for_sqlite_scratch() {
    let _gate = crate::FORK_GATE.read().unwrap_or_else(|e| e.into_inner());
    let (temp, handles, path) = create_store();
    let live = filesystem_root(&handles, 1);
    initialize(&handles, 1, live);
    let dead = whole_file(&handles, b"nobody reaches this object");
    let before = generation(&handles);
    drop(handles);
    let long = temp.join(&"x".repeat(120));
    std::fs::rename(&path, &long).unwrap();
    let receipt = reopen(&long).compact(&request(3)).unwrap();
    assert_eq!(receipt.path, CompactPath::Rebuild);
    let reopened = reopen(&long);
    assert_eq!(generation(&reopened), before + 1);
    assert!(located(&reopened, live));
    assert!(!located(&reopened, dead));
    clean(&reopened);
}

/// A competing file arrives after the visited scratch was created but
/// before build reserved its target. Abort must remove only files it owns.
#[test]
fn a_collision_before_target_reservation_keeps_the_existing_file() {
    let _gate = crate::FORK_GATE.read().unwrap_or_else(|e| e.into_inner());
    let (_temp, handles, path) = create_store();
    let live = filesystem_root(&handles, 1);
    initialize(&handles, 1, live);
    let dead = whole_file(&handles, b"unreachable data");
    let before = generation(&handles);
    let mut collision = None;
    let result = handles.compact_observed(&request(8), &mut |phase| {
        if phase == "build" {
            let target = artifacts::staged_visited(&path).with_extension("db");
            assert!(!target.exists());
            std::fs::write(&target, b"existing file").unwrap();
            collision = Some(target);
        }
    });
    let target = collision.expect("build reached the collision");
    assert!(matches!(result, Err(HistoryError::Exists(_))), "{result:?}");
    assert_eq!(std::fs::read(&target).unwrap(), b"existing file");
    assert_eq!(artifacts::rebuild_entries(&path), vec![target.clone()]);
    let reopened = reopen(&path);
    assert_eq!(generation(&reopened), before);
    assert!(located(&reopened, live));
    assert!(located(&reopened, dead));
    std::fs::remove_file(target).unwrap();
    let receipt = reopened.compact(&request(9)).unwrap();
    assert_eq!(receipt.generation_after, before + 1);
    clean(&reopen(&path));
}

#[test]
fn replacing_the_verified_target_cannot_install_or_delete_the_substitute() {
    let _gate = crate::FORK_GATE.read().unwrap_or_else(|e| e.into_inner());
    fn substitute(path: &Path) {
        let staged = artifacts::staged_target(path);
        std::fs::remove_file(&staged).unwrap();
        std::fs::write(staged, b"unrelated replacement").unwrap();
    }

    let (_temp, handles, path) = create_store();
    let live = filesystem_root(&handles, 1);
    initialize(&handles, 1, live);
    let dead = whole_file(&handles, b"unreachable data");
    let before = generation(&handles);
    let mut req = request(10);
    req.before_install_hook = Some(substitute);
    let error = handles.compact(&req).unwrap_err();
    assert!(matches!(error, HistoryError::Conflict(_)), "{error:?}");
    let unexpected = artifacts::staged_target(&path);
    assert_eq!(
        std::fs::read(&unexpected).unwrap(),
        b"unrelated replacement"
    );
    std::fs::remove_file(unexpected).unwrap();
    let reopened = reopen(&path);
    assert_eq!(generation(&reopened), before);
    assert!(located(&reopened, dead));
    assert!(located(&reopened, live));
    clean(&reopened);
}

const FOREIGN_STORE: &str = "LAYERFS_COMPACTION_FOREIGN_STORE";
const FOREIGN_READY: &str = "LAYERFS_COMPACTION_FOREIGN_READY";

/// Child half of `another_client_holding_the_store_is_busy_at_admission`:
/// opens the Store, announces readiness and holds it until killed.
#[test]
fn foreign_client_child() {
    let _gate = crate::FORK_GATE.read().unwrap_or_else(|e| e.into_inner());
    let Some(store) = std::env::var_os(FOREIGN_STORE) else {
        return;
    };
    let ready = std::env::var_os(FOREIGN_READY).expect("the ready path");
    let connection = rusqlite::Connection::open(Path::new(&store)).expect("the child's connection");
    let _: i64 = connection
        .query_row("SELECT count(*) FROM pack", [], |row| row.get(0))
        .expect("a read through the held Store");
    std::fs::write(&ready, b"ready").expect("announce readiness");
    std::thread::sleep(std::time::Duration::from_secs(60));
    drop(connection);
}

/// Kills and reaps the foreign client on every exit, so a failed assertion
/// cannot leave it holding the Store for the rest of the test run.
#[cfg(target_os = "linux")]
struct Foreign(std::process::Child);

#[cfg(target_os = "linux")]
impl Drop for Foreign {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// §5.1/§7 admission: another process holds the Store open, so its `-shm`
/// remains and the seal would refuse only after the whole mark. The run
/// refuses `Busy` at admission instead, leaving no intent, op record or
/// scratch. Once that client is gone (here a killed client, which also leaves
/// the sidecars a crash leaves), the next run rebuilds.
#[cfg(target_os = "linux")]
#[test]
fn another_client_holding_the_store_is_busy_at_admission() {
    let _gate = crate::FORK_GATE.write().unwrap_or_else(|e| e.into_inner());
    let (temp, handles, path) = create_store();
    let live = filesystem_root(&handles, 1);
    initialize(&handles, 1, live);
    let _dead = whole_file(&handles, b"a pack the rebuild would collect");
    let before = generation(&handles);
    // `store.compact` closes this process's cached handle first; the Store is
    // then cleanly closed and the foreign client is what holds it open.
    handles.seal().expect("close the Store");
    let ready = temp.join("foreign.ready");
    let foreign = std::process::Command::new(std::env::current_exe().expect("test binary"))
        .args(["--exact", "compact::foreign_client_child", "--nocapture"])
        .env(FOREIGN_STORE, &path)
        .env(FOREIGN_READY, &ready)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("the foreign client");
    let foreign = Foreign(foreign);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while !ready.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "the foreign client never opened the Store"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert!(
        beside(&path, "-shm").exists(),
        "the open client keeps the Store sidecar"
    );

    let refused = reopen(&path);
    let error = refused.compact(&request(46)).unwrap_err();
    assert!(matches!(error, HistoryError::Busy), "{error:?}");
    assert!(
        !compact_path(&path).exists(),
        "no staged Store on admission Busy"
    );
    assert!(
        !visited_path(&path).exists(),
        "no mark scratch on admission Busy"
    );
    assert!(!op_path(&path).exists(), "no op record on admission Busy");

    // The client is killed, leaving the sidecars a crash leaves. The next run
    // is not refused by them: no process holds those descriptions, so the
    // seal checkpoints, closes and removes them.
    drop(foreign);
    let reopened = reopen(&path);
    assert_eq!(generation(&reopened), before, "the Store is unchanged");
    let receipt = reopened.compact(&request(47)).unwrap();
    assert_eq!(receipt.path, CompactPath::Rebuild);
    let final_handles = reopen(&path);
    assert!(located(&final_handles, live), "the live root survives");
    clean(&final_handles);
}

#[test]
fn a_store_without_wholly_dead_packs_takes_the_none_path() {
    let _gate = crate::FORK_GATE.read().unwrap_or_else(|e| e.into_inner());
    let (_temp, handles, path) = create_store();
    let live = filesystem_root(&handles, 1);
    initialize(&handles, 1, live);
    let before = generation(&handles);
    let receipt = handles.compact(&request(2)).unwrap();
    assert_eq!(receipt.path, CompactPath::None);
    assert_eq!(receipt.dead_bytes_bound, 0);
    assert_eq!(
        receipt.dead_bytes_refined, receipt.dead_bytes_bound,
        "the none path does not refine"
    );
    assert_eq!(receipt.generation_after, before);
    assert_eq!(receipt.physical_shrink, 0);
    assert!(!compact_path(&path).exists());
    assert!(!op_path(&path).exists());
}

#[test]
fn a_wholly_dead_pack_is_rebuilt_away() {
    let _gate = crate::FORK_GATE.read().unwrap_or_else(|e| e.into_inner());
    let (_temp, handles, path) = create_store();
    let live = filesystem_root(&handles, 1);
    initialize(&handles, 1, live);
    let dead = whole_file(&handles, b"nobody reaches this object");
    let before = generation(&handles);
    let receipt = handles.compact(&request(3)).unwrap();
    assert_eq!(receipt.path, CompactPath::Rebuild);
    assert_eq!(receipt.generation_before, before);
    assert_eq!(receipt.generation_after, before + 1);
    assert!(!compact_path(&path).exists());
    assert!(!visited_path(&path).exists());
    assert!(!op_path(&path).exists());
    for suffix in ["-wal", "-shm", "-journal"] {
        let mut name = path.as_os_str().to_os_string();
        name.push(suffix);
        assert!(!PathBuf::from(name).exists(), "sidecar {suffix} remains");
    }

    let reopened = reopen(&path);
    assert_eq!(generation(&reopened), before + 1);
    assert!(located(&reopened, live), "the retained object survives");
    assert!(!located(&reopened, dead), "the dead object is collected");
    clean(&reopened);
}

/// The list of `packs`, as a mark hands its retained packs over.
fn ids(packs: &[i64]) -> layerfs_persistence::Sequence {
    let space = layerfs_persistence::internals::Space::new(std::env::temp_dir());
    let mut list = layerfs_persistence::Sequence::new(&space);
    for pack in packs {
        list.push(*pack as u64).unwrap();
    }
    list
}

/// The windows the product cuts for a file of `file` bytes whose packs are
/// `lengths`: of the sealed file, or (`staged`) of the file a rebuild writes.
fn cut_windows(
    staged: bool,
    lengths: &std::collections::BTreeMap<i64, u64>,
    retained: &[i64],
    file: u64,
) -> layerfs_history::error::HistoryResult<Vec<layerfs_persistence::internals::Window>> {
    use layerfs_persistence::internals::{staged_windows, windows};
    let packs = lengths.iter().map(|(pack, length)| Ok((*pack, *length)));
    let mut cut = Vec::new();
    let mut each = |window| {
        cut.push(window);
        Ok(())
    };
    if staged {
        let kept: u64 = retained.iter().filter_map(|pack| lengths.get(pack)).sum();
        staged_windows(packs, &ids(retained), file.saturating_sub(kept), &mut each)?;
    } else {
        let total: u64 = lengths.values().sum();
        windows(packs, &ids(retained), file.saturating_sub(total), &mut each)?;
    }
    Ok(cut)
}

/// The pack copy runs one window of retained packs per statement, and a long
/// run of dead packs ends a window. Retained packs on both sides of such a run
/// are two windows, and both arrive in the rebuilt Store.
#[test]
fn retained_packs_on_both_sides_of_a_long_dead_run_are_all_copied() {
    let _gate = crate::FORK_GATE.read().unwrap_or_else(|e| e.into_inner());
    use layerfs_persistence::internals::GAP_BYTES;
    use std::collections::{BTreeMap, BTreeSet};

    let (_temp, handles, path) = create_store();
    let early = filesystem_root(&handles, 1);
    initialize(&handles, 1, early);
    // More than `GAP_BYTES` of wholly dead packs. The bytes do not compress,
    // so the stored run is as long as the payload.
    let mut state = 0x9e37_79b9_7f4a_7c15_u64;
    let mut dead = Vec::new();
    for _ in 0..120 {
        let bytes: Vec<u8> = (0..100_000)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                state.to_le_bytes()[0]
            })
            .collect();
        dead.push(whole_file(&handles, &bytes));
    }
    let late = filesystem_root(&handles, 2);
    initialize(&handles, 2, late);
    let before = generation(&handles);

    // The plan the build will make: the retained packs are every pack that
    // holds no dead object, and the dead run splits them into two windows.
    let (lengths, retained, dead_bytes) = {
        let connection = rusqlite::Connection::open_with_flags(
            &path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        let mut dead_packs = BTreeSet::new();
        for id in &dead {
            let pack: i64 = connection
                .query_row(
                    "SELECT pack_id FROM object_location WHERE object_id=?1",
                    rusqlite::params![id.as_bytes().as_slice()],
                    |row| row.get(0),
                )
                .unwrap();
            dead_packs.insert(pack);
        }
        let mut statement = connection
            .prepare("SELECT pack_id,length FROM pack ORDER BY pack_id")
            .unwrap();
        let lengths: BTreeMap<i64, u64> = statement
            .query_map([], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)? as u64))
            })
            .unwrap()
            .map(Result::unwrap)
            .collect();
        let retained: Vec<i64> = lengths
            .keys()
            .copied()
            .filter(|pack| !dead_packs.contains(pack))
            .collect();
        let dead_bytes: u64 = dead_packs.iter().map(|pack| lengths[pack]).sum();
        (lengths, retained, dead_bytes)
    };
    assert!(dead_bytes > GAP_BYTES, "the dead run is {dead_bytes} bytes");
    let file = std::fs::metadata(&path).unwrap().len();
    let plan = cut_windows(false, &lengths, &retained, file).unwrap();
    assert_eq!(plan.len(), 2, "{plan:?}");
    assert!(plan[0].last < plan[1].first);

    let receipt = handles.compact(&request(48)).unwrap();
    assert_eq!(receipt.path, CompactPath::Rebuild);
    assert_eq!(receipt.dead_bytes_bound, dead_bytes);
    let reopened = reopen(&path);
    assert_eq!(generation(&reopened), before + 1);
    for id in [early, late] {
        assert!(located(&reopened, id), "retained root {id} survives");
    }
    for id in &dead {
        assert!(!located(&reopened, *id), "dead object {id} is collected");
    }
    let rebuilt =
        rusqlite::Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .unwrap();
    let packs: Vec<i64> = rebuilt
        .prepare("SELECT pack_id FROM pack ORDER BY pack_id")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(packs, retained, "every retained pack, and only those");
    drop(rebuilt);
    // Two windows: each one's packs are in the totals once.
    let (totals, sums) = pack_totals_and_sums(&path);
    assert_eq!(totals, sums);
    let kept: u64 = retained.iter().map(|pack| lengths[pack]).sum();
    assert_eq!(u64::try_from(totals.0).unwrap(), kept);
    clean(&reopened);
}

/// The verification reads the fresh file's `pack` rows one window at a time.
/// A rebuild that keeps more than one window of payload is verified over
/// several ranges, and every retained pack is counted in exactly one of them:
/// the run installs, and the installed totals are the sums over its packs.
#[test]
fn a_rebuild_keeping_more_than_one_window_is_verified_window_by_window() {
    let _gate = crate::FORK_GATE.read().unwrap_or_else(|e| e.into_inner());
    use layerfs_persistence::internals::WINDOW_BYTES;
    use std::collections::BTreeMap;

    // A whole-file object holds at most 131,071 raw bytes.
    const FILE_BYTES: usize = 100_000;
    let (_temp, handles, path) = create_store();
    // Bytes that do not compress: a pack is as long as its file.
    let mut state = 0x9e37_79b9_7f4a_7c15_u64;
    let mut file = || -> Vec<u8> {
        let mut bytes = Vec::with_capacity(FILE_BYTES);
        while bytes.len() < FILE_BYTES {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            bytes.extend_from_slice(&state.to_le_bytes());
        }
        bytes
    };
    // One Branch whose 720 Commits each keep one file (72 MB), and 100 files
    // no Commit reaches (10 MB) between them.
    let genesis = filesystem_root(&handles, 1);
    let stack = initialize(&handles, 1, genesis);
    let work = support::branch_id(1);
    fork(&handles, stack.id, work, 1);
    let mut live = vec![genesis];
    let mut dead = Vec::new();
    for index in 0..720 {
        let (root, kept) = file_root(&handles, &file());
        commit(&handles, work, root);
        live.extend([root, kept]);
        if index == 100 {
            for _ in 0..100 {
                dead.push(whole_file(&handles, &file()));
            }
        }
    }
    let before = generation(&handles);

    let receipt = handles.compact(&request(49)).unwrap();
    assert_eq!(receipt.path, CompactPath::Rebuild);
    let reopened = reopen(&path);
    assert_eq!(generation(&reopened), before + 1);
    for id in &live {
        assert!(located(&reopened, *id), "retained file {id} survives");
    }
    for id in &dead {
        assert!(!located(&reopened, *id), "dead file {id} is collected");
    }

    // The plan the verification read by: the fresh file's packs are all
    // retained, and they are more than one window.
    let lengths: BTreeMap<i64, u64> = {
        let rebuilt = rusqlite::Connection::open_with_flags(
            &path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        let mut statement = rebuilt
            .prepare("SELECT pack_id,length FROM pack ORDER BY pack_id")
            .unwrap();
        let lengths = statement
            .query_map([], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)? as u64))
            })
            .unwrap()
            .map(Result::unwrap)
            .collect();
        lengths
    };
    let retained: Vec<i64> = lengths.keys().copied().collect();
    let kept: u64 = lengths.values().sum();
    assert!(kept > WINDOW_BYTES, "{kept} bytes kept");
    let bytes = std::fs::metadata(&path).unwrap().len();
    let plan = cut_windows(true, &lengths, &retained, bytes).unwrap();
    assert!(plan.len() > 1, "{plan:?}");
    assert_eq!(
        plan,
        cut_windows(false, &lengths, &retained, bytes).unwrap()
    );
    assert_eq!(plan.first().unwrap().first, retained[0]);
    assert_eq!(plan.last().unwrap().last, *retained.last().unwrap());
    let (totals, sums) = pack_totals_and_sums(&path);
    assert_eq!(totals, sums);
    assert_eq!(u64::try_from(totals.0).unwrap(), kept);
    clean(&reopened);
}

#[test]
fn retained_history_and_its_objects_survive_a_rebuild() {
    let _gate = crate::FORK_GATE.read().unwrap_or_else(|e| e.into_inner());
    let (_temp, handles, path) = create_store();
    let genesis = filesystem_root(&handles, 1);
    let committed = filesystem_root(&handles, 2);
    let stack = initialize(&handles, 1, genesis);
    let work = support::branch_id(1);
    fork(&handles, stack.id, work, 1);
    let commit_id = commit(&handles, work, committed);
    publish(&handles, stack.id, work);
    let dead = whole_file(&handles, b"a pack no retained root reaches");
    let before = generation(&handles);
    let receipt = handles.compact(&request(4)).unwrap();
    assert_eq!(receipt.path, CompactPath::Rebuild);
    let reopened = reopen(&path);
    assert_eq!(generation(&reopened), before + 1);
    assert!(reopened.history.commit(commit_id).unwrap().is_some());
    assert!(reopened.history.layer_stack(stack.id).unwrap().is_some());
    for id in [genesis, committed] {
        assert!(located(&reopened, id), "object {id} survives");
    }
    assert!(!located(&reopened, dead));
    clean(&reopened);
}

/// The Store's logical total, the sum of its Commit and Layer rows, and the
/// LayerStack, Branch, Commit and Layer rows it holds.
fn history_rows(path: &Path) -> (i64, i64, [i64; 4]) {
    let sql = rusqlite::Connection::open(path).unwrap();
    let count = |text: &str| sql.query_row(text, [], |row| row.get(0)).unwrap();
    (
        count("SELECT logical FROM store_totals WHERE id=1"),
        count(
            "SELECT (SELECT COALESCE(SUM(logical),0) FROM \"commit\")+\
(SELECT COALESCE(SUM(logical),0) FROM layer)",
        ),
        [
            count("SELECT count(*) FROM layer_stack"),
            count("SELECT count(*) FROM branch"),
            count("SELECT count(*) FROM \"commit\""),
            count("SELECT count(*) FROM layer"),
        ],
    )
}

#[test]
fn a_rebuild_collects_a_deleted_project_whole_and_keeps_clean_totals() {
    let _gate = crate::FORK_GATE.read().unwrap_or_else(|e| e.into_inner());
    let (_temp, handles, path) = create_store();
    let mut stacks = Vec::new();
    for n in [1, 2] {
        let genesis = filesystem_root(&handles, n);
        let committed = filesystem_root(&handles, n + 2);
        let stack = initialize(&handles, n, genesis);
        let work = support::branch_id(n);
        fork(&handles, stack.id, work, n);
        commit(&handles, work, committed);
        publish(&handles, stack.id, work);
        stacks.push(stack.id);
    }
    let (logical, rows, held) = history_rows(&path);
    assert_eq!((logical, held), (rows, [2, 2, 2, 4]));

    // Two projects of the same rows: with one deleted, half stay.
    handles
        .history
        .mark_stack_deleted(stacks[1], 2_000)
        .unwrap();
    let receipt = handles.compact(&request(32)).unwrap();
    assert_eq!(receipt.path, CompactPath::Rebuild);
    let reopened = reopen(&path);
    assert_eq!(
        history_rows(&path),
        (logical / 2, logical / 2, [1, 1, 1, 2])
    );
    assert!(reopened.history.layer_stack(stacks[0]).unwrap().is_some());
    clean(&reopened);

    // No live project is an empty closure, not the absence of one.
    reopened
        .history
        .mark_stack_deleted(stacks[0], 3_000)
        .unwrap();
    let receipt = reopened.compact(&request(33)).unwrap();
    assert_eq!(receipt.path, CompactPath::Rebuild);
    let reopened = reopen(&path);
    assert_eq!(history_rows(&path), (0, 0, [0; 4]));
    clean(&reopened);
}

#[test]
fn history_written_after_a_mark_is_not_collected() {
    let _gate = crate::FORK_GATE.read().unwrap_or_else(|e| e.into_inner());
    let (_temp, handles, path) = create_store();
    let genesis = filesystem_root(&handles, 1);
    let committed = filesystem_root(&handles, 2);
    let one = initialize(&handles, 1, genesis);
    let work = support::branch_id(1);
    fork(&handles, one.id, work, 1);
    handles.history.mark_history_closure().unwrap();

    // The mark is older than this Commit, this fork and this project: the
    // rebuild marks afresh and keeps all three.
    commit(&handles, work, committed);
    fork(&handles, one.id, support::branch_id(2), 2);
    initialize(&handles, 3, genesis);
    let before = history_rows(&path);
    assert_eq!(before.2, [2, 2, 1, 2]);
    let _ = whole_file(&handles, &[7; 8 * 1024]);
    let receipt = handles.compact(&request(34)).unwrap();
    assert_eq!(receipt.path, CompactPath::Rebuild);
    let reopened = reopen(&path);
    assert_eq!(history_rows(&path), before);
    clean(&reopened);
}

#[test]
fn a_stray_staged_name_is_refused_and_not_deleted() {
    let _gate = crate::FORK_GATE.read().unwrap_or_else(|e| e.into_inner());
    let (_temp, handles, path) = create_store();
    let live = filesystem_root(&handles, 1);
    initialize(&handles, 1, live);
    let _ = whole_file(&handles, b"dead");
    let stray = compact_path(&path);
    std::fs::write(&stray, b"not a Store").unwrap();
    let error = handles.compact(&request(5)).unwrap_err();
    assert!(
        matches!(error, layerfs_history::HistoryError::Exists(_)),
        "{error:?}"
    );
    assert!(stray.exists(), "a name no record names is not deleted");
}

#[test]
fn a_build_failpoint_leaves_a_restartable_artifact() {
    let _gate = crate::FORK_GATE.read().unwrap_or_else(|e| e.into_inner());
    let (_temp, handles, path) = create_store();
    let live = filesystem_root(&handles, 1);
    initialize(&handles, 1, live);
    let dead = whole_file(&handles, b"dead");
    let before = generation(&handles);
    let error = handles
        .compact(&request_at(6, CompactFailpoint::AfterBuild))
        .unwrap_err();
    assert!(
        matches!(error, layerfs_history::HistoryError::UnknownOutcome),
        "{error:?}"
    );
    let (targets, visits) = artifacts::scratch_main(&path);
    assert_eq!(targets.len(), 1, "the staged .db Store remains");
    assert_eq!(visits.len(), 1, "the .visited scratch remains");
    assert!(!compact_path(&path).exists(), "no legacy .compact written");
    assert!(
        !visited_path(&path).exists(),
        "no legacy .compact-visited written"
    );
    artifacts::assert_raw_phase_compact(&path);
    assert!(op_path(&path).exists(), "the op record remains");

    let reopened = reopen(&path);
    assert_eq!(
        generation(&reopened),
        before,
        "the old Store is still the live one"
    );
    let receipt = reopened.compact(&request(7)).unwrap();
    assert_eq!(receipt.path, CompactPath::Rebuild);
    assert_eq!(receipt.generation_after, before + 1);
    assert!(
        artifacts::rebuild_entries(&path).is_empty(),
        "no new scratch after recovery"
    );
    assert!(!compact_path(&path).exists());
    assert!(!visited_path(&path).exists());
    assert!(!op_path(&path).exists());
    let final_handles = reopen(&path);
    assert!(!located(&final_handles, dead));
    clean(&final_handles);
}

#[test]
fn an_installed_but_unsettled_run_is_judged_at_g_plus_one() {
    let _gate = crate::FORK_GATE.read().unwrap_or_else(|e| e.into_inner());
    let (_temp, handles, path) = create_store();
    let live = filesystem_root(&handles, 1);
    initialize(&handles, 1, live);
    let dead = whole_file(&handles, b"dead");
    let before = generation(&handles);
    let error = handles
        .compact(&request_at(8, CompactFailpoint::AfterInstall))
        .unwrap_err();
    assert!(
        matches!(error, layerfs_history::HistoryError::UnknownOutcome),
        "{error:?}"
    );
    assert!(op_path(&path).exists());
    let reopened = reopen(&path);
    assert_eq!(
        generation(&reopened),
        before + 1,
        "the new Store is already installed"
    );
    // §9/§11 F41-1: an installed leftover (`G + 1`) reports the original
    // rebuild, `G -> G+1`, with the totals the record saved at the build; it
    // does not re-run the §3 decision on the already rebuilt Store.
    let receipt = reopened.compact(&request(9)).unwrap();
    assert_eq!(receipt.path, CompactPath::Rebuild);
    assert_eq!(receipt.generation_before, before);
    assert_eq!(receipt.generation_after, before + 1);
    assert!(
        receipt.dead_bytes_bound > 0,
        "the adopted report keeps the collected bytes: {receipt:?}"
    );
    assert_eq!(receipt.dead_bytes_refined, receipt.dead_bytes_bound);
    assert!(
        receipt.logical_discarded > 0,
        "the adopted report keeps the collected canonical bytes: {receipt:?}"
    );
    assert_eq!(
        receipt.residue.artifacts,
        Vec::<String>::new(),
        "the settle leaves no residue"
    );
    assert!(!op_path(&path).exists());
    assert!(!compact_path(&path).exists());
    let final_handles = reopen(&path);
    assert!(
        !located(&final_handles, dead),
        "the install collected the dead pack"
    );
    clean(&final_handles);
}

/// F41-1: a crash-resumed installed compaction answers the same §11 `Rebuild`
/// report a completed run returns: `G -> G+1` with the collected totals, not
/// a `none` decision at `G + 1` with zeros. SQLite and PostgreSQL resumes now
/// agree on the report items (§9, §11, §12).
#[test]
fn an_installed_leftover_reports_the_same_rebuild_as_a_completed_run() {
    let _gate = crate::FORK_GATE.read().unwrap_or_else(|e| e.into_inner());
    // The completed control run.
    let (_control_temp, control, control_path) = create_store();
    let control_live = filesystem_root(&control, 1);
    initialize(&control, 1, control_live);
    let _control_dead = whole_file(&control, b"a pack the parity runs collect");
    let control_before = generation(&control);
    let expected = control.compact(&request(0x7e)).unwrap();
    assert_eq!(expected.path, CompactPath::Rebuild);
    assert_eq!(expected.generation_before, control_before);
    assert_eq!(expected.generation_after, control_before + 1);
    assert!(expected.dead_bytes_bound > 0);
    clean(&reopen(&control_path));

    // The crashed run leaves the same rebuild installed but unsettled.
    let (_temp, handles, path) = create_store();
    let live = filesystem_root(&handles, 1);
    initialize(&handles, 1, live);
    let dead = whole_file(&handles, b"a pack the parity runs collect");
    let before = generation(&handles);
    let error = handles
        .compact(&request_at(0x7f, CompactFailpoint::DuringSettle))
        .unwrap_err();
    assert!(
        matches!(error, layerfs_history::HistoryError::UnknownOutcome),
        "{error:?}"
    );
    let adopted = reopen(&path)
        .compact(&request(0x80))
        .expect("the installed leftover is settled");
    assert_eq!(adopted.path, expected.path);
    assert_eq!(adopted.generation_before, expected.generation_before);
    assert_eq!(adopted.generation_after, expected.generation_after);
    assert_eq!(adopted.dead_bytes_bound, expected.dead_bytes_bound);
    assert_eq!(adopted.dead_bytes_refined, expected.dead_bytes_refined);
    assert_eq!(adopted.logical_discarded, expected.logical_discarded);
    assert_eq!(adopted.physical_shrink, expected.physical_shrink);
    assert_eq!(adopted.backend_reusable, expected.backend_reusable);
    assert_eq!(adopted.kept_waste, expected.kept_waste);
    assert_eq!(adopted.residue.artifacts, expected.residue.artifacts);
    assert_eq!(before, control_before, "the fixtures are identical");
    assert!(!located(&reopen(&path), dead));
}

/// The staged artifact name the tests below make non-removable: a directory,
/// which `remove_file` refuses, so `clear_artifacts` reports it as residue.
fn stuck_artifact(store: &Path) -> PathBuf {
    let mut name = store.as_os_str().to_os_string();
    name.push(".compact-visited-journal");
    PathBuf::from(name)
}

/// The test-only `CompactRequest::before_install_hook` runs after the admission
/// leftover check and before the install fence: it stages the stuck artifact so
/// the settle meets a non-removable residue (§9).
fn stage_stuck_artifact(store: &Path) {
    std::fs::create_dir(stuck_artifact(store)).expect("stage the stuck artifact");
}

/// §9/§11: a settle that leaves a residue keeps the op record, so the next run
/// adopts the recorded leftover instead of refusing an unrecorded staged name
/// as `Exists`. While the artifact cannot be removed the recorded leftover is
/// refused and the Store is untouched; once it is gone the next run settles it
/// and leaves no residue.
#[test]
fn a_settle_residue_keeps_the_op_record_recoverable() {
    let _gate = crate::FORK_GATE.read().unwrap_or_else(|e| e.into_inner());
    let (_temp, handles, path) = create_store();
    let live = filesystem_root(&handles, 1);
    initialize(&handles, 1, live);
    let dead = whole_file(&handles, b"a pack the rebuild would collect");
    let before = generation(&handles);
    let staged = CompactRequest {
        op_id: [24; 16],
        before_install_hook: Some(stage_stuck_artifact),
        ..CompactRequest::default()
    };

    let receipt = handles.compact(&staged).unwrap();
    assert_eq!(receipt.path, CompactPath::Rebuild);
    let collected = receipt.dead_bytes_bound;
    assert!(collected > 0, "the rebuild collected the dead pack");
    let stuck = stuck_artifact(&path);
    assert_eq!(
        receipt.residue.artifacts,
        vec![stuck
            .file_name()
            .expect("artifact name")
            .to_string_lossy()
            .into_owned()],
        "the settle reports the artifact it cannot remove: {:?}",
        receipt.residue
    );
    assert!(stuck.is_dir(), "the stuck artifact remains");
    assert!(
        compact_op_status(&path).is_some(),
        "a settle residue keeps the op record as the next run's breadcrumb"
    );

    // The recorded leftover is refused while the artifact cannot be removed;
    // the record still names it.
    let reopened = reopen(&path);
    let error = reopened.compact(&request(25)).unwrap_err();
    assert!(
        matches!(error, HistoryError::Integrity(_)),
        "the recorded residue is refused: {error:?}"
    );
    assert!(
        compact_op_status(&path).is_some(),
        "the record survives the refusal"
    );

    // The artifact removable, the recorded leftover settles: the next run
    // removes the record and leaves a clean Store.
    std::fs::remove_dir(&stuck).expect("clear the stuck artifact");
    let reopened = reopen(&path);
    let receipt = reopened.compact(&request(26)).unwrap();
    // F41-1: the installed leftover answers the original `Rebuild` G -> G+1
    // report from its op record, not a fresh `none` decision at G+1.
    assert_eq!(receipt.path, CompactPath::Rebuild);
    assert_eq!(receipt.generation_before, before);
    assert_eq!(receipt.generation_after, before + 1);
    assert_eq!(
        receipt.dead_bytes_bound, collected,
        "the adopted report keeps the collected bytes"
    );
    assert_eq!(receipt.dead_bytes_refined, collected);
    assert!(
        receipt.residue.artifacts.is_empty(),
        "residue after recovery: {:?}",
        receipt.residue
    );
    assert!(compact_op_status(&path).is_none(), "the record settles");
    assert!(!op_path(&path).exists());
    let final_handles = reopen(&path);
    assert_eq!(generation(&final_handles), before + 1);
    assert!(!located(&final_handles, dead), "the dead pack is collected");
    clean(&final_handles);
}

/// §9: with no op record, a non-removable artifact is refused as `Exists` and
/// nothing is deleted or installed, so the no-record branch does not strand the
/// Store: once the artifact is gone the next run recovers from `G`.
#[test]
fn an_unrecorded_non_removable_artifact_does_not_strand_the_store() {
    let _gate = crate::FORK_GATE.read().unwrap_or_else(|e| e.into_inner());
    let (_temp, handles, path) = create_store();
    let live = filesystem_root(&handles, 1);
    initialize(&handles, 1, live);
    let dead = whole_file(&handles, b"a pack the rebuild would collect");
    let before = generation(&handles);
    let stuck = stuck_artifact(&path);
    std::fs::create_dir(&stuck).expect("stage the unrecorded artifact");

    let error = handles.compact(&request(27)).unwrap_err();
    assert!(
        matches!(error, HistoryError::Exists(_)),
        "the unrecorded artifact is refused: {error:?}"
    );
    assert!(compact_op_status(&path).is_none(), "no record is written");
    assert!(stuck.is_dir(), "the refusal deletes nothing");
    // The live Store is untouched: same generation, same stored objects.
    let reopened = reopen(&path);
    assert_eq!(generation(&reopened), before);
    assert!(located(&reopened, live), "the live object survives");
    assert!(
        located(&reopened, dead),
        "the dead pack is still stored at G"
    );

    // The obstacle gone, the next run rebuilds from `G` and leaves a clean
    // Store: the refusal was recoverable, never a stranded state.
    std::fs::remove_dir(&stuck).expect("clear the unrecorded artifact");
    let receipt = reopened.compact(&request(28)).unwrap();
    assert_eq!(receipt.path, CompactPath::Rebuild);
    assert_eq!(receipt.generation_before, before);
    assert_eq!(receipt.generation_after, before + 1);
    assert!(
        receipt.residue.artifacts.is_empty(),
        "residue after recovery: {:?}",
        receipt.residue
    );
    let final_handles = reopen(&path);
    assert!(!located(&final_handles, dead), "the dead pack is collected");
    clean(&final_handles);
}

#[test]
fn the_receipt_carries_every_section_11_field() {
    let _gate = crate::FORK_GATE.read().unwrap_or_else(|e| e.into_inner());
    let (_temp, handles, _path) = create_store();
    let live = filesystem_root(&handles, 1);
    initialize(&handles, 1, live);
    let _ = whole_file(&handles, b"dead");
    let before = generation(&handles);
    let receipt = handles.compact(&request(30)).unwrap();
    assert_eq!(receipt.path, CompactPath::Rebuild);
    let report = &receipt;
    assert_eq!(report.generation_before, before);
    assert_eq!(report.generation_after, before + 1);
    assert_eq!(report.dead_bytes_refined, report.dead_bytes_bound);
    assert!(report.estimate);
    assert!(
        report
            .zero_reasons
            .iter()
            .all(|zero| zero.wire_field() != "dead_bytes_bound"),
        "a rebuild with dead bytes does not explain a zero"
    );
}

/// An observed run is told each phase once, in order, as it starts, by the
/// names `store.status` shows; a run with nothing to rebuild stops at `mark`.
#[test]
fn an_observed_run_is_told_each_phase_once_in_order() {
    let _gate = crate::FORK_GATE.read().unwrap_or_else(|e| e.into_inner());
    let (_temp, handles, _path) = create_store();
    let live = filesystem_root(&handles, 1);
    initialize(&handles, 1, live);
    let _ = whole_file(&handles, b"dead");
    let mut phases = Vec::new();
    let receipt = handles
        .compact_observed(&request(34), &mut |phase| phases.push(phase))
        .unwrap();
    assert_eq!(receipt.path, CompactPath::Rebuild);
    assert_eq!(phases, ["mark", "build", "verify", "install"]);

    let (_temp, handles, _path) = create_store();
    let mut phases = Vec::new();
    let receipt = handles
        .compact_observed(&request(35), &mut |phase| phases.push(phase))
        .unwrap();
    assert_eq!(receipt.path, CompactPath::None);
    assert_eq!(phases, ["mark"]);
}

/// Unwinding releases the marker lock without rewriting the file, even
/// when the worker remains alive and can run another compaction.
#[test]
fn a_panic_releases_the_record_without_rewriting_it() {
    let _gate = crate::FORK_GATE.read().unwrap_or_else(|e| e.into_inner());
    let (_temp, handles, path) = create_store();
    let request = CompactRequest {
        op_id: [36; 16],
        owner_pid: Some(std::process::id()),
        ..CompactRequest::default()
    };
    let mut held = None;
    let run = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        handles.compact_observed(&request, &mut |phase| {
            held = Some((
                artifacts::read_op_text(&path),
                compact_op_status(&path).expect("live marker"),
            ));
            assert_ne!(phase, "mark", "the observer stops the run in mark");
        })
    }));
    assert!(run.is_err(), "the run unwound");
    let op = compact_op_status(&path).expect("the run left its record");
    assert_eq!(op.op_id, [36; 16]);
    let (text, live) = held.unwrap();
    assert!(!live.returned);
    assert_eq!(live.status(true).state, "busy");
    assert_eq!(artifacts::op_field(&text, "returned"), None);
    assert_eq!(text, artifacts::read_op_text(&path));
    assert!(op.returned, "the marker lock was released on unwind");
    assert_eq!(op.status(true).state, "unresolved");
}

#[test]
fn the_empty_store_report_explains_its_zeros() {
    let _gate = crate::FORK_GATE.read().unwrap_or_else(|e| e.into_inner());
    let (_temp, handles, path) = create_store();
    let receipt = handles.compact(&request(31)).unwrap();
    let report = &receipt;
    assert_eq!(report.path, CompactPath::None);
    assert_eq!(report.generation_before, report.generation_after);
    assert_eq!(report.dead_bytes_refined, report.dead_bytes_bound);
    assert!(report.estimate);
    assert!(
        report.zero_reasons.iter().any(|zero| {
            zero.field == "deadBytesBound"
                && zero.wire_field() == "dead_bytes_bound"
                && zero.reason == "empty-store"
        }),
        "the empty store names its zero: {:?}",
        report.zero_reasons
    );
    assert!(report.residue.artifacts.is_empty());
    assert!(compact_op_status(&path).is_none(), "none settles its op");
}

#[test]
fn a_leftover_op_reports_its_phase_and_state() {
    let _gate = crate::FORK_GATE.read().unwrap_or_else(|e| e.into_inner());
    let (_temp, handles, path) = create_store();
    let live = filesystem_root(&handles, 1);
    initialize(&handles, 1, live);
    let _ = whole_file(&handles, b"dead");
    let before = generation(&handles);
    let error = handles
        .compact(&CompactRequest {
            op_id: [21; 16],
            owner_pid: Some(std::process::id()),
            failpoint: Some(CompactFailpoint::AfterBuild),
            ..CompactRequest::default()
        })
        .unwrap_err();
    assert!(
        matches!(error, layerfs_history::HistoryError::UnknownOutcome),
        "{error:?}"
    );
    let op = compact_op_status(&path).expect("the leftover op record is readable");
    assert_eq!(op.op_id, [21; 16]);
    assert_eq!(op.generation, i64::try_from(before).unwrap());
    assert_eq!(op.phase, "mark", "phase=compact projects as coarse mark");
    artifacts::assert_raw_phase_compact(&path);
    assert_eq!(op.owner_pid, Some(std::process::id()));
    assert!(op.started_ms > 0);
    assert!(
        op.returned,
        "the call returned, so the record is no longer in flight"
    );

    // A returned run's record is a leftover: even its still-live owner pid
    // does not make it `busy`, and its outcome stays uncertain.
    let leftover = op.status(true);
    assert_eq!(leftover.id, "op-15151515151515151515151515151515");
    assert_eq!(leftover.name, "store.compact");
    assert_eq!(leftover.phase, "mark");
    assert_eq!(leftover.started, op.started_ms);
    assert!(leftover.uncertain, "an unsettled record is uncertain");
    assert_eq!(leftover.state, "unresolved");
    assert_eq!(
        leftover.phases,
        &["mark", "build", "verify", "install", "cleanup"][..],
        "the SQLite phase order, including the cleanup settle"
    );

    let gone = op.status(false);
    assert!(gone.uncertain);
    assert_eq!(gone.state, "unresolved");
    assert_eq!(gone.phase, "mark");

    // The committed compaction admission intent has nullable `phase = None`.
    {
        let connection = rusqlite::Connection::open(&path).unwrap();
        let phases: Vec<Option<String>> = connection
            .prepare("SELECT phase FROM gc_intent WHERE kind = 'compaction'")
            .unwrap()
            .query_map([], |row| row.get::<_, Option<String>>(0))
            .unwrap()
            .map(|row| row.unwrap())
            .collect();
        assert_eq!(phases, vec![None], "compaction intent phase stays NULL");
        drop(connection);
    }

    // The next run settles the recorded leftover: artifact, intent and op go.
    let reopened = reopen(&path);
    let receipt = reopened.compact(&request(22)).unwrap();
    assert_eq!(receipt.path, CompactPath::Rebuild);
    assert!(
        compact_op_status(&path).is_none(),
        "the op record is settled"
    );
    assert!(receipt.residue.artifacts.is_empty());
    assert_eq!(receipt.residue.bytes, 0);
    assert!(receipt.residue.reason.is_none());
    assert!(!compact_path(&path).exists());
}

#[test]
fn generation_increases_once_per_installed_rebuild() {
    let _gate = crate::FORK_GATE.read().unwrap_or_else(|e| e.into_inner());
    let (_temp, handles, path) = create_store();
    let first = filesystem_root(&handles, 1);
    initialize(&handles, 1, first);
    let _ = whole_file(&handles, b"first dead root");
    let start = generation(&handles);
    assert_eq!(
        handles.compact(&request(10)).unwrap().generation_after,
        start + 1
    );
    let reopened = reopen(&path);
    let _ = whole_file(&reopened, b"second dead root");
    let receipt = reopened.compact(&request(11)).unwrap();
    assert_eq!(receipt.generation_before, start + 1);
    assert_eq!(receipt.generation_after, start + 2);
    let final_handles = reopen(&path);
    assert_eq!(generation(&final_handles), start + 2);
    assert!(located(&final_handles, first));
    clean(&final_handles);
}

// --- Fences, thresholds, grouped and acquisition layouts (T8.1) ---

thread_local! {
    /// The Store file the install-fence test renames over the sealed path.
    static REPLACEMENT: RefCell<Option<PathBuf>> = const { RefCell::new(None) };
}

/// The test-only hook CompactRequest::before_install_hook runs: replace the
/// Store path with the prepared file after the seal and before the rename.
fn replace_store(path: &Path) {
    let replacement = REPLACEMENT
        .with(|slot| slot.borrow_mut().take())
        .expect("a prepared replacement");
    std::fs::rename(&replacement, path).expect("replace the sealed Store");
}

/// The stored length of every pack, read after the Store is closed.
fn pack_lengths(path: &Path) -> Vec<u64> {
    let connection =
        rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .expect("read-only Store");
    let mut statement = connection
        .prepare("SELECT length FROM pack ORDER BY pack_id")
        .expect("pack rows");
    let rows = statement
        .query_map([], |row| row.get::<_, i64>(0))
        .expect("pack lengths");
    rows.map(|row| u64::try_from(row.expect("a pack length")).expect("nonnegative"))
        .collect()
}

/// Every acquisition working row the rebuild must clear.
fn acquisition_rows(path: &Path) -> i64 {
    let connection =
        rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .expect("read-only Store");
    ["init_operation", "init_entry", "init_host_file"]
        .iter()
        .map(|table| {
            connection
                .query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
                    row.get::<_, i64>(0)
                })
                .expect("acquisition row count")
        })
        .sum()
}

fn create_with(
    layout: SqlitePackLayout,
    acquisition: SqliteAcquisitionSchema,
) -> (Temp, SqliteHandles, PathBuf) {
    let temp = Temp::new("sqlite-compact-layout");
    let path = temp.join("store.sqlite");
    let handles = SqliteHandles::create(
        PersistenceConfig::sqlite(path.clone())
            .with_sqlite_profile(SqlitePersistenceProfile::Normal)
            .with_sqlite_pack_layout(layout)
            .with_sqlite_acquisition(acquisition),
        StoragePolicy::frozen_default(),
        &HistoryCatalogConfig {
            binding_key: BINDING.to_vec(),
            cursor_key: [71; 32],
            incarnation: 7,
        },
    )
    .unwrap();
    (temp, handles, path)
}

/// One Store whose live whole-file roots are retained and whose dead
/// whole-file packs no retained root reaches.
///
/// Every object has the same canonical length, so every pack has the same
/// stored length: the wholly dead byte ratio is dead / (live + dead) exactly.
fn ratio_store(live: usize, dead: usize) -> (Temp, SqliteHandles, PathBuf) {
    let (temp, handles, path) = create_store();
    for index in 0..live {
        let root = whole_file(&handles, format!("live-{index:06}").as_bytes());
        initialize(&handles, u8::try_from(index + 1).unwrap(), root);
    }
    for index in 0..dead {
        let _ = whole_file(&handles, format!("dead-{index:06}").as_bytes());
    }
    (temp, handles, path)
}

#[test]
fn nine_percent_wholly_dead_bytes_take_the_none_path() {
    let _gate = crate::FORK_GATE.read().unwrap_or_else(|e| e.into_inner());
    let (_temp, handles, path) = ratio_store(91, 9);
    let before = generation(&handles);
    let receipt = handles.compact(&request(20)).unwrap();
    assert_eq!(receipt.path, CompactPath::None);
    assert_eq!(receipt.generation_after, before);
    assert!(!compact_path(&path).exists());
    assert!(!op_path(&path).exists());
    let lengths = pack_lengths(&path);
    assert_eq!(lengths.len(), 100, "one pack per object: {lengths:?}");
    let unit = lengths[0];
    assert!(lengths.iter().all(|length| *length == unit));
    assert_eq!(receipt.dead_bytes_bound, 9 * unit);
    assert!(
        9 * unit * 10 < 100 * unit,
        "9% wholly dead bytes are below the threshold"
    );
}

#[test]
fn ten_percent_wholly_dead_bytes_rebuild_at_the_threshold() {
    let _gate = crate::FORK_GATE.read().unwrap_or_else(|e| e.into_inner());
    let (_temp, handles, path) = ratio_store(90, 10);
    let before = generation(&handles);
    let receipt = handles.compact(&request(21)).unwrap();
    assert_eq!(receipt.path, CompactPath::Rebuild);
    assert_eq!(receipt.generation_before, before);
    assert_eq!(receipt.generation_after, before + 1);
    let lengths = pack_lengths(&path);
    assert_eq!(
        lengths.len(),
        90,
        "ten dead packs are collected: {lengths:?}"
    );
    let unit = lengths[0];
    assert!(lengths.iter().all(|length| *length == unit));
    assert_eq!(receipt.dead_bytes_bound, 10 * unit);
    assert!(
        10 * unit * 10 >= (90 + 10) * unit,
        "exactly 10% wholly dead bytes take the rebuild path"
    );
}

#[test]
fn thirty_percent_wholly_dead_bytes_rebuild_above_the_threshold() {
    let _gate = crate::FORK_GATE.read().unwrap_or_else(|e| e.into_inner());
    let (_temp, handles, path) = ratio_store(70, 30);
    let before = generation(&handles);
    let receipt = handles.compact(&request(22)).unwrap();
    assert_eq!(receipt.path, CompactPath::Rebuild);
    assert_eq!(receipt.generation_after, before + 1);
    let lengths = pack_lengths(&path);
    assert_eq!(lengths.len(), 70, "thirty dead packs are collected");
    let unit = lengths[0];
    assert!(lengths.iter().all(|length| *length == unit));
    assert_eq!(receipt.dead_bytes_bound, 30 * unit);
    assert!(30 * unit * 10 > (70 + 30) * unit);
}

#[test]
fn a_store_replaced_between_seal_and_install_is_conflict() {
    let _gate = crate::FORK_GATE.read().unwrap_or_else(|e| e.into_inner());
    let (_temp, handles, path) = create_store();
    let live = filesystem_root(&handles, 1);
    initialize(&handles, 1, live);
    let _ = whole_file(&handles, b"a pack the rebuild would collect");

    // A second valid Store at the same generation: replacing the path with it
    // changes the (dev, ino) pair and leaves size, mtime and counter unrelated.
    let (_replacement_temp, replacement_handles, replacement_path) = create_store();
    let replacement_generation = generation(&replacement_handles);
    replacement_handles.seal().unwrap();
    REPLACEMENT.with(|slot| *slot.borrow_mut() = Some(replacement_path));

    let request = CompactRequest {
        op_id: [23; 16],
        before_install_hook: Some(replace_store),
        ..CompactRequest::default()
    };
    let error = handles.compact(&request).unwrap_err();
    match error {
        HistoryError::Conflict(text) => {
            assert_eq!(text, "the sealed Store identity changed", "{text}");
        }
        other => panic!("expected the sealed-state Conflict, got {other:?}"),
    }

    // No install: every artifact is gone and the replacement is untouched.
    assert!(!compact_path(&path).exists());
    assert!(!visited_path(&path).exists());
    assert!(!op_path(&path).exists());
    let reopened = reopen(&path);
    assert_eq!(generation(&reopened), replacement_generation);
}

#[test]
fn a_store_replaced_under_an_open_handle_is_stale_at_the_next_transaction() {
    let _gate = crate::FORK_GATE.read().unwrap_or_else(|e| e.into_inner());
    let (_temp, handles, path) = create_store();
    let live = filesystem_root(&handles, 1);
    initialize(&handles, 1, live);

    let (_replacement_temp, replacement_handles, replacement_path) = create_store();
    replacement_handles.seal().unwrap();
    std::fs::rename(&replacement_path, &path).unwrap();

    // The handle still owns the old inode; the fence refuses before anything runs.
    let error = handles.history.mark().unwrap_err();
    assert!(matches!(error, HistoryError::StaleStore), "{error:?}");
}

#[test]
fn a_capacity_failure_leaves_the_store_unchanged() {
    let _gate = crate::FORK_GATE.read().unwrap_or_else(|e| e.into_inner());
    let (_temp, handles, path) = create_store();
    let live = filesystem_root(&handles, 1);
    initialize(&handles, 1, live);
    let dead = whole_file(&handles, b"a pack the rebuild would collect");
    let before = generation(&handles);
    let error = handles
        .compact(&request_at(24, CompactFailpoint::CapacityAtBuild))
        .unwrap_err();
    assert!(matches!(error, HistoryError::Capacity(_)), "{error:?}");
    assert!(!compact_path(&path).exists());
    assert!(!visited_path(&path).exists());
    assert!(!op_path(&path).exists());
    let reopened = reopen(&path);
    assert_eq!(generation(&reopened), before, "the old Store is unchanged");
    assert!(located(&reopened, dead), "nothing was collected");
    let receipt = reopened.compact(&request(25)).unwrap();
    assert_eq!(receipt.path, CompactPath::Rebuild);
    let final_handles = reopen(&path);
    assert!(!located(&final_handles, dead));
    clean(&final_handles);
}

/// The Store file's `(size, mtime, database change counter)`: the same tuple the
/// install fence seals, so an equal tuple across a call means no write was
/// committed to the file.
fn store_file_tuple(path: &Path) -> (u64, std::time::SystemTime, u32) {
    use std::io::{Read as _, Seek as _, SeekFrom};
    let metadata = std::fs::metadata(path).unwrap();
    let modified = metadata.modified().unwrap();
    let mut file = std::fs::File::open(path).unwrap();
    let mut header = [0u8; 4];
    file.seek(SeekFrom::Start(24)).unwrap();
    file.read_exact(&mut header).unwrap();
    (metadata.len(), modified, u32::from_be_bytes(header))
}

/// The rebuilt Store's `(stored, metadata)` totals beside the same two sums
/// taken over its `pack` rows: the build sums them window by window.
fn pack_totals_and_sums(path: &Path) -> ((i64, i64), (i64, i64)) {
    let connection =
        rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .unwrap();
    connection
        .query_row(
            "SELECT t.stored,t.metadata,(SELECT COALESCE(SUM(length),0) FROM pack),\
(SELECT COALESCE(SUM(CASE WHEN domain=0 THEN length ELSE 0 END),0) FROM pack) \
FROM store_totals t WHERE t.id=1",
            [],
            |row| Ok(((row.get(0)?, row.get(1)?), (row.get(2)?, row.get(3)?))),
        )
        .unwrap()
}

/// The raw table counts a compaction must leave behind; the Store is closed
/// after `compact` consumes its handles, so a plain read is safe.
fn table_count(path: &Path, table: &str) -> i64 {
    let connection = rusqlite::Connection::open(path).unwrap();
    connection
        .query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
            row.get(0)
        })
        .unwrap()
}

/// A v1 marker for the fixture's catalog at the specified generation.
fn write_op_record(path: &Path, generation: u64) {
    let zeros = "00".repeat(32);
    let id = layerfs_history::CatalogId::derive(BINDING).unwrap();
    let catalog = artifacts::hex(id.as_slice());
    let text = format!(
        "version=1\nop_id=00112233445566778899aabbccddeeff\ngeneration={generation}\n\
phase=mark\nstarted_ms=1\nowner_pid=\nowner_pid_start=\nowner_pid_boot=\n\
catalog_id={catalog}\nnext_history_serial=1\nnext_pack_id=1\n\
next_ordinal=1\nmark_serial=0\nmark_pack_id=1\nmark_digest={zeros}\nmark_totals=0,0,0,0\n\
mark_stamp=0\nhistory_rows=0\nlive_heads_digest={zeros}\n"
    );
    std::fs::write(op_path(path), text).unwrap();
}

/// The owner facts the first run records; the oracle accepts only them.
const OWNER_START: u64 = 7;
const OWNER_BOOT: u128 = 9;

/// This process's PID-namespace inode, when the platform names one.
fn this_pid_namespace() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        let target = std::fs::read_link("/proc/self/ns/pid").ok()?;
        let text = target.to_str()?;
        text.strip_prefix("pid:[")?.strip_suffix(']')?.parse().ok()
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

/// The liveness oracle the production caller supplies: only the recorded
/// owner facts of this live process are accepted.
fn live_owner(
    pid: Option<u32>,
    start: Option<u64>,
    boot: Option<u128>,
    namespace: Option<u64>,
) -> bool {
    pid == Some(std::process::id())
        && start == Some(OWNER_START)
        && boot == Some(OWNER_BOOT)
        && namespace == this_pid_namespace()
}

/// The `gc_intent` rows one operation left in the Store at `path`.
fn intent_count(path: &Path, op_id: &[u8; 16]) -> i64 {
    let hex: String = op_id.iter().fold(String::new(), |mut text, byte| {
        use std::fmt::Write as _;
        let _ = write!(text, "{byte:02x}");
        text
    });
    let connection = rusqlite::Connection::open(path).unwrap();
    connection
        .query_row(
            &format!("SELECT count(*) FROM gc_intent WHERE op_id = x'{hex}'"),
            [],
            |row| row.get(0),
        )
        .unwrap()
}

/// The lower-case hex text of a 16-byte operation identity.
fn hex16(bytes: &[u8; 16]) -> String {
    bytes
        .iter()
        .fold(String::with_capacity(32), |mut text, byte| {
            use std::fmt::Write as _;
            let _ = write!(text, "{byte:02x}");
            text
        })
}

/// The second compaction in the regression: it runs after the first released
/// the writer lane and before the first settled. The owner the record names is
/// this live process, so the second must refuse it and change nothing.
fn refuse_live_owner(store: &Path) {
    let first = compact_op_status(store).expect("the first run's record");
    assert!(!first.returned, "the owner holds the install marker");
    assert_eq!(first.status(true).state, "busy");
    // A caller with no process evidence must respect the marker lock too.
    let error = reopen(store).compact(&request(0x7c)).unwrap_err();
    assert!(matches!(error, HistoryError::BusyOp(_)), "{error:?}");
    let second = reopen(store);
    let error = second
        .compact(&CompactRequest {
            op_id: [0x7b; 16],
            owner_live: Some(live_owner),
            ..CompactRequest::default()
        })
        .expect_err("a live owner's record is not adopted");
    match error {
        HistoryError::BusyOp(state) => {
            assert_eq!(state.kind, GcIntentKind::Compaction);
            assert_eq!(state.scope_kind, GcScopeKind::Store);
            assert_eq!(state.entity, "store");
            assert_eq!(
                state.phase.as_deref(),
                Some("mark"),
                "live-owner BusyOp uses coarse mark"
            );
            assert_eq!(state.op, hex16(&first.op_id));
            assert!(!state.uncertain);
        }
        other => panic!("the live owner refuses the second compaction with BusyOp: {other:?}"),
    }
    let recorded = compact_op_status(store).expect("the first run's record survives");
    assert_eq!(recorded.op_id, first.op_id, "the first op record is kept");
    assert_eq!(
        recorded.phase, "mark",
        "the first phase projects coarse mark"
    );
    artifacts::assert_raw_phase_compact(store);
    assert_eq!(recorded.owner_pid, Some(std::process::id()));
    // The record keeps the namespace this process wrote, so a probe in another
    // namespace never reads the owner as live.
    let text = std::fs::read_to_string(op_path(store)).expect("the op record text");
    let namespace = this_pid_namespace().map_or_else(String::new, |ns| ns.to_string());
    assert!(
        text.contains(&format!("owner_pid_namespace={namespace}\n")),
        "the recorded owner namespace: {text}"
    );
    assert!(
        table_count(store, "kept_node") > 0,
        "the first run's kept_node closure survives"
    );
    assert_eq!(
        intent_count(store, &first.op_id),
        1,
        "the first run's admission intent survives"
    );
}

/// #49 round 2: a compaction that released the writer lane but has not yet
/// settled is not a leftover. A second compaction that takes the lane in that
/// window must refuse the live owner's record instead of adopting it (which
/// would release the first run's intent, clear its `kept_node` rows and remove
/// its record); the first run then settles and leaves the Store clean.
#[test]
fn a_live_owners_settle_window_refuses_a_second_compaction() {
    let _gate = crate::FORK_GATE.read().unwrap_or_else(|e| e.into_inner());
    let (_temp, handles, path) = create_store();
    let live = filesystem_root(&handles, 1);
    initialize(&handles, 1, live);
    let dead = whole_file(&handles, b"a pack the two runs would judge");
    let before = generation(&handles);
    let receipt = handles
        .compact(&CompactRequest {
            op_id: [0x7a; 16],
            owner_pid: Some(std::process::id()),
            owner_pid_start: Some(OWNER_START),
            owner_pid_boot: Some(OWNER_BOOT),
            owner_live: Some(live_owner),
            before_settle_hook: Some(refuse_live_owner),
            ..CompactRequest::default()
        })
        .expect("the first run settles");
    assert_eq!(receipt.path, CompactPath::Rebuild);
    assert_eq!(receipt.generation_before, before);
    assert_eq!(receipt.generation_after, before + 1);
    assert!(
        receipt.residue.artifacts.is_empty(),
        "the first run's settle leaves no residue: {:?}",
        receipt.residue
    );
    // The refused second run wrote nothing: no op, no kept_node, no scratch.
    assert!(compact_op_status(&path).is_none(), "the op record settles");
    assert!(!op_path(&path).exists());
    assert!(!compact_path(&path).exists());
    assert!(!visited_path(&path).exists());
    assert_eq!(table_count(&path, "kept_node"), 0);
    assert_eq!(table_count(&path, "gc_intent"), 0);
    let final_handles = reopen(&path);
    assert_eq!(generation(&final_handles), before + 1);
    assert!(located(&final_handles, live), "the live root still reads");
    assert!(
        !located(&final_handles, dead),
        "the rebuild collected the dead pack"
    );
    clean(&final_handles);
}

/// When the writer that took the lane in the settle window let go of it.
static SETTLE_WINDOW_WRITER: std::sync::Mutex<Option<std::thread::JoinHandle<std::time::Instant>>> =
    std::sync::Mutex::new(None);

/// A writer that takes the Store's lane in the settle window and keeps it for
/// a while, as a Commit that was waiting for the rebuild would. The lane is
/// taken here, on the compaction's own thread, so it is held before the settle
/// starts.
fn hold_the_lane_past_the_settle(store: &Path) {
    let directory = std::fs::File::open(store.parent().expect("the Store's directory")).unwrap();
    let lane = nix::fcntl::Flock::lock(directory, nix::fcntl::FlockArg::LockExclusive)
        .map_err(|(_, error)| error)
        .expect("the lane is free after the rename");
    let writer = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(400));
        let released = std::time::Instant::now();
        drop(lane);
        released
    });
    *SETTLE_WINDOW_WRITER.lock().unwrap() = Some(writer);
}

/// The settle clears the admission intent and the `kept_node` rows in the
/// installed Store. That is a write, so it waits for the writers' lane: an
/// admitted writer has no busy handler, and a settle that wrote beside it left
/// that writer `Busy` (seen as a Commit that failed right after a rebuild).
#[test]
fn the_settle_waits_for_a_writer_that_holds_the_lane() {
    let _gate = crate::FORK_GATE.read().unwrap_or_else(|e| e.into_inner());
    let (_temp, handles, path) = create_store();
    let live = filesystem_root(&handles, 1);
    initialize(&handles, 1, live);
    let dead = whole_file(&handles, b"a pack the settle test collects");
    let before = generation(&handles);
    let receipt = handles
        .compact(&CompactRequest {
            op_id: [0x7c; 16],
            before_settle_hook: Some(hold_the_lane_past_the_settle),
            ..CompactRequest::default()
        })
        .expect("the run settles once the lane is free");
    let returned = std::time::Instant::now();
    let released = SETTLE_WINDOW_WRITER
        .lock()
        .unwrap()
        .take()
        .expect("the hook took the lane")
        .join()
        .unwrap();
    assert!(
        returned >= released,
        "the settle wrote to the Store while another writer held the lane"
    );
    assert_eq!(receipt.path, CompactPath::Rebuild);
    assert_eq!(receipt.generation_after, before + 1);
    assert!(
        receipt.residue.artifacts.is_empty(),
        "the settle leaves no residue: {:?}",
        receipt.residue
    );
    assert!(compact_op_status(&path).is_none(), "the op record settles");
    assert_eq!(table_count(&path, "kept_node"), 0);
    assert_eq!(table_count(&path, "gc_intent"), 0);
    let final_handles = reopen(&path);
    assert!(located(&final_handles, live), "the live root still reads");
    assert!(
        !located(&final_handles, dead),
        "the rebuild collected the dead pack"
    );
    clean(&final_handles);
}

/// #49 round 3: a run that returns with `UnknownOutcome` leaves its record
/// behind while its owner pid (this live process) is still alive. That record
/// belongs to a returned run, not an in-flight one: the next call with the
/// production liveness oracle must adopt and settle it instead of returning
/// `Busy` forever (§9). The in-flight window is still covered by
/// `a_live_owners_settle_window_refuses_a_second_compaction`.
#[test]
fn a_returned_unknown_outcome_is_judged_by_the_next_run() {
    let _gate = crate::FORK_GATE.read().unwrap_or_else(|e| e.into_inner());
    let (_temp, handles, path) = create_store();
    let live = filesystem_root(&handles, 1);
    initialize(&handles, 1, live);
    let dead = whole_file(&handles, b"a pack the next run would judge");
    let before = generation(&handles);
    let error = handles
        .compact(&CompactRequest {
            op_id: [0x6c; 16],
            owner_pid: Some(std::process::id()),
            owner_pid_start: Some(OWNER_START),
            owner_pid_boot: Some(OWNER_BOOT),
            owner_live: Some(live_owner),
            failpoint: Some(CompactFailpoint::AfterBuild),
            ..CompactRequest::default()
        })
        .unwrap_err();
    assert!(matches!(error, HistoryError::UnknownOutcome), "{error:?}");
    let returned = compact_op_status(&path).expect("the returned run's record");
    assert!(
        returned.returned,
        "the record is unlocked once the call replies"
    );
    assert_eq!(
        returned.owner_pid,
        Some(std::process::id()),
        "the owner pid is still this live process"
    );
    assert_eq!(
        returned.status(true).state,
        "unresolved",
        "a returned run's leftover is not busy"
    );

    // The next run takes the lane with the production oracle; the record's
    // owner pid is still live, but the run returned, so it is a leftover.
    let reopened = reopen(&path);
    let receipt = reopened
        .compact(&CompactRequest {
            op_id: [0x6d; 16],
            owner_live: Some(live_owner),
            ..CompactRequest::default()
        })
        .expect("the returned run's leftover is judged, not refused");
    assert_eq!(receipt.path, CompactPath::Rebuild);
    assert_eq!(receipt.generation_before, before);
    assert_eq!(receipt.generation_after, before + 1);
    assert!(
        compact_op_status(&path).is_none(),
        "the leftover is settled"
    );
    assert!(!compact_path(&path).exists());
    assert!(!visited_path(&path).exists());
    let final_handles = reopen(&path);
    assert!(!located(&final_handles, dead), "the dead pack is collected");
    clean(&final_handles);
}

/// #49 round 3: a run that returns with a settle residue also returns to its
/// caller. Its record stays as the next run's breadcrumb, but it is a
/// leftover, not an in-flight run: the next call with the production oracle
/// adopts it instead of refusing `Busy` while the owner pid lives.
#[test]
fn a_returned_residue_is_judged_by_the_next_run() {
    let _gate = crate::FORK_GATE.read().unwrap_or_else(|e| e.into_inner());
    let (_temp, handles, path) = create_store();
    let live = filesystem_root(&handles, 1);
    initialize(&handles, 1, live);
    let dead = whole_file(&handles, b"a pack the next run would judge");
    let before = generation(&handles);
    let receipt = handles
        .compact(&CompactRequest {
            op_id: [0x6e; 16],
            owner_pid: Some(std::process::id()),
            owner_pid_start: Some(OWNER_START),
            owner_pid_boot: Some(OWNER_BOOT),
            owner_live: Some(live_owner),
            before_install_hook: Some(stage_stuck_artifact),
            ..CompactRequest::default()
        })
        .expect("the rebuild installs and leaves a residue");
    assert_eq!(receipt.path, CompactPath::Rebuild);
    assert!(
        !receipt.residue.artifacts.is_empty(),
        "the settle reports the stuck artifact: {:?}",
        receipt.residue
    );
    let returned = compact_op_status(&path).expect("the returned residue's record");
    assert!(returned.returned, "the record is unlocked");
    assert_eq!(returned.status(true).state, "unresolved");

    // The recorded leftover is not refused `Busy` while the artifact cannot be
    // removed: the next run adopts it and reports the `Integrity` residue.
    let stuck = stuck_artifact(&path);
    let reopened = reopen(&path);
    let error = reopened
        .compact(&CompactRequest {
            op_id: [0x6f; 16],
            owner_live: Some(live_owner),
            ..CompactRequest::default()
        })
        .unwrap_err();
    assert!(
        matches!(error, HistoryError::Integrity(_)),
        "the returned residue is adopted, not refused Busy: {error:?}"
    );
    assert!(
        compact_op_status(&path).is_some(),
        "the record survives the adopted residue"
    );

    // The artifact removable, the same oracle settles the returned leftover.
    std::fs::remove_dir(&stuck).expect("clear the stuck artifact");
    let receipt = reopen(&path)
        .compact(&CompactRequest {
            op_id: [0x70; 16],
            owner_live: Some(live_owner),
            ..CompactRequest::default()
        })
        .expect("the returned residue is settled");
    // F41-1: the returned residue was an installed `G + 1`, so the settle
    // answers the first run's `Rebuild` report from the record.
    assert_eq!(receipt.path, CompactPath::Rebuild);
    assert_eq!(receipt.generation_before, before);
    assert_eq!(receipt.generation_after, before + 1);
    assert!(receipt.dead_bytes_bound > 0);
    assert_eq!(receipt.dead_bytes_refined, receipt.dead_bytes_bound);
    assert!(compact_op_status(&path).is_none(), "the record settles");
    let final_handles = reopen(&path);
    assert!(
        !located(&final_handles, dead),
        "the first run collected the dead pack"
    );
    clean(&final_handles);
}

/// #711 finding 1: a `none` compaction writes nothing into the live Store's
/// persistent state. The §6.1 closure and the §5.1 admission intent are one
/// write transaction, and the `none` decision rolls it back: no `kept_node`
/// row, no `gc_intent` row and no WAL frame is committed, so the Store file's
/// `(size, mtime, change counter)` is unchanged. The §6.3 visited scratch is
/// written only for a rebuild, so this path creates no temporary file and
/// reports `peakTempBytes` 0 with the `none-path` reason.
#[test]
fn a_none_path_leaves_no_mark_state() {
    let _gate = crate::FORK_GATE.read().unwrap_or_else(|e| e.into_inner());
    let (_temp, handles, path) = create_store();
    let live = filesystem_root(&handles, 1);
    initialize(&handles, 1, live);
    // Close the seeding session first: its close checkpoints the WAL, so the
    // tuple below is the quiesced file the `none` call must leave untouched.
    drop(handles);
    let handles = reopen(&path);
    let before = store_file_tuple(&path);
    assert_eq!(table_count(&path, "kept_node"), 0);
    let receipt = handles.compact(&request(0x75)).unwrap();
    assert_eq!(receipt.path, CompactPath::None);
    assert_eq!(
        receipt.peak_temp_bytes, 0,
        "the none path writes no visited scratch"
    );
    assert!(
        receipt
            .zero_reasons
            .iter()
            .any(|zero| zero.field == "peakTempBytes" && zero.reason == "none-path"),
        "a zero peakTempBytes names its reason: {:?}",
        receipt.zero_reasons
    );
    assert!(
        !visited_path(&path).exists(),
        "the none path leaves no visited scratch"
    );
    assert!(!op_path(&path).exists());
    assert_eq!(
        table_count(&path, "kept_node"),
        0,
        "the rolled-back mark leaves no mark state in the live Store"
    );
    assert_eq!(
        table_count(&path, "gc_intent"),
        0,
        "the rolled-back mark leaves no admission intent"
    );
    assert_eq!(
        store_file_tuple(&path),
        before,
        "the none path commits no write: the Store file is unchanged"
    );
    clean(&reopen(&path));
}

/// D5: a cooperative stop asked after the mark is committed and before the
/// seal answers `Stopped` and releases what the run took through its own
/// session: no admission intent, no `kept_node` closure, no op record and
/// no artifact stay, the generation is unchanged, and the next run
/// rebuilds as if none had run.
#[test]
fn a_stop_before_the_seal_answers_stopped_and_leaves_nothing() {
    let _gate = crate::FORK_GATE.read().unwrap_or_else(|e| e.into_inner());
    let (_temp, handles, path) = create_store();
    let live = filesystem_root(&handles, 1);
    initialize(&handles, 1, live);
    let dead = whole_file(&handles, b"nobody reaches this object either");
    let before = generation(&handles);
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stopped = CompactRequest {
        stop: Some(stop.clone()),
        ..request_at(0x76, CompactFailpoint::StopBeforeSeal)
    };
    assert!(matches!(
        handles.compact(&stopped),
        Err(HistoryError::Stopped)
    ));
    assert!(
        stop.load(std::sync::atomic::Ordering::Acquire),
        "the stop was asked where `BeforeSeal` stops"
    );
    assert!(!op_path(&path).exists(), "the stop leaves no op record");
    assert!(!compact_path(&path).exists());
    assert!(!visited_path(&path).exists());
    assert_eq!(table_count(&path, "gc_intent"), 0, "the intent is released");
    assert_eq!(table_count(&path, "kept_node"), 0, "the closure is cleared");

    let handles = reopen(&path);
    assert_eq!(generation(&handles), before);
    let receipt = handles.compact(&request(0x77)).unwrap();
    assert_eq!(receipt.path, CompactPath::Rebuild);
    assert_eq!(receipt.generation_after, before + 1);
    let reopened = reopen(&path);
    assert!(located(&reopened, live));
    assert!(!located(&reopened, dead));
    clean(&reopened);
}

/// D4: a statement the build's stop watcher interrupts answers `Stopped`
/// (`db_error`, as the build maps every statement's failure); any other
/// failure keeps its own class.
#[test]
fn an_interrupted_statement_is_stopped_and_nothing_else_is() {
    let _gate = crate::FORK_GATE.read().unwrap_or_else(|e| e.into_inner());
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::time::Duration;
    let db_error = layerfs_persistence::internals::db_error;
    let connection = rusqlite::Connection::open_in_memory().unwrap();
    let interrupt = connection.get_interrupt_handle();
    let done = Arc::new(AtomicBool::new(false));
    // the watcher interrupts until the statement returns, however long
    let watcher = {
        let done = done.clone();
        std::thread::spawn(move || {
            while !done.load(Ordering::Acquire) {
                interrupt.interrupt();
                std::thread::sleep(Duration::from_millis(1));
            }
        })
    };
    // bounded: ten million rows take seconds, against an interrupt every
    // millisecond, so a statement no interrupt stops still returns, and
    // its answer fails the test (#373 review F11)
    let long = "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n \
                WHERE i < 10000000) SELECT count(*) FROM n";
    let answered = connection.query_row(long, [], |row| row.get::<_, i64>(0));
    done.store(true, Ordering::Release);
    watcher.join().unwrap();
    let error = answered.unwrap_err();
    assert_eq!(
        error.sqlite_error_code(),
        Some(rusqlite::ErrorCode::OperationInterrupted),
        "{error}"
    );
    assert!(matches!(db_error(error), HistoryError::Stopped));
    let other = (connection.execute("DELETE FROM no_such_table", [])).unwrap_err();
    let answered = db_error(other);
    assert!(!matches!(answered, HistoryError::Stopped), "{answered:?}");
}

/// #711 finding 4: the incomplete op record is an artifact of the recorded
/// set, not an unrecorded staged name: the next run removes it and proceeds.
#[test]
fn an_incomplete_op_record_is_removed_rather_than_refused() {
    let _gate = crate::FORK_GATE.read().unwrap_or_else(|e| e.into_inner());
    let (_temp, handles, path) = create_store();
    let live = filesystem_root(&handles, 1);
    initialize(&handles, 1, live);
    let mut temporary = op_path(&path).as_os_str().to_os_string();
    temporary.push(".tmp");
    let temporary = PathBuf::from(temporary);
    std::fs::write(&temporary, b"version=1\n").unwrap();
    let receipt = handles.compact(&request(0x76)).unwrap();
    assert_eq!(receipt.path, CompactPath::None);
    assert!(!temporary.exists(), "the incomplete record is removed");
    clean(&reopen(&path));
}

/// #52 F52-3: §9 names the whole SQLite artifact set, not just `.compact`.
/// The staged file's `-wal`, `-shm` and `-journal`, the visited scratch's
/// `-journal`, the incomplete op record and every `-mj*` super-journal are
/// created together, and the next run removes all of them and recovers.
#[test]
fn the_whole_artifact_set_is_removed_by_the_next_run() {
    let _gate = crate::FORK_GATE.read().unwrap_or_else(|e| e.into_inner());
    let (_temp, handles, path) = create_store();
    let live = filesystem_root(&handles, 1);
    initialize(&handles, 1, live);
    let before = generation(&handles);
    let mut artifacts = Vec::new();
    for suffix in [
        ".compact",
        ".compact-journal",
        ".compact-wal",
        ".compact-shm",
        ".compact-visited",
        ".compact-visited-journal",
        ".compact-op.tmp",
        ".compact-mj0001",
    ] {
        let mut name = path.as_os_str().to_os_string();
        name.push(suffix);
        artifacts.push(PathBuf::from(name));
    }
    for artifact in &artifacts {
        std::fs::write(artifact, b"a crash left this artifact").unwrap();
    }
    write_op_record(&path, before);
    assert!(
        artifacts.iter().all(|artifact| artifact.exists()),
        "the fixture creates the full artifact set"
    );

    let receipt = handles.compact(&request(0x78)).unwrap();
    assert_eq!(receipt.path, CompactPath::None);
    assert!(
        receipt.residue.artifacts.is_empty(),
        "the settle reports no residue: {:?}",
        receipt.residue
    );
    for artifact in &artifacts {
        assert!(
            !artifact.exists(),
            "{} must be removed by the next run",
            artifact.display()
        );
    }
    assert!(!op_path(&path).exists(), "the op record is settled");

    let recovered = reopen(&path);
    assert_eq!(generation(&recovered), before, "the Store recovered");
    assert!(located(&recovered, live), "the live root still reads");
    clean(&recovered);
}

/// #711 finding 5: §9 judges a leftover by the generation it names. A record at
/// neither `G` nor `G-1` does not describe this Store, so it is refused and
/// nothing it names is deleted.
#[test]
fn a_leftover_record_for_another_generation_is_refused() {
    let _gate = crate::FORK_GATE.read().unwrap_or_else(|e| e.into_inner());
    let (_temp, handles, path) = create_store();
    let live = filesystem_root(&handles, 1);
    initialize(&handles, 1, live);
    let before = generation(&handles);
    let stray = compact_path(&path);
    std::fs::write(&stray, b"a staged file no generation names").unwrap();
    write_op_record(&path, before + 5);
    let error = handles.compact(&request(0x77)).unwrap_err();
    assert!(
        matches!(error, HistoryError::Integrity(_)),
        "a record for another generation is Integrity: {error:?}"
    );
    assert!(
        stray.exists(),
        "a record at another generation deletes nothing it names"
    );
    assert!(
        op_path(&path).exists(),
        "the record stays for its own Store"
    );
}

fn layout_round_trip(layout: SqlitePackLayout) {
    let (_temp, handles, path) = create_with(layout, SqliteAcquisitionSchema::Absent);
    let live = filesystem_root(&handles, 1);
    initialize(&handles, 1, live);

    // The none path: the stored layout opens and a mark-only run leaves it.
    let receipt = handles.compact(&request(26)).unwrap();
    assert_eq!(receipt.path, CompactPath::None);
    let reopened = reopen(&path);
    assert_eq!(reopened.profile().pack_layout, layout);

    // A rebuild collects a wholly dead pack and preserves the layout.
    let dead = whole_file(&reopened, b"a wholly dead pack in a grouped layout");
    let before = generation(&reopened);
    let receipt = reopened.compact(&request(27)).unwrap();
    assert_eq!(receipt.path, CompactPath::Rebuild);
    assert_eq!(receipt.generation_after, before + 1);
    let final_handles = reopen(&path);
    assert_eq!(final_handles.profile().pack_layout, layout);
    assert!(located(&final_handles, live));
    assert!(!located(&final_handles, dead));
    // `pack` holds no payload in the group-row layouts and is summed whole.
    let (totals, sums) = pack_totals_and_sums(&path);
    assert_eq!(totals, sums);
    assert!(totals.0 > 0);
    clean(&final_handles);
}

#[test]
fn group_rows_layout_opens_compacts_and_takes_none() {
    let _gate = crate::FORK_GATE.read().unwrap_or_else(|e| e.into_inner());
    layout_round_trip(SqlitePackLayout::GroupRows);
}

#[test]
fn group_rows_indexed_layout_opens_compacts_and_takes_none() {
    let _gate = crate::FORK_GATE.read().unwrap_or_else(|e| e.into_inner());
    layout_round_trip(SqlitePackLayout::GroupRowsIndexed);
}

#[test]
fn acquisition_layout_opens_compacts_and_clears_working_rows() {
    let _gate = crate::FORK_GATE.read().unwrap_or_else(|e| e.into_inner());
    let (_temp, handles, path) =
        create_with(SqlitePackLayout::GroupRows, SqliteAcquisitionSchema::Tables);
    assert_eq!(
        handles.profile().acquisition,
        SqliteAcquisitionSchema::Tables
    );
    let live = filesystem_root(&handles, 1);
    initialize(&handles, 1, live);
    // Dead-owner init working rows without a live owner are discarded during
    // compaction and do not block the none path.
    let connection = rusqlite::Connection::open(&path).unwrap();
    connection
        .execute(
            "INSERT INTO init_operation(owner_epoch,phase,source_device,source_inode,stack_id,scope) \
             VALUES(1,1,zeroblob(8),zeroblob(8),zeroblob(16),zeroblob(32))",
            [],
        )
        .unwrap();
    drop(connection);
    let reopened_dead = reopen(&path);
    let receipt = reopened_dead.compact(&request(27)).unwrap();
    assert_eq!(receipt.path, CompactPath::None);
    assert_eq!(acquisition_rows(&path), 0, "abandoned init rows cleared");

    // Live working rows on an active session refuse compaction with a working-rows message.
    use layerfs_storage::port::acquisition::{Acquisition as _, Begin};
    handles
        .acquisition
        .begin(&Begin {
            source_device: 1,
            source_inode: 2,
            stack: [0x22; 16],
            scope: ObjectId::from_bytes(&[0x33; 32]).unwrap(),
        })
        .unwrap();
    let error = handles.compact(&request(28)).unwrap_err();
    assert!(
        matches!(error, layerfs_history::HistoryError::BusyWorkingRows(_)),
        "a live acquisition must refuse the compaction: {error:?}"
    );
    assert!(
        error.to_string().contains("working rows"),
        "refusal should name working rows: {error}"
    );

    // Clear the live acquisition row from outside; the none path then leaves the
    // acquisition tables and takes no rebuild.
    let connection = rusqlite::Connection::open(&path).unwrap();
    connection
        .execute("DELETE FROM init_operation", [])
        .unwrap();
    drop(connection);
    let none_handles = reopen(&path);
    let receipt = none_handles.compact(&request(28)).unwrap();
    assert_eq!(receipt.path, CompactPath::None);
    let reopened = reopen(&path);
    assert_eq!(
        reopened.profile().acquisition,
        SqliteAcquisitionSchema::Tables
    );

    // A rebuild clears the working rows and keeps the acquisition tables.
    let dead = whole_file(&reopened, b"a wholly dead pack with acquisition tables");
    let before = generation(&reopened);
    let mut source = crate::fixtures::table_rows(&path);
    let receipt = reopened.compact(&request(29)).unwrap();
    let mut rebuilt = crate::fixtures::table_rows(&path);
    // Only live pack units survive. Init scratch must be empty at rest.
    let old_units = source.remove("pack_unit").unwrap();
    let new_units = rebuilt.remove("pack_unit").unwrap();
    assert!(new_units > 0 && new_units < old_units);
    for table in ["init_operation", "init_entry", "init_host_file"] {
        assert_eq!(source.remove(table), Some(0), "{table}");
        assert_eq!(rebuilt.remove(table), Some(0), "{table}");
    }
    let (_plain, _handles, plain_path) = create_store();
    let plain = crate::fixtures::table_rows(&plain_path);
    assert!(source.keys().eq(plain.keys()), "unexpected source schema");
    assert!(rebuilt.keys().eq(plain.keys()), "unexpected rebuilt schema");
    assert_eq!(receipt.path, CompactPath::Rebuild);
    assert_eq!(receipt.generation_after, before + 1);
    let final_handles = reopen(&path);
    assert_eq!(
        final_handles.profile().acquisition,
        SqliteAcquisitionSchema::Tables
    );
    assert!(located(&final_handles, live));
    assert!(!located(&final_handles, dead));
    assert_eq!(acquisition_rows(&path), 0, "working rows are cleared");
    clean(&final_handles);
}

/// §6.3: the mark writes the visited set into `<store>.compact-visited`, one
/// row per reached object, and the retained packs are exactly those rows'
/// packs.
#[test]
fn the_mark_writes_its_visited_set_into_the_scratch_table() {
    let _gate = crate::FORK_GATE.read().unwrap_or_else(|e| e.into_inner());
    let (_temp, handles, path) = create_store();
    let live = filesystem_root(&handles, 1);
    initialize(&handles, 1, live);
    let dead = whole_file(&handles, b"reached by no retained root");
    let scratch = visited_path(&path);
    let mark = handles.history.mark_with_scratch(&scratch).unwrap();
    assert!(scratch.exists(), "the mark writes the temp-file table");
    let connection =
        rusqlite::Connection::open_with_flags(&scratch, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .unwrap();
    let rows: i64 = connection
        .query_row("SELECT count(*) FROM visited", [], |row| row.get(0))
        .unwrap();
    assert_eq!(
        u64::try_from(rows).unwrap(),
        mark.objects().len() as u64,
        "one row per reached object"
    );
    let packs: i64 = connection
        .query_row("SELECT count(*) FROM live_pack", [], |row| row.get(0))
        .unwrap();
    assert_eq!(
        u64::try_from(packs).unwrap(),
        mark.objects().packs().len() as u64,
        "one row per retained pack"
    );
    let (visited_packs, unlisted): (i64, i64) = connection
        .query_row(
            "SELECT count(DISTINCT pack_id),\
                    count(*) FILTER (WHERE pack_id NOT IN (SELECT pack_id FROM live_pack)) \
               FROM visited",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(
        visited_packs, packs,
        "every retained pack holds a visited row"
    );
    assert_eq!(unlisted, 0, "every visited row's pack is retained");
    // A row is the object's whole locator, as the Store holds it: the build
    // writes the kept locators from this table.
    connection
        .execute(
            "ATTACH DATABASE ?1 AS store",
            rusqlite::params![path.to_str().unwrap()],
        )
        .unwrap();
    let same: i64 = connection
        .query_row(
            "SELECT count(*) FROM visited v JOIN store.object_location l \
ON l.object_id=v.object_id AND l.role=v.role AND l.canonical_length=v.canonical_length \
AND l.pack_id=v.pack_id AND l.group_number=v.group_number \
AND l.record_number=v.record_number",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(same, rows, "every visited row is the Store's locator");
    connection.execute_batch("DETACH DATABASE store").unwrap();
    let present: i64 = connection
        .query_row(
            "SELECT count(*) FROM visited WHERE object_id=?1",
            rusqlite::params![live.as_bytes().as_slice()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(present, 1, "the reached root has a row");
    let absent: i64 = connection
        .query_row(
            "SELECT count(*) FROM visited WHERE object_id=?1",
            rusqlite::params![dead.as_bytes().as_slice()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(absent, 0, "a dead object is not in the visited set");
    for suffix in ["-journal", "-wal", "-shm"] {
        let mut sidecar = scratch.as_os_str().to_os_string();
        sidecar.push(suffix);
        assert!(
            !PathBuf::from(sidecar).exists(),
            "the table leaves no journal sidecar"
        );
    }
    drop(connection);
    std::fs::remove_file(&scratch).unwrap();
}

/// #776 S2: a seal refused because another connection keeps the sidecars is a
/// definite failure, and its cleanup (the intent and `kept_node` delete, the
/// op record) is a write to the live Store. The run holds Store X and its
/// writer lane through seal and cleanup, so a writer queued on the directory
/// lane gets it only once that cleanup has committed. The competitor starts
/// before `compact` (startup rendezvous), yields while polling directory
/// `LockExclusiveNonblock` (bounded iterations, no sleep and no clock
/// deadline) until `compact` holds the lane, then blocks in `LockExclusive`
/// on the directory flock itself. The instant that blocking flock returns
/// it takes SQLite `BEGIN IMMEDIATE` with `Duration::ZERO` and checks
/// `intents`, `kept_node` and the op record while still holding the lane;
/// if lane release preceded cleanup, either its `BEGIN IMMEDIATE` meets
/// cleanup's write lock or cleanup's meets ours and cannot delete the rows.
#[test]
fn a_refused_seal_cleans_up_under_the_writer_lane() {
    let _gate = crate::FORK_GATE.read().unwrap_or_else(|e| e.into_inner());
    use nix::fcntl::{Flock, FlockArg};
    use std::sync::mpsc;

    let (_temp, handles, path) = create_store();
    let live = filesystem_root(&handles, 1);
    initialize(&handles, 1, live);
    let _dead = whole_file(&handles, b"a pack the rebuild would collect");
    // An in-process connection keeps `-wal` and `-shm` past the seal's close.
    let held = rusqlite::Connection::open(&path).unwrap();
    let _: i64 = held
        .query_row("SELECT count(*) FROM pack", [], |row| row.get(0))
        .unwrap();

    let directory = path.parent().unwrap().to_path_buf();
    let store = path.clone();
    let (started_tx, started_rx) = mpsc::channel::<()>();
    let competitor = std::thread::spawn(move || -> Result<(i64, i64, bool), String> {
        let queued = std::fs::File::open(&directory).unwrap();
        started_tx.send(()).unwrap();
        let mut saw_lane_held = false;
        for _ in 0..2_000_000 {
            match Flock::lock(
                std::fs::File::open(&directory).unwrap(),
                FlockArg::LockExclusiveNonblock,
            ) {
                Ok(free) => {
                    drop(free);
                    std::thread::yield_now();
                }
                Err(_) => {
                    saw_lane_held = true;
                    break;
                }
            }
        }
        if !saw_lane_held {
            return Err(
                "directory lane was never observed held before compact finished".to_owned(),
            );
        }
        let lane =
            Flock::lock(queued, FlockArg::LockExclusive).map_err(|(_, errno)| errno.to_string())?;
        let conn = rusqlite::Connection::open(&store).map_err(|e| e.to_string())?;
        conn.busy_timeout(std::time::Duration::ZERO)
            .map_err(|e| e.to_string())?;
        conn.execute_batch("BEGIN IMMEDIATE")
            .map_err(|e| format!("lane granted before cleanup released SQLite write lock: {e}"))?;
        let read = (|| -> rusqlite::Result<(i64, i64, bool)> {
            let intents: i64 = conn.query_row(
                "SELECT count(*) FROM gc_intent WHERE op_id = ?1",
                [[48u8; 16].to_vec()],
                |row| row.get(0),
            )?;
            let kept: i64 =
                conn.query_row("SELECT count(*) FROM kept_node", [], |row| row.get(0))?;
            Ok((intents, kept, op_path(&store).exists()))
        })();
        let _ = conn.execute_batch("ROLLBACK");
        drop(conn);
        drop(lane);
        read.map_err(|e| e.to_string())
    });
    started_rx.recv().expect("competitor thread started");

    let error = handles.compact(&request(48)).unwrap_err();
    assert!(
        matches!(
            error,
            HistoryError::Conflict("Store sidecar remains after seal")
        ),
        "{error:?}"
    );
    let (next_writer_intents, next_writer_kept, next_writer_op_left) = competitor
        .join()
        .expect("next writer thread did not panic")
        .expect("next writer inspected cleanup under the acquired lane");
    assert_eq!(
        (next_writer_intents, next_writer_kept, next_writer_op_left),
        (0, 0, false),
        "next writer acquiring the lane found cleanup already complete"
    );
    let intents: i64 = held
        .query_row(
            "SELECT count(*) FROM gc_intent WHERE op_id = ?1",
            [[48u8; 16].to_vec()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(intents, 0, "the definite failure released its intent");
    assert!(!op_path(&path).exists(), "and removed its op record");
    let kept: i64 = held
        .query_row("SELECT count(*) FROM kept_node", [], |row| row.get(0))
        .unwrap();
    assert_eq!(kept, 0, "the definite failure cleared its kept_node rows");
    drop(held);
    drop(reopen(&path));
}

fn compact_object_bytes(handles: &SqliteHandles, id: ObjectId) -> Vec<u8> {
    let storage = Storage::new(handles.storage.clone()).unwrap();
    storage
        .reader()
        .unwrap()
        .read_objects(&[id])
        .unwrap()
        .into_iter()
        .next()
        .expect("one object")
}

/// Legacy SQL `gc_op` row on a format-5 Store (layerfs-project#471 PR-6a):
/// ordinary open/read and current upgrade leave it untouched; compaction
/// refuses `Busy` before deleting abandoned Init rows, preserving the row,
/// heads, totals and abandoned working rows; deleting it unblocks compaction.
#[test]
fn a_legacy_gc_op_row_refuses_compact_and_survives_open_and_upgrade() {
    let _gate = crate::FORK_GATE.read().unwrap_or_else(|e| e.into_inner());
    use layerfs_persistence::upgrade::{upgrade_sqlite, UpgradeOutcome, UpgradeRequest};
    use std::sync::atomic::AtomicBool;

    let temp = Temp::new("sqlite-compact-gc-op-blocker");
    let path = temp.join("store.sqlite");
    let config = PersistenceConfig::sqlite(path.clone())
        .with_sqlite_profile(SqlitePersistenceProfile::Normal)
        .with_sqlite_acquisition(SqliteAcquisitionSchema::Tables);
    let handles = SqliteHandles::create(
        config.clone(),
        StoragePolicy::frozen_default(),
        &HistoryCatalogConfig {
            binding_key: BINDING.to_vec(),
            cursor_key: [71; 32],
            incarnation: 7,
        },
    )
    .unwrap();
    let live = filesystem_root(&handles, 1);
    let stack = initialize(&handles, 1, live);
    let live_bytes = compact_object_bytes(&handles, live);
    let _dead = whole_file(&handles, b"dead");

    // Abandoned Init row from a dead epoch: a normal compact would discard it.
    {
        let connection = rusqlite::Connection::open(&path).unwrap();
        connection
            .execute(
                "INSERT INTO init_operation(owner_epoch,phase,source_device,source_inode,stack_id,scope) \
                 VALUES(999,1,zeroblob(8),zeroblob(8),zeroblob(16),zeroblob(32))",
                [],
            )
            .unwrap();
        let uv: i64 = connection
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        assert!((96..=104).contains(&uv), "format 5 user_version: {uv}");
        drop(connection);
    }
    assert_eq!(table_count(&path, "init_operation"), 1);
    let before = generation(&handles);
    let heads_before = layerfs_persistence::read_heads(&path).unwrap();
    let totals_before = pack_totals_and_sums(&path);
    drop(handles);

    let gc_op_row = |path: &Path| -> (i64, String, i64) {
        let connection =
            rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
                .unwrap();
        connection
            .query_row(
                "SELECT generation,phase,started_ms FROM gc_op WHERE id=1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap()
    };

    {
        let connection = rusqlite::Connection::open(&path).unwrap();
        connection
            .execute(
                "INSERT INTO gc_op(id,generation,phase,started_ms) VALUES(1,?1,'build',1)",
                rusqlite::params![i64::try_from(before).unwrap()],
            )
            .unwrap();
        drop(connection);
    }
    assert_eq!(table_count(&path, "gc_op"), 1);

    // Ordinary open/read preserves the row.
    let read_only = SqliteHandles::open_read_only(config.clone(), BINDING, [71; 32]).unwrap();
    assert_eq!(generation(&read_only), before);
    assert!(read_only.history.layer_stack(stack.id).unwrap().is_some());
    drop(read_only);
    let open_rw = SqliteHandles::open_writable(config.clone(), BINDING, [71; 32]).unwrap();
    assert_eq!(table_count(&path, "gc_op"), 1);
    assert_eq!(
        gc_op_row(&path),
        (i64::try_from(before).unwrap(), "build".to_owned(), 1)
    );

    // compact refuses Busy before touching abandoned Init rows, heads or totals.
    let error = open_rw.compact(&request(0xb1)).unwrap_err();
    assert!(
        matches!(error, HistoryError::Busy),
        "expected Busy, got {error:?}"
    );
    assert_eq!(table_count(&path, "gc_op"), 1, "gc_op row preserved");
    assert_eq!(
        gc_op_row(&path),
        (i64::try_from(before).unwrap(), "build".to_owned(), 1)
    );
    assert_eq!(
        table_count(&path, "init_operation"),
        1,
        "abandoned Init rows preserved by preflight Busy"
    );
    assert_eq!(
        layerfs_persistence::read_heads(&path).unwrap(),
        heads_before,
        "heads unchanged"
    );
    assert_eq!(
        pack_totals_and_sums(&path),
        totals_before,
        "totals unchanged"
    );
    assert!(!op_path(&path).exists(), "no marker written on Busy");
    assert!(
        artifacts::rebuild_entries(&path).is_empty(),
        "no new scratch on Busy"
    );
    {
        let check = SqliteHandles::open_writable(config.clone(), BINDING, [71; 32]).unwrap();
        assert_eq!(generation(&check), before);
        assert!(located(&check, live), "live root still readable at G");
        drop(check);
    }

    // Current format upgrade leaves the `gc_op` row untouched.
    let cancel = AtomicBool::new(false);
    let report = upgrade_sqlite(
        &path,
        &UpgradeRequest {
            cancel: &cancel,
            failpoint: None,
        },
        &mut |_| {},
    )
    .expect("upgrade_sqlite on current Store");
    assert_eq!(report.outcome, UpgradeOutcome::Current);
    assert_eq!(table_count(&path, "gc_op"), 1);
    assert_eq!(
        gc_op_row(&path),
        (i64::try_from(before).unwrap(), "build".to_owned(), 1)
    );

    // Removing the row unblocks compaction: abandoned rows cleaned and rebuild runs.
    {
        let connection = rusqlite::Connection::open(&path).unwrap();
        connection
            .execute("DELETE FROM gc_op WHERE id=1", [])
            .unwrap();
        drop(connection);
    }
    let compact_handles = SqliteHandles::open_writable(config, BINDING, [71; 32]).unwrap();
    let receipt = compact_handles.compact(&request(0xb2)).unwrap();
    assert_eq!(receipt.path, CompactPath::Rebuild);
    assert_eq!(receipt.generation_before, before);
    assert_eq!(receipt.generation_after, before + 1);
    assert!(receipt.residue.artifacts.is_empty());
    assert_eq!(table_count(&path, "gc_op"), 0);
    assert_eq!(
        table_count(&path, "init_operation"),
        0,
        "abandoned Init rows now cleaned"
    );
    assert!(artifacts::rebuild_entries(&path).is_empty());
    assert!(!op_path(&path).exists());
    let final_handles = SqliteHandles::open_writable(
        PersistenceConfig::sqlite(path.clone())
            .with_sqlite_profile(SqlitePersistenceProfile::Normal)
            .with_sqlite_acquisition(SqliteAcquisitionSchema::Tables),
        BINDING,
        [71; 32],
    )
    .unwrap();
    assert!(located(&final_handles, live));
    assert_eq!(compact_object_bytes(&final_handles, live), live_bytes);
    assert!(final_handles
        .history
        .layer_stack(stack.id)
        .unwrap()
        .is_some());
    clean(&final_handles);
}

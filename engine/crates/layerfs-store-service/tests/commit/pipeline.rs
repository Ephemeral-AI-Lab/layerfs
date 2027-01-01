//! The product Commit builds on one thread and saves on another
//! (`store/pipeline.rs`). It must give the roots and stored bytes the same
//! constructor gives on one thread, and the first failure must end both
//! sides: a refused object stops the producer, a failed construction
//! abandons the Save, and nothing is published either way.
//!
//! The failures are real Store refusals: from the start of the `construct`
//! phase a second connection holds the Store's write lock, so the next
//! write fails `Busy` with no busy handler.
//!
//! The construct pool belongs to the Store, not to the Commit
//! (layerfs-project#391): sequential Commits keep one thread, concurrent
//! Workspaces overlap up to the pool ceiling without head-of-line blocking,
//! past a refused Commit, and the pool joins when the Store drops.
use crate::installed;
use crate::support;

use layerfs_content::{filesystem::PathName, ContentError, FinalizedConsumer};
use layerfs_history::{BranchId, CommitOutcome, HistoryName, LayerStackId, WorkspaceId};
use layerfs_protocol::sdk::SdkValue;
use layerfs_store_service::telemetry::{mark_phases, Recording};
use layerfs_store_service::{
    store::{
        BindRequest, BoundWorkspace, CommitError, CommitFailure, CommitOptions, CommitPhase,
        CommitSuccess,
    },
    workspace::commit::digests::StoreDigests,
};
use layerfs_vfs::{CapturedNamespace, Operation, Outcome, Position, Time};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    sync::{Barrier, Once},
};

const MIB: usize = 1024 * 1024;

/// Stores live below Cargo's target tmp: a Linux build container's `/tmp`
/// is overlayfs, which a SQLite Store refuses.
fn tmp() {
    static SET: Once = Once::new();
    SET.call_once(|| std::env::set_var("TMPDIR", env!("CARGO_TARGET_TMPDIR")));
}

fn random(len: usize, mut seed: u64) -> Vec<u8> {
    let mut out = vec![0u8; len];
    for word in out.chunks_mut(8) {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        word.copy_from_slice(&seed.to_le_bytes()[..word.len()]);
    }
    out
}

fn base(source: &std::path::Path) -> usize {
    std::fs::write(source.join("keep.bin"), random(MIB, 7)).unwrap();
    std::fs::write(source.join("small.txt"), b"small base file\n").unwrap();
    2
}

fn bind(fixture: &support::Fixture, id: u8) -> BoundWorkspace {
    fixture
        .service
        .store
        .bind(
            fixture.owner.client(),
            BindRequest {
                workspace: WorkspaceId::from_authority([id; 32]).unwrap(),
                branch: BranchId::named(
                    LayerStackId::from_authority([23; 16]),
                    &HistoryName::new("lane").unwrap(),
                ),
            },
        )
        .unwrap()
        .workspace
}

/// Creates each named file at the root, or overwrites it from `at`, in
/// 128 KiB writes as the kernel sends them.
fn write(workspace: &BoundWorkspace, files: &[(&str, u64, &[u8])]) {
    let operation = workspace.operation().unwrap();
    let route = operation.workspace().route();
    let source = operation
        .overlay()
        .acquire_base_source(route, 9001)
        .unwrap();
    let view = operation.workspace().view_for_source(source).unwrap();
    let apply = |op: Operation| {
        let applied = operation
            .workspace()
            .mutate(
                operation.overlay(),
                operation.ports(),
                &view,
                op,
                Time {
                    seconds: 123,
                    nanoseconds: 0,
                },
            )
            .unwrap();
        let Outcome::Applied { publication, stat } = applied else {
            panic!("Workspace mutation: {applied:?}");
        };
        operation.overlay().reply_attempted(publication).unwrap();
        stat
    };
    for (name, at, bytes) in files {
        let name = PathName::new(name).unwrap();
        let serial = match view.lookup(operation.overlay(), view.root_serial(), &name) {
            Ok(found) => found.serial,
            Err(_) => {
                apply(Operation::Create {
                    parent: view.root_serial(),
                    name,
                    mode: 0o644,
                })
                .expect("created")
                .serial
            }
        };
        for (index, piece) in bytes.chunks(128 * 1024).enumerate() {
            apply(Operation::Write {
                serial,
                position: Position::At(at + (index * 128 * 1024) as u64),
                data: piece.to_vec().into(),
            });
        }
    }
    drop(view);
    operation
        .overlay()
        .release_base_source(route, source)
        .unwrap();
}

fn options() -> CommitOptions {
    CommitOptions {
        caller: None,
        force: false,
        message: Some("pipeline".into()),
        expected: None,
        writeback: false,
    }
}

/// The same captured constructor on the calling thread, writing straight
/// into the Save, through the caller-constructor driver.
fn single_thread(fixture: &support::Fixture, workspace: &BoundWorkspace) -> CommitSuccess {
    let store = &fixture.service.store;
    let operation = workspace.operation().unwrap();
    let route = operation.workspace().route();
    let owners = Cell::new(None);
    let committed = workspace
        .commit(|save, capture, _| {
            let request = capture.generation.number() as u64;
            let reader = operation
                .overlay()
                .acquire_captured_reader(route, capture, request)
                .map_err(CommitError::Owner)?;
            let owner = operation
                .overlay()
                .acquire_operation(route, request)
                .map_err(CommitError::Owner)?;
            owners.set(Some((reader, owner)));
            let policy = store.policy().construction();
            let digests = StoreDigests(store.history());
            let mut sink = save.sink();
            let scratch = store.commit_notes_scratch();
            let namespace_notes = Box::new(scratch.begin(4 * 1024 * 1024));
            let file_scratch = scratch.clone();
            let file_notes = move |_serial: u64| -> Box<dyn layerfs_content::IndexedEditBacking> {
                Box::new(file_scratch.begin(4 * 1024 * 1024))
            };
            let attempt = CapturedNamespace::new(
                operation.workspace(),
                operation.overlay(),
                reader,
                owner,
                namespace_notes,
                &file_notes,
            )
            .with_digests(&digests)
            .construct_untimed(
                policy,
                &policy.capacities(),
                save,
                &mut sink as &mut dyn FinalizedConsumer,
            );
            Ok(attempt.result.expect("single-thread construction").root)
        })
        .unwrap_or_else(|failure| panic!("single-thread Commit: {failure:?}"));
    let (reader, owner) = owners.take().expect("owners acquired");
    operation
        .overlay()
        .release_captured_reader(route, reader)
        .unwrap();
    operation.overlay().release_operation(route, owner).unwrap();
    committed
}

fn root(committed: &CommitSuccess) -> [u8; 32] {
    match &committed.history {
        Some(CommitOutcome::Committed { record, .. }) => record.root.to_bytes(),
        other => panic!("not committed: {other:?}"),
    }
}

#[test]
fn pipelined_commit_matches_single_thread() {
    tmp();
    let host = installed::Fixture::built("pipe-base", base);
    let path = host.config.path.clone();
    let ours = support::Fixture::open(installed::Fixture::cloned("pipe-ours", &path, 2));
    let theirs = support::Fixture::open(installed::Fixture::cloned("pipe-theirs", &path, 2));
    for fixture in [&ours, &theirs] {
        fixture.fork("lane");
    }
    let (piped, single) = (bind(&ours, 41), bind(&theirs, 41));
    // Large: a new 12 MiB file (many Save waves, a full queue) and an edit
    // of the base file; then small: a few small files.
    let big = random(12 * MIB, 11);
    let edit = random(64 * 1024, 13);
    let large: &[(&str, u64, &[u8])] = &[("big.bin", 0, &big), ("keep.bin", 4096, &edit)];
    let small: &[(&str, u64, &[u8])] = &[
        ("a.txt", 0, b"alpha\n"),
        ("b.txt", 0, b"beta\n"),
        ("small.txt", 0, b"changed\n"),
    ];
    for changes in [large, small] {
        write(&piped, changes);
        write(&single, changes);
        let ours = piped.commit_captured(&options()).unwrap();
        let theirs = single_thread(&theirs, &single);
        assert_eq!(root(&ours), root(&theirs));
        assert_eq!(ours.saved.inserted, theirs.saved.inserted);
        assert_eq!(ours.saved.canonical_bytes, theirs.saved.canonical_bytes);
        assert_eq!(ours.saved.stored_bytes, theirs.saved.stored_bytes);
        assert_eq!(ours.saved.packs, theirs.saved.packs);
    }
    for (workspace, fixture) in [(piped, ours), (single, theirs)] {
        workspace.close().unwrap();
        fixture.cleanup();
    }
    host.cleanup();
}

/// The receipt holds both threads' hand-over walls and the Save's stage
/// walls (#343): observations beside the result, never part of it.
#[test]
fn a_pipelined_commit_reports_its_handoff_and_save_stage_walls() {
    tmp();
    let fixture = support::Fixture::new("pipe-profile", base);
    fixture.fork("lane");
    let workspace = bind(&fixture, 44);
    write(&workspace, &[("big.bin", 0, &random(4 * MIB, 23))]);
    let committed = workspace.commit_captured(&options()).unwrap();
    let namespace = committed.namespace.as_ref().expect("constructor ran");
    assert!(
        namespace.work.expect("producer work").file_chunk_ns > 0,
        "a chunked file reads whole-file runs"
    );
    let handoff = namespace.handoff;
    let save = committed.save.as_ref().expect("the Save ran");
    println!(
        "PIPELINE_PROFILE handoff={handoff:?} stages={:?}",
        save.stages
    );
    assert!(handoff.accept_ns > 0 && handoff.wait_ns > 0, "{handoff:?}");
    for stage in save.stages {
        assert!(stage.calls == 0 || stage.wall_ns > 0, "{stage:?}");
    }
    workspace.close().unwrap();
    fixture.cleanup();
}

/// The producer's tree has nodes for every changed file. However many there
/// are, the phases after `construct` are still recorded
/// (layerfs-project#343).
#[test]
fn many_files_leave_room_for_the_later_phases() {
    tmp();
    let fixture = support::Fixture::new("pipe-many-files", base);
    fixture.fork("lane");
    let workspace = bind(&fixture, 44);
    let names: Vec<String> = (0..1_200).map(|n| format!("f{n:04}")).collect();
    let files: Vec<_> = (names.iter())
        .map(|name| (name.as_str(), 0, name.as_bytes()))
        .collect();
    write(&workspace, &files);
    let recording = Recording::start();
    workspace.commit_captured(&options()).unwrap();
    let reports = recording.finish();
    let commit = (reports.iter())
        .filter_map(|report| report.root())
        .find(|root| root.name() == "commit")
        .expect("the Commit's tree");
    let phases: Vec<_> = commit.children().iter().map(|node| node.name()).collect();
    for phase in ["construct", "validate", "publish", "install"] {
        assert!(phases.contains(&phase), "no {phase} in {phases:?}");
    }
    workspace.close().unwrap();
    fixture.cleanup();
}

/// From the start of `construct` a second connection holds the Store's
/// write lock; the guard ends it.
struct Locked {
    connection: Rc<rusqlite::Connection>,
    _recording: Recording,
}
impl Locked {
    fn at_construct(path: &std::path::Path) -> Self {
        let connection = Rc::new(rusqlite::Connection::open(path).unwrap());
        let recording = Recording::start();
        let held = connection.clone();
        mark_phases(Some(Box::new(move |name, end| {
            if name == "construct" && !end {
                held.execute_batch("BEGIN EXCLUSIVE").unwrap();
            }
        })));
        Self {
            connection,
            _recording: recording,
        }
    }
}
impl Drop for Locked {
    fn drop(&mut self) {
        mark_phases(None);
        let _ = self.connection.execute_batch("ROLLBACK");
    }
}

fn head(fixture: &support::Fixture) -> Option<layerfs_history::CommitId> {
    fixture
        .service
        .store
        .history()
        .branch_snapshot(BranchId::named(
            LayerStackId::from_authority([23; 16]),
            &HistoryName::new("lane").unwrap(),
        ))
        .unwrap()
        .unwrap()
        .branch
        .head_commit
}

fn failed(fixture: &support::Fixture, workspace: &BoundWorkspace) -> Box<CommitFailure> {
    let before = head(fixture);
    let failure = {
        let _locked = Locked::at_construct(&fixture.host.config.path);
        workspace
            .commit_captured(&options())
            .expect_err("Commit under a held write lock")
    };
    assert_eq!(failure.phase, CommitPhase::Construct, "{failure:?}");
    assert!(failure.published.is_none(), "{failure:?}");
    assert!(failure.saved.is_none(), "the Save never finished");
    assert_eq!(head(fixture), before, "nothing published");
    failure
}

#[test]
fn save_failure_stops_the_producer() {
    tmp();
    let fixture = support::Fixture::new("pipe-save-fails", base);
    fixture.fork("lane");
    let workspace = bind(&fixture, 42);
    // Far more than one Save wave: the first wave's write is refused while
    // the producer is still inside the file.
    let big = random(32 * MIB, 17);
    write(&workspace, &[("big.bin", 0, &big)]);
    let failure = failed(&fixture, &workspace);
    // The Save's refusal is the first cause; the producer only saw its
    // hand-over refused and stopped inside the file.
    let CommitError::Construction { original, storage } = &failure.error else {
        panic!("not a Save failure: {failure:?}");
    };
    assert!(!storage.is_unknown_outcome(), "{storage:?}");
    assert!(
        matches!(
            original.as_ref(),
            CommitError::Content {
                error: ContentError::OutputRejected,
                ..
            }
        ),
        "{original:?}"
    );
    let namespace = failure.namespace.as_ref().expect("constructor ran");
    let work = namespace.work.expect("producer work");
    assert_eq!(work.files_constructed, 0, "stopped inside the file");
    fixture.cleanup();
}

#[test]
fn construction_failure_abandons_the_save() {
    tmp();
    let fixture = support::Fixture::new("pipe-construct-fails", base);
    fixture.fork("lane");
    let workspace = bind(&fixture, 43);
    // Less than one Save wave stays in the Save's pending batch; the
    // producer's own write, the new chunked file's digest, is the first one
    // refused.
    let chunked = random(MIB, 19);
    write(
        &workspace,
        &[("a.txt", 0, b"alpha\n"), ("c.bin", 0, &chunked)],
    );
    let failure = failed(&fixture, &workspace);
    // The producer's own first cause, kept as the product type it is: a
    // definite pre-effect refusal is `History(Busy)`, never a Workspace
    // service wrapper read as an unknown outcome (#647).
    assert!(
        matches!(
            failure.error,
            CommitError::History(layerfs_history::HistoryError::Busy)
        ),
        "not the producer's own refusal: {:?}",
        failure.error
    );
    assert!(
        !failure.error.uncertain(),
        "a refusal made before any effect is not unknown: {:?}",
        failure.error
    );
    fixture.cleanup();
}

/// The rounds of [`reused`], the one before which a Commit is refused, and
/// how many of them run on one Workspace before it is closed and another is
/// bound.
const ROUNDS: usize = 20;
const REFUSED: usize = 7;
const REBIND_EVERY: usize = 4;

/// What a sequence of Commits has done on its Store when it tells `see`.
#[derive(Clone, Copy, Debug)]
enum Stage {
    /// Nothing was constructed yet: a read-only Store, or `UpToDate` Commits.
    Nothing,
    /// Sequential Commits constructed on the Store; a refused one counts.
    Sequential,
    /// Eight concurrent Workspaces constructed on the Store.
    Concurrent,
    /// The Store is dropped.
    Dropped,
}

/// Many sequential Commits of one Store construct on its pool, across
/// Workspaces bound again after others closed: every Commit publishes the root
/// the one-thread constructor gives, and a Commit refused in its construction
/// leaves the next one untouched.
#[test]
fn commits_of_one_store_publish_the_one_thread_roots_past_a_refused_one() {
    reused(|_| {});
}

/// Eight Workspaces of one Store Commit at once (more than the pool cap of 4):
/// up to four construct in parallel, the rest wait in FIFO order, no Commit
/// waits on itself, and all eight publish, merged over the ones before.
#[test]
fn concurrent_commits_of_one_store_all_publish_through_pool() {
    concurrent(|_| {});
}

/// While a large Commit is mid-construction on one pool thread (paused at its
/// first wave publish while its producer is still filling the pipe), a small
/// Commit on another Workspace constructs on another pool thread and publishes
/// to completion. A single-thread worker deadlocks here.
#[test]
fn concurrent_small_commit_finishes_while_large_commit_constructs() {
    use layerfs_content::ObjectId;
    use layerfs_persistence::{SqliteHandles, SqlitePersistenceProfile};
    use layerfs_storage::{
        location::{InodeValueRow, LocatedObject, SignatureRow},
        port::{
            AcquiredPackRead, PackPersistence, PackReadPlan, PersistedPack, PersistedPackRead,
            PersistenceError, Publication, Published, PublishedPack, Reserve, Reserved,
        },
        ReservationBlocks, Storage, StoragePolicy,
    };
    use layerfs_store_service::{
        store::{ReaderFactory, Store, StoreReader},
        Owner, OwnerConfig,
    };
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Condvar, Mutex,
    };
    use std::thread::{self, ThreadId};
    use std::time::{Duration, Instant};

    struct Gate {
        large_thread: Mutex<Option<ThreadId>>,
        paused: AtomicBool,
        state: Mutex<(bool, bool)>, // (large_paused, small_done)
        wake: Condvar,
    }

    struct PauseFirstPublish {
        inner: Arc<dyn PackPersistence>,
        gate: Arc<Gate>,
    }

    impl PackPersistence for PauseFirstPublish {
        fn policy(&self) -> Result<StoragePolicy, PersistenceError> {
            self.inner.policy()
        }
        fn locate(
            &self,
            ids: &[ObjectId],
            out: &mut Vec<LocatedObject>,
        ) -> Result<(), PersistenceError> {
            self.inner.locate(ids, out)
        }
        fn read_packs(
            &self,
            ids: &[i64],
            out: &mut Vec<PersistedPack>,
        ) -> Result<(), PersistenceError> {
            self.inner.read_packs(ids, out)
        }
        fn read_pack_selection(
            &self,
            id: i64,
            plan: &mut dyn PackReadPlan,
        ) -> Result<PersistedPackRead, PersistenceError> {
            self.inner.read_pack_selection(id, plan)
        }
        fn read_scoped_pack(
            &self,
            id: i64,
            plan: &mut dyn PackReadPlan,
        ) -> Result<AcquiredPackRead, PersistenceError> {
            self.inner.read_scoped_pack(id, plan)
        }
        fn inode_values(
            &self,
            ordinals: &[u32],
            out: &mut Vec<InodeValueRow>,
        ) -> Result<(), PersistenceError> {
            self.inner.inode_values(ordinals, out)
        }
        fn signatures(&self, out: &mut Vec<SignatureRow>) -> Result<(), PersistenceError> {
            self.inner.signatures(out)
        }
        fn reserve(&self, request: Reserve) -> Result<Reserved, PersistenceError> {
            self.inner.reserve(request)
        }
        fn publication_pack_cost(
            &self,
            pack: &PublishedPack,
        ) -> Result<(usize, u64), PersistenceError> {
            self.inner.publication_pack_cost(pack)
        }
        fn publish(&self, batch: &Publication) -> Result<Published, PersistenceError> {
            let is_large = *self.gate.large_thread.lock().unwrap() == Some(thread::current().id());
            if is_large && !self.gate.paused.swap(true, Ordering::SeqCst) {
                let mut state = self.gate.state.lock().unwrap();
                state.0 = true;
                self.gate.wake.notify_all();
                let deadline = Instant::now() + Duration::from_secs(30);
                while !state.1 {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    assert!(
                        !remaining.is_zero(),
                        "small Commit did not finish while large Commit was mid-construction"
                    );
                    let (next, _) = self.gate.wake.wait_timeout(state, remaining).unwrap();
                    state = next;
                }
            }
            self.inner.publish(batch)
        }
    }

    tmp();
    let seed = support::Fixture::new("pipe-parallel", base);
    seed.fork("lane");
    let host = seed.close();
    assert_eq!(host.config.sqlite_profile, SqlitePersistenceProfile::Normal);

    let handles =
        SqliteHandles::open_writable(host.config.clone(), installed::BINDING, installed::CURSOR)
            .unwrap();
    let gate = Arc::new(Gate {
        large_thread: Mutex::new(None),
        paused: AtomicBool::new(false),
        state: Mutex::new((false, false)),
        wake: Condvar::new(),
    });
    let writer: Arc<dyn PackPersistence> = Arc::new(PauseFirstPublish {
        inner: handles.storage,
        gate: Arc::clone(&gate),
    });
    let read_config = host.config.clone();
    let make_reader = move || -> StoreReader {
        let ro = SqliteHandles::open_read_only(
            read_config.clone(),
            installed::BINDING,
            installed::CURSOR,
        )
        .unwrap();
        StoreReader::new(Storage::new(ro.storage).unwrap(), Arc::new(ro.history))
    };
    let control = make_reader();
    let factory: ReaderFactory = Arc::new(move |_| Ok(make_reader()));
    let owner_cfg = OwnerConfig::default();
    let store = Arc::new(
        Store::new(
            writer,
            Arc::new(handles.history),
            control,
            factory,
            64 * 1024,
            ReservationBlocks::default(),
            owner_cfg.namespaces,
        )
        .unwrap(),
    );
    store.set_merge_scratch(layerfs_persistence::MergeScratch::local(
        host.directory.clone(),
    ));
    let owner = Owner::start(
        &host.directory.join("overlay-parallel.sqlite"),
        layerfs_overlay::ProfileConfig::default(),
        owner_cfg,
    )
    .unwrap();
    let bind_ws = |id: u8| {
        store
            .bind(
                owner.client(),
                BindRequest {
                    workspace: WorkspaceId::from_authority([id; 32]).unwrap(),
                    branch: BranchId::named(
                        LayerStackId::from_authority([23; 16]),
                        &HistoryName::new("lane").unwrap(),
                    ),
                },
            )
            .unwrap()
            .workspace
    };

    let large_ws = bind_ws(81);
    let small_ws = bind_ws(82);
    // 20 MiB > 1 SQLite Save wave (4 MiB) + the SQLite hand-over queue
    // (8 * 256 KiB = 2 MiB), so the large producer is still occupying its pool
    // thread at wave 1 publish.
    let big = random(20 * MIB, 31);
    write(&large_ws, &[("big.bin", 0, &big)]);
    write(&small_ws, &[("small-parallel.txt", 0, b"concurrent ok\n")]);

    let gate_large = Arc::clone(&gate);
    let gate_small = Arc::clone(&gate);
    std::thread::scope(|scope| {
        let large = scope.spawn(move || {
            *gate_large.large_thread.lock().unwrap() = Some(thread::current().id());
            let committed = large_ws.commit_captured(&options()).unwrap();
            large_ws.close().unwrap();
            committed
        });
        let small = scope.spawn(move || {
            let mut state = gate_small.state.lock().unwrap();
            let deadline = Instant::now() + Duration::from_secs(30);
            while !state.0 {
                let remaining = deadline.saturating_duration_since(Instant::now());
                assert!(
                    !remaining.is_zero(),
                    "large Commit never reached its first wave publish"
                );
                let (next, _) = gate_small.wake.wait_timeout(state, remaining).unwrap();
                state = next;
            }
            drop(state);
            let committed = small_ws.commit_captured(&options()).unwrap();
            small_ws.close().unwrap();
            let mut state = gate_small.state.lock().unwrap();
            state.1 = true;
            gate_small.wake.notify_all();
            committed
        });
        let small_out = small.join().unwrap();
        let large_out = large.join().unwrap();
        assert!(matches!(
            small_out.history,
            Some(CommitOutcome::Committed { .. })
        ));
        assert!(matches!(
            large_out.history,
            Some(CommitOutcome::Committed { .. })
        ));
    });

    assert!(gate.paused.load(Ordering::SeqCst));
    let check_ws = bind_ws(83);
    let op = check_ws.operation().unwrap();
    let route = op.workspace().route();
    let source = op.overlay().acquire_base_source(route, 9002).unwrap();
    let view = op.workspace().view_for_source(source).unwrap();
    let small_stat = view
        .lookup(
            op.overlay(),
            view.root_serial(),
            &PathName::new("small-parallel.txt").unwrap(),
        )
        .unwrap();
    assert_eq!(small_stat.logical_len, b"concurrent ok\n".len() as u64);
    let big_stat = view
        .lookup(
            op.overlay(),
            view.root_serial(),
            &PathName::new("big.bin").unwrap(),
        )
        .unwrap();
    assert_eq!(big_stat.logical_len, (20 * MIB) as u64);
    drop(view);
    op.overlay().release_base_source(route, source).unwrap();
    drop(op);
    check_ws.close().unwrap();
    drop((owner, store));
    host.cleanup();
}

/// Set in the child process that counts.
#[cfg(target_os = "linux")]
const ALONE: &str = "LFS_CONSTRUCT_THREADS_ALONE";

/// The construct threads of this process, by name. The kernel keeps the first
/// 15 characters of a thread's name.
#[cfg(target_os = "linux")]
fn construct_threads() -> usize {
    std::fs::read_dir("/proc/self/task")
        .unwrap()
        .filter_map(|task| std::fs::read_to_string(task.ok()?.path().join("comm")).ok())
        .filter(|name| name.starts_with("layerfs-commit-"))
        .count()
}

/// Bounded construct pool per Store: zero before its first construction, one
/// for sequential work, at most 4 under 8-way concurrency, and zero after
/// drop. The count is of the whole process, so it runs in its own child
/// process running only this test.
#[cfg(target_os = "linux")]
#[test]
fn construct_pool_stays_bounded_and_ends_with_the_store() {
    if std::env::var_os(ALONE).is_some() {
        return counted();
    }
    use std::io::Read as _;
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "pipeline::construct_pool_stays_bounded_and_ends_with_the_store",
            "--nocapture",
        ])
        .env(ALONE, "1")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdout_pipe = child.stdout.take().unwrap();
    let mut stderr_pipe = child.stderr.take().unwrap();
    let out_reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout_pipe.read_to_end(&mut buf);
        buf
    });
    let err_reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stderr_pipe.read_to_end(&mut buf);
        buf
    });
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            let said = String::from_utf8_lossy(&out_reader.join().unwrap_or_default()).into_owned();
            let errors =
                String::from_utf8_lossy(&err_reader.join().unwrap_or_default()).into_owned();
            panic!("child construct-pool test exceeded 60 s deadline\n{said}{errors}");
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    };
    let stdout = out_reader.join().unwrap();
    let stderr = err_reader.join().unwrap();
    let said = String::from_utf8_lossy(&stdout);
    let errors = String::from_utf8_lossy(&stderr);
    print!("{said}");
    eprint!("{errors}");
    assert!(
        status.success() && said.contains("1 passed"),
        "{said}{errors}"
    );
}

#[cfg(target_os = "linux")]
fn counted() {
    let see = |stage| {
        let n = construct_threads();
        match stage {
            Stage::Nothing | Stage::Dropped => assert_eq!(n, 0, "{stage:?}"),
            Stage::Sequential => assert_eq!(n, 1, "{stage:?}"),
            Stage::Concurrent => assert!(
                (1..=4).contains(&n),
                "{stage:?}: expected 1..=4 construct threads, saw {n}"
            ),
        }
    };
    assert_eq!(construct_threads(), 0, "a process that committed nothing");
    concurrent(see);
    reused(see);
}

/// `ROUNDS` Commits on one Store, on Workspaces bound again every
/// `REBIND_EVERY` rounds, against the same changes constructed on one thread
/// in a copy of the Store. At round `REFUSED` the Workspace's own Commit is
/// refused in its construction, so the construct thread has a refused job
/// behind it from then on, and the Commit after it takes the rows it kept.
/// `see` is told where the sequence stands.
fn reused(see: impl Fn(Stage)) {
    tmp();
    let host = installed::Fixture::built("pipe-reuse-base", base);
    let path = host.config.path.clone();
    let ours = support::Fixture::open(installed::Fixture::cloned("pipe-reuse-ours", &path, 2));
    let theirs = support::Fixture::open(installed::Fixture::cloned("pipe-reuse-theirs", &path, 2));
    for fixture in [&ours, &theirs] {
        fixture.fork("lane");
    }
    // A clean Workspace's `UpToDate` constructs nothing.
    let clean = {
        let fresh = bind(&ours, 50);
        let committed = fresh.commit_captured(&options()).unwrap();
        fresh.close().unwrap();
        committed
    };
    assert!(matches!(
        clean.history,
        Some(CommitOutcome::UpToDate { .. })
    ));
    see(Stage::Nothing);
    // The Owner retires a closed Workspace's overlay in the background and
    // admits sixteen at once, so few are bound here.
    let mut bound: Option<(BoundWorkspace, BoundWorkspace)> = None;
    for round in 0..ROUNDS {
        if round % REBIND_EVERY == 0 {
            if let Some((mine, reference)) = bound.take() {
                mine.close().unwrap();
                reference.close().unwrap();
            }
            let id = 60 + (round / REBIND_EVERY) as u8;
            bound = Some((bind(&ours, id), bind(&theirs, id)));
        }
        let (mine, reference) = bound.as_ref().unwrap();
        if round == REFUSED {
            // A chunked file: its digest is the producer's own first write,
            // the first one the lock refuses. Both Workspaces keep its rows,
            // and the Commits below take them.
            let bytes = random(MIB, 79);
            write(mine, &[("refused.bin", 0, &bytes)]);
            write(reference, &[("refused.bin", 0, &bytes)]);
            failed(&ours, mine);
            see(Stage::Sequential);
        }
        let files = changes(round);
        let files: Vec<(&str, u64, &[u8])> = files
            .iter()
            .map(|(name, at, bytes)| (name.as_str(), *at, bytes.as_slice()))
            .collect();
        write(mine, &files);
        write(reference, &files);
        let committed = mine.commit_captured(&options()).unwrap();
        assert_eq!(
            root(&committed),
            root(&single_thread(&theirs, reference)),
            "round {round}"
        );
        // The handle the Store's first Commit opened, and no other: every
        // closed Workspace handed it on, and the refused Commit kept it, as
        // one refused `Busy` does (#768).
        assert_eq!(
            ours.service.store.reuse_work().producers,
            1,
            "round {round}"
        );
        see(Stage::Sequential);
    }
    // A closed Workspace keeps its Store until it is dropped.
    {
        let (mine, reference) = bound.take().unwrap();
        mine.close().unwrap();
        reference.close().unwrap();
    }
    let copies = [ours.close(), theirs.close()];
    see(Stage::Dropped);
    host.cleanup();
    for copy in copies {
        copy.cleanup();
    }
}

/// Round `round`'s changes: a new file, and 32 KiB into the base file where
/// no earlier round wrote.
fn changes(round: usize) -> Vec<(String, u64, Vec<u8>)> {
    let seed = 100 + round as u64;
    vec![
        (
            format!("round-{round}.txt"),
            0,
            random(4096 + 64 * round, seed),
        ),
        (
            "keep.bin".to_owned(),
            (round as u64) * 32 * 1024,
            random(32 * 1024, seed + 1),
        ),
    ]
}

/// Eight Workspaces of one Store, each with a new file of its own, Commit at
/// once; each file is read back from the Branch. `see` is told where the
/// sequence stands.
fn concurrent(see: impl Fn(Stage)) {
    tmp();
    let fixture = support::Fixture::new("pipe-concurrent", base);
    fixture.fork("lane");
    let files: Vec<(String, String)> = (0..8u8)
        .map(|index| (format!("w{index}.txt"), format!("workspace {index}\n")))
        .collect();
    let workspaces: Vec<BoundWorkspace> = files
        .iter()
        .enumerate()
        .map(|(index, (name, text))| {
            let workspace = bind(&fixture, 60 + index as u8);
            write(&workspace, &[(name.as_str(), 0, text.as_bytes())]);
            workspace
        })
        .collect();
    see(Stage::Nothing);
    let barrier = Barrier::new(workspaces.len());
    let barrier = &barrier;
    let roots: Vec<_> = std::thread::scope(|scope| {
        let workers: Vec<_> = workspaces
            .into_iter()
            .map(|workspace| {
                scope.spawn(move || {
                    barrier.wait();
                    let committed = workspace.commit_captured(&options()).unwrap();
                    workspace.close().unwrap();
                    root(&committed)
                })
            })
            .collect();
        workers
            .into_iter()
            .map(|worker| worker.join().unwrap())
            .collect()
    });
    assert_eq!(roots.len(), files.len());
    see(Stage::Concurrent);
    for (name, text) in &files {
        let published = fixture.call(
            "file.read",
            vec![
                ("branch", SdkValue::text("lane")),
                ("path", SdkValue::text(format!("/{name}"))),
            ],
        );
        assert_eq!(published.get_text("text"), Some(text.as_str()), "/{name}");
    }
    fixture.close().cleanup();
    see(Stage::Dropped);
}

/// Real `MergeRecords` notes backing wrapper recording spill files opened and
/// backing lifetime, so tests prove the 4 MiB budget boundary and per-file
/// release on the actual `MergeRecords` implementation (not a memory map).
struct WatchNotes {
    inner: layerfs_persistence::MergeRecords,
    watch: Rc<RefCell<NoteWatch>>,
    file: bool,
}

#[derive(Default)]
struct NoteWatch {
    spills: u64,
    spill_peak_bytes: u64,
    created: u64,
    dropped: u64,
    live: u64,
    max_live: u64,
}

impl WatchNotes {
    fn new(
        inner: layerfs_persistence::MergeRecords,
        watch: &Rc<RefCell<NoteWatch>>,
        file: bool,
    ) -> Self {
        {
            let mut w = watch.borrow_mut();
            w.created += 1;
            w.live += 1;
            if file {
                w.max_live = w.max_live.max(w.live);
            }
        }
        Self {
            inner,
            watch: Rc::clone(watch),
            file,
        }
    }
}

impl Drop for WatchNotes {
    fn drop(&mut self) {
        let work = self.inner.work();
        let mut w = self.watch.borrow_mut();
        w.spills += work.spills;
        w.spill_peak_bytes = w.spill_peak_bytes.max(work.spill_peak_bytes);
        w.dropped += 1;
        if self.file {
            w.live -= 1;
        }
    }
}

impl layerfs_content::IndexedEditBacking for WatchNotes {
    fn get(
        &mut self,
        key: layerfs_content::EditRecordKey,
    ) -> layerfs_content::ContentResult<Option<Vec<u8>>> {
        self.inner.get(key)
    }
    fn get_many(
        &mut self,
        keys: &[layerfs_content::EditRecordKey],
    ) -> layerfs_content::ContentResult<Vec<Option<Vec<u8>>>> {
        self.inner.get_many(keys)
    }
    fn entries_after(
        &mut self,
        kind: u32,
        after: Option<[u8; 32]>,
    ) -> layerfs_content::ContentResult<Option<layerfs_content::IndexedRecordPage>> {
        self.inner.entries_after(kind, after)
    }
    fn apply(
        &mut self,
        changes: Vec<layerfs_content::EditRecordChange>,
    ) -> layerfs_content::ContentResult<layerfs_content::EditRecordApply> {
        self.inner.apply(changes)
    }
    fn keys_after(
        &mut self,
        kind: u32,
        after: Option<[u8; 32]>,
    ) -> layerfs_content::ContentResult<Vec<[u8; 32]>> {
        self.inner.keys_after(kind, after)
    }
}

/// `single_thread` with an explicit notes budget and per-instance `WatchNotes`
/// wrapping each real `MergeRecords`.
fn single_thread_watched(
    fixture: &support::Fixture,
    workspace: &BoundWorkspace,
    budget: usize,
    ns_watch: &Rc<RefCell<NoteWatch>>,
    file_watch: &Rc<RefCell<NoteWatch>>,
) -> CommitSuccess {
    let store = &fixture.service.store;
    let operation = workspace.operation().unwrap();
    let route = operation.workspace().route();
    let owners = Cell::new(None);
    let committed = workspace
        .commit(|save, capture, _| {
            let request = capture.generation.number() as u64;
            let reader = operation
                .overlay()
                .acquire_captured_reader(route, capture, request)
                .map_err(CommitError::Owner)?;
            let owner = operation
                .overlay()
                .acquire_operation(route, request)
                .map_err(CommitError::Owner)?;
            owners.set(Some((reader, owner)));
            let policy = store.policy().construction();
            let digests = StoreDigests(store.history());
            let mut sink = save.sink();
            let scratch = store.commit_notes_scratch();
            let namespace_notes = Box::new(WatchNotes::new(scratch.begin(budget), ns_watch, false));
            let file_scratch = scratch.clone();
            let file_watch = Rc::clone(file_watch);
            let file_notes = move |_serial: u64| -> Box<dyn layerfs_content::IndexedEditBacking> {
                Box::new(WatchNotes::new(
                    file_scratch.begin(budget),
                    &file_watch,
                    true,
                ))
            };
            let attempt = CapturedNamespace::new(
                operation.workspace(),
                operation.overlay(),
                reader,
                owner,
                namespace_notes,
                &file_notes,
            )
            .with_digests(&digests)
            .construct_untimed(
                policy,
                &policy.capacities(),
                save,
                &mut sink as &mut dyn FinalizedConsumer,
            );
            Ok(attempt.result.expect("watched construction").root)
        })
        .unwrap_or_else(|failure| panic!("watched single-thread Commit: {failure:?}"));
    let (reader, owner) = owners.take().expect("owners acquired");
    operation
        .overlay()
        .release_captured_reader(route, reader)
        .unwrap();
    operation.overlay().release_operation(route, owner).unwrap();
    committed
}

fn merge_note_files(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
    std::fs::read_dir(dir)
        .unwrap()
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .map(|name| name.to_string_lossy().starts_with(".layerfs-merge-"))
                .unwrap_or(false)
        })
        .collect()
}

fn base_with_mods(src: &std::path::Path) -> usize {
    let n = base(src);
    for k in 0..8u64 {
        std::fs::write(src.join(format!("mod{k}.bin")), random(32 * 1024, 100 + k)).unwrap();
    }
    n + 8
}

#[test]
fn private_notes_spill_budget_matches_resident_and_leaves_no_files() {
    tmp();
    let host = installed::Fixture::built("pipe-notes-base", base_with_mods);
    let path = host.config.path.clone();
    let resident = support::Fixture::open(installed::Fixture::cloned("pipe-notes-res", &path, 10));
    let spilled = support::Fixture::open(installed::Fixture::cloned("pipe-notes-sp", &path, 10));
    resident.fork("lane");
    spilled.fork("lane");
    let ws_res = bind(&resident, 61);
    let ws_sp = bind(&spilled, 61);

    // Round 1: a small Commit (including partial edits to base files) on an
    // 8 KiB budget never opens a spill file and still runs per-file notes.
    let small_r: &[(&str, u64, &[u8])] = &[
        ("small-a.txt", 0, b"alpha\n"),
        ("small-b.txt", 0, b"beta\n"),
        ("mod0.bin", 64, b"small-partial-edit-0123456789"),
    ];
    write(&ws_res, small_r);
    write(&ws_sp, small_r);
    let (ns_small, fl_small) = (
        Rc::new(RefCell::new(NoteWatch::default())),
        Rc::new(RefCell::new(NoteWatch::default())),
    );
    let (ns_small_c, fl_small_c) = (
        Rc::new(RefCell::new(NoteWatch::default())),
        Rc::new(RefCell::new(NoteWatch::default())),
    );
    let r_small = single_thread_watched(&resident, &ws_res, 8 * 1024, &ns_small, &fl_small);
    let s_small = single_thread_watched(&spilled, &ws_sp, 8 * 1024, &ns_small_c, &fl_small_c);
    assert_eq!(root(&r_small), root(&s_small));
    assert_eq!(ns_small.borrow().spills, 0, "small resident spilled");
    assert_eq!(ns_small_c.borrow().spills, 0, "small budget notes spilled");
    assert!(
        fl_small_c.borrow().created >= 1,
        "small per-file notes factory never ran"
    );
    assert_eq!(
        fl_small_c.borrow().spills,
        0,
        "small per-file notes spilled"
    );

    // Round 2: 600 long-name new files (namespace notes) plus partial indexed
    // edits to 9 existing base files exceed a 16 KiB namespace budget by >20x
    // while fitting easily in 4 MiB; resident and spilled roots must match.
    let names: Vec<String> = (0..600)
        .map(|i| format!("f{i:04}_{}", "n".repeat(100)))
        .collect();
    let chunk = random(4096, 777);
    let mut files: Vec<(&str, u64, &[u8])> = names
        .iter()
        .map(|n| (n.as_str(), 0, &b"data\n"[..]))
        .collect();
    let mod_names: Vec<String> = (0..8).map(|k| format!("mod{k}.bin")).collect();
    for name in &mod_names {
        files.push((name.as_str(), 128, &chunk));
    }
    files.push(("keep.bin", 4096, &chunk));
    write(&ws_res, &files);
    write(&ws_sp, &files);

    let (ns_res, fl_res) = (
        Rc::new(RefCell::new(NoteWatch::default())),
        Rc::new(RefCell::new(NoteWatch::default())),
    );
    let (ns_sp, fl_sp) = (
        Rc::new(RefCell::new(NoteWatch::default())),
        Rc::new(RefCell::new(NoteWatch::default())),
    );
    let r_large = single_thread_watched(&resident, &ws_res, 4 * MIB, &ns_res, &fl_res);
    let s_large = single_thread_watched(&spilled, &ws_sp, 16 * 1024, &ns_sp, &fl_sp);
    assert_eq!(
        root(&r_large),
        root(&s_large),
        "resident and spilled roots differ"
    );
    assert_eq!(
        ns_res.borrow().spills,
        0,
        "4 MiB budget spilled on 600 small files"
    );
    assert!(
        ns_sp.borrow().spills > 0,
        "16 KiB budget did not spill namespace notes"
    );
    assert!(
        ns_sp.borrow().spill_peak_bytes > 0,
        "spill file size peak not recorded"
    );
    assert!(
        fl_sp.borrow().created >= 9,
        "per-file factory ran only {} times",
        fl_sp.borrow().created
    );
    assert_eq!(
        fl_sp.borrow().created,
        fl_sp.borrow().dropped,
        "file notes leaked"
    );
    assert!(
        fl_sp.borrow().max_live <= 4,
        "too many file backings alive: {}",
        fl_sp.borrow().max_live
    );
    eprintln!(
        "WATCH_STATS ns_sp_spills={} ns_sp_peak={} files_created={} files_max_live={} files_spills={}",
        ns_sp.borrow().spills,
        ns_sp.borrow().spill_peak_bytes,
        fl_sp.borrow().created,
        fl_sp.borrow().max_live,
        fl_sp.borrow().spills
    );

    // Round 3: production `commit_captured` on the same trees stays equal too.
    write(&ws_res, &[("prod-c.txt", 0, b"prod\n")]);
    write(&ws_sp, &[("prod-c.txt", 0, b"prod\n")]);
    let r_prod = ws_res.commit_captured(&options()).unwrap();
    let s_prod = ws_sp.commit_captured(&options()).unwrap();
    assert_eq!(root(&r_prod), root(&s_prod));

    assert!(
        merge_note_files(&resident.host.directory).is_empty(),
        "resident dir has spill files"
    );
    assert!(
        merge_note_files(&spilled.host.directory).is_empty(),
        "spilled dir has spill files"
    );

    for (workspace, fixture) in [(ws_res, resident), (ws_sp, spilled)] {
        workspace.close().unwrap();
        fixture.cleanup();
    }
    host.cleanup();
}

/// Child of `private_notes_spill_refusal_keeps_real_cause`, started under a
/// file size limit with `SIGXFSZ` ignored (`scale.rs` pattern): private
/// `MergeRecords` spill past the budget, a write fails, and `MergeRecords`
/// keeps the real `PersistenceError` whose Storage refusal a Commit reports
/// through `CommitError::Storage` (the cause path `captured.rs`'s
/// `note_read_failure` uses: `CommitError::Storage(error.into())` + `lookup`).
#[test]
fn private_notes_spill_refusal_child() {
    use layerfs_content::{
        EditRecordChange, EditRecordExpected, EditRecordKey, IndexedEditBacking,
    };

    let Some(folder) = std::env::var_os("LAYERFS_COMMIT_NOTES_LIMIT_CHILD") else {
        return;
    };
    let folder = std::path::PathBuf::from(folder);
    let budget = 64 * 1024;
    let mut records = layerfs_persistence::MergeScratch::local(folder.clone()).begin(budget);
    let mut batches = 0u32;
    let mut refused = false;
    for batch in 0..2_000u32 {
        batches = batch + 1;
        let changes: Vec<EditRecordChange> = (batch * 60..batch * 60 + 60)
            .map(|n| {
                let mut key = [0u8; 32];
                key[..4].copy_from_slice(&n.to_be_bytes());
                EditRecordChange {
                    key: EditRecordKey { kind: 7, key },
                    expected: EditRecordExpected::Missing,
                    value: Some(vec![(n % 251) as u8; 1000]),
                }
            })
            .collect();
        if IndexedEditBacking::apply(&mut records, changes).is_err() {
            refused = true;
            break;
        }
    }
    assert!(refused && batches < 2_000, "notes never refused a spill");
    let records_pe = records
        .failure()
        .cloned()
        .expect("MergeRecords recorded the failure");
    let mapped = CommitError::Storage(records_pe.clone().into());
    let storage = match mapped {
        CommitError::Storage(storage) => storage,
        other => panic!("expected CommitError::Storage, got {other:?}"),
    };
    let got =
        layerfs_store_service::lookup::spill_refusal(&storage).expect("recognized spill refusal");
    let want = layerfs_store_service::lookup::merge_failure(records_pe);
    assert_eq!(got, want);
    assert_ne!(
        got.message, "indexed edit backing original refusal",
        "generic backing label must not replace the spill cause"
    );
    drop(records);
    assert!(
        merge_note_files(&folder).is_empty(),
        "leftover spill files in {}",
        folder.display()
    );
    println!("COMMIT_NOTES_REFUSAL_OK\t{}\t{}", got.code, got.message);
}

#[test]
fn private_notes_spill_refusal_keeps_real_cause() {
    tmp();
    let folder = std::path::PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("lfs-commit-notes-lim-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&folder);
    std::fs::create_dir_all(&folder).unwrap();
    assert!(layerfs_persistence::local_filesystem(&folder).is_ok());
    let limit_bytes = 64 * 1024 + 16 * 4096 + 2048;
    let child_test = "pipeline::private_notes_spill_refusal_child";
    let child = std::process::Command::new("sh")
        .arg("-c")
        .arg(format!(
            "ulimit -f {} && trap '' XFSZ && exec \"$0\" \"$@\"",
            limit_bytes / 512
        ))
        .arg(std::env::current_exe().unwrap())
        .args(["--exact", child_test, "--nocapture"])
        .env("LAYERFS_COMMIT_NOTES_LIMIT_CHILD", &folder)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&child.stdout);
    assert!(
        child.status.success()
            && stdout.contains("COMMIT_NOTES_REFUSAL_OK")
            && stdout.contains("test result: ok. 1 passed"),
        "{stdout}\n{}",
        String::from_utf8_lossy(&child.stderr)
    );
    assert!(
        merge_note_files(&folder).is_empty(),
        "spill files survived in {}",
        folder.display()
    );
    std::fs::remove_dir_all(&folder).unwrap();
}

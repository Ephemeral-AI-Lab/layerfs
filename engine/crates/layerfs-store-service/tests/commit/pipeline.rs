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
//! The construct thread belongs to the Store, not to the Commit
//! (layerfs-project#391): Commits of one Store take turns on it, past a
//! refused one, and it ends with the Store.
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
    cell::Cell,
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
            let attempt =
                CapturedNamespace::new(operation.workspace(), operation.overlay(), reader, owner)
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
    /// A Commit constructed; a refused one counts.
    Constructed,
    /// The Store is dropped.
    Dropped,
}

/// Many Commits of one Store construct on its one thread, across Workspaces
/// bound again after others closed: every Commit publishes the root the
/// one-thread constructor gives, and a Commit refused in its construction
/// leaves the next one untouched.
#[test]
fn commits_of_one_store_publish_the_one_thread_roots_past_a_refused_one() {
    reused(|_| {});
}

/// Four Workspaces of one Store Commit at once: each construction takes the
/// Store's one construct thread in turn, no Commit waits on itself, and all
/// publish, merged over the ones before.
#[test]
fn concurrent_commits_of_one_store_all_publish_through_one_thread() {
    concurrent(|_| {});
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

/// One construct thread per Store: none before its first construction, one
/// from then on whatever it was put through, and none after its drop. The
/// count is of the whole process, and this binary's other tests run Commits
/// of their own beside it, so it runs in a process of its own: this binary
/// running this one test.
#[cfg(target_os = "linux")]
#[test]
fn one_construct_thread_per_store_ends_with_the_store() {
    if std::env::var_os(ALONE).is_some() {
        return counted();
    }
    let child = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "pipeline::one_construct_thread_per_store_ends_with_the_store",
            "--nocapture",
        ])
        .env(ALONE, "1")
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&child.stdout);
    let errors = String::from_utf8_lossy(&child.stderr);
    print!("{said}");
    eprint!("{errors}");
    assert!(
        child.status.success() && said.contains("1 passed"),
        "{said}{errors}"
    );
}

#[cfg(target_os = "linux")]
fn counted() {
    let see = |stage| {
        let expected = match stage {
            Stage::Nothing | Stage::Dropped => 0,
            Stage::Constructed => 1,
        };
        assert_eq!(construct_threads(), expected, "{stage:?}");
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
            see(Stage::Constructed);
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
        see(Stage::Constructed);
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

/// Four Workspaces of one Store, each with a new file of its own, Commit at
/// once; each file is read back from the Branch. `see` is told where the
/// sequence stands.
fn concurrent(see: impl Fn(Stage)) {
    tmp();
    let fixture = support::Fixture::new("pipe-concurrent", base);
    fixture.fork("lane");
    let files: Vec<(String, String)> = (0..4u8)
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
    see(Stage::Constructed);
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

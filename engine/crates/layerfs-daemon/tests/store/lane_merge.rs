//! #355: the two-stage merge at Commit. A Workspace Commit merges with the
//! head it reads before the publication lane; when another Commit lands
//! before it takes the lane, only what that Commit changed is merged into
//! the result, in memory, inside the lane. More than the lane's bound is
//! refused `LaneMerge`; a conflict there follows the ordinary conflict rules.
//!
//! The Commit under test runs over a Store whose history wrapper holds its
//! first `publish_lane` call until the test has landed the other Commit, at
//! the public catalog boundary. Every wait is bounded.
use crate::sdk::{installed, support};

use layerfs_content::filesystem::PathName;
use layerfs_daemon::store::{ReaderFactory, Store, StoreReader};
use layerfs_daemon::workspace::Service;
use layerfs_history::records::*;
use layerfs_history::*;
use layerfs_persistence::SqliteHandles;
use layerfs_protocol::daemon::{CommitControl, Reply, Request};
use layerfs_protocol::sdk::SdkValue;
use layerfs_storage::{ReservationBlocks, Storage};
use layerfs_vfs::{Operation, Outcome, Position, Time};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use std::{fs, thread};

const LANE: &str = "lane";
/// How long a held Commit waits for the test before going on by itself.
const LIMIT: Duration = Duration::from_secs(30);

#[derive(Default)]
struct State {
    armed: bool,
    entered: bool,
    released: bool,
}

/// Holds the first `publish_lane` call until released.
#[derive(Default)]
struct Gate {
    state: Mutex<State>,
    changed: Condvar,
}

impl Gate {
    fn wait(&self, done: impl Fn(&State) -> bool) -> bool {
        let deadline = Instant::now() + LIMIT;
        let mut state = self.state.lock().unwrap();
        while !done(&state) {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return false;
            }
            state = self.changed.wait_timeout(state, remaining).unwrap().0;
        }
        true
    }
    fn hold(&self) {
        let armed = std::mem::take(&mut self.state.lock().unwrap().armed);
        if armed {
            self.state.lock().unwrap().entered = true;
            self.changed.notify_all();
            self.wait(|state| state.released);
        }
    }
    fn arm(&self) {
        *self.state.lock().unwrap() = State {
            armed: true,
            ..State::default()
        };
    }
    fn release(&self) {
        self.state.lock().unwrap().released = true;
        self.changed.notify_all();
    }
}

struct Gated {
    handles: Arc<SqliteHandles>,
    gate: Arc<Gate>,
    holds: Arc<Mutex<Vec<(f64, u64)>>>,
}

/// One lane hold, timed from acquisition to drop, with the writer session's
/// statements over it.
struct Timed {
    _lane: PublishLane,
    handles: Arc<SqliteHandles>,
    start: Instant,
    statements: u64,
    holds: Arc<Mutex<Vec<(f64, u64)>>>,
}

impl Drop for Timed {
    fn drop(&mut self) {
        let ms = self.start.elapsed().as_secs_f64() * 1000.0;
        let statements = self.handles.diagnostics().unwrap().statements - self.statements;
        self.holds.lock().unwrap().push((ms, statements));
    }
}

macro_rules! forward {
    ($($name:ident($($arg:ident: $ty:ty),*) -> $out:ty;)*) => {$(
        fn $name(&self, $($arg: $ty),*) -> $out { self.handles.history.$name($($arg),*) }
    )*};
}

impl HistoryCatalog for Gated {
    forward! {
        catalog_id() -> CatalogId;
        incarnation() -> u64;
        layer_stack(id: LayerStackId) -> HistoryResult<Option<LayerStackRecord>>;
        layer_stacks(page: &Page) -> HistoryResult<PageResult<LayerStackRecord>>;
        layer_stack_named(name: &HistoryName) -> HistoryResult<Option<LayerStackRecord>>;
        branch(id: BranchId) -> HistoryResult<Option<BranchRecord>>;
        branch_named(stack: LayerStackId, name: &HistoryName) -> HistoryResult<Option<BranchRecord>>;
        branch_snapshot(id: BranchId) -> HistoryResult<Option<BranchSnapshot>>;
        branches(stack: LayerStackId, page: &Page) -> HistoryResult<PageResult<BranchRecord>>;
        commit(id: CommitId) -> HistoryResult<Option<CommitRecord>>;
        layer(id: LayerId) -> HistoryResult<Option<LayerRecord>>;
        commit_history(request: &CommitHistoryRequest) -> HistoryResult<PageResult<CommitRecord>>;
        merge_base(left: NodeId, right: NodeId) -> HistoryResult<Option<NodeId>>;
        is_ancestor(ancestor: NodeId, descendant: NodeId) -> HistoryResult<bool>;
        overwritten(layer: LayerId, position: u64, limit: u16) -> HistoryResult<Vec<LayerId>>;
        statistics() -> HistoryResult<StoreStatistics>;
        record_init(totals: &InitStatistics) -> HistoryResult<()>;
        record_bindings(rows: &[BindingHint]) -> HistoryResult<()>;
        bindings_of(child: u64) -> HistoryResult<Vec<BindingHint>>;
        initialize_layerstack(request: &StackInitialization) -> HistoryResult<LayerStackRecord>;
        fork(request: &ForkRequest) -> HistoryResult<BranchSnapshot>;
        commit_branch(request: &CommitRequest) -> HistoryResult<CommitOutcome>;
        add_layer(request: &AddLayerRequest) -> HistoryResult<AddLayerOutcome>;
        merge_branch(request: &BranchMergeRequest) -> HistoryResult<BranchSnapshot>;
        reserve_inodes(request: &ReserveRequest) -> HistoryResult<Reservation>;
    }
    fn publish_lane(&self) -> HistoryResult<PublishLane> {
        self.gate.hold();
        let lane = self.handles.history.publish_lane()?;
        Ok(PublishLane::new(Box::new(Timed {
            _lane: lane,
            handles: self.handles.clone(),
            start: Instant::now(),
            statements: self.handles.diagnostics().unwrap().statements,
            holds: self.holds.clone(),
        })))
    }
}

/// SDK calls on the installed Store, and a daemon `Service` over a second
/// Store on the same file whose lane is gated.
struct Fixture {
    sdk: support::Fixture,
    service: Arc<Service>,
    store: Arc<Store>,
    gate: Arc<Gate>,
    holds: Arc<Mutex<Vec<(f64, u64)>>>,
}

fn fixture(label: &str) -> Fixture {
    fixture_with(label, |_| 0)
}

/// [`fixture`] over a project that also holds what `build` writes, which
/// returns its entry count.
fn fixture_with(label: &str, build: impl FnOnce(&std::path::Path) -> usize) -> Fixture {
    let sdk = support::Fixture::new(label, |source| {
        fs::write(source.join("seed.txt"), b"seed\n").unwrap();
        1 + build(source)
    });
    sdk.fork(LANE);
    let config = sdk.host.config.clone();
    let handles = Arc::new(
        SqliteHandles::open_writable(config.clone(), installed::BINDING, installed::CURSOR)
            .unwrap(),
    );
    let factory: ReaderFactory = Arc::new(move |_| {
        let read =
            SqliteHandles::open_read_only(config.clone(), installed::BINDING, installed::CURSOR)?;
        Ok(StoreReader::new(
            Storage::new(read.storage)?,
            Arc::new(read.history),
        ))
    });
    let control = factory(0).unwrap();
    let gate = Arc::new(Gate::default());
    let holds = Arc::new(Mutex::new(Vec::new()));
    let history = Gated {
        handles: handles.clone(),
        gate: gate.clone(),
        holds: holds.clone(),
    };
    let store = Arc::new(
        Store::new(
            handles.storage.clone(),
            Arc::new(history),
            control,
            factory,
            2 * 1024 * 1024,
            ReservationBlocks::default(),
            16,
        )
        .unwrap(),
    );
    // The daemon's one Service constructor, which every daemon path (a Store
    // opened at startup, installed, kept after a late install failure) uses:
    // it sets the merge spill folder, the overlay template's.
    // A name a killed daemon's spill left in the folder goes here.
    let left = sdk.host.directory.join(".layerfs-merge-1-00-0");
    fs::write(&left, b"left").unwrap();
    let overlay = sdk.host.directory.join("overlay.sqlite");
    let service = layerfs_daemon::application::internals::serving_service(
        store.clone(),
        &sdk.owner,
        None,
        None,
        0,
        overlay.to_str().unwrap(),
        &Arc::default(),
    );
    assert_eq!(
        store.merge_spill_directory(),
        Some(sdk.host.directory.as_path())
    );
    assert!(!left.exists(), "the daemon sweeps a killed spill's name");
    Fixture {
        sdk,
        service,
        store,
        gate,
        holds,
    }
}

impl Fixture {
    /// The last lane hold: milliseconds and writer statements.
    fn last_hold(&self) -> (f64, u64) {
        *self.holds.lock().unwrap().last().expect("a lane hold")
    }
}

/// Mounts a Workspace on the lane and writes `/name`, without committing.
fn mounted_write(
    fixture: &Fixture,
    id: u8,
    name: &str,
    bytes: &[u8],
) -> layerfs_protocol::daemon::WorkspaceToken {
    mounted_writes(fixture, id, &[(name.to_owned(), bytes.to_vec())])
}

/// Mounts a Workspace on the lane and writes each `/name`, without
/// committing.
fn mounted_writes(
    fixture: &Fixture,
    id: u8,
    files: &[(String, Vec<u8>)],
) -> layerfs_protocol::daemon::WorkspaceToken {
    let bound = fixture
        .service
        .execute_control(&Request::Mount {
            workspace: WorkspaceId::from_authority([id; 32]).unwrap(),
            target: layerfs_protocol::daemon::BindTarget::Id(BranchId::named(
                LayerStackId::from_authority([23; 16]),
                &HistoryName::new(LANE).unwrap(),
            )),
            place: layerfs_protocol::daemon::MountPlace::default(),
        })
        .unwrap();
    let Reply::Bound { token, .. } = bound.reply else {
        panic!("binding: {:?}", bound.reply);
    };
    let operation = fixture.service.operation(token).unwrap();
    let route = operation.workspace().route();
    let source = operation
        .overlay()
        .acquire_base_source(route, 9000 + u64::from(id))
        .unwrap();
    let view = operation.workspace().view_for_source(source).unwrap();
    let now = Time {
        seconds: 123,
        nanoseconds: 0,
    };
    let apply = |op| {
        let outcome = operation
            .workspace()
            .mutate(operation.overlay(), operation.ports(), &view, op, now)
            .unwrap();
        match outcome {
            Outcome::Applied { publication, stat } => {
                operation.overlay().reply_attempted(publication).unwrap();
                stat
            }
            Outcome::Unchanged { stat } => stat,
        }
    };
    let parent = view.root_serial();
    for (name, bytes) in files {
        let name = PathName::new(name).unwrap();
        let serial = match view.lookup(operation.overlay(), parent, &name) {
            Ok(found) => found.serial,
            Err(_) => {
                apply(Operation::Create {
                    parent,
                    name,
                    mode: 0o644,
                })
                .expect("created inode")
                .serial
            }
        };
        apply(Operation::SetAttributes {
            serial,
            mode: None,
            mtime: None,
            size: Some(0),
        });
        // in 64 KiB writes, as the kernel sends them
        for (index, piece) in bytes.chunks(64 * 1024).enumerate() {
            apply(Operation::Write {
                serial,
                position: Position::At(index as u64 * 64 * 1024),
                data: piece.to_vec().into(),
            });
        }
    }
    drop(view);
    operation
        .overlay()
        .release_base_source(route, source)
        .unwrap();
    token
}

fn write(fixture: &Fixture, path: &str, text: &str) {
    fixture.sdk.call(
        "file.write",
        vec![
            ("branch", SdkValue::text(LANE)),
            ("path", SdkValue::text(path)),
            ("content", SdkValue::text(text)),
        ],
    );
}

fn read(fixture: &Fixture, path: &str) -> Option<String> {
    fixture
        .sdk
        .try_call(
            "file.read",
            vec![
                ("branch", SdkValue::text(LANE)),
                ("path", SdkValue::text(path)),
            ],
        )
        .ok()
        .and_then(|value| value.get_text("text").map(str::to_owned))
}

/// What the held Commit did once released: its reply and wall time from
/// the release to the reply.
struct Held {
    reply: Result<Reply, String>,
    ms: f64,
}

/// Commits `token` with its lane held, runs `land` while it is held, then
/// releases it.
fn commit_held(
    fixture: &Fixture,
    token: layerfs_protocol::daemon::WorkspaceToken,
    land: impl FnOnce(),
) -> Held {
    fixture.gate.arm();
    let held = thread::scope(|scope| {
        let worker = scope.spawn(|| {
            fixture
                .service
                .execute_control(&Request::Commit(
                    CommitControl {
                        caller: None,
                        token,
                        force: false,
                        message: None,
                        expected: None,
                    },
                    None,
                ))
                .map(|done| done.reply)
                .map_err(|failure| format!("{failure:?}"))
        });
        assert!(
            fixture.gate.wait(|state| state.entered),
            "the Commit reached the lane"
        );
        land();
        let start = Instant::now();
        fixture.gate.release();
        let reply = worker.join().unwrap();
        Held {
            reply,
            ms: start.elapsed().as_secs_f64() * 1000.0,
        }
    });
    fixture
        .service
        .execute_control(&Request::ReleaseUnattached(token))
        .unwrap();
    held
}

/// An uncontended Commit of the same shape, for the lane hold beside it.
fn commit_plain(fixture: &Fixture, token: layerfs_protocol::daemon::WorkspaceToken) -> Held {
    let start = Instant::now();
    let reply = fixture
        .service
        .execute_control(&Request::Commit(
            CommitControl {
                caller: None,
                token,
                force: false,
                message: None,
                expected: None,
            },
            None,
        ))
        .map(|done| done.reply)
        .map_err(|failure| format!("{failure:?}"));
    let held = Held {
        reply,
        ms: start.elapsed().as_secs_f64() * 1000.0,
    };
    fixture
        .service
        .execute_control(&Request::ReleaseUnattached(token))
        .unwrap();
    held
}

fn published(reply: &Result<Reply, String>) -> bool {
    matches!(
        reply,
        Ok(Reply::Committed {
            merged: None,
            folded: false,
            ..
        } | Reply::Committed {
            merged: Some(_),
            folded: false,
            ..
        })
    )
}

#[test]
fn a_commit_landing_before_the_lane_is_merged_in_the_lane() {
    let fixture = fixture("lane-merge-one");
    let plain = mounted_write(&fixture, 80, "plain.txt", b"plain\n");
    let plain = commit_plain(&fixture, plain);
    assert!(published(&plain.reply), "{:?}", plain.reply);
    let plain_hold = fixture.last_hold();
    let token = mounted_write(&fixture, 81, "a.txt", b"a\n");
    // The head moves before the Commit reads it: the first stage merges.
    write(&fixture, "/c.txt", "c\n");
    let before = fixture.store.save_counters().merge;
    let held = commit_held(&fixture, token, || write(&fixture, "/b.txt", "b\n"));
    assert!(published(&held.reply), "{:?}", held.reply);
    let moved_hold = fixture.last_hold();
    let after = fixture.store.save_counters().merge;
    assert_eq!(after.lane_steps - before.lane_steps, 1);
    assert_eq!(after.lane_refused, before.lane_refused);
    let paths = after.lane_paths - before.lane_paths;
    assert!((1..=4).contains(&paths), "{after:?}");
    for (path, text) in [("/a.txt", "a\n"), ("/b.txt", "b\n"), ("/c.txt", "c\n")] {
        assert_eq!(read(&fixture, path).as_deref(), Some(text), "{path}");
    }
    println!(
        "LANE_MERGE lane_hold uncontended_ms={:.2} uncontended_statements={} \
         moved_head_ms={:.2} moved_head_statements={} lane_paths={paths}; \
         release_to_reply uncontended_ms={:.1} moved_head_ms={:.1} samples=1",
        plain_hold.0, plain_hold.1, moved_hold.0, moved_hold.1, plain.ms, held.ms
    );
    fixture.sdk.cleanup();
}

/// The first Commits after a folder is hidden start from a head that still
/// holds it, so the lane step takes the folder out of its base. The folder is
/// one row more than the reference rows a tree update holds in memory.
#[test]
fn a_large_hidden_folder_leaves_the_lane_step_its_base() {
    let files = layerfs_content::filesystem::FilesystemResources::default().maximum_pending_records;
    let fixture = fixture_with("lane-merge-hidden", |source| {
        fs::create_dir(source.join("big")).unwrap();
        for file in 0..files - 1 {
            fs::write(source.join(format!("big/f{file}")), format!("{file}\n")).unwrap();
        }
        files
    });
    let hide = vec![("path", SdkValue::text("/big"))];
    fixture.sdk.call("project.hide_path", hide);
    let token = mounted_write(&fixture, 88, "a.txt", b"a\n");
    let before = fixture.store.save_counters().merge;
    let held = commit_held(&fixture, token, || write(&fixture, "/b.txt", "b\n"));
    assert!(published(&held.reply), "{:?}", held.reply);
    let after = fixture.store.save_counters().merge;
    assert_eq!(after.lane_steps - before.lane_steps, 1);
    for (path, text) in [
        ("/a.txt", "a\n"),
        ("/b.txt", "b\n"),
        ("/seed.txt", "seed\n"),
    ] {
        assert_eq!(read(&fixture, path).as_deref(), Some(text), "{path}");
    }
    assert_eq!(read(&fixture, "/big/f0"), None);
    println!(
        "LANE_MERGE hidden lane_hold_ms={:.1}",
        fixture.last_hold().0
    );
    fixture.sdk.cleanup();
}

/// The lane's work follows what landed in between, not the Commit: a
/// Workspace Commit of 1,000 files with one file landing before its lane
/// holds the lane for about as many statements as a one-file Commit.
#[test]
fn the_lane_hold_follows_what_landed_not_the_commit() {
    let fixture = fixture("lane-merge-size");
    let mut holds = Vec::new();
    for (id, count) in [(84u8, 1usize), (85, 1000)] {
        let files: Vec<_> = (0..count)
            .map(|n| (format!("w{id}-{n:04}.txt"), format!("{n}\n").into_bytes()))
            .collect();
        let token = mounted_writes(&fixture, id, &files);
        let landed = format!("/landed{id}.txt");
        let held = commit_held(&fixture, token, || write(&fixture, &landed, "x\n"));
        assert!(published(&held.reply), "{:?}", held.reply);
        holds.push((count, fixture.last_hold()));
        let steps = fixture.store.save_counters().merge.lane_steps;
        assert_eq!(steps as usize, holds.len(), "each Commit took a lane step");
    }
    println!("LANE_MERGE_SIZE holds={holds:?} samples=1");
    let (small, large) = (holds[0].1 .1, holds[1].1 .1);
    assert!(
        large <= small + small / 2,
        "1,000 files held the lane for {large} statements, one file for {small}"
    );
    fixture.sdk.cleanup();
}

#[test]
fn a_conflict_landing_before_the_lane_follows_the_conflict_rules() {
    let fixture = fixture("lane-merge-conflict");
    let token = mounted_write(&fixture, 82, "seed.txt", b"workspace\n");
    let held = commit_held(&fixture, token, || write(&fixture, "/seed.txt", "head\n"));
    assert!(
        matches!(held.reply, Ok(Reply::Conflict(_))),
        "{:?}",
        held.reply
    );
    assert_eq!(fixture.store.save_counters().merge.lane_steps, 1);
    assert_eq!(read(&fixture, "/seed.txt").as_deref(), Some("head\n"));
    fixture.sdk.cleanup();
}

#[test]
fn a_conflict_landing_before_the_lane_reports_a_directory_chmod() {
    let fixture = fixture("lane-merge-conflict-chmod");
    let token = mounted_write(&fixture, 86, "seed.txt", b"workspace\n");
    let held = commit_held(&fixture, token, || {
        fixture.sdk.chmod(LANE, "/", 0o700);
        write(&fixture, "/seed.txt", "head\n");
    });
    let Ok(Reply::Conflict(report)) = held.reply else {
        panic!("expected conflict: {:?}", held.reply);
    };
    assert_eq!(fixture.store.save_counters().merge.lane_steps, 1);
    assert_eq!(report.written, ["/", "/seed.txt"]);
    assert!(!report.truncated);
    fixture.sdk.cleanup();
}

#[test]
fn more_than_the_lane_bound_is_refused_and_counted() {
    let fixture = fixture("lane-merge-refused");
    let token = mounted_write(&fixture, 83, "a.txt", b"a\n");
    let many = layerfs_daemon::store::LANE_MERGE_PATHS + 1;
    let held = commit_held(&fixture, token, || {
        let changes = (0..many)
            .map(|n| support::write(&format!("/many{n:05}"), "x\n"))
            .collect();
        fixture.sdk.apply(LANE, changes);
    });
    let refusal = held.reply.expect_err("refused in the lane");
    assert!(refusal.contains("LaneMerge"), "{refusal}");
    let counters = fixture.store.save_counters().merge;
    assert_eq!((counters.lane_steps, counters.lane_refused), (0, 1));
    assert_eq!(read(&fixture, "/a.txt"), None, "nothing was published");
    assert_eq!(read(&fixture, "/many00000").as_deref(), Some("x\n"));
    fixture.sdk.cleanup();
}

/// #352 F-073: in the lane, a file's bytes are compared only up to the text
/// bound, so the hold does not grow with a file's size. Worst case: the
/// Workspace and the Commit that landed hold 9 MiB files of the same length
/// that differ only in their last bytes, and the base differs from both at
/// the first byte. 9 MiB is past the lane's 1 MiB and the merge's 8 MiB. Above
/// the bound the roots decide, as before F-073: a
/// conflict. The file holds NUL bytes, so since #1265 its first 8,000 bytes
/// make it `binary`, and the lane does not refuse it.
#[test]
fn the_lane_does_not_compare_a_large_file_byte_by_byte() {
    const LENGTH: usize = 9 * 1024 * 1024;
    const { assert!(LENGTH as u64 > layerfs_content::compare::text::MAXIMUM_MERGE_TEXT_BYTES) };
    let fixture = fixture("lane-merge-large");
    let ours: Vec<u8> = (0..LENGTH).map(|n| (n % 251) as u8).collect();
    let mut base = ours.clone();
    base[0] ^= 1;
    let mut theirs = ours.clone();
    theirs[LENGTH - 1] ^= 1;
    fixture
        .sdk
        .apply(LANE, vec![support::write("/big.bin", base)]);
    let token = mounted_write(&fixture, 86, "big.bin", &ours);
    let held = commit_held(&fixture, token, || {
        fixture
            .sdk
            .apply(LANE, vec![support::write("/big.bin", theirs)]);
    });
    let Ok(Reply::Conflict(report)) = &held.reply else {
        panic!("{:?}", held.reply);
    };
    let kinds: Vec<_> = report
        .conflicts
        .iter()
        .map(|conflict| conflict.kind)
        .collect();
    assert_eq!(kinds, [layerfs_content::merge::ConflictKind::Binary]);
    let (ms, statements) = fixture.last_hold();
    assert_eq!(fixture.store.save_counters().merge.lane_steps, 1);
    println!(
        "LANE_MERGE_LARGE bytes={LENGTH} lane_hold_ms={ms:.2} lane_hold_statements={statements} \
         release_to_reply_ms={:.1} samples=1",
        held.ms
    );
    fixture.sdk.cleanup();
}

/// A text past the merge's byte bound is `too_large` in the lane too: the
/// merge before the lane could not merge it either, so the lane does not
/// refuse it `LaneText` (#1265).
#[test]
fn a_text_past_the_merge_bound_is_too_large_in_the_lane() {
    let fixture = fixture("lane-merge-too-large");
    let count = layerfs_content::compare::text::MAXIMUM_MERGE_TEXT_BYTES as usize / 64 + 1;
    let base = (1..=count)
        .map(|n| format!("line {n:06} {n:051}\n"))
        .collect::<Vec<_>>()
        .concat();
    fixture
        .sdk
        .apply(LANE, vec![support::write("/huge.txt", base.clone())]);
    let ours = base.replacen("line 000001 ", "LINE 000001 ", 1);
    let last = format!("line {count:06} ");
    let theirs = base.replacen(&last, &last.to_uppercase(), 1);
    let token = mounted_write(&fixture, 88, "huge.txt", ours.as_bytes());
    let held = commit_held(&fixture, token, || {
        fixture
            .sdk
            .apply(LANE, vec![support::write("/huge.txt", theirs)]);
    });
    let Ok(Reply::Conflict(report)) = &held.reply else {
        panic!("{:?}", held.reply);
    };
    let kinds: Vec<_> = report
        .conflicts
        .iter()
        .map(|conflict| conflict.kind)
        .collect();
    assert_eq!(kinds, [layerfs_content::merge::ConflictKind::TooLarge]);
    assert_eq!(fixture.store.save_counters().merge.lane_refused, 0);
    fixture.sdk.cleanup();
}

/// A file past 1 MiB whose first 8,000 bytes are not text is `binary` in
/// the lane, not refused `LaneText`: the head is judged before the size
/// (#1265).
#[test]
fn a_binary_past_the_lane_bound_is_binary_not_refused() {
    let fixture = fixture("lane-merge-binary-head");
    let mut base = (1..=32_768)
        .map(|n| format!("line {n:06} {n:051}\n"))
        .collect::<Vec<_>>()
        .concat()
        .into_bytes();
    base[10] = 0;
    assert!(base.len() as u64 > layerfs_content::compare::MAXIMUM_TEXT_BYTES);
    fixture
        .sdk
        .apply(LANE, vec![support::write("/mixed.dat", base.clone())]);
    let mut ours = base.clone();
    ours[100] = b'O';
    let mut theirs = base;
    let end = theirs.len() - 2;
    theirs[end] = b'T';
    let token = mounted_write(&fixture, 89, "mixed.dat", &ours);
    let held = commit_held(&fixture, token, || {
        fixture
            .sdk
            .apply(LANE, vec![support::write("/mixed.dat", theirs)]);
    });
    let Ok(Reply::Conflict(report)) = &held.reply else {
        panic!("{:?}", held.reply);
    };
    let kinds: Vec<_> = report
        .conflicts
        .iter()
        .map(|conflict| conflict.kind)
        .collect();
    assert_eq!(kinds, [layerfs_content::merge::ConflictKind::Binary]);
    assert_eq!(fixture.store.save_counters().merge.lane_refused, 0);
    fixture.sdk.cleanup();
}

fn commit(
    fixture: &Fixture,
    token: layerfs_protocol::daemon::WorkspaceToken,
) -> Result<Reply, String> {
    fixture
        .service
        .execute_control(&Request::Commit(
            CommitControl {
                caller: None,
                token,
                force: false,
                message: None,
                expected: None,
            },
            None,
        ))
        .map(|done| done.reply)
        .map_err(|failure| format!("{failure:?}"))
}

/// #1265: in the lane a file both sides changed is merged line by line only
/// within `MAXIMUM_TEXT_BYTES`, so the hold does not grow with its size. A
/// larger text that the merge before the lane merges is refused `LaneText`:
/// nothing is published, the lane counts a refusal, and the next Commit of
/// the same Workspace merges both changes.
#[test]
fn a_text_past_the_lane_bound_is_refused_and_the_next_commit_merges_it() {
    let fixture = fixture("lane-merge-text");
    let base = (1..=17_000)
        .map(|n| format!("line {n:06} {n:051}\n"))
        .collect::<Vec<_>>()
        .concat();
    assert!(base.len() as u64 > layerfs_content::compare::MAXIMUM_TEXT_BYTES);
    fixture
        .sdk
        .apply(LANE, vec![support::write("/big.txt", base.clone())]);
    let ours = base.replacen("line 000001 ", "LINE 000001 ", 1);
    let theirs = base.replacen("line 017000 ", "LINE 017000 ", 1);
    let token = mounted_write(&fixture, 87, "big.txt", ours.as_bytes());
    fixture.gate.arm();
    let first = thread::scope(|scope| {
        let worker = scope.spawn(|| commit(&fixture, token));
        assert!(
            fixture.gate.wait(|state| state.entered),
            "the Commit reached the lane"
        );
        fixture
            .sdk
            .apply(LANE, vec![support::write("/big.txt", theirs)]);
        fixture.gate.release();
        worker.join().unwrap()
    });
    let refusal = first.expect_err("refused in the lane");
    assert!(refusal.contains("LaneText"), "{refusal}");
    let counters = fixture.store.save_counters().merge;
    assert_eq!((counters.lane_steps, counters.lane_refused), (0, 1));
    let line = |n: i64| {
        let reply = fixture.sdk.call(
            "file.read",
            vec![
                ("branch", SdkValue::text(LANE)),
                ("path", SdkValue::text("/big.txt")),
                ("startLine", SdkValue::Int(n)),
                ("endLine", SdkValue::Int(n)),
            ],
        );
        reply.get_text("text").unwrap()[..12].to_owned()
    };
    assert_eq!(line(1), "line 000001 ", "nothing was published");
    let second = commit(&fixture, token);
    assert!(published(&second), "{second:?}");
    assert_eq!(line(1), "LINE 000001 ");
    assert_eq!(line(17_000), "LINE 017000 ");
    fixture
        .service
        .execute_control(&Request::ReleaseUnattached(token))
        .unwrap();
    fixture.sdk.cleanup();
}

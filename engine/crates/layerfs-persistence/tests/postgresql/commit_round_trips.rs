//! layerfs-project #67: the fixed statements and transactions of a Commit's
//! Store calls on SQLite and PostgreSQL: a Branch snapshot, a reservation, a
//! Save's publication and the lane-held head check and publication, and
//! whole-pack reads by id (#70). A Commit held by a mount label (#471) has
//! the unheld call's counts, fused and separate.
//! Each line printed `COUNT` is one call's counter delta on one session.
//!
//! Needs `LAYERFS_TEST_POSTGRES_URL` for the PostgreSQL half; NOT_RUN
//! without it.
use crate::support;

use layerfs_content::{construct_bytes, ObjectId};
use layerfs_history::records::{
    CommitMeta, CommitOutcome, CommitRequest, CommitVia, ForkRequest, ForkSource, GcIntent,
    GcIntentKind, GcScopeKind, StackInitialization,
};
use layerfs_history::{BranchId, HistoryCatalog, HistoryCatalogConfig};
use layerfs_persistence::{
    HistoryProvider, PersistenceConfig, PostgresHandles, PostgresSelection, SqlWork, SqliteHandles,
    SqlitePersistenceProfile,
};
use layerfs_storage::{
    port::{PackPersistence, PersistenceError, Reserve},
    Storage, StoragePolicy,
};
use layerfs_telemetry::timer::Timing;
use std::sync::Arc;
use support::{branch_id, name, root, stack, Temp};

pub(super) const BINDING: &[u8] = b"postgresql-commit-round-trips";
pub(super) const CURSOR: [u8; 32] = [67; 32];

pub(super) fn catalog() -> HistoryCatalogConfig {
    HistoryCatalogConfig {
        binding_key: BINDING.to_vec(),
        cursor_key: CURSOR,
        incarnation: 3,
    }
}

/// The catalog of a session that registers a label: a binding of its own,
/// because the advisory keys of a label are hashed from its catalog and the
/// tests of a program share a database.
pub(super) fn own_catalog(binding: &str) -> HistoryCatalogConfig {
    HistoryCatalogConfig {
        binding_key: binding.as_bytes().to_vec(),
        cursor_key: CURSOR,
        incarnation: 3,
    }
}

/// Drops the test's schema when the test ends, pass or fail.
pub(super) struct Schema {
    pub(super) url: String,
    pub(super) name: String,
}
impl Drop for Schema {
    fn drop(&mut self) {
        if let Ok(mut client) = postgres::Client::connect(&self.url, postgres::NoTls) {
            let _ = client.batch_execute(&format!("DROP SCHEMA IF EXISTS {} CASCADE", self.name));
        }
    }
}

fn bytes(seed: u32, len: usize) -> Vec<u8> {
    let mut state = seed.wrapping_mul(2654435761) | 1;
    (0..len)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            (state >> 24) as u8
        })
        .collect()
}

/// One Save of `files`; returns the last root.
fn save(storage: &Storage, files: &[Vec<u8>]) -> ObjectId {
    let save = storage.begin_save().unwrap();
    let mut last = None;
    for file in files {
        let root = Timing::disabled("construct", |scope| {
            construct_bytes(
                storage.policy().construction(),
                &storage.policy().construction().capacities(),
                file,
                &mut save.sink(),
                scope.child("content"),
            )
        })
        .0
        .unwrap()
        .root;
        last = Some(root);
    }
    save.finish().unwrap();
    last.unwrap()
}

/// One Save of `files`; its outcome.
fn save_all(engine: &Engine<'_>, files: &[Vec<u8>]) -> Outcome {
    let save = engine.storage.begin_save().unwrap();
    for file in files {
        Timing::disabled("construct", |scope| {
            construct_bytes(
                engine.storage.policy().construction(),
                &engine.storage.policy().construction().capacities(),
                file,
                &mut save.sink(),
                scope.child("content"),
            )
        })
        .0
        .unwrap();
    }
    let outcome = save.finish().unwrap();
    Outcome {
        packs: outcome.packs,
        stored_bytes: outcome.stored_bytes,
        full_records: outcome.full_records,
        prefix_records: outcome.prefix_records,
    }
}

#[derive(Debug)]
#[allow(dead_code)]
struct Outcome {
    packs: u64,
    stored_bytes: u64,
    full_records: u64,
    prefix_records: u64,
}

/// Counter delta of one call.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(super) struct Delta {
    pub(super) statements: u64,
    pub(super) transactions: u64,
    pub(super) commits: u64,
    pub(super) rollbacks: u64,
    pub(super) round_trips: u64,
    pub(super) prepares: u64,
}
impl Delta {
    pub(super) fn of(before: &SqlWork, after: &SqlWork) -> Self {
        Self {
            statements: after.statements - before.statements,
            transactions: after.transactions - before.transactions,
            commits: after.commits - before.commits,
            rollbacks: after.rollbacks - before.rollbacks,
            round_trips: after.round_trips - before.round_trips,
            prepares: after.prepares - before.prepares,
        }
    }
}

struct Engine<'a> {
    label: &'static str,
    storage: Storage,
    persistence: Arc<dyn PackPersistence>,
    history: &'a dyn HistoryCatalog,
    provider: &'a HistoryProvider,
    work: Box<dyn Fn() -> SqlWork + 'a>,
}

impl Engine<'_> {
    fn measure<T>(&self, phase: &str, f: impl FnOnce() -> T) -> (T, Delta) {
        counted(self.label, phase, &self.work, f)
    }
}

/// One call's counter delta on a PostgreSQL session, printed as a `COUNT`
/// line; round trips and prepares are counted on PostgreSQL only.
pub(super) fn counted<T>(
    label: &str,
    phase: &str,
    work: &dyn Fn() -> SqlWork,
    call: impl FnOnce() -> T,
) -> (T, Delta) {
    let before = work();
    let value = call();
    let delta = Delta::of(&before, &work());
    eprintln!(
        "COUNT {label} {phase}: statements={} transactions={} commits={} rollbacks={} \
         round_trips={} prepares={}",
        delta.statements,
        delta.transactions,
        delta.commits,
        delta.rollbacks,
        delta.round_trips,
        delta.prepares,
    );
    (value, delta)
}

/// The measured calls on one engine; returns each phase's delta.
fn run(engine: &Engine<'_>, branch: BranchId) -> Vec<(&'static str, Delta)> {
    let mut out = Vec::new();
    let genesis = save(&engine.storage, &[b"genesis tree".to_vec()]);
    let record = engine
        .history
        .initialize_layerstack(&StackInitialization {
            logical: 0,
            stack: stack(1),
            name: name("main"),
            scope: root(200),
            profile: root(201),
            genesis_root: genesis,
        })
        .unwrap();
    engine
        .history
        .fork(&ForkRequest {
            stack: stack(1),
            branch,
            name: name("work"),
            source: ForkSource::Layer(record.head_layer),
        })
        .unwrap();
    // Warm each statement once so prepares do not count below.
    let warm = save(&engine.storage, &[bytes(1, 5000)]);
    let commit = |candidate: ObjectId| {
        let lane = engine.history.publish_lane().unwrap();
        let now = engine.history.branch_snapshot(branch).unwrap().unwrap();
        let outcome = engine
            .history
            .commit_branch(&CommitRequest {
                branch,
                expected_head: now.branch.head_commit,
                expected_base: now.branch.base_layer,
                expected_root: now.effective_root,
                candidate_root: candidate,
                profile: root(201),
                scope: root(200),
                second_parent: None,
                meta: CommitMeta::new(CommitVia::Files),
                force: false,
                required_head: None,
            })
            .unwrap();
        drop(lane);
        assert!(matches!(outcome, CommitOutcome::Committed { .. }));
    };
    commit(warm);
    let second = save(&engine.storage, &[bytes(2, 5000)]);
    commit(second);

    let (snapshot, delta) = engine.measure("branch_snapshot", || {
        engine.history.branch_snapshot(branch).unwrap().unwrap()
    });
    assert!(snapshot.branch.head_commit.is_some());
    out.push(("branch_snapshot", delta));
    let (_, delta) = engine.measure("reserve", || {
        engine
            .persistence
            .reserve(Reserve {
                packs: 4,
                ordinals: 0,
            })
            .unwrap()
    });
    out.push(("reserve", delta));
    let small: Vec<_> = (0..100).map(|n| bytes(100 + n, 3000)).collect();
    let (hundred, delta) = engine.measure("save 100 files", || save(&engine.storage, &small));
    out.push(("save 100 files", delta));
    let large = [bytes(7, 8 << 20)];
    let (_, delta) = engine.measure("save 8 MiB", || save(&engine.storage, &large));
    out.push(("save 8 MiB", delta));
    // Similar 23-byte files, each a delta candidate of the last (#67): no
    // PREFIX record can beat their FULL record, so none seals and publishes
    // the one before it.
    let similar: Vec<_> = (0..1000)
        .map(|n| format!("round trip file {n:06}\n").into_bytes())
        .collect();
    let (outcome, delta) = engine.measure("save 1000 similar files", || save_all(engine, &similar));
    eprintln!("STORAGE {} similar 23 B: {outcome:?}", engine.label);
    assert_eq!((outcome.full_records, outcome.prefix_records), (1000, 0));
    assert!(outcome.packs <= 2, "{outcome:?}");
    out.push(("save 1000 similar files", delta));
    // Similar 200-byte files, where a PREFIX record can win: reported only.
    let header = "x".repeat(180);
    let similar: Vec<_> = (0..200)
        .map(|n| format!("{header} similar {n:06}\n").into_bytes())
        .collect();
    let (outcome, delta) = engine.measure("save 200 similar 200 B files", || {
        save_all(engine, &similar)
    });
    eprintln!("STORAGE {} similar 200 B: {outcome:?}", engine.label);
    out.push(("save 200 similar 200 B files", delta));
    let (_, delta) = engine.measure("lane + head + commit_branch", || commit(hundred));
    out.push(("lane + head + commit_branch", delta));
    // #768: the Workspace Commit's form, where taking the lane also checks
    // the head the caller read before it; the head read follows only when
    // the provider did not check it (SQLite) or found it moved.
    let unmoved_commit = |candidate: ObjectId, now: layerfs_history::BranchSnapshot| {
        let (lane, unmoved) = engine
            .history
            .publish_lane_unmoved(branch, now.branch.head_commit, now.branch.base_layer)
            .unwrap();
        let now = match unmoved {
            true => now,
            false => engine.history.branch_snapshot(branch).unwrap().unwrap(),
        };
        let outcome = engine
            .history
            .commit_branch(&CommitRequest {
                branch,
                expected_head: now.branch.head_commit,
                expected_base: now.branch.base_layer,
                expected_root: now.effective_root,
                candidate_root: candidate,
                profile: root(201),
                scope: root(200),
                second_parent: None,
                meta: CommitMeta::new(CommitVia::Files),
                force: false,
                required_head: None,
            })
            .unwrap();
        drop(lane);
        assert!(matches!(outcome, CommitOutcome::Committed { .. }));
        unmoved
    };
    let third = save(&engine.storage, &[bytes(10, 5000)]);
    // The head read before the lane is the caller's, outside the count.
    let before = engine.history.branch_snapshot(branch).unwrap().unwrap();
    let (unmoved, delta) = engine.measure("lane with head check + commit_branch", || {
        unmoved_commit(third, before.clone())
    });
    assert_eq!(unmoved, engine.label == "postgresql");
    out.push(("lane with head check + commit_branch", delta));
    // A head that moved since the caller read it, and a Branch that is not
    // there, are never answered unmoved: the caller then reads the Branch.
    for (probe, head) in [
        (branch, before.branch.head_commit),
        (branch_id(99), before.branch.head_commit),
    ] {
        let (lane, unmoved) = engine
            .history
            .publish_lane_unmoved(probe, head, before.branch.base_layer)
            .unwrap();
        drop(lane);
        assert!(
            !unmoved,
            "{}: a moved or absent head is not unmoved",
            engine.label
        );
    }
    let (_, delta) = engine.measure("snapshot + 1 file save", || {
        let now = engine.history.branch_snapshot(branch).unwrap().unwrap();
        let again = save(&engine.storage, &[bytes(9, 5000)]);
        (now, again)
    });
    out.push(("snapshot + 1 file save", delta));
    // #70: whole packs by id are one statement; a missing id is refused
    // before any body is sent.
    let mut located = Vec::new();
    engine
        .persistence
        .locate(&[genesis, second], &mut located)
        .unwrap();
    let mut ids: Vec<i64> = located.iter().map(|row| row.location.pack_id).collect();
    ids.sort_unstable();
    ids.dedup();
    assert_eq!(ids.len(), 2, "two Saves, two packs");
    // Warm the statement so its prepare does not count below.
    engine
        .persistence
        .read_packs(&ids, &mut Vec::new())
        .unwrap();
    let mut packs = Vec::new();
    let (_, delta) = engine.measure("read_packs 2", || {
        engine.persistence.read_packs(&ids, &mut packs).unwrap()
    });
    assert_eq!(packs.len(), 2);
    out.push(("read_packs 2", delta));
    let mut none = Vec::new();
    let (missing, delta) = engine.measure("read_packs missing", || {
        engine
            .persistence
            .read_packs(&[ids[0], i64::MAX], &mut none)
    });
    assert!(
        matches!(missing, Err(PersistenceError::Missing)),
        "{missing:?}"
    );
    assert!(none.is_empty());
    out.push(("read_packs missing", delta));

    // layerfs-project#471: a Commit held by a mount label reads it in the
    // statement it already sends, so its counters are the unheld call's.
    let holder = [0x47; 16];
    let intent = GcIntent::shared(
        holder,
        GcIntentKind::Mount,
        GcScopeKind::Branch,
        branch.as_slice(),
    )
    .in_project(stack(1).as_slice())
    .named(Some("main"), Some("work"));
    engine.history.gc_register(&intent).unwrap();
    let request = |candidate: ObjectId| {
        let now = engine.history.branch_snapshot(branch).unwrap().unwrap();
        CommitRequest {
            branch,
            expected_head: now.branch.head_commit,
            expected_base: now.branch.base_layer,
            expected_root: now.effective_root,
            candidate_root: candidate,
            profile: root(201),
            scope: root(200),
            second_parent: None,
            meta: CommitMeta::new(CommitVia::Files),
            force: false,
            required_head: None,
        }
    };
    let held_commit = |candidate: ObjectId| {
        let lane = engine.history.publish_lane().unwrap();
        let outcome = engine
            .history
            .commit_branch_held(&request(candidate), holder)
            .unwrap();
        drop(lane);
        assert!(matches!(outcome, CommitOutcome::Committed { .. }));
    };
    held_commit(save(&engine.storage, &[bytes(11, 5000)]));
    let fourth = save(&engine.storage, &[bytes(12, 5000)]);
    let (_, delta) = engine.measure("lane + held commit_branch", || held_commit(fourth));
    out.push(("lane + held commit_branch", delta));
    let fused = |candidate: ObjectId, held: Option<[u8; 16]>| {
        let outcome = engine
            .provider
            .committer()
            .commit_with_holder(None, stack(1), &request(candidate), &[], held)
            .map_err(|error| match error {
                layerfs_persistence::Fused::History(error) => error,
                other => panic!("fused: {other:?}"),
            })
            .unwrap();
        assert!(matches!(outcome, CommitOutcome::Committed { .. }));
    };
    // Each statement is warmed once: a daemon's open prepares both head
    // statements, a plain open prepares a statement at its first use.
    fused(save(&engine.storage, &[bytes(13, 5000)]), None);
    fused(save(&engine.storage, &[bytes(16, 5000)]), Some(holder));
    // The Save is outside the count: a Branch snapshot and the one flight.
    let (plain, held_root) = (
        save(&engine.storage, &[bytes(14, 5000)]),
        save(&engine.storage, &[bytes(15, 5000)]),
    );
    let (_, unheld) = engine.measure("fused commit", || fused(plain, None));
    let (_, held) = engine.measure("held fused commit", || fused(held_root, Some(holder)));
    assert_eq!(unheld, held, "{}", engine.label);
    out.push(("fused commit", unheld));
    out.push(("held fused commit", held));
    out
}

#[test]
fn commit_store_calls_are_counted_on_both_engines() {
    let Ok(url) = std::env::var("LAYERFS_TEST_POSTGRES_URL") else {
        eprintln!("NOT_RUN: LAYERFS_TEST_POSTGRES_URL is unset");
        return;
    };
    let temp = Temp::new("commit-round-trips");
    let sqlite = SqliteHandles::create(
        PersistenceConfig::sqlite(temp.join("store"))
            .with_sqlite_profile(SqlitePersistenceProfile::Normal),
        StoragePolicy::frozen_default(),
        &catalog(),
    )
    .unwrap();
    let sqlite_engine = Engine {
        label: "sqlite",
        storage: Storage::new(sqlite.storage.clone()).unwrap(),
        persistence: sqlite.storage.clone() as Arc<dyn PackPersistence>,
        history: &sqlite.history,
        provider: &sqlite.history,
        work: Box::new(|| sqlite.diagnostics().unwrap()),
    };
    let sqlite_counts = run(&sqlite_engine, branch_id(1));

    let schema = Schema {
        url: url.clone(),
        name: format!("lfs67_{}", std::process::id()),
    };
    let selection = PostgresSelection::new(&url, &schema.name);
    drop(PostgresHandles::create(&selection, StoragePolicy::frozen_default(), &catalog()).unwrap());
    let pg = PostgresHandles::open_writable(&selection, BINDING, CURSOR).unwrap();
    let pg_engine = Engine {
        label: "postgresql",
        storage: Storage::new(pg.storage.clone() as Arc<dyn PackPersistence>).unwrap(),
        persistence: pg.storage.clone() as Arc<dyn PackPersistence>,
        history: &pg.history,
        provider: &pg.history,
        work: Box::new(|| pg.diagnostics().unwrap()),
    };
    let pg_counts = run(&pg_engine, branch_id(1));
    assert_eq!(sqlite_counts.len(), pg_counts.len());
    // One Save of 1,000 similar 23-byte files: one publication, not 1,000.
    let similar = pg_counts
        .iter()
        .find(|(p, _)| *p == "save 1000 similar files")
        .unwrap()
        .1;
    assert!(similar.transactions <= 3, "{similar:?}");
    let pg = |phase: &str| pg_counts.iter().find(|(p, _)| *p == phase).unwrap().1;
    // #67: a Branch snapshot is one statement outside any transaction.
    let snapshot = pg("branch_snapshot");
    assert_eq!((snapshot.round_trips, snapshot.transactions), (1, 0));
    // A reservation is one message: BEGIN, one UPDATE … RETURNING, COMMIT
    // (#412: three round trips before).
    assert_eq!(pg("reserve").round_trips, 1);
    // The lane: its BEGIN, the head read, commit_branch's BEGIN, one read of
    // the Branch, its roots and its project epoch (spec §5: one snapshot),
    // the position read, Commit insert and parent line in one message,
    // lineage insert, advance, the epoch's FOR SHARE re-check, and the lane
    // check with COMMIT in one round trip (finding #10: `pg_xact_status` of the lane transaction on
    // the writer), then the lane's ROLLBACK. The lane barrier rides in the
    // lane's BEGIN and the nested write's BEGIN, so it adds no round trip.
    // Before #768's Commit cuts: 15 (a Branch probe, the epoch read and a
    // re-read; the lane check on the lane connection).
    assert_eq!(pg("lane + head + commit_branch").round_trips, 11);
    // The Workspace Commit's form: the head check rides in the lane's BEGIN
    // batch, so an unmoved head costs no read in the lane.
    assert_eq!(pg("lane with head check + commit_branch").round_trips, 10);
    // #471: the held calls cost what the unheld ones do (asserted on each
    // engine above); a fused Commit stays one flight, held or not: the
    // snapshot the caller reads, then the message.
    assert_eq!(
        (
            pg("held fused commit").round_trips,
            pg("held fused commit").prepares
        ),
        (2, 0)
    );
    assert_eq!(
        pg("lane + held commit_branch"),
        pg("lane + head + commit_branch")
    );
    // #70: descriptors and bodies in one statement, found or missing.
    assert_eq!(pg("read_packs 2").round_trips, 1);
    assert_eq!(pg("read_packs missing").round_trips, 1);
    let sqlite = |phase: &str| sqlite_counts.iter().find(|(p, _)| *p == phase).unwrap().1;
    // SQLite runs the same joined statement inside BEGIN/COMMIT.
    assert_eq!(sqlite("branch_snapshot").statements, 3);
    drop(schema);
}

#[derive(Clone, Copy)]
enum Path {
    Separate,
    Fused,
    Tailed,
}

impl Path {
    fn said(self) -> (&'static str, u8) {
        match self {
            Self::Separate => ("a separate Commit", 0),
            Self::Fused => ("a fused Commit", 1),
            Self::Tailed => ("a fused Commit with a tail", 2),
        }
    }
}

/// One Commit path on its own session, with (`held`) and without the held
/// reads: the project of the session, which lives to the end of the
/// comparison, and the counters of the first Commit and of the second.
fn session(url: &str, path: Path, held: bool) -> (Schema, [Delta; 2]) {
    let (said, index) = path.said();
    let binding = format!("lfs471c_{index}_{}_{}", std::process::id(), u8::from(held));
    let schema = Schema {
        url: url.to_owned(),
        name: binding.clone(),
    };
    let selection = PostgresSelection::new(url, &schema.name);
    drop(
        PostgresHandles::create(
            &selection,
            StoragePolicy::frozen_default(),
            &own_catalog(&binding),
        )
        .unwrap(),
    );
    let pg = PostgresHandles::open_writable(&selection, binding.as_bytes(), CURSOR).unwrap();
    let storage = Storage::new(pg.storage.clone() as Arc<dyn PackPersistence>).unwrap();
    let history = &pg.history;
    let genesis = save(&storage, &[b"genesis tree".to_vec()]);
    let record = history
        .initialize_layerstack(&StackInitialization {
            logical: 0,
            stack: stack(1),
            name: name("main"),
            scope: root(200),
            profile: root(201),
            genesis_root: genesis,
        })
        .unwrap();
    history
        .fork(&ForkRequest {
            stack: stack(1),
            branch: branch_id(1),
            name: name("work"),
            source: ForkSource::Layer(record.head_layer),
        })
        .unwrap();
    // A Workspace's bind registers its label before its first Commit; both
    // sessions register it, so each is as warm as the other.
    let holder = [0x47; 16];
    let label = GcIntent::shared(
        holder,
        GcIntentKind::Mount,
        GcScopeKind::Branch,
        branch_id(1).as_slice(),
    )
    .in_project(stack(1).as_slice())
    .named(Some("main"), Some("work"));
    history.gc_register(&label).unwrap();
    let request = |candidate: ObjectId| {
        let now = history.branch_snapshot(branch_id(1)).unwrap().unwrap();
        CommitRequest {
            branch: branch_id(1),
            expected_head: now.branch.head_commit,
            expected_base: now.branch.base_layer,
            expected_root: now.effective_root,
            candidate_root: candidate,
            profile: root(201),
            scope: root(200),
            second_parent: None,
            meta: CommitMeta::new(CommitVia::Files),
            force: false,
            required_head: None,
        }
    };
    let mut deltas = [Delta::default(); 2];
    for (round, state) in ["cold", "warm"].into_iter().enumerate() {
        let phase = format!("{state} {said}{}", if held { ", held" } else { "" });
        let (outcome, delta) =
            counted(
                "postgresql",
                &phase,
                &|| pg.diagnostics().unwrap(),
                || match path {
                    Path::Separate => {
                        let request = request(save(&storage, &[bytes(31 + round as u32, 5000)]));
                        let lane = history.publish_lane().unwrap();
                        let outcome = if held {
                            history
                                .commit_branch_held(&request, holder)
                                .map_err(layerfs_persistence::Fused::History)
                        } else {
                            history
                                .commit_branch(&request)
                                .map_err(layerfs_persistence::Fused::History)
                        };
                        drop(lane);
                        outcome
                    }
                    Path::Fused => {
                        let request = request(save(&storage, &[bytes(41 + round as u32, 5000)]));
                        if held {
                            history.committer().commit_with_holder(
                                None,
                                stack(1),
                                &request,
                                &[],
                                Some(holder),
                            )
                        } else {
                            history.committer().commit(None, stack(1), &request, &[])
                        }
                    }
                    Path::Tailed => {
                        // The Workspace Commit's form: the Save's last
                        // publication is prepared and the Commit sends it.
                        let save = storage.begin_save().unwrap();
                        let candidate = Timing::disabled("construct", |scope| {
                            construct_bytes(
                                storage.policy().construction(),
                                &storage.policy().construction().capacities(),
                                &bytes(51 + round as u32, 5000),
                                &mut save.sink(),
                                scope.child("content"),
                            )
                        })
                        .0
                        .unwrap()
                        .root;
                        let tail = save.finish_prepared().unwrap();
                        let request = request(candidate);
                        let outcome = if held {
                            history.committer().commit_with_holder(
                                tail.publication(),
                                stack(1),
                                &request,
                                &[],
                                Some(holder),
                            )
                        } else {
                            history
                                .committer()
                                .commit(tail.publication(), stack(1), &request, &[])
                        };
                        if matches!(outcome, Ok(CommitOutcome::Committed { .. })) {
                            tail.acknowledged().unwrap();
                        } else {
                            tail.refused();
                        }
                        outcome
                    }
                },
            );
        assert!(
            matches!(outcome, Ok(CommitOutcome::Committed { .. })),
            "{phase}: {outcome:?}"
        );
        deltas[round] = delta;
    }
    (schema, deltas)
}

/// layerfs-project#471: on a session that opened for the Commit and on one
/// that has sent each statement once, the Commit that reads its mount label
/// prepares and sends what the Commit that reads none does — separate,
/// fused, and fused with the Save's tail.
#[test]
fn a_held_commit_costs_the_unheld_one_on_a_cold_and_on_a_warm_session() {
    let Ok(url) = std::env::var("LAYERFS_TEST_POSTGRES_URL") else {
        eprintln!("NOT_RUN: LAYERFS_TEST_POSTGRES_URL is unset");
        return;
    };
    for path in [Path::Separate, Path::Fused, Path::Tailed] {
        let (_plain, plain) = session(&url, path, false);
        let (_held, held) = session(&url, path, true);
        assert_eq!(
            held,
            plain,
            "{}: the held Commit is the plain one, cold and warm",
            path.said().0
        );
    }
}

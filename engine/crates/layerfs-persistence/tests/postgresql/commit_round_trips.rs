//! layerfs-project #67: the fixed statements and transactions of a Commit's
//! Store calls on SQLite and PostgreSQL: a Branch snapshot, a reservation, a
//! Save's publication and the lane-held head check and publication, and
//! whole-pack reads by id (#70).
//! Each line printed `COUNT` is one call's counter delta on one session.
//!
//! Needs `LAYERFS_TEST_POSTGRES_URL` for the PostgreSQL half; NOT_RUN
//! without it.
use crate::support;

use layerfs_content::{construct_bytes, ObjectId};
use layerfs_history::records::{
    CommitMeta, CommitOutcome, CommitRequest, CommitVia, ForkRequest, ForkSource,
    StackInitialization,
};
use layerfs_history::{BranchId, HistoryCatalog, HistoryCatalogConfig};
use layerfs_persistence::{
    PersistenceConfig, PostgresHandles, PostgresSelection, SqlWork, SqliteHandles,
    SqlitePersistenceProfile,
};
use layerfs_storage::{
    port::{PackPersistence, PersistenceError, Reserve},
    Storage, StoragePolicy,
};
use layerfs_telemetry::timer::Timing;
use std::sync::Arc;
use support::{branch_id, name, root, stack, Temp};

const BINDING: &[u8] = b"postgresql-commit-round-trips";
const CURSOR: [u8; 32] = [67; 32];

fn catalog() -> HistoryCatalogConfig {
    HistoryCatalogConfig {
        binding_key: BINDING.to_vec(),
        cursor_key: CURSOR,
        incarnation: 3,
    }
}

/// Drops the test's schema when the test ends, pass or fail.
struct Schema {
    url: String,
    name: String,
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
struct Delta {
    statements: u64,
    transactions: u64,
    commits: u64,
    rollbacks: u64,
    round_trips: u64,
    prepares: u64,
}
impl Delta {
    fn of(before: &SqlWork, after: &SqlWork) -> Self {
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
    work: Box<dyn Fn() -> SqlWork + 'a>,
}

impl Engine<'_> {
    fn measure<T>(&self, phase: &str, f: impl FnOnce() -> T) -> (T, Delta) {
        let before = (self.work)();
        let value = f();
        let delta = Delta::of(&before, &(self.work)());
        // Round trips and prepares are counted on PostgreSQL only.
        eprintln!(
            "COUNT {} {phase}: statements={} transactions={} commits={} rollbacks={} \
             round_trips={} prepares={}",
            self.label,
            delta.statements,
            delta.transactions,
            delta.commits,
            delta.rollbacks,
            delta.round_trips,
            delta.prepares,
        );
        (value, delta)
    }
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
    // #70: descriptors and bodies in one statement, found or missing.
    assert_eq!(pg("read_packs 2").round_trips, 1);
    assert_eq!(pg("read_packs missing").round_trips, 1);
    let sqlite = |phase: &str| sqlite_counts.iter().find(|(p, _)| *p == phase).unwrap().1;
    // SQLite runs the same joined statement inside BEGIN/COMMIT.
    assert_eq!(sqlite("branch_snapshot").statements, 3);
    drop(schema);
}

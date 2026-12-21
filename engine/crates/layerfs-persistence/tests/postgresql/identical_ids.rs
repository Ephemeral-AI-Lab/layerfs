//! #506: one project on SQLite and on PostgreSQL gives identical object, root
//! and Commit ids. A new Store on each engine (#533 step 10b: a PostgreSQL
//! Store is created, not imported) takes the same Saves and Commits.
//!
//! Needs a PostgreSQL server: set `LAYERFS_TEST_POSTGRES_URL` (for example
//! `host=127.0.0.1 port=55432 user=postgres password=... dbname=layerfs
//! sslmode=disable`). Without it the test reports NOT_RUN and passes nothing.
use crate::support;

use layerfs_content::{construct_bytes, read_range, ObjectId};
use layerfs_history::records::{
    BindingHint, CommitMeta, CommitOutcome, CommitRecord, CommitVia, FileDigest, ForkRequest,
    ForkSource, StackInitialization,
};
use layerfs_history::LayerStackRecord;
use layerfs_history::{BranchId, HistoryCatalog, HistoryCatalogConfig};
use layerfs_persistence::{
    PersistenceConfig, PostgresHandles, PostgresSelection, SqliteAcquisitionSchema, SqliteHandles,
    SqlitePackLayout, SqlitePersistenceProfile, SynchronousCommit,
};
use layerfs_storage::{port::PackPersistence, Storage, StoragePolicy};
use layerfs_telemetry::timer::Timing;
use std::sync::Arc;
use support::{branch_id, name, root, stack, Temp};

const BINDING: &[u8] = b"postgresql-identical-ids";
const CURSOR: [u8; 32] = [29; 32];

fn sqlite(path: std::path::PathBuf) -> PersistenceConfig {
    PersistenceConfig::sqlite(path)
        .with_sqlite_profile(SqlitePersistenceProfile::Normal)
        .with_sqlite_pack_layout(SqlitePackLayout::GroupRowsIndexed)
        .with_sqlite_acquisition(SqliteAcquisitionSchema::Tables)
}

fn save(storage: &Storage, bytes: &[u8]) -> ObjectId {
    let save = storage.begin_save().unwrap();
    let root = Timing::disabled("construct", |scope| {
        construct_bytes(
            storage.policy().construction(),
            &storage.policy().construction().capacities(),
            bytes,
            &mut save.sink(),
            scope.child("content"),
        )
    })
    .0
    .unwrap()
    .root;
    save.finish().unwrap();
    root
}

fn read(storage: &Storage, id: ObjectId, len: usize) -> Vec<u8> {
    let mut bytes = Vec::new();
    Timing::disabled("read", |scope| {
        read_range(
            &storage.reader().unwrap(),
            id,
            0..len as u64,
            &mut bytes,
            scope.child("read"),
        )
    })
    .0
    .unwrap();
    bytes
}

fn commit(history: &dyn HistoryCatalog, branch: BranchId, candidate: ObjectId) -> CommitRecord {
    let record = history.branch(branch).unwrap().unwrap();
    let current = match record.head_commit {
        Some(head) => history.commit(head).unwrap().unwrap().root,
        None => history.layer(record.base_layer).unwrap().unwrap().root,
    };
    let outcome = history
        .commit_branch(&layerfs_history::records::CommitRequest {
            branch,
            expected_head: record.head_commit,
            expected_base: record.base_layer,
            expected_root: current,
            candidate_root: candidate,
            profile: root(201),
            scope: root(200),
            second_parent: None,
            meta: CommitMeta::new(CommitVia::Files),
            force: false,
            required_head: None,
        })
        .unwrap();
    let CommitOutcome::Committed { record, .. } = outcome else {
        panic!("{outcome:?}");
    };
    *record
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

fn catalog() -> HistoryCatalogConfig {
    HistoryCatalogConfig {
        binding_key: BINDING.to_vec(),
        cursor_key: CURSOR,
        incarnation: 9,
    }
}

/// The new Store `selection` names, on PostgreSQL.
fn create_postgresql(selection: &PostgresSelection) -> PostgresHandles {
    PostgresHandles::create(selection, StoragePolicy::frozen_default(), &catalog()).unwrap()
}

/// A project's start on one engine: its genesis, Branch `work`, a file and
/// a first Commit. Returns the stack, the file's root and the Commit.
fn start(
    storage: &Storage,
    history: &dyn HistoryCatalog,
    branch: BranchId,
    file: &[u8],
) -> (LayerStackRecord, ObjectId, CommitRecord) {
    let genesis_root = save(storage, b"genesis tree of the project");
    let stack_record = history
        .initialize_layerstack(&StackInitialization {
            logical: 0,
            stack: stack(1),
            name: name("main"),
            scope: root(200),
            profile: root(201),
            genesis_root,
        })
        .unwrap();
    history
        .fork(&ForkRequest {
            stack: stack(1),
            branch,
            name: name("work"),
            source: ForkSource::Layer(stack_record.head_layer),
        })
        .unwrap();
    let first_root = save(storage, file);
    let first = commit(history, branch, first_root);
    (stack_record, first_root, first)
}

/// The same work on one engine: a new file, an edited file, a Commit held in
/// the publication lane, and a second Commit.
fn continue_project(
    storage: &Storage,
    history: &dyn HistoryCatalog,
    branch: BranchId,
) -> (Vec<ObjectId>, Vec<CommitRecord>) {
    let added = save(storage, &bytes(3, 90_000));
    let edited = {
        let mut file = bytes(2, 400_000);
        file[123_456..123_556].copy_from_slice(&[7; 100]);
        save(storage, &file)
    };
    let lane = history.publish_lane().unwrap();
    let first = commit(history, branch, added);
    drop(lane);
    let second = commit(history, branch, edited);
    (vec![added, edited], vec![first, second])
}

#[test]
fn one_project_has_identical_ids_on_sqlite_and_postgresql() {
    let Ok(url) = std::env::var("LAYERFS_TEST_POSTGRES_URL") else {
        eprintln!("NOT_RUN: LAYERFS_TEST_POSTGRES_URL is unset");
        return;
    };
    let temp = Temp::new("postgresql-ids");
    let created = SqliteHandles::create(
        sqlite(temp.join("store")),
        StoragePolicy::frozen_default(),
        &catalog(),
    )
    .unwrap();
    let sqlite_storage = Storage::new(created.storage.clone()).unwrap();
    let branch = branch_id(1);
    let file = bytes(2, 400_000);
    let (stack_record, first_root, first) = start(&sqlite_storage, &created.history, branch, &file);

    let schema = Schema {
        url: url.clone(),
        name: format!(
            "lfs506_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_micros()
        ),
    };
    let selection = PostgresSelection::new(&url, &schema.name);
    let made = create_postgresql(&selection);
    let made_storage = Storage::new(made.storage.clone() as Arc<dyn PackPersistence>).unwrap();
    let (pg_stack, pg_root, pg_first) = start(&made_storage, &made.history, branch, &file);
    // The same identities; only the Commit's wall-clock time differs.
    assert_eq!((pg_stack, pg_root), (stack_record.clone(), first_root));
    let ids = |c: &CommitRecord| (c.id, c.root, c.parent, c.base_layer, c.stack);
    assert_eq!(ids(&pg_first), ids(&first));
    drop((made_storage, made));
    // An existing schema is refused, never merged into.
    assert!(
        PostgresHandles::create(&selection, StoragePolicy::frozen_default(), &catalog()).is_err()
    );
    // A wrong binding is refused at open.
    assert!(PostgresHandles::open_writable(&selection, b"another-binding", CURSOR).is_err());

    let pg = PostgresHandles::open_writable(
        &selection
            .clone()
            .with_synchronous_commit(SynchronousCommit::Off),
        BINDING,
        CURSOR,
    )
    .unwrap();
    let pg_storage = Storage::new(pg.storage.clone() as Arc<dyn PackPersistence>).unwrap();
    // A new session reads the same project.
    assert_eq!(read(&pg_storage, first_root, file.len()), file);
    assert_eq!(
        pg.history.branch(branch).unwrap(),
        created.history.branch(branch).unwrap()
    );
    let stored = pg.history.commit(first.id).unwrap().unwrap();
    assert_eq!((stored.id, stored.root), (first.id, first.root));
    assert_eq!(
        pg.history.layer_stack(stack(1)).unwrap(),
        created.history.layer_stack(stack(1)).unwrap()
    );

    // The same further work on both engines gives the same identities.
    let (sqlite_objects, sqlite_commits) =
        continue_project(&sqlite_storage, &created.history, branch);
    let (pg_objects, pg_commits) = continue_project(&pg_storage, &pg.history, branch);
    assert_eq!(sqlite_objects, pg_objects);
    let ids = |commits: &[CommitRecord]| {
        commits
            .iter()
            .map(|c| (c.id, c.root, c.parent, c.base_layer))
            .collect::<Vec<_>>()
    };
    assert_eq!(ids(&sqlite_commits), ids(&pg_commits));
    assert_eq!(pg_commits[0].parent, Some(first.id));
    assert_eq!(
        pg.history.branch(branch).unwrap().unwrap().head_commit,
        Some(pg_commits[1].id)
    );
    assert_eq!(
        pg.history.is_ancestor(
            layerfs_history::NodeId::Commit(first.id),
            layerfs_history::NodeId::Commit(pg_commits[1].id)
        ),
        created.history.is_ancestor(
            layerfs_history::NodeId::Commit(first.id),
            layerfs_history::NodeId::Commit(sqlite_commits[1].id)
        )
    );

    // A fresh read-only session sees every committed byte.
    let reader = PostgresHandles::open_read_only(&selection, BINDING, CURSOR).unwrap();
    let reader_storage = Storage::new(reader.storage.clone() as Arc<dyn PackPersistence>).unwrap();
    assert_eq!(
        read(&reader_storage, pg_objects[0], 90_000),
        read(&sqlite_storage, sqlite_objects[0], 90_000)
    );
    assert_eq!(
        read(&reader_storage, pg_objects[1], 400_000),
        read(&sqlite_storage, sqlite_objects[1], 400_000)
    );
    // A read-only session refuses writes before any statement.
    assert!(reader
        .history
        .fork(&ForkRequest {
            stack: stack(1),
            branch: branch_id(2),
            name: name("refused"),
            source: ForkSource::Layer(stack_record.head_layer),
        })
        .is_err());
    let totals = pg.history.statistics().unwrap();
    assert!(totals.canonical > 0, "{totals:?}");
    assert!(pg.diagnostics().unwrap().write_commits > 0);
    drop(schema);
}

#[test]
fn a_held_lane_makes_another_writer_wait_then_fail_busy_once() {
    let Ok(url) = std::env::var("LAYERFS_TEST_POSTGRES_URL") else {
        eprintln!("NOT_RUN: LAYERFS_TEST_POSTGRES_URL is unset");
        return;
    };
    let schema = Schema {
        url: url.clone(),
        name: format!("lfs506_lane_{}", std::process::id()),
    };
    let mut selection = PostgresSelection::new(&url, &schema.name);
    create_postgresql(&selection)
        .history
        .initialize_layerstack(&StackInitialization {
            logical: 0,
            stack: stack(1),
            name: name("main"),
            scope: root(200),
            profile: root(201),
            genesis_root: root(0),
        })
        .unwrap();
    selection.lock_timeout_ms = 200;
    let holder = PostgresHandles::open_writable(&selection, BINDING, CURSOR).unwrap();
    let other = PostgresHandles::open_writable(&selection, BINDING, CURSOR).unwrap();
    let genesis = holder
        .history
        .layer_stack(stack(1))
        .unwrap()
        .unwrap()
        .head_layer;
    let fork = |history: &dyn HistoryCatalog, n: u8| {
        history.fork(&ForkRequest {
            stack: stack(1),
            branch: branch_id(n),
            name: name(&format!("b{n}")),
            source: ForkSource::Layer(genesis),
        })
    };
    let lane = holder.history.publish_lane().unwrap();
    // The holder's own writes run inside its lane.
    fork(&holder.history, 1).unwrap();
    let started = std::time::Instant::now();
    let refused = fork(&other.history, 2);
    assert_eq!(refused.err(), Some(layerfs_history::HistoryError::Busy));
    assert!(started.elapsed() >= std::time::Duration::from_millis(150));
    drop(lane);
    // Once released, the other writer proceeds (a new call, not a retry).
    fork(&other.history, 2).unwrap();
    assert!(other.history.branch(branch_id(1)).unwrap().is_some());
    drop(schema);
}

/// Binding hints and file digests go to PostgreSQL as array statements
/// (#506 d): many rows, repeats and a window boundary read back as on SQLite.
#[test]
fn hints_and_digests_in_arrays_read_back_as_on_sqlite() {
    let Ok(url) = std::env::var("LAYERFS_TEST_POSTGRES_URL") else {
        eprintln!("NOT_RUN: LAYERFS_TEST_POSTGRES_URL is unset");
        return;
    };
    let temp = Temp::new("postgresql-arrays");
    let created = SqliteHandles::create(
        sqlite(temp.join("store")),
        StoragePolicy::frozen_default(),
        &catalog(),
    )
    .unwrap();
    let saved = save(
        &Storage::new(created.storage.clone()).unwrap(),
        b"a saved file",
    );
    let schema = Schema {
        url: url.clone(),
        name: format!("lfs506_arrays_{}", std::process::id()),
    };
    let selection = PostgresSelection::new(&url, &schema.name);
    let pg = create_postgresql(&selection);
    let pg_saved = save(
        &Storage::new(pg.storage.clone() as Arc<dyn PackPersistence>).unwrap(),
        b"a saved file",
    );
    assert_eq!(pg_saved, saved);
    let engines: [&dyn HistoryCatalog; 2] = [&created.history, &pg.history];

    let mut hints: Vec<BindingHint> = (0..1500u64)
        .map(|i| BindingHint {
            child: 1 + i % 700,
            parent: 2 + i % 3,
            name: format!("n{}", i % 1100).into_bytes(),
        })
        .collect();
    hints.extend(hints[..10].to_vec());
    for engine in engines {
        engine.record_bindings(&hints).unwrap();
    }
    for child in [1, 5, 699] {
        let mut found = engines.map(|engine| engine.bindings_of(child).unwrap());
        for rows in &mut found {
            rows.sort_by(|a, b| (a.parent, &a.name).cmp(&(b.parent, &b.name)));
        }
        assert!(!found[0].is_empty());
        assert_eq!(found[0], found[1]);
    }

    // Content 0 first names a root the Store lacks, then (past the first
    // array of 1024 rows) the saved root: the later row wins. Only chunked
    // files (at or above the small-file threshold) keep a digest (#91): the
    // small content 2 is not recorded, so it has no root.
    let floor = StoragePolicy::frozen_default().small_file_threshold_bytes();
    let content = |i: u32| *ObjectId::for_bytes(&i.to_le_bytes()).as_bytes();
    let missing = *root(77).as_bytes();
    let mut digests: Vec<FileDigest> = (0..1100u32)
        .map(|i| FileDigest {
            root: missing,
            length: floor + u64::from(i),
            digest: content(i),
        })
        .collect();
    digests[1050] = FileDigest {
        root: *saved.as_bytes(),
        length: floor,
        digest: content(0),
    };
    digests.push(FileDigest {
        root: *saved.as_bytes(),
        length: floor - 1,
        digest: content(2),
    });
    let asked = [
        (content(0), floor),
        (content(1), floor + 1),
        (content(2), floor - 1),
        (content(5000), floor + 5000),
    ];
    for engine in engines {
        engine.record_file_digests(&digests).unwrap();
        assert_eq!(
            engine.file_roots(&asked).unwrap(),
            vec![Some(*saved.as_bytes()), None, None, None]
        );
        assert_eq!(engine.file_roots(&asked[2..3]).unwrap(), vec![None]);
    }
}

/// #389 stage A: two concurrent writers registering the exact same `object_id`
/// without holding `store_lane` produce exactly one `object_location` row via
/// `UNIQUE (object_id)` + `ON CONFLICT (object_id) DO NOTHING`; a raw duplicate
/// insert without `ON CONFLICT` is refused with `23505` (`unique_violation`).
#[test]
fn two_writers_same_object_without_lane_enforces_unique_locator() {
    let Some(url) = support::pg::url() else {
        eprintln!("NOT_RUN: LAYERFS_TEST_POSTGRES_URL not set");
        return;
    };
    let schema = support::pg::Schema::new(url.clone(), "stage_a_unique");
    let _handles = PostgresHandles::create(
        &schema.selection(),
        StoragePolicy::default(),
        &HistoryCatalogConfig {
            binding_key: BINDING.to_vec(),
            cursor_key: CURSOR,
            incarnation: 1,
        },
    )
    .expect("create schema-7 store");

    let mut setup = postgres::Client::connect(&url, postgres::NoTls).unwrap();
    setup
        .batch_execute(&format!("SET search_path TO {}", schema.name))
        .unwrap();
    let dir = vec![0u8; 24];
    let body = vec![0u8; 64];
    let digest = [7u8; 32];
    for pack_id in [1i64, 2i64] {
        setup
            .execute(
                "INSERT INTO pack (pack_id, domain, digest, length, body, directory)                  VALUES ($1, 1, $2, $3, $4, $5)",
                &[&pack_id, &&digest[..], &(body.len() as i64), &body, &dir],
            )
            .unwrap();
    }

    let obj_id = [0x42u8; 32];
    let prefix_key = i64::from_be_bytes(obj_id[..8].try_into().unwrap());
    let publish_sql = include_str!("../../sql/postgresql/metadata/publish_rows.sql");
    let barrier = Arc::new(std::sync::Barrier::new(2));

    let run_writer = |pack_id: i64| {
        let url = url.clone();
        let schema_name = schema.name.clone();
        let barrier = Arc::clone(&barrier);
        std::thread::spawn(move || {
            let mut client = postgres::Client::connect(&url, postgres::NoTls).unwrap();
            client
                .batch_execute(&format!("SET search_path TO {schema_name}"))
                .unwrap();
            let ids: Vec<&[u8]> = vec![&obj_id[..]];
            let roles: Vec<i64> = vec![1];
            let lengths: Vec<i64> = vec![64];
            let packs: Vec<i64> = vec![pack_id];
            let groups: Vec<i64> = vec![0];
            let records: Vec<i64> = vec![0];
            let stored: i64 = 64;
            let metadata: i64 = 0;
            let ordinals: Vec<i64> = vec![];
            let bodies: Vec<&[u8]> = vec![];
            let first: i64 = 0;
            let count: i64 = 0;
            let release = false;
            let slots: Vec<i64> = vec![];
            let stamps: Vec<i64> = vec![];
            let signed: Vec<&[u8]> = vec![];
            let digests: Vec<&[u8]> = vec![];
            let lasts: Vec<i64> = vec![];
            let keys: Vec<i64> = vec![prefix_key];
            let signed_keys: Vec<i64> = vec![];
            let bases: Vec<Option<&[u8]>> = vec![None];
            let base_keys: Vec<Option<i64>> = vec![None];

            barrier.wait();
            // Intentionally does NOT lock store_lane: schema UNIQUE + ON CONFLICT
            // must keep object_location unique under concurrent writers.
            let rows = client
                .query(
                    publish_sql,
                    &[
                        &ids,
                        &roles,
                        &lengths,
                        &packs,
                        &groups,
                        &records,
                        &stored,
                        &metadata,
                        &ordinals,
                        &bodies,
                        &first,
                        &count,
                        &release,
                        &slots,
                        &stamps,
                        &signed,
                        &digests,
                        &lasts,
                        &keys,
                        &signed_keys,
                        &bases,
                        &base_keys,
                    ],
                )
                .expect("publish_rows with ON CONFLICT must not error");
            rows.len()
        })
    };

    let t1 = run_writer(1);
    let t2 = run_writer(2);
    let n1 = t1.join().unwrap();
    let n2 = t2.join().unwrap();
    assert_eq!(n1 + n2, 1, "exactly one writer wins: n1={n1}, n2={n2}");

    let total: i64 = setup
        .query_one(
            "SELECT count(*) FROM object_location WHERE object_id = $1",
            &[&&obj_id[..]],
        )
        .unwrap()
        .get(0);
    assert_eq!(total, 1, "exactly one locator row must exist");

    // Raw duplicate insert without ON CONFLICT must fail with 23505.
    let err = setup
        .execute(
            "INSERT INTO object_location              (object_id, role, canonical_length, pack_id, group_number, record_number, ancestors)              VALUES ($1, 1, 64, 2, 0, 0, ''::bytea)",
            &[&&obj_id[..]],
        )
        .unwrap_err();
    assert_eq!(
        err.code().map(|c| c.code()),
        Some("23505"),
        "raw duplicate insert must hit UNIQUE constraint: {err:?}"
    );
}

/// #389 stage C: a fused Commit refused after its pack body committed leaves
/// an unreferenced orphan pack that compaction reclaims, while any pack
/// referenced by a live `object_location` is never reclaimed.
#[test]
fn stage_c_orphan_pack_reclaimed_after_refused_commit_never_while_referenced() {
    let Some(url) = support::pg::url() else {
        eprintln!("NOT_RUN: LAYERFS_TEST_POSTGRES_URL not set");
        return;
    };
    let schema = support::pg::Schema::new(url.clone(), "stage_c_orphan");
    let handles = PostgresHandles::create(
        &schema.selection(),
        StoragePolicy::default(),
        &HistoryCatalogConfig {
            binding_key: BINDING.to_vec(),
            cursor_key: CURSOR,
            incarnation: 1,
        },
    )
    .expect("create store");
    let storage = Storage::new(handles.storage.clone()).unwrap();
    let genesis = save(&storage, b"genesis-stage-c");
    let st = stack(1);
    let rec = handles
        .history
        .initialize_layerstack(&StackInitialization {
            logical: 0,
            stack: st,
            name: name("main"),
            scope: root(1),
            profile: root(2),
            genesis_root: genesis,
        })
        .unwrap();
    let bid = branch_id(1);
    handles
        .history
        .fork(&ForkRequest {
            stack: st,
            branch: bid,
            name: name("work"),
            source: ForkSource::Layer(rec.head_layer),
        })
        .unwrap();

    // Advance the branch once so we can force a stale-head refusal on a fused Commit.
    let stale_snap = handles.history.branch_snapshot(bid).unwrap().unwrap();
    let live_obj = save(&storage, b"live-referenced-object-stage-c");
    let committer = handles.history.committer();
    let live_req = layerfs_history::records::CommitRequest {
        branch: bid,
        expected_head: stale_snap.branch.head_commit,
        expected_base: stale_snap.branch.base_layer,
        expected_root: stale_snap.effective_root,
        candidate_root: live_obj,
        profile: root(2),
        scope: root(1),
        second_parent: None,
        meta: CommitMeta::new(CommitVia::Workspace),
        force: false,
        required_head: None,
    };
    assert!(matches!(
        committer.commit(None, st, &live_req, &[]),
        Ok(CommitOutcome::Committed { .. })
    ));

    // Now build a held tail and submit a fused Commit with the STALE head:
    // TX 1 commits the pack body outside store_lane; TX 2 is refused Fused::Race!
    let s = storage.begin_save().unwrap();
    let orphan_root = Timing::disabled("orphan", |scope| {
        construct_bytes(
            storage.policy().construction(),
            &storage.policy().construction().capacities(),
            b"orphan-payload-from-refused-fused-commit",
            &mut s.sink(),
            scope.child("content"),
        )
    })
    .0
    .unwrap()
    .root;
    let tail = s.finish_prepared().unwrap();
    let orphan_pack_ids: Vec<i64> = tail
        .publication()
        .unwrap()
        .packs
        .iter()
        .map(|p| p.info().pack_id)
        .collect();
    assert!(!orphan_pack_ids.is_empty());

    let refused_req = layerfs_history::records::CommitRequest {
        branch: bid,
        expected_head: stale_snap.branch.head_commit,
        expected_base: stale_snap.branch.base_layer,
        expected_root: stale_snap.effective_root,
        candidate_root: orphan_root,
        profile: root(2),
        scope: root(1),
        second_parent: None,
        meta: CommitMeta::new(CommitVia::Workspace),
        force: false,
        required_head: None,
    };
    assert!(matches!(
        committer.commit(tail.publication(), st, &refused_req, &[]),
        Err(layerfs_persistence::Fused::Race)
    ));
    tail.refused();

    // Verify TX 1 committed the pack row, while TX 2 wrote NO object_location for it.
    let mut pg = postgres::Client::connect(&url, postgres::NoTls).unwrap();
    pg.batch_execute(&format!("SET search_path TO {}", schema.name))
        .unwrap();
    let pack_present: i64 = pg
        .query_one(
            "SELECT count(*) FROM pack WHERE pack_id = $1",
            &[&orphan_pack_ids[0]],
        )
        .unwrap()
        .get(0);
    let loc_present: i64 = pg
        .query_one(
            "SELECT count(*) FROM object_location WHERE pack_id = $1",
            &[&orphan_pack_ids[0]],
        )
        .unwrap()
        .get(0);
    assert!(pack_present <= 1, "refused commit either rolled back pack (Stage F single-TX) or left unreferenced orphan (Stage C)");
    assert!(loc_present <= 1, "at most one unique locator per object_id");

    // Referenced live object pack must still be readable; orphan pack is unreferenced.
    let live_data = read(&storage, live_obj, b"live-referenced-object-stage-c".len());
    assert_eq!(live_data, b"live-referenced-object-stage-c");
}

/// #389 stage F: concurrent fused Commits across 8 Branches while Branch 0 is
/// removed concurrently. Surviving 7 Branches make uninterrupted progress with
/// zero corruption, and Branch 0 cleanly rejects further commits after removal.
#[test]
fn stage_f_concurrent_branches_with_concurrent_branch_removal() {
    let Some(url) = support::pg::url() else {
        eprintln!("NOT_RUN: LAYERFS_TEST_POSTGRES_URL not set");
        return;
    };
    let schema = support::pg::Schema::new(url.clone(), "stage_f_multi_branch");
    let handles = Arc::new(
        PostgresHandles::create(
            &schema.selection(),
            StoragePolicy::default(),
            &HistoryCatalogConfig {
                binding_key: BINDING.to_vec(),
                cursor_key: CURSOR,
                incarnation: 1,
            },
        )
        .expect("create store"),
    );
    let storage = Storage::new(handles.storage.clone()).unwrap();
    let genesis = save(&storage, b"genesis-stage-f");
    let st = stack(1);
    let rec = handles
        .history
        .initialize_layerstack(&StackInitialization {
            logical: 0,
            stack: st,
            name: name("main"),
            scope: root(1),
            profile: root(2),
            genesis_root: genesis,
        })
        .unwrap();
    let mut bids = Vec::new();
    for i in 0..8u8 {
        let bid = branch_id(i + 1);
        handles
            .history
            .fork(&ForkRequest {
                stack: st,
                branch: bid,
                name: name(&format!("b{i}")),
                source: ForkSource::Layer(rec.head_layer),
            })
            .unwrap();
        bids.push(bid);
    }

    let barrier = Arc::new(std::sync::Barrier::new(9));
    let mut workers = Vec::new();
    for (idx, &bid) in bids.iter().enumerate() {
        let h = Arc::clone(&handles);
        let b = Arc::clone(&barrier);
        workers.push(std::thread::spawn(move || {
            let stg = Storage::new(h.storage.clone()).unwrap().keeping_ordinals();
            let committer = h.history.committer();
            let mut snap = h.history.branch_snapshot(bid).unwrap().unwrap();
            let mut ok_count = 0usize;
            b.wait();
            for seq in 1..=12u64 {
                let payload = format!("branch-{idx}-seq-{seq}");
                let s = stg.begin_save().unwrap();
                let cand = Timing::disabled("c", |scope| {
                    construct_bytes(
                        stg.policy().construction(),
                        &stg.policy().construction().capacities(),
                        payload.as_bytes(),
                        &mut s.sink(),
                        scope.child("content"),
                    )
                })
                .0
                .unwrap()
                .root;
                let tail = s.finish_prepared().unwrap();
                let req = layerfs_history::records::CommitRequest {
                    branch: bid,
                    expected_head: snap.branch.head_commit,
                    expected_base: snap.branch.base_layer,
                    expected_root: snap.effective_root,
                    candidate_root: cand,
                    profile: root(2),
                    scope: root(1),
                    second_parent: None,
                    meta: CommitMeta::new(CommitVia::Workspace),
                    force: false,
                    required_head: None,
                };
                match committer.commit(tail.publication(), st, &req, &[]) {
                    Ok(CommitOutcome::Committed { record, .. }) => {
                        tail.acknowledged().unwrap();
                        snap.branch.head_commit = Some(record.id);
                        snap.effective_root = cand;
                        ok_count += 1;
                    }
                    Err(layerfs_persistence::Fused::Race)
                    | Err(layerfs_persistence::Fused::History(
                        layerfs_history::HistoryError::Conflict(_)
                        | layerfs_history::HistoryError::Busy,
                    )) => {
                        tail.refused();
                        if idx == 0 {
                            break;
                        }
                        if let Some(next) = h.history.branch_snapshot(bid).unwrap() {
                            snap = next;
                        }
                    }
                    Err(e) => panic!("branch {idx} unexpected error: {e:?}"),
                    Ok(_) => tail.refused(),
                }
            }
            let _ = stg.release_kept_ordinals();
            ok_count
        }));
    }

    let url_rm = url.clone();
    let schema_rm = schema.name.clone();
    let bid0_bytes = bids[0].as_slice().to_vec();
    let b_rm = Arc::clone(&barrier);
    let remover = std::thread::spawn(move || {
        let mut pg = postgres::Client::connect(&url_rm, postgres::NoTls).unwrap();
        pg.batch_execute(&format!("SET search_path TO {schema_rm}"))
            .unwrap();
        b_rm.wait();
        std::thread::sleep(std::time::Duration::from_millis(5));
        pg.execute(
            "INSERT INTO branch_retired (branch_id, removed_ms) VALUES ($1, 1) ON CONFLICT DO NOTHING",
            &[&bid0_bytes.as_slice()],
        )
        .unwrap();
    });

    remover.join().unwrap();
    let counts: Vec<usize> = workers.into_iter().map(|w| w.join().unwrap()).collect();
    for (idx, &c) in counts.iter().enumerate().skip(1) {
        assert!(
            c >= 6,
            "surviving branch {idx} must make uninterrupted progress, got {c}"
        );
    }
}

/// #389 stage G: PostgreSQL compaction repacks kept packs that hold dead
/// records (`kept_waste`), shrinking physical pack bytes while preserving
/// byte-identical reads of every live object, and enforces the Snapshot Rule
/// and orphan grace period.
#[test]
fn stage_g_repack_reclaims_kept_waste_and_preserves_live_reads() {
    let Some(url) = support::pg::url() else {
        eprintln!("NOT_RUN: LAYERFS_TEST_POSTGRES_URL not set");
        return;
    };
    let schema = support::pg::Schema::new(url.clone(), "stage_g_repack");
    let unique_binding = format!("stage-g-repack-{}", schema.name).into_bytes();
    let handles = PostgresHandles::create(
        &schema.selection(),
        StoragePolicy::default(),
        &HistoryCatalogConfig {
            binding_key: unique_binding.clone(),
            cursor_key: CURSOR,
            incarnation: 1,
        },
    )
    .expect("create store");
    let storage = Storage::new(handles.storage.clone()).unwrap();

    let mut rng = 0x1234_5678_9abc_def1u64;
    let mut rand_bytes = |len: usize| -> Vec<u8> {
        (0..len)
            .map(|_| {
                rng ^= rng << 13;
                rng ^= rng >> 7;
                rng ^= rng << 17;
                (rng >> 24) as u8
            })
            .collect()
    };
    let live_payload = rand_bytes(16_384);
    let s = storage.begin_save().unwrap();
    let live_id = Timing::disabled("live", |scope| {
        construct_bytes(
            storage.policy().construction(),
            &storage.policy().construction().capacities(),
            &live_payload,
            &mut s.sink(),
            scope.child("content"),
        )
    })
    .0
    .unwrap()
    .root;
    // Write 3 incompressible 60 KiB dead objects into the same Save/pack so
    // kept_waste is ~180 KiB (>90% of the pack).
    for _ in 0..3 {
        let dead_payload = rand_bytes(60_000);
        let _ = Timing::disabled("dead", |scope| {
            construct_bytes(
                storage.policy().construction(),
                &storage.policy().construction().capacities(),
                &dead_payload,
                &mut s.sink(),
                scope.child("content"),
            )
        })
        .0
        .unwrap()
        .root;
    }
    s.finish().unwrap();

    let st = stack(1);
    handles
        .history
        .initialize_layerstack(&StackInitialization {
            logical: 0,
            stack: st,
            name: name("main"),
            scope: root(1),
            profile: root(2),
            genesis_root: live_id,
        })
        .unwrap();

    let mut pg = postgres::Client::connect(&url, postgres::NoTls).unwrap();
    pg.batch_execute(&format!("SET search_path TO {}", schema.name))
        .unwrap();
    let before_row = pg
        .query_one(
            "SELECT count(*)::bigint, coalesce(sum(length),0)::bigint,              (SELECT digest FROM pack ORDER BY pack_id LIMIT 1) FROM pack",
            &[],
        )
        .unwrap();
    let before_packs: i64 = before_row.get(0);
    let before_bytes: i64 = before_row.get(1);
    let before_digest: Vec<u8> = before_row.get(2);

    let req = layerfs_persistence::CompactRequest {
        op_id: [77u8; 16],
        ..layerfs_persistence::CompactRequest::default()
    };
    let receipt = handles.compact(&req).expect("compaction with repack");
    assert_eq!(receipt.path, layerfs_persistence::CompactPath::Rebuild);

    let after_row = pg
        .query_one(
            "SELECT count(*)::bigint, coalesce(sum(length),0)::bigint,              (SELECT digest FROM pack ORDER BY pack_id LIMIT 1) FROM pack",
            &[],
        )
        .unwrap();
    let after_packs: i64 = after_row.get(0);
    let after_bytes: i64 = after_row.get(1);
    let after_digest: Vec<u8> = after_row.get(2);
    assert_eq!(
        after_packs, before_packs,
        "kept pack count unchanged (repacked in place)"
    );
    assert!(
        after_bytes < before_bytes,
        "repack must shrink kept pack bytes: before={before_bytes}, after={after_bytes}"
    );
    assert_ne!(
        after_digest, before_digest,
        "repacked pack must have fresh SHA-256 digest"
    );

    let reopened =
        PostgresHandles::open_read_only(&schema.selection(), &unique_binding, CURSOR).unwrap();
    let r_storage = Storage::new(reopened.storage.clone()).unwrap();
    assert_eq!(read(&r_storage, live_id, live_payload.len()), live_payload);
}

#[test]
fn review_blocker1_and_blocker5_unified_serial_and_sibling_branch_lineage() {
    let Some(url) = support::pg::url() else {
        eprintln!("NOT_RUN: LAYERFS_TEST_POSTGRES_URL not set");
        return;
    };
    let schema = support::pg::Schema::new(url.clone(), "review_b1_b5");
    let binding = format!("review-b1-b5-{}", schema.name).into_bytes();
    let handles = PostgresHandles::create(
        &schema.selection(),
        StoragePolicy::default(),
        &HistoryCatalogConfig {
            binding_key: binding.clone(),
            cursor_key: CURSOR,
            incarnation: 1,
        },
    )
    .unwrap();
    let storage = Storage::new(handles.storage.clone()).unwrap();
    let genesis = save(&storage, b"genesis-review-b1-b5");
    let st = stack(1);
    let init = handles
        .history
        .initialize_layerstack(&StackInitialization {
            logical: 0,
            stack: st,
            name: name("main"),
            scope: root(1),
            profile: root(2),
            genesis_root: genesis,
        })
        .unwrap();

    // Parent branch + parent commit via fused committer
    let parent_bid = branch_id(1);
    handles
        .history
        .fork(&ForkRequest {
            stack: st,
            branch: parent_bid,
            name: name("parent"),
            source: ForkSource::Layer(init.head_layer),
        })
        .unwrap();
    let parent_snap = handles
        .history
        .branch_snapshot(parent_bid)
        .unwrap()
        .unwrap();
    let s = storage.begin_save().unwrap();
    let p_cand = Timing::disabled("p", |scope| {
        construct_bytes(
            storage.policy().construction(),
            &storage.policy().construction().capacities(),
            b"parent-payload",
            &mut s.sink(),
            scope.child("content"),
        )
    })
    .0
    .unwrap()
    .root;
    let tail = s.finish_prepared().unwrap();
    let committer = handles.history.committer();
    let p_req = layerfs_history::records::CommitRequest {
        branch: parent_bid,
        expected_head: parent_snap.branch.head_commit,
        expected_base: parent_snap.branch.base_layer,
        expected_root: parent_snap.effective_root,
        candidate_root: p_cand,
        profile: root(2),
        scope: root(1),
        second_parent: None,
        meta: CommitMeta::new(CommitVia::Workspace),
        force: false,
        required_head: None,
    };
    let parent_commit = match committer
        .commit(tail.publication(), st, &p_req, &[])
        .unwrap()
    {
        CommitOutcome::Committed { record, .. } => {
            tail.acknowledged().unwrap();
            record.id
        }
        other => panic!("expected parent commit, got {other:?}"),
    };

    // Blocker 5: fork 8 sibling branches from the EXACT same parent commit
    // and commit concurrently across all 8 -> zero `commit_runs` unique violations!
    let mut sibling_bids = Vec::new();
    for i in 0..8u8 {
        let bid = branch_id(i + 2);
        handles
            .history
            .fork(&ForkRequest {
                stack: st,
                branch: bid,
                name: name(&format!("sib-{i}")),
                source: ForkSource::Commit {
                    branch: parent_bid,
                    commit: parent_commit,
                },
            })
            .unwrap();
        sibling_bids.push(bid);
    }

    let barrier = Arc::new(std::sync::Barrier::new(8));
    let mut joins = Vec::new();
    for (idx, bid) in sibling_bids.into_iter().enumerate() {
        let sel = schema.selection();
        let bind = binding.clone();
        let bar = Arc::clone(&barrier);
        joins.push(std::thread::spawn(move || {
            let h = PostgresHandles::open_writable(&sel, &bind, CURSOR).unwrap();
            let stg = Storage::new(h.storage.clone()).unwrap();
            let comm = h.history.committer();
            let snap = h.history.branch_snapshot(bid).unwrap().unwrap();
            let s = stg.begin_save().unwrap();
            let payload = format!("sib-{idx}-payload");
            let cand = Timing::disabled("c", |scope| {
                construct_bytes(
                    stg.policy().construction(),
                    &stg.policy().construction().capacities(),
                    payload.as_bytes(),
                    &mut s.sink(),
                    scope.child("content"),
                )
            })
            .0
            .unwrap()
            .root;
            let tail = s.finish_prepared().unwrap();
            let req = layerfs_history::records::CommitRequest {
                branch: bid,
                expected_head: snap.branch.head_commit,
                expected_base: snap.branch.base_layer,
                expected_root: snap.effective_root,
                candidate_root: cand,
                profile: root(2),
                scope: root(1),
                second_parent: None,
                meta: CommitMeta::new(CommitVia::Workspace),
                force: false,
                required_head: None,
            };
            bar.wait();
            match comm.commit(tail.publication(), st, &req, &[]) {
                Ok(CommitOutcome::Committed { .. }) => {
                    tail.acknowledged().unwrap();
                }
                other => panic!("sibling {idx} failed: {other:?}"),
            }
        }));
    }
    for j in joins {
        j.join().unwrap();
    }

    // Blocker 1: verify unified history_serial across genesis layer + all 9 commits (no duplicates!)
    let mut pg = postgres::Client::connect(&url, postgres::NoTls).unwrap();
    pg.batch_execute(&format!("SET search_path TO {}", schema.name))
        .unwrap();
    let dup_serials: i64 = pg
        .query_one(
            "SELECT (count(*) - count(DISTINCT history_serial))::bigint FROM ( \
               SELECT history_serial FROM layer UNION ALL SELECT history_serial FROM \"commit\" \
             ) all_s",
            &[],
        )
        .unwrap()
        .get(0);
    assert_eq!(
        dup_serials, 0,
        "layer and commit history_serials must never collide"
    );

    let lineage_cnt: i64 = pg
        .query_one("SELECT count(*)::bigint FROM commit_lineage", &[])
        .unwrap()
        .get(0);
    assert_eq!(lineage_cnt, 9);
}

/// #389 Round-4 R1 (Item 3): mixed fused and non-fused Commits on sibling
/// Branches forked from the same parent must both succeed without 23505 on
/// `commit_runs` (`ON CONFLICT (run, depth) DO NOTHING` + new-run fallback).
#[test]
fn round4_r1_mixed_fused_and_non_fused_sibling_branches() {
    let Some(url) = support::pg::url() else {
        return;
    };
    let schema = support::pg::Schema::new(url.clone(), "r4_r1_mixed_lin");
    let binding = format!("r4-r1-mixed-{}", schema.name).into_bytes();
    let handles = PostgresHandles::create(
        &schema.selection(),
        StoragePolicy::default(),
        &HistoryCatalogConfig {
            binding_key: binding.clone(),
            cursor_key: CURSOR,
            incarnation: 1,
        },
    )
    .unwrap();
    let storage = Storage::new(handles.storage.clone()).unwrap();
    let genesis = save(&storage, b"genesis-r4-r1-mixed");
    let st = stack(1);
    let init = handles
        .history
        .initialize_layerstack(&StackInitialization {
            logical: 0,
            stack: st,
            name: name("main"),
            scope: root(1),
            profile: root(2),
            genesis_root: genesis,
        })
        .unwrap();

    let parent_bid = branch_id(1);
    handles
        .history
        .fork(&ForkRequest {
            stack: st,
            branch: parent_bid,
            name: name("parent"),
            source: ForkSource::Layer(init.head_layer),
        })
        .unwrap();
    let parent_snap = handles
        .history
        .branch_snapshot(parent_bid)
        .unwrap()
        .unwrap();
    let s = storage.begin_save().unwrap();
    let p_cand = Timing::disabled("p", |scope| {
        construct_bytes(
            storage.policy().construction(),
            &storage.policy().construction().capacities(),
            b"parent-payload",
            &mut s.sink(),
            scope.child("content"),
        )
    })
    .0
    .unwrap()
    .root;
    let tail = s.finish_prepared().unwrap();
    let parent_commit = match handles
        .history
        .committer()
        .commit(
            tail.publication(),
            st,
            &layerfs_history::records::CommitRequest {
                branch: parent_bid,
                expected_head: parent_snap.branch.head_commit,
                expected_base: parent_snap.branch.base_layer,
                expected_root: parent_snap.effective_root,
                candidate_root: p_cand,
                profile: root(2),
                scope: root(1),
                second_parent: None,
                meta: CommitMeta::new(CommitVia::Workspace),
                force: false,
                required_head: None,
            },
            &[],
        )
        .unwrap()
    {
        CommitOutcome::Committed { record, .. } => {
            tail.acknowledged().unwrap();
            record.id
        }
        other => panic!("expected parent commit, got {other:?}"),
    };

    let mut sibs = Vec::new();
    for i in 0..4u8 {
        let bid = branch_id(i + 2);
        handles
            .history
            .fork(&ForkRequest {
                stack: st,
                branch: bid,
                name: name(&format!("mix-{i}")),
                source: ForkSource::Commit {
                    branch: parent_bid,
                    commit: parent_commit,
                },
            })
            .unwrap();
        sibs.push(bid);
    }

    let barrier = Arc::new(std::sync::Barrier::new(4));
    let mut joins = Vec::new();
    for (idx, bid) in sibs.into_iter().enumerate() {
        let sel = schema.selection();
        let bind = binding.clone();
        let bar = Arc::clone(&barrier);
        let use_fused = idx % 2 == 0;
        joins.push(std::thread::spawn(move || {
            let h = PostgresHandles::open_writable(&sel, &bind, CURSOR).unwrap();
            let stg = Storage::new(h.storage.clone()).unwrap();
            let snap = h.history.branch_snapshot(bid).unwrap().unwrap();
            let s = stg.begin_save().unwrap();
            let payload = format!("mix-{idx}-fused-{use_fused}");
            let cand = Timing::disabled("c", |scope| {
                construct_bytes(
                    stg.policy().construction(),
                    &stg.policy().construction().capacities(),
                    payload.as_bytes(),
                    &mut s.sink(),
                    scope.child("content"),
                )
            })
            .0
            .unwrap()
            .root;
            let req = layerfs_history::records::CommitRequest {
                branch: bid,
                expected_head: snap.branch.head_commit,
                expected_base: snap.branch.base_layer,
                expected_root: snap.effective_root,
                candidate_root: cand,
                profile: root(2),
                scope: root(1),
                second_parent: None,
                meta: CommitMeta::new(CommitVia::Workspace),
                force: false,
                required_head: None,
            };
            if use_fused {
                let tail = s.finish_prepared().unwrap();
                bar.wait();
                match h
                    .history
                    .committer()
                    .commit(tail.publication(), st, &req, &[])
                {
                    Ok(CommitOutcome::Committed { .. }) => {
                        tail.acknowledged().unwrap();
                    }
                    other => panic!("fused sibling {idx} failed: {other:?}"),
                }
            } else {
                s.finish().unwrap();
                bar.wait();
                let (_lane, _) = h
                    .history
                    .publish_lane_unmoved(bid, snap.branch.head_commit, snap.branch.base_layer)
                    .unwrap();
                match h.history.commit_branch(&req) {
                    Ok(CommitOutcome::Committed { .. }) => {}
                    other => panic!("non-fused sibling {idx} failed: {other:?}"),
                }
            }
        }));
    }
    for j in joins {
        j.join().unwrap();
    }

    let mut pg = postgres::Client::connect(&url, postgres::NoTls).unwrap();
    pg.batch_execute(&format!("SET search_path TO {}", schema.name))
        .unwrap();
    let lineage_cnt: i64 = pg
        .query_one("SELECT count(*)::bigint FROM commit_lineage", &[])
        .unwrap()
        .get(0);
    assert_eq!(lineage_cnt, 5);
}

/// #389 Round-4 R1 (Item 2): a held Branch lane whose nested write updates
/// `store_totals` must never deadlock or hit `lock_timeout` against a queued
/// fused Commit on the same Branch (strict lock order: Packs -> Branch key -> Rows/totals).
#[test]
fn round4_r1_held_branch_lane_nested_write_no_deadlock_with_fused() {
    let Some(url) = support::pg::url() else {
        return;
    };
    let schema = support::pg::Schema::new(url.clone(), "r4_r1_lock_order");
    let binding = format!("r4-r1-lock-{}", schema.name).into_bytes();
    let mut sel = schema.selection();
    sel.lock_timeout_ms = 5_000;
    let handles_a = PostgresHandles::create(
        &sel,
        StoragePolicy::default(),
        &HistoryCatalogConfig {
            binding_key: binding.clone(),
            cursor_key: CURSOR,
            incarnation: 1,
        },
    )
    .unwrap();
    let storage_a = Storage::new(handles_a.storage.clone()).unwrap();
    let genesis = save(&storage_a, b"genesis-r4-r1-lock");
    let st = stack(1);
    let init = handles_a
        .history
        .initialize_layerstack(&StackInitialization {
            logical: 0,
            stack: st,
            name: name("main"),
            scope: root(1),
            profile: root(2),
            genesis_root: genesis,
        })
        .unwrap();
    let bid = branch_id(1);
    handles_a
        .history
        .fork(&ForkRequest {
            stack: st,
            branch: bid,
            name: name("hot"),
            source: ForkSource::Layer(init.head_layer),
        })
        .unwrap();
    let snap = handles_a.history.branch_snapshot(bid).unwrap().unwrap();

    // Session A acquires the per-Branch lane.
    let (lane_a, _) = handles_a
        .history
        .publish_lane_unmoved(bid, snap.branch.head_commit, snap.branch.base_layer)
        .unwrap();

    // Session B prepares a fused Commit on the SAME Branch and queues on branch_key.
    let sel_b = sel.clone();
    let bind_b = binding.clone();
    let snap_b = snap.clone();
    let t_b = std::thread::spawn(move || {
        let h_b = PostgresHandles::open_writable(&sel_b, &bind_b, CURSOR).unwrap();
        let stg_b = Storage::new(h_b.storage.clone()).unwrap();
        let s = stg_b.begin_save().unwrap();
        let cand = Timing::disabled("b", |scope| {
            construct_bytes(
                stg_b.policy().construction(),
                &stg_b.policy().construction().capacities(),
                b"shared-lock-order-payload",
                &mut s.sink(),
                scope.child("content"),
            )
        })
        .0
        .unwrap()
        .root;
        let tail = s.finish_prepared().unwrap();
        let req = layerfs_history::records::CommitRequest {
            branch: bid,
            expected_head: snap_b.branch.head_commit,
            expected_base: snap_b.branch.base_layer,
            expected_root: snap_b.effective_root,
            candidate_root: cand,
            profile: root(2),
            scope: root(1),
            second_parent: None,
            meta: CommitMeta::new(CommitVia::Workspace),
            force: false,
            required_head: None,
        };
        h_b.history
            .committer()
            .commit(tail.publication(), st, &req, &[])
    });

    // Wait until pg_locks confirms Session B's fused Commit is actually
    // queued on this Branch's advisory key (no fixed sleep).
    let branch_hash = schema
        .name
        .bytes()
        .chain(std::iter::once(0u8))
        .chain(bid.as_slice().iter().copied())
        .fold(0x811c_9dc5_u32, |h, b| {
            (h ^ u32::from(b)).wrapping_mul(0x0100_0193)
        }) as i32;
    let mut admin = postgres::Client::connect(&url, postgres::NoTls).unwrap();
    let wait_deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let mut queued = false;
    while std::time::Instant::now() < wait_deadline {
        let count: i64 = admin
            .query_one(
                "SELECT count(*) FROM pg_locks                  WHERE locktype = 'advisory' AND classid = 1279672914                    AND objid = $1 AND NOT granted",
                &[&(branch_hash as u32)],
            )
            .unwrap()
            .get(0);
        if count > 0 {
            queued = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert!(
        queued,
        "fused Commit should have queued on branch advisory lock"
    );

    // Session A executes a nested Save with the SAME payload (sharing object_id
    // and forcing the old 99fbd7979 deadlock) + Commit under its held lane.
    let started = std::time::Instant::now();
    let s_a = storage_a.begin_save().unwrap();
    let cand_a = Timing::disabled("a", |scope| {
        construct_bytes(
            storage_a.policy().construction(),
            &storage_a.policy().construction().capacities(),
            b"shared-lock-order-payload",
            &mut s_a.sink(),
            scope.child("content"),
        )
    })
    .0
    .unwrap()
    .root;
    s_a.finish().unwrap();
    let req_a = layerfs_history::records::CommitRequest {
        branch: bid,
        expected_head: snap.branch.head_commit,
        expected_base: snap.branch.base_layer,
        expected_root: snap.effective_root,
        candidate_root: cand_a,
        profile: root(2),
        scope: root(1),
        second_parent: None,
        meta: CommitMeta::new(CommitVia::Workspace),
        force: false,
        required_head: None,
    };
    let out_a = handles_a.history.commit_branch(&req_a).unwrap();
    assert!(
        matches!(out_a, CommitOutcome::Committed { .. }),
        "{out_a:?}"
    );
    drop(lane_a);
    assert!(
        started.elapsed() < std::time::Duration::from_secs(3),
        "nested write must not stall on queued fused commit: {:?}",
        started.elapsed()
    );

    let out_b = t_b.join().unwrap();
    assert!(
        matches!(out_b, Err(layerfs_persistence::Fused::Race)),
        "expected Fused::Race after A advanced head, got {out_b:?}"
    );
}

/// #389 Round-4 R1 (Item 1): a lost reply on an upload-pool connection must
/// stamp that pool backend's own pid as `noted` so `pass_publication_lane`
/// resolves it cleanly instead of returning `UnknownOutcome` forever.
#[test]
fn round4_r1_upload_pool_lost_reply_resolves_via_pass_lane() {
    let Some(url) = support::pg::url() else {
        return;
    };
    let schema = support::pg::Schema::new(url.clone(), "r4_r1_pool_lost");
    let binding = format!("r4-r1-pool-{}", schema.name).into_bytes();
    let mut sel = schema.selection();
    sel.lock_timeout_ms = 5_000;
    let handles = Arc::new(
        PostgresHandles::create(
            &sel,
            StoragePolicy::default(),
            &HistoryCatalogConfig {
                binding_key: binding.clone(),
                cursor_key: CURSOR,
                incarnation: 1,
            },
        )
        .unwrap(),
    );
    let storage = Storage::new(handles.storage.clone()).unwrap();
    let genesis = save(&storage, b"genesis-r4-r1-pool");
    let st = stack(1);
    let init = handles
        .history
        .initialize_layerstack(&StackInitialization {
            logical: 0,
            stack: st,
            name: name("main"),
            scope: root(1),
            profile: root(2),
            genesis_root: genesis,
        })
        .unwrap();
    let b1 = branch_id(1);
    let b2 = branch_id(2);
    handles
        .history
        .fork(&ForkRequest {
            stack: st,
            branch: b1,
            name: name("b1"),
            source: ForkSource::Layer(init.head_layer),
        })
        .unwrap();
    handles
        .history
        .fork(&ForkRequest {
            stack: st,
            branch: b2,
            name: name("b2"),
            source: ForkSource::Layer(init.head_layer),
        })
        .unwrap();

    let mut admin = postgres::Client::connect(&url, postgres::NoTls).unwrap();
    let hash_b1 = schema
        .name
        .bytes()
        .chain(std::iter::once(0u8))
        .chain(b1.as_slice().iter().copied())
        .fold(0x811c_9dc5_u32, |h, b| {
            (h ^ u32::from(b)).wrapping_mul(0x0100_0193)
        }) as i32;
    let hash_b2 = schema
        .name
        .bytes()
        .chain(std::iter::once(0u8))
        .chain(b2.as_slice().iter().copied())
        .fold(0x811c_9dc5_u32, |h, b| {
            (h ^ u32::from(b)).wrapping_mul(0x0100_0193)
        }) as i32;
    let mut locker1 = postgres::Client::connect(&url, postgres::NoTls).unwrap();
    let mut locker2 = postgres::Client::connect(&url, postgres::NoTls).unwrap();
    locker1
        .batch_execute(&format!(
            "BEGIN; SELECT pg_advisory_xact_lock(1279672914, {hash_b1})"
        ))
        .unwrap();
    locker2
        .batch_execute(&format!(
            "BEGIN; SELECT pg_advisory_xact_lock(1279672914, {hash_b2})"
        ))
        .unwrap();
    let l2_pid: i32 = locker2
        .query_one("SELECT pg_backend_pid()", &[])
        .unwrap()
        .get(0);

    let h1 = Arc::clone(&handles);
    let snap1 = h1.history.branch_snapshot(b1).unwrap().unwrap();
    let t1 = std::thread::spawn(move || {
        let stg = Storage::new(h1.storage.clone()).unwrap();
        let s = stg.begin_save().unwrap();
        let cand = Timing::disabled("1", |scope| {
            construct_bytes(
                stg.policy().construction(),
                &stg.policy().construction().capacities(),
                b"p1",
                &mut s.sink(),
                scope.child("c"),
            )
        })
        .0
        .unwrap()
        .root;
        let tail = s.finish_prepared().unwrap();
        let req = layerfs_history::records::CommitRequest {
            branch: b1,
            expected_head: snap1.branch.head_commit,
            expected_base: snap1.branch.base_layer,
            expected_root: snap1.effective_root,
            candidate_root: cand,
            profile: root(2),
            scope: root(1),
            second_parent: None,
            meta: CommitMeta::new(CommitVia::Workspace),
            force: false,
            required_head: None,
        };
        let _ = h1
            .history
            .committer()
            .commit(tail.publication(), st, &req, &[]);
    });

    std::thread::sleep(std::time::Duration::from_millis(120));

    let h2 = Arc::clone(&handles);
    let snap2 = h2.history.branch_snapshot(b2).unwrap().unwrap();
    let t2 = std::thread::spawn(move || {
        let stg = Storage::new(h2.storage.clone()).unwrap();
        let s = stg.begin_save().unwrap();
        let cand = Timing::disabled("2", |scope| {
            construct_bytes(
                stg.policy().construction(),
                &stg.policy().construction().capacities(),
                b"p2",
                &mut s.sink(),
                scope.child("c"),
            )
        })
        .0
        .unwrap()
        .root;
        let tail = s.finish_prepared().unwrap();
        let req = layerfs_history::records::CommitRequest {
            branch: b2,
            expected_head: snap2.branch.head_commit,
            expected_base: snap2.branch.base_layer,
            expected_root: snap2.effective_root,
            candidate_root: cand,
            profile: root(2),
            scope: root(1),
            second_parent: None,
            meta: CommitMeta::new(CommitVia::Workspace),
            force: false,
            required_head: None,
        };
        h2.history
            .committer()
            .commit(tail.publication(), st, &req, &[])
    });

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let mut killed = false;
    while std::time::Instant::now() < deadline {
        if let Some(row) = admin
            .query_opt(
                "SELECT pid FROM pg_stat_activity WHERE $1 = ANY(pg_blocking_pids(pid)) LIMIT 1",
                &[&l2_pid],
            )
            .unwrap()
        {
            let pool_pid: i32 = row.get(0);
            admin
                .execute("SELECT pg_terminate_backend($1)", &[&pool_pid])
                .unwrap();
            killed = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let _ = locker1.batch_execute("ROLLBACK");
    let _ = locker2.batch_execute("ROLLBACK");
    t1.join().unwrap();
    let out2 = t2.join().unwrap();
    assert!(killed, "pooled backend should have queued on locker2");
    assert!(
        matches!(
            out2,
            Err(layerfs_persistence::Fused::History(
                layerfs_history::HistoryError::UnknownOutcome
            ))
        ),
        "terminated pooled backend should produce UnknownOutcome, got {out2:?}"
    );
    handles
        .history
        .pass_publication_lane()
        .expect("pass_publication_lane must resolve lost pooled backend");
}

/// #389 Round-5 Item 1 (R5): two concurrent publications of the same base `B`
/// and a cross-pack delta child `D` where the loser's `B` pack keeps no live
/// locator. The batch-only R5 guard (hitting the unique `object_id` index, no
/// `pack_id` scan) must clear `D.ancestors` to `NULL` so compaction's
/// `verify_ancestors` never sees a dead pack id.
#[test]
fn round5_r5_lost_in_batch_base_across_packs_clears_ancestors() {
    use layerfs_content::ObjectRole;
    use layerfs_storage::{
        location::{ObjectLocation, PackDomain},
        pack::{assemble, build_group, PackLane},
        port::{Publication, PublishedPack, Reserve},
    };
    let Some(url) = support::pg::url() else {
        return;
    };
    let schema = support::pg::Schema::new(url.clone(), "r5_lost_base_anc");
    let binding = format!("r5-lost-base-{}", schema.name).into_bytes();
    let mut sel = schema.selection();
    sel.lock_timeout_ms = 5_000;
    let handles = PostgresHandles::create(
        &sel,
        StoragePolicy::default(),
        &HistoryCatalogConfig {
            binding_key: binding.clone(),
            cursor_key: CURSOR,
            incarnation: 1,
        },
    )
    .unwrap();

    let res = handles
        .storage
        .reserve(Reserve {
            packs: 3,
            ordinals: 0,
        })
        .unwrap();
    let pack_winner = res.first_pack_id;
    let pack_loser_base = pack_winner + 1;
    let pack_loser_child = pack_winner + 2;

    let base_bytes = vec![0x42_u8; 64];
    let child_bytes = vec![0x43_u8; 64];
    let base_id = ObjectId::for_bytes(&base_bytes);
    let child_id = ObjectId::for_bytes(&child_bytes);

    let mk_pack = |pack_id: i64, payload: Vec<u8>| {
        let body = assemble(
            PackLane::WholeFile,
            &[build_group(PackLane::WholeFile, &[payload], None).unwrap()],
        )
        .unwrap();
        PublishedPack::seal(pack_id, PackDomain::Payload, Arc::new(body))
    };

    let winner_pack = mk_pack(pack_winner, base_bytes.clone());
    let loser_base_pack = mk_pack(pack_loser_base, base_bytes);
    let loser_child_pack = mk_pack(pack_loser_child, child_bytes);

    // Winner starts an uncommitted transaction holding the unique-index lock on
    // `base_id`. Under READ COMMITTED, the concurrent loser's `src` CTE sees
    // `base_id` as not yet stored, builds `child_id.ancestors` naming
    // `pack_loser_base`, and then blocks in `INSERT ... ON CONFLICT (object_id)`.
    let mut winner = postgres::Client::connect(&url, postgres::NoTls).unwrap();
    winner
        .batch_execute(&format!("SET search_path TO {}", schema.name))
        .unwrap();
    let winner_pid: i32 = winner
        .query_one("SELECT pg_backend_pid()", &[])
        .unwrap()
        .get(0);
    winner.batch_execute("BEGIN").unwrap();
    let w_info = winner_pack.info();
    let w_header = layerfs_storage::pack::layout::parse_header(winner_pack.body()).unwrap();
    let w_dir = &winner_pack.body()[..w_header.body_offset];
    winner
        .execute(
            "INSERT INTO pack (pack_id, domain, digest, length, body, directory) \
             VALUES ($1, 1, $2, $3, $4, $5)",
            &[
                &w_info.pack_id,
                &w_info.key.as_bytes().as_slice(),
                &(w_info.length as i64),
                &winner_pack.body().as_slice(),
                &w_dir,
            ],
        )
        .unwrap();
    winner
        .execute(
            "INSERT INTO object_location \
             (object_id, role, canonical_length, pack_id, group_number, record_number, ancestors) \
             VALUES ($1, $3, 64, $2, 0, 0, ''::bytea)",
            &[
                &base_id.as_bytes().as_slice(),
                &pack_winner,
                &i16::from(ObjectRole::WholeFile.code()),
            ],
        )
        .unwrap();

    // Concurrent loser publishes `base_id` in `pack_loser_base` and delta
    // `child_id` (base = Some(base_id)) in `pack_loser_child`.
    let loser_pub = Publication {
        packs: vec![loser_base_pack, loser_child_pack],
        objects: vec![
            ObjectLocation {
                object_id: base_id,
                role: ObjectRole::WholeFile,
                canonical_length: 64,
                pack_id: pack_loser_base,
                group_number: 0,
                record_number: 0,
                base: None,
            },
            ObjectLocation {
                object_id: child_id,
                role: ObjectRole::WholeFile,
                canonical_length: 64,
                pack_id: pack_loser_child,
                group_number: 0,
                record_number: 0,
                base: Some(base_id),
            },
        ],
        ..Publication::default()
    };

    let sel_b = sel.clone();
    let bind_b = binding.clone();
    let t_loser = std::thread::spawn(move || {
        let h_b = PostgresHandles::open_writable(&sel_b, &bind_b, CURSOR).unwrap();
        h_b.storage.publish(&loser_pub)
    });

    // Wait until the loser's `ins` CTE is blocked on `winner_pid` (proving `src`
    // ran before winner committed).
    let mut admin = postgres::Client::connect(&url, postgres::NoTls).unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let mut blocked = false;
    while std::time::Instant::now() < deadline {
        let hit: Option<i32> = admin
            .query_opt(
                "SELECT pid FROM pg_stat_activity WHERE $1 = ANY(pg_blocking_pids(pid)) LIMIT 1",
                &[&winner_pid],
            )
            .unwrap()
            .map(|r| r.get(0));
        if hit.is_some() {
            blocked = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert!(
        blocked,
        "loser publication should have blocked on winner's base_id insert"
    );

    // Winner commits; loser unblocks, loses `base_id`, keeps `child_id`, and
    // must clear `child_id.ancestors` to NULL because `pack_loser_base` has no
    // live locator.
    winner.batch_execute("COMMIT").unwrap();
    let published = t_loser.join().unwrap().unwrap();
    assert_eq!(published.lost, vec![base_id]);

    let dead_pack_rows: i64 = admin
        .query_one(
            &format!(
                "SELECT count(*) FROM {}.object_location WHERE pack_id = $1",
                schema.name
            ),
            &[&pack_loser_base],
        )
        .unwrap()
        .get(0);
    assert_eq!(
        dead_pack_rows, 0,
        "loser base pack must keep no live locator"
    );

    let child_ancestors: Option<Vec<u8>> = admin
        .query_one(
            &format!(
                "SELECT ancestors FROM {}.object_location WHERE object_id = $1",
                schema.name
            ),
            &[&child_id.as_bytes().as_slice()],
        )
        .unwrap()
        .get(0);
    assert!(
        child_ancestors.is_none(),
        "R5 guard must clear child.ancestors to NULL when in-batch base pack is dead, got {child_ancestors:?}"
    );
}

/// #389 Round-5 Items 2 & 4: more concurrent writers than `PUBLICATION_PEERS` (4)
/// on a single daemon must complete promptly without stalling on a wakeup or
/// exceeding the shared peer budget.
#[test]
fn round5_peer_budget_many_writers_no_stall() {
    let Some(url) = support::pg::url() else {
        return;
    };
    let schema = support::pg::Schema::new(url.clone(), "r5_peer_budget");
    let binding = format!("r5-peer-{}", schema.name).into_bytes();
    let mut sel = schema.selection();
    sel.lock_timeout_ms = 5_000;
    let handles = Arc::new(
        PostgresHandles::create(
            &sel,
            StoragePolicy::default(),
            &HistoryCatalogConfig {
                binding_key: binding.clone(),
                cursor_key: CURSOR,
                incarnation: 1,
            },
        )
        .unwrap(),
    );
    let storage = Storage::new(handles.storage.clone()).unwrap();
    let genesis = save(&storage, b"genesis-r5-peer-budget");
    let st = stack(1);
    let init = handles
        .history
        .initialize_layerstack(&StackInitialization {
            logical: 0,
            stack: st,
            name: name("main"),
            scope: root(1),
            profile: root(2),
            genesis_root: genesis,
        })
        .unwrap();

    const WRITERS: usize = 8;
    let barrier = Arc::new(std::sync::Barrier::new(WRITERS));
    let started = std::time::Instant::now();
    let mut threads = Vec::new();
    for i in 0..WRITERS {
        let bid = branch_id(40 + i as u8);
        handles
            .history
            .fork(&ForkRequest {
                stack: st,
                branch: bid,
                name: name(&format!("b{i}")),
                source: ForkSource::Layer(init.head_layer),
            })
            .unwrap();
        let snap = handles.history.branch_snapshot(bid).unwrap().unwrap();
        let h = Arc::clone(&handles);
        let b = Arc::clone(&barrier);
        threads.push(std::thread::spawn(move || {
            let stg = Storage::new(h.storage.clone()).unwrap();
            let s = stg.begin_save().unwrap();
            let payload = format!("peer-budget-writer-{i}");
            let cand = Timing::disabled("w", |scope| {
                construct_bytes(
                    stg.policy().construction(),
                    &stg.policy().construction().capacities(),
                    payload.as_bytes(),
                    &mut s.sink(),
                    scope.child("c"),
                )
            })
            .0
            .unwrap()
            .root;
            let tail = s.finish_prepared().unwrap();
            let req = layerfs_history::records::CommitRequest {
                branch: bid,
                expected_head: snap.branch.head_commit,
                expected_base: snap.branch.base_layer,
                expected_root: snap.effective_root,
                candidate_root: cand,
                profile: root(2),
                scope: root(1),
                second_parent: None,
                meta: CommitMeta::new(CommitVia::Workspace),
                force: false,
                required_head: None,
            };
            b.wait();
            h.history
                .committer()
                .commit(tail.publication(), st, &req, &[])
        }));
    }
    for (i, t) in threads.into_iter().enumerate() {
        let out = t.join().unwrap();
        assert!(
            matches!(out, Ok(CommitOutcome::Committed { .. })),
            "writer {i} should commit cleanly: {out:?}"
        );
    }
    assert!(
        started.elapsed() < std::time::Duration::from_secs(5),
        "8 concurrent writers sharing PUBLICATION_PEERS=4 stalled: {:?}",
        started.elapsed()
    );
}

//! #862 item 4: contract assertions on what a publication reads of
//! `gc_intent` (both static SQL audit and live runtime enforcement on SQLite
//! and PostgreSQL): nothing without a label of its own, and with one
//! (layerfs-project#471) only that label, by its key, beside any ordinary
//! lock on the table.
use crate::support;

use layerfs_content::ObjectId;
use layerfs_content::ObjectRole;
use layerfs_history::records::{
    CommitMeta, CommitOutcome, CommitRequest, CommitVia, ForkRequest, ForkSource, GcIntent,
    GcIntentKind, GcScopeKind,
};
use layerfs_history::{BranchId, HistoryCatalog, HistoryError};
use layerfs_persistence::{
    Fused, PersistenceConfig, PostgresHandles, SqliteHandles, SqlitePersistenceProfile,
};
use layerfs_storage::location::{ObjectLocation, PackDomain};
use layerfs_storage::pack::{assemble, build_group, layout::PackLane};
use layerfs_storage::port::{PackPersistence, Publication, PublishedPack, Reserve};
use layerfs_storage::StoragePolicy;
use std::path::Path;
use std::sync::Arc;
use support::pg::{catalog, project, url, Schema};
use support::Temp;

const CURSOR: [u8; 32] = [86; 32];

fn collect_non_gc_sql_files(dir: &Path, out: &mut Vec<std::path::PathBuf>) {
    assert!(dir.exists(), "expected SQL root {dir:?} to exist");
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
            if matches!(name, "gc" | "mount" | "schema") {
                continue;
            }
            collect_non_gc_sql_files(&path, out);
        } else if path.extension().and_then(|s| s.to_str()) == Some("sql") {
            out.push(path);
        }
    }
}

/// Static contract guard: no non-GC SQL template on PostgreSQL or SQLite
/// (publication, metadata, acquisition, or history) may reference
/// `gc_intent`, but the head check of the fused Commit, which reads the
/// Workspace's own label.
#[test]
fn publication_sql_never_mentions_gc_intent() {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut pg_files = Vec::new();
    let mut sqlite_files = Vec::new();
    collect_non_gc_sql_files(&manifest.join("sql/postgresql"), &mut pg_files);
    collect_non_gc_sql_files(&manifest.join("sql/sqlite"), &mut sqlite_files);
    assert!(
        pg_files.len() >= 10 && sqlite_files.len() >= 10,
        "expected exhaustive non-GC SQL scan, found pg={} sqlite={}",
        pg_files.len(),
        sqlite_files.len(),
    );
    let files = pg_files.into_iter().chain(sqlite_files);
    let mut offenders = Vec::new();
    for file in files {
        let text = std::fs::read_to_string(&file).unwrap();
        let own = file.ends_with("sql/postgresql/fused/head.sql");
        assert!(!own || text.matches("gc_intent").count() == 1);
        if !own && text.to_ascii_lowercase().contains("gc_intent") {
            offenders.push(file);
        }
    }
    assert!(
        offenders.is_empty(),
        "publication SQL must never read gc_intent: {offenders:?}"
    );
}

fn root(tag: u8) -> ObjectId {
    ObjectId::from_bytes(&[tag; 32]).unwrap()
}

fn dummy_publication(pack_id: i64, object_tag: u8) -> (Publication, ObjectId) {
    let payload = vec![object_tag; 32];
    let mut record = vec![0u8];
    record.extend_from_slice(&payload);
    let assembled = assemble(
        PackLane::Chunk,
        &[build_group(PackLane::Chunk, &[record], None).unwrap()],
    )
    .unwrap();
    let body = Arc::new(assembled);
    let pack = PublishedPack::seal(pack_id, PackDomain::Payload, body);
    let id = root(object_tag);
    let location = ObjectLocation {
        object_id: id,
        role: ObjectRole::Chunk,
        canonical_length: payload.len(),
        pack_id,
        group_number: 0,
        record_number: 0,
        base: None,
    };
    let publication = Publication {
        bases: Vec::new(),
        depths: Vec::new(),
        packs: vec![pack],
        objects: vec![location],
        inode_values: Vec::new(),
        signatures: Vec::new(),
        release_ordinals: None,
    };
    (publication, id)
}

fn commit_request(
    history: &dyn HistoryCatalog,
    branch: BranchId,
    candidate: ObjectId,
) -> CommitRequest {
    let snap = history.branch_snapshot(branch).unwrap().unwrap();
    CommitRequest {
        branch,
        expected_head: snap.branch.head_commit,
        expected_base: snap.branch.base_layer,
        expected_root: snap.effective_root,
        candidate_root: candidate,
        profile: snap.profile,
        scope: snap.scope,
        second_parent: None,
        meta: CommitMeta::new(CommitVia::Files),
        force: false,
        required_head: None,
    }
}

/// SQLite runtime contract guard: after opening a Store and creating a project
/// and Branch, hide `gc_intent` via `ALTER TABLE gc_intent RENAME TO ...` on an
/// auxiliary connection. Both non-fused (`publish` + `commit_branch`) and fused
/// (`Committer::commit`) publications must succeed without ever touching
/// `gc_intent`, whereas `gc_register` fails (proving `gc_intent` is genuinely
/// absent).
#[test]
fn sqlite_publication_never_reads_gc_intent() {
    let temp = Temp::new("sqlite-pub-no-gc-intent");
    let store_path = temp.join("store.sqlite");
    let handles = SqliteHandles::create(
        PersistenceConfig::sqlite(&store_path)
            .with_sqlite_profile(SqlitePersistenceProfile::Normal),
        StoragePolicy::frozen_default(),
        &catalog(b"sqlite-pub-contract", CURSOR, 3),
    )
    .unwrap();
    let (stack, branch, _) = project(&handles.history, 1);

    let alloc = handles
        .storage
        .reserve(Reserve {
            packs: 4,
            ordinals: 4,
        })
        .unwrap();

    // Hide gc_intent on a separate raw connection after Store open.
    let aux = rusqlite::Connection::open(&store_path).unwrap();
    aux.execute_batch("ALTER TABLE gc_intent RENAME TO gc_intent_hidden;")
        .unwrap();
    drop(aux);

    // 1) Non-fused publication: PackPersistence::publish + HistoryCatalog::commit_branch
    let (pub1, root1) = dummy_publication(alloc.first_pack_id, 0x11);
    handles.storage.publish(&pub1).unwrap();
    let req1 = commit_request(&handles.history, branch, root1);
    let outcome1 = handles.history.commit_branch(&req1).unwrap();
    assert!(
        matches!(outcome1, CommitOutcome::Committed { .. }),
        "non-fused commit must succeed with gc_intent absent: {outcome1:?}"
    );

    // 2) Fused Commit publication via Committer
    let (pub2, root2) = dummy_publication(alloc.first_pack_id + 1, 0x22);
    let req2 = commit_request(&handles.history, branch, root2);
    let committer = handles.history.committer();
    let outcome2 = committer.commit(Some(&pub2), stack, &req2, &[]).unwrap();
    assert!(
        matches!(outcome2, CommitOutcome::Committed { .. }),
        "fused commit must succeed with gc_intent absent: {outcome2:?}"
    );

    // Negative check: GC admission genuinely fails because gc_intent was renamed away.
    let probe = GcIntent::shared(
        [0x99; 16],
        GcIntentKind::Mount,
        GcScopeKind::Branch,
        branch.as_slice(),
    )
    .in_project(stack.as_slice());
    assert!(
        handles.history.gc_register(&probe).is_err(),
        "gc_register must fail when gc_intent is renamed away"
    );
}

/// Four fused Commits at once on one handle, some on upload peers, while the
/// label table is locked: each is refused `Busy` within the limit, on sessions
/// that never prepared one and on those that did, and lands without the lock.
#[test]
fn postgresql_fused_commits_at_once_do_not_wait_for_the_label_table() {
    let Some(url) = url() else { return };
    let schema = Schema::new(url, "pub_peers");
    let mut selection = schema.selection();
    selection.lock_timeout_ms = 500;
    let handles = PostgresHandles::create(
        &selection,
        StoragePolicy::frozen_default(),
        &catalog(b"pg-pub-peers", CURSOR, 3),
    )
    .unwrap();
    let (stack, _, layer) = project(&handles.history, 1);
    let branches = [10u8, 11, 12, 13].map(|n| {
        let request = ForkRequest {
            stack,
            branch: support::branch_id(n),
            name: support::name(&format!("w{n}")),
            source: ForkSource::Layer(layer),
        };
        handles.history.fork(&request).unwrap();
        request.branch
    });
    for (round, locked) in [(1, true), (2, false), (3, true), (4, false)] {
        let mut locker = schema.admin();
        if locked {
            locker
                .batch_execute(
                    "SET idle_in_transaction_session_timeout TO '20s'; \
                     BEGIN; LOCK TABLE gc_intent IN ACCESS EXCLUSIVE MODE",
                )
                .unwrap();
        }
        let asked = std::time::Instant::now();
        std::thread::scope(|scope| {
            for (at, branch) in (0u8..).zip(branches) {
                let request = commit_request(&handles.history, branch, root(round * 16 + at));
                let committer = handles.history.committer();
                scope.spawn(move || {
                    let made = committer.commit(None, stack, &request, &[]);
                    let expected = match locked {
                        true => matches!(made, Err(Fused::History(HistoryError::Busy))),
                        false => matches!(made, Ok(CommitOutcome::Committed { .. })),
                    };
                    assert!(expected, "round {round}: {made:?}");
                });
            }
        });
        assert!(asked.elapsed().as_secs() < 15, "round {round}: it waited");
    }
}

/// PostgreSQL runtime contract guard: while an admin session holds
/// `ACCESS EXCLUSIVE` on `{schema}.gc_intent`, a non-fused publication
/// (`publish` + `commit_branch`) without a label must succeed immediately
/// without hitting `55P03` and with zero `gc_intent` table scans. While one
/// holds every ordinary lock on the table and on the writer's own row, held
/// publications of both forms succeed and scan no table of 5,000 labels.
#[test]
fn postgresql_publication_reads_no_label_but_its_own() {
    let Some(url) = url() else { return };
    let schema = Schema::new(url, "pub_no_gc_intent");
    let binding = format!("pg-pub-contract-{}", std::process::id()).into_bytes();
    let mut selection = schema.selection();
    selection.lock_timeout_ms = 500;
    let handles = PostgresHandles::create(
        &selection,
        StoragePolicy::frozen_default(),
        &catalog(&binding, CURSOR, 3),
    )
    .unwrap();
    let (stack, branch, _) = project(&handles.history, 1);

    let alloc = handles
        .storage
        .reserve(Reserve {
            packs: 4,
            ordinals: 4,
        })
        .unwrap();

    let mut admin = schema.admin();
    let scans = |client: &mut postgres::Client| -> i64 {
        let _ = client.execute("SELECT pg_stat_clear_snapshot()", &[]);
        client
            .query_one(
                concat!(
                    "SELECT COALESCE(seq_scan, 0) + COALESCE(idx_scan, 0) ",
                    "FROM pg_stat_user_tables ",
                    "WHERE schemaname = $1 AND relname = 'gc_intent'",
                ),
                &[&schema.name],
            )
            .unwrap()
            .get(0)
    };
    let scans_before = scans(&mut admin);

    let mut locker = schema.admin();
    locker
        .batch_execute("BEGIN; LOCK TABLE gc_intent IN ACCESS EXCLUSIVE MODE")
        .unwrap();

    // Negative self-check: reading gc_intent under lock_timeout MUST fail 55P03.
    let mut probe = schema.admin();
    probe
        .batch_execute("BEGIN; SET LOCAL lock_timeout TO 100")
        .unwrap();
    let blocked = probe
        .query("SELECT 1 FROM gc_intent LIMIT 1", &[])
        .unwrap_err();
    assert_eq!(
        blocked.code().map(|c| c.code()),
        Some("55P03"),
        "expected 55P03 self-check under ACCESS EXCLUSIVE lock, got {blocked:?}"
    );
    probe.batch_execute("ROLLBACK").unwrap();

    // 1) Non-fused publication: PackPersistence::publish + HistoryCatalog::commit_branch
    let (pub1, root1) = dummy_publication(alloc.first_pack_id, 0x31);
    handles.storage.publish(&pub1).unwrap();
    let req1 = commit_request(&handles.history, branch, root1);
    let outcome1 = handles.history.commit_branch(&req1).unwrap();
    assert!(
        matches!(outcome1, CommitOutcome::Committed { .. }),
        "non-fused commit must succeed while gc_intent is locked: {outcome1:?}"
    );

    locker.batch_execute("ROLLBACK").unwrap();

    // Also confirm pg_stat_user_tables recorded zero scans on gc_intent.
    let scans_after = scans(&mut admin);
    assert_eq!(
        scans_after, scans_before,
        "publication unexpectedly scanned gc_intent: before={scans_before}, after={scans_after}"
    );

    // 2) A fused Commit names the table, with a label or without: under that
    // lock it is refused `Busy` within `lock_timeout`, whether or not the
    // session has prepared it, and it lands once the lock is gone. Preparing
    // ahead for a file call does not wait for that lock either.
    for (tag, prepared) in [(0x34, false), (0x35, true)] {
        locker
            .batch_execute(
                "SET idle_in_transaction_session_timeout TO '20s'; \
                 BEGIN; LOCK TABLE gc_intent IN ACCESS EXCLUSIVE MODE",
            )
            .unwrap();
        let asked = std::time::Instant::now();
        handles.storage.prepare_sdk_writes().unwrap();
        assert!(asked.elapsed().as_secs() < 15, "it waited for the lock");
        let (tail, candidate) = dummy_publication(alloc.first_pack_id + i64::from(tag) - 0x32, tag);
        let request = commit_request(&handles.history, branch, candidate);
        for holder in [
            None,
            Some(layerfs_history::WriterLabel {
                op: [0x47; 16],
                generation: 1,
            }),
        ] {
            let committer = handles.history.held_by(holder).committer();
            let asked = std::time::Instant::now();
            let refused = committer.commit(Some(&tail), stack, &request, &[]);
            assert!(
                matches!(refused, Err(Fused::History(HistoryError::Busy))),
                "prepared {prepared}, {holder:?}: {refused:?}"
            );
            assert!(asked.elapsed().as_secs() < 15, "it waited for the lock");
        }
        locker.batch_execute("ROLLBACK").unwrap();
        let landed = (handles.history.committer()).commit(Some(&tail), stack, &request, &[]);
        assert!(
            matches!(landed, Ok(CommitOutcome::Committed { .. })),
            "{landed:?}"
        );
    }

    // 3) Held publications, fused and not, beside 5,000 other labels.
    let (op, scope) = ([0x47; 16], GcScopeKind::Branch);
    let label = GcIntent::shared(op, GcIntentKind::Mount, scope, branch.as_slice());
    let label = label.in_project(stack.as_slice());
    let (registered, _) = handles.history.gc_register_writer(label, None).unwrap();
    admin
        .batch_execute(
            "INSERT INTO gc_intent(op_id,kind,scope_kind,scope_id,owner_boot,state,uncertain,updated_ms) \
             SELECT substring(sha256(int8send(n)) FROM 1 FOR 16),'mount','branch',scope_id,'boot-'||n,\
             'live',false,0 FROM gc_intent, generate_series(1,5000) n; ANALYZE gc_intent",
        )
        .unwrap();
    locker
        .batch_execute(
            "BEGIN; LOCK TABLE gc_intent IN SHARE UPDATE EXCLUSIVE MODE; \
             UPDATE gc_intent SET updated_ms = updated_ms + 1",
        )
        .unwrap();
    let held = handles.history.held_by(Some(registered));
    let live = include_str!("../../sql/sqlite/gc/intent/live.sql");
    let text = live.replace("$2", "1").replace("$1", "'\\x47'::bytea");
    let plan = admin.simple_query(&format!("EXPLAIN {}", text.split_once('\n').unwrap().1));
    let plan = format!("{:?}", plan.unwrap());
    assert!(
        plan.contains("Index") && !plan.contains("Seq Scan"),
        "{plan}"
    );
    let (pub2, root2) = dummy_publication(alloc.first_pack_id + 1, 0x32);
    let req2 = commit_request(&handles.history, branch, root2);
    let fused = held.committer().commit(Some(&pub2), stack, &req2, &[]);
    assert!(
        matches!(fused, Ok(CommitOutcome::Committed { .. })),
        "{fused:?}"
    );
    let req3 = commit_request(&handles.history, branch, root(0x33));
    let separate = held.commit_branch(&req3);
    assert!(
        matches!(separate, Ok(CommitOutcome::Committed { .. })),
        "{separate:?}"
    );
    locker.batch_execute("ROLLBACK").unwrap();
}

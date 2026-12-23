//! A Store the previous release created, when each Commit's caller was still
//! named its author (#1104): SQLite schema 4 and PostgreSQL schema 5 as that
//! release wrote them, rebuilt here from a fresh Store by renaming `caller`
//! back to `author` (PostgreSQL renames the CHECK constraint back too) and
//! recording the previous schema exactly as its frozen texts say. The column
//! keeps its place and its values: two Commits, one with `Some("dsh_x_1")`
//! and one with no caller, keep their identities through the refusal, the
//! upgrade and the reads after it, and their values come back as callers.
//! Each previous-schema Store is refused at open by name and upgraded in
//! place by its one step. The PostgreSQL half is NOT_RUN without
//! `LAYERFS_TEST_POSTGRES_URL`.
#![cfg(any(target_os = "macos", target_os = "linux"))]
use crate::support;

use layerfs_history::records::{CommitMeta, CommitOutcome, CommitRequest, CommitVia};
use layerfs_history::{BranchId, CommitId, HistoryCatalog, HistoryCatalogConfig};
use layerfs_persistence::internals;
use layerfs_persistence::upgrade::{
    postgresql_format, postgresql_format_evidence, sqlite_format_evidence, upgrade_postgresql,
    upgrade_sqlite, FormatStatus, UpgradeOutcome, UpgradeRequest,
};
use layerfs_persistence::{
    PersistenceConfig, PostgresHandles, SqliteHandles, SqlitePersistenceProfile,
};
use layerfs_storage::port::PersistenceError;
use std::net::ToSocketAddrs;
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};
use support::Temp;

const BINDING: &[u8] = b"upgrade-previous-schema";

/// One Commit on `branch` by `caller` over its head.
fn commit_by(history: &dyn HistoryCatalog, branch: BranchId, tag: u8, caller: Option<&str>) {
    let mut request = support::pg::commit_request(history, branch, support::root(tag));
    request.meta = CommitMeta {
        caller: caller.map(str::to_owned),
        ..CommitMeta::new(CommitVia::Files)
    };
    match history.commit_branch(&request).unwrap() {
        CommitOutcome::Committed { .. } => {}
        other => panic!("not committed: {other:?}"),
    }
}

/// After the upgrade: the Branch takes a Commit with a caller, which reads
/// back with it, over a head whose identity the upgrade kept; the Commits
/// made before it kept their ids and their values, the NULL one included.
fn takes_a_caller(history: &dyn HistoryCatalog, branch: BranchId, head: CommitId, named: CommitId) {
    assert!(history.commit(head).unwrap().is_some());
    let named_before = history.commit(named).unwrap().unwrap();
    assert_eq!(named_before.meta.caller.as_deref(), Some("dsh_x_1"));
    let unnamed = history.commit(head).unwrap().unwrap();
    assert_eq!(unnamed.meta.caller, None);
    let request = CommitRequest {
        meta: CommitMeta {
            caller: Some("agent-a".to_owned()),
            ..CommitMeta::new(CommitVia::Files)
        },
        ..support::pg::commit_request(history, branch, support::root(9))
    };
    let CommitOutcome::Committed { record, .. } = history.commit_branch(&request).unwrap() else {
        panic!("not committed");
    };
    assert_eq!(record.parent, Some(head));
    let found = history.commit(record.id).unwrap().unwrap();
    assert_eq!(found.meta.caller.as_deref(), Some("agent-a"));
}

fn refused_by_name(opened: Option<PersistenceError>, name: &str) {
    match opened {
        Some(PersistenceError::Refused { status }) => assert!(
            status.starts_with(name)
                && status.contains("caller")
                && status.contains("layerfs store upgrade <store>")
                && layerfs_persistence::upgradable_store(&status)
                && layerfs_persistence::outdated_store(&status).is_some(),
            "{status}"
        ),
        other => panic!("{name}: {other:?}"),
    }
}

fn sqlite_config(path: &Path) -> PersistenceConfig {
    PersistenceConfig::sqlite(path.to_path_buf())
        .with_sqlite_profile(SqlitePersistenceProfile::Normal)
}

fn sqlite_rows(c: &rusqlite::Connection) -> Vec<(String, String, String)> {
    let mut s = c
        .prepare("SELECT type,name,sql FROM sqlite_schema WHERE substr(name,1,7)!='sqlite_' ORDER BY type,name")
        .unwrap();
    let rows = s
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    rows
}

/// The definition text a SQLite Store records for its schema rows.
fn recorded_definition(rows: &[(String, String, String)]) -> String {
    let mut text = String::new();
    for (kind, name, sql) in rows {
        for part in [kind, name, sql] {
            text.push_str(part);
            text.push('\n');
        }
    }
    text
}

fn sqlite_ids(c: &rusqlite::Connection) -> Vec<Vec<u8>> {
    let mut s = c
        .prepare("SELECT commit_id FROM \"commit\" UNION ALL SELECT layer_id FROM layer ORDER BY 1")
        .unwrap();
    let ids = s
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    ids
}

/// Rewrites a fresh SQLite Store into schema 4 as a fresh schema-4 Store is
/// (every schema row byte-identical to the frozen texts'): the column is
/// renamed back to `author` in place, so it keeps its values, the rows are
/// rewritten to the frozen texts and the version cells go back one step.
/// Returns the fresh Store's schema-5 `user_version`.
fn make_sqlite_v4(path: &Path) -> i64 {
    let c = rusqlite::Connection::open(path).unwrap();
    let current: i64 = c
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    let old = current - 20;
    let (source, rows) = internals::sqlite_v4_source_and_rows(old);
    c.execute_batch(
        "ALTER TABLE \"commit\" RENAME COLUMN caller TO author; PRAGMA writable_schema=ON",
    )
    .unwrap();
    for (kind, name, sql) in &rows {
        c.execute(
            "UPDATE sqlite_schema SET sql=?1 WHERE type=?2 AND name=?3",
            [sql, kind, name],
        )
        .unwrap();
    }
    c.execute_batch(&format!(
        "PRAGMA writable_schema=RESET; PRAGMA user_version={old}; \
         UPDATE store_policy SET schema_version={old}; UPDATE history_meta SET schema_version={old}"
    ))
    .unwrap();
    drop(c);
    let c = rusqlite::Connection::open(path).unwrap();
    let live = sqlite_rows(&c);
    assert_eq!(live, rows, "the rebuilt Store is a fresh schema-4 Store");
    let definition = recorded_definition(&live);
    c.execute(
        "UPDATE history_meta SET schema_source=?1, schema_definition=?2",
        [&source, &definition],
    )
    .unwrap();
    let check: String = c
        .query_row("PRAGMA integrity_check", [], |r| r.get(0))
        .unwrap();
    assert_eq!(check, "ok");
    current
}

#[test]
fn a_sqlite_schema_4_store_is_refused_upgraded_and_keeps_its_callers() {
    let temp = Temp::new("upgrade-sqlite-v4");
    let path = temp.join("store.sqlite");
    let config = HistoryCatalogConfig {
        cursor_key: [3; 32],
        binding_key: BINDING.to_vec(),
        incarnation: 1,
    };
    let (branch, head, named) = {
        let history = support::sqlite::create(&path, &config).unwrap();
        let (_, branch, _) = support::pg::project(&history, 1);
        commit_by(&history, branch, 2, Some("dsh_x_1"));
        let named = history
            .branch(branch)
            .unwrap()
            .unwrap()
            .head_commit
            .unwrap();
        commit_by(&history, branch, 3, None);
        let head = history
            .branch(branch)
            .unwrap()
            .unwrap()
            .head_commit
            .unwrap();
        (branch, head, named)
    };
    let current = make_sqlite_v4(&path);
    let before = sqlite_ids(&rusqlite::Connection::open(&path).unwrap());
    let callers_before: Vec<Option<String>> = rusqlite::Connection::open(&path)
        .unwrap()
        .prepare("SELECT author FROM \"commit\" ORDER BY created_ms")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert!(
        callers_before.contains(&Some("dsh_x_1".to_owned())) && callers_before.contains(&None),
        "{callers_before:?}"
    );
    for opened in [
        SqliteHandles::open_writable(sqlite_config(&path), BINDING, [3; 32]).err(),
        SqliteHandles::open_read_only(sqlite_config(&path), BINDING, [3; 32]).err(),
    ] {
        refused_by_name(opened, "SQLite Store schema version 4");
    }
    let evidence = sqlite_format_evidence(&path).unwrap();
    assert_eq!(
        (
            evidence.raw,
            evidence.variant.as_deref(),
            evidence.format.status
        ),
        (current - 20, Some("4"), FormatStatus::Outdated)
    );

    let request = UpgradeRequest {
        cancel: &AtomicBool::new(false),
        failpoint: None,
    };
    let report = upgrade_sqlite(&path, &request, &mut |_| {}).unwrap();
    assert_eq!(report.outcome, UpgradeOutcome::Upgraded);
    assert_eq!((report.format_before, report.format_after), (4, 5));
    assert_eq!(report.steps, vec!["4->5".to_owned()]);

    let c = rusqlite::Connection::open(&path).unwrap();
    assert_eq!(sqlite_ids(&c), before, "Commit ids unchanged");
    let callers_after: Vec<Option<String>> = c
        .prepare("SELECT caller FROM \"commit\" ORDER BY created_ms")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(callers_after, callers_before, "caller values kept");
    let user_version: i64 = c
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    assert_eq!(user_version, current);
    let (source, definition): (String, String) = c
        .query_row(
            "SELECT schema_source,schema_definition FROM history_meta",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    let (target, now) = internals::sqlite_target_and_current_source(current);
    assert_eq!((&source, &source), (&target, &now));
    let live = recorded_definition(&sqlite_rows(&c));
    assert_eq!(definition, live);
    assert!(live.contains(
        "caller TEXT CHECK(caller IS NULL OR length(CAST(caller AS BLOB)) BETWEEN 1 AND 255)"
    ));
    drop(c);

    let handles = SqliteHandles::open_writable(sqlite_config(&path), BINDING, [3; 32]).unwrap();
    takes_a_caller(&handles.history, branch, head, named);
}

#[test]
fn a_postgresql_schema_5_store_is_refused_upgraded_and_keeps_its_callers() {
    let Some(url) = support::pg::url() else {
        return;
    };
    let schema = support::pg::Schema::new(url, "upgrade_v5_fresh");
    let (branch, head, named) = {
        let handles = schema.create(BINDING, [4; 32]);
        let (_, branch, _) = support::pg::project(&handles.history, 1);
        commit_by(&handles.history, branch, 2, Some("dsh_x_1"));
        let named = handles
            .history
            .branch(branch)
            .unwrap()
            .unwrap()
            .head_commit
            .unwrap();
        commit_by(&handles.history, branch, 3, None);
        let head = handles
            .history
            .branch(branch)
            .unwrap()
            .unwrap()
            .head_commit
            .unwrap();
        (branch, head, named)
    };
    let fresh_definition = schema.definition();
    let mut admin = schema.admin();
    let source: String = admin
        .query_one("SELECT schema_source FROM history_meta", &[])
        .unwrap()
        .get(0);
    let acquisition = source == internals::postgresql_target_and_current_source(true).0;
    assert!(acquisition || source == internals::postgresql_target_and_current_source(false).0);
    // What a schema-5 build created: the column named `author` in the same
    // place (the values come along), its CHECK constraint named
    // `commit_author_check`, the prefix index and no unique `object_id` key,
    // version 5 in both cells and both named CHECKs,
    // the schema-5 source and its live definition.
    admin
        .batch_execute(
            "ALTER TABLE \"commit\" RENAME COLUMN caller TO author; DROP INDEX object_location_object_id; \
             CREATE INDEX object_location_prefix ON object_location \
             ((('x' || encode(substring(object_id FROM 1 FOR 8), 'hex'))::bit(64)::bigint)); \
             ALTER TABLE \"commit\" RENAME CONSTRAINT commit_caller_check TO commit_author_check; \
             ALTER TABLE history_meta DROP CONSTRAINT history_meta_schema_version_check; \
             ALTER TABLE store_policy DROP CONSTRAINT store_policy_schema_version_check; \
             UPDATE history_meta SET schema_version = 5; UPDATE store_policy SET schema_version = 5; \
             ALTER TABLE history_meta ADD CONSTRAINT history_meta_schema_version_check \
             CHECK (schema_version = 5); \
             ALTER TABLE store_policy ADD CONSTRAINT store_policy_schema_version_check \
             CHECK (schema_version = 5)",
        )
        .unwrap();
    let (v5_source, v5_columns) = internals::postgresql_v5_source_and_columns(acquisition);
    assert_eq!(
        schema.definition(),
        v5_columns,
        "the frozen fresh schema-5 columns"
    );
    admin
        .execute(
            "UPDATE history_meta SET schema_source = $1, schema_definition = $2",
            &[&v5_source, &v5_columns],
        )
        .unwrap();
    let ids = |admin: &mut postgres::Client| -> Vec<Vec<u8>> {
        admin
            .query(
                "SELECT commit_id FROM \"commit\" UNION ALL SELECT layer_id FROM layer ORDER BY 1",
                &[],
            )
            .unwrap()
            .iter()
            .map(|r| r.get(0))
            .collect()
    };
    let incarnation = |admin: &mut postgres::Client| -> i64 {
        admin
            .query_one("SELECT catalog_incarnation FROM history_meta", &[])
            .unwrap()
            .get(0)
    };
    let before = ids(&mut admin);
    let callers_before: Vec<Option<String>> = admin
        .query("SELECT author FROM \"commit\" ORDER BY created_ms", &[])
        .unwrap()
        .iter()
        .map(|r| r.get(0))
        .collect();
    assert!(
        callers_before.contains(&Some("dsh_x_1".to_owned())) && callers_before.contains(&None),
        "{callers_before:?}"
    );
    let g = incarnation(&mut admin);
    for opened in [
        PostgresHandles::open_read_only(&schema.selection(), BINDING, [4; 32]).err(),
        PostgresHandles::open_writable(&schema.selection(), BINDING, [4; 32]).err(),
    ] {
        refused_by_name(opened, "PostgreSQL Store schema version 5");
    }
    let format = postgresql_format(&schema.url, &schema.name).unwrap();
    assert_eq!(
        (format.version, format.status),
        (Some(5), FormatStatus::Outdated)
    );
    let evidence = postgresql_format_evidence(&schema.url, &schema.name).unwrap();
    assert_eq!((evidence.raw, evidence.variant.as_deref()), (5, Some("5")));

    let request = UpgradeRequest {
        cancel: &AtomicBool::new(false),
        failpoint: None,
    };
    let report = upgrade_postgresql(&schema.url, &schema.name, &request, &mut |_| {}).unwrap();
    assert_eq!(report.outcome, UpgradeOutcome::Upgraded);
    assert_eq!((report.format_before, report.format_after), (5, 8));
    assert_eq!(
        report.steps,
        vec!["5->6".to_owned(), "6->7".to_owned(), "7->8".to_owned()]
    );
    assert_eq!(report.work.round_trips, 2);
    assert_eq!(ids(&mut admin), before, "Commit ids unchanged");
    let callers_after: Vec<Option<String>> = admin
        .query("SELECT caller FROM \"commit\" ORDER BY created_ms", &[])
        .unwrap()
        .iter()
        .map(|r| r.get(0))
        .collect();
    assert_eq!(callers_after, callers_before, "caller values kept");
    assert_eq!(incarnation(&mut admin), g + 3);
    // The constraint is the fresh schema-6 one's, not the old author's.
    let names: Vec<String> = admin
        .query(
            "SELECT conname FROM pg_constraint WHERE conrelid='\"commit\"'::regclass \
             AND conname IN ('commit_author_check', 'commit_caller_check')",
            &[],
        )
        .unwrap()
        .iter()
        .map(|r| r.get(0))
        .collect();
    assert_eq!(
        names,
        ["commit_caller_check"],
        "the rename renamed the CHECK"
    );
    let row = admin
        .query_one(
            "SELECT schema_source, schema_definition FROM history_meta",
            &[],
        )
        .unwrap();
    let (source, definition): (String, String) = (row.get(0), row.get(1));
    assert_eq!(
        source,
        internals::postgresql_target_and_current_source(acquisition).1
    );
    // `caller` sits where a fresh Store has it too: the rename kept the
    // column's position either way.
    assert_eq!(definition, fresh_definition);
    assert_eq!(schema.definition(), fresh_definition);
    drop(admin);

    let mut resolver =
        |host: &str, port: u16, _: Instant| -> std::io::Result<Vec<std::net::SocketAddr>> {
            (host, port).to_socket_addrs().map(|found| found.collect())
        };
    PostgresHandles::open_diagnostic(
        &schema.selection(),
        BINDING,
        [4; 32],
        Some(Instant::now() + Duration::from_secs(20)),
        &mut resolver,
    )
    .expect("the doctor's open admits the upgraded Store")
    .diagnose(
        layerfs_persistence::diagnostic::Options {
            quick: false,
            deadline: None,
            cancelled: None,
        },
        &mut |o| {
            assert!(
                o.outcome != layerfs_persistence::diagnostic::Outcome::Fail,
                "{}: {}",
                o.id,
                o.message
            )
        },
    )
    .unwrap();
    let handles = PostgresHandles::open_writable(&schema.selection(), BINDING, [4; 32]).unwrap();
    takes_a_caller(&handles.history, branch, head, named);
}

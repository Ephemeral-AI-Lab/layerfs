//! A Store the previous release created, before each Commit could record its
//! author (#1104): SQLite schema 3 and PostgreSQL schema 4 as that release
//! wrote them, rebuilt here from a fresh Store by taking `author` away and
//! recording the previous schema exactly as its frozen texts say. Each is
//! refused at open by name, upgraded in place by its one step, keeps every
//! Commit's identity and then records an author. The PostgreSQL half is
//! NOT_RUN without `LAYERFS_TEST_POSTGRES_URL`.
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

/// One Commit on `branch` by `author` over its head.
fn commit_by(history: &dyn HistoryCatalog, branch: BranchId, tag: u8, author: Option<&str>) {
    let mut request = support::pg::commit_request(history, branch, support::root(tag));
    request.meta = CommitMeta {
        author: author.map(str::to_owned),
        ..CommitMeta::new(CommitVia::Files)
    };
    match history.commit_branch(&request).unwrap() {
        CommitOutcome::Committed { .. } => {}
        other => panic!("not committed: {other:?}"),
    }
}

/// After the upgrade: the Branch takes a Commit with an author, which reads
/// back with it, over a head whose identity the upgrade kept.
fn takes_an_author(history: &dyn HistoryCatalog, branch: BranchId, head: CommitId) {
    assert!(history.commit(head).unwrap().is_some());
    let request = CommitRequest {
        meta: CommitMeta {
            author: Some("agent-a".to_owned()),
            ..CommitMeta::new(CommitVia::Files)
        },
        ..support::pg::commit_request(history, branch, support::root(9))
    };
    let CommitOutcome::Committed { record, .. } = history.commit_branch(&request).unwrap() else {
        panic!("not committed");
    };
    assert_eq!(record.parent, Some(head));
    let found = history.commit(record.id).unwrap().unwrap();
    assert_eq!(found.meta.author.as_deref(), Some("agent-a"));
}

fn refused_by_name(opened: Option<PersistenceError>, name: &str) {
    match opened {
        Some(PersistenceError::Refused { status }) => assert!(
            status.starts_with(name)
                && status.contains("#1104")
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

/// Rewrites a fresh SQLite Store into schema 3 as a fresh schema-3 Store is
/// (every schema row byte-identical to the frozen texts'), returning its
/// schema-4 `user_version`.
fn make_sqlite_v3(path: &Path) -> i64 {
    let c = rusqlite::Connection::open(path).unwrap();
    let current: i64 = c
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    let old = current - 20;
    let (source, rows) = internals::sqlite_v3_source_and_rows(old);
    c.execute_batch("ALTER TABLE \"commit\" DROP COLUMN author; PRAGMA writable_schema=ON")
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
    assert_eq!(live, rows, "the rebuilt Store is a fresh schema-3 Store");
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
fn a_sqlite_schema_3_store_is_refused_upgraded_and_takes_an_author() {
    let temp = Temp::new("upgrade-sqlite-v3");
    let path = temp.join("store.sqlite");
    let config = HistoryCatalogConfig {
        cursor_key: [3; 32],
        binding_key: BINDING.to_vec(),
        incarnation: 1,
    };
    let (branch, head) = {
        let history = support::sqlite::create(&path, &config).unwrap();
        let (_, branch, _) = support::pg::project(&history, 1);
        commit_by(&history, branch, 2, None);
        let head = history
            .branch(branch)
            .unwrap()
            .unwrap()
            .head_commit
            .unwrap();
        (branch, head)
    };
    let current = make_sqlite_v3(&path);
    let before = sqlite_ids(&rusqlite::Connection::open(&path).unwrap());
    for opened in [
        SqliteHandles::open_writable(sqlite_config(&path), BINDING, [3; 32]).err(),
        SqliteHandles::open_read_only(sqlite_config(&path), BINDING, [3; 32]).err(),
    ] {
        refused_by_name(opened, "SQLite Store schema version 3");
    }
    let evidence = sqlite_format_evidence(&path).unwrap();
    assert_eq!(
        (
            evidence.raw,
            evidence.variant.as_deref(),
            evidence.format.status
        ),
        (current - 20, Some("3"), FormatStatus::Outdated)
    );

    let request = UpgradeRequest {
        cancel: &AtomicBool::new(false),
        failpoint: None,
    };
    let report = upgrade_sqlite(&path, &request, &mut |_| {}).unwrap();
    assert_eq!(report.outcome, UpgradeOutcome::Upgraded);
    assert_eq!((report.format_before, report.format_after), (3, 4));
    assert_eq!(report.steps, vec!["3->4".to_owned()]);

    let c = rusqlite::Connection::open(&path).unwrap();
    assert_eq!(sqlite_ids(&c), before);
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
        "author TEXT CHECK(author IS NULL OR length(CAST(author AS BLOB)) BETWEEN 1 AND 255)"
    ));
    drop(c);

    let handles = SqliteHandles::open_writable(sqlite_config(&path), BINDING, [3; 32]).unwrap();
    takes_an_author(&handles.history, branch, head);
}

#[test]
fn a_postgresql_schema_4_store_is_refused_upgraded_and_takes_an_author() {
    let Some(url) = support::pg::url() else {
        return;
    };
    let schema = support::pg::Schema::new(url, "upgrade_v4_fresh");
    let (branch, head) = {
        let handles = schema.create(BINDING, [4; 32]);
        let (_, branch, _) = support::pg::project(&handles.history, 1);
        commit_by(&handles.history, branch, 2, None);
        let head = handles
            .history
            .branch(branch)
            .unwrap()
            .unwrap()
            .head_commit
            .unwrap();
        (branch, head)
    };
    let fresh_definition = schema.definition();
    let mut admin = schema.admin();
    let source: String = admin
        .query_one("SELECT schema_source FROM history_meta", &[])
        .unwrap()
        .get(0);
    let acquisition = source == internals::postgresql_target_and_current_source(true).0;
    assert!(acquisition || source == internals::postgresql_target_and_current_source(false).0);
    // What a schema-4 build created: no `author`, version 4 in both cells
    // and both named CHECKs, the schema-4 source and its live definition.
    admin
        .batch_execute(
            "ALTER TABLE \"commit\" DROP COLUMN author; \
             ALTER TABLE history_meta DROP CONSTRAINT history_meta_schema_version_check; \
             ALTER TABLE store_policy DROP CONSTRAINT store_policy_schema_version_check; \
             UPDATE history_meta SET schema_version = 4; UPDATE store_policy SET schema_version = 4; \
             ALTER TABLE history_meta ADD CONSTRAINT history_meta_schema_version_check \
             CHECK (schema_version = 4); \
             ALTER TABLE store_policy ADD CONSTRAINT store_policy_schema_version_check \
             CHECK (schema_version = 4)",
        )
        .unwrap();
    let (v4_source, v4_columns) = internals::postgresql_v4_source_and_columns(acquisition);
    assert_eq!(
        schema.definition(),
        v4_columns,
        "the frozen fresh schema-4 columns"
    );
    admin
        .execute(
            "UPDATE history_meta SET schema_source = $1, schema_definition = $2",
            &[&v4_source, &v4_columns],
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
    let g = incarnation(&mut admin);
    for opened in [
        PostgresHandles::open_read_only(&schema.selection(), BINDING, [4; 32]).err(),
        PostgresHandles::open_writable(&schema.selection(), BINDING, [4; 32]).err(),
    ] {
        refused_by_name(opened, "PostgreSQL Store schema version 4");
    }
    let format = postgresql_format(&schema.url, &schema.name).unwrap();
    assert_eq!(
        (format.version, format.status),
        (Some(4), FormatStatus::Outdated)
    );
    let evidence = postgresql_format_evidence(&schema.url, &schema.name).unwrap();
    assert_eq!((evidence.raw, evidence.variant.as_deref()), (4, Some("4")));

    let request = UpgradeRequest {
        cancel: &AtomicBool::new(false),
        failpoint: None,
    };
    let report = upgrade_postgresql(&schema.url, &schema.name, &request, &mut |_| {}).unwrap();
    assert_eq!(report.outcome, UpgradeOutcome::Upgraded);
    assert_eq!((report.format_before, report.format_after), (4, 5));
    assert_eq!(report.steps, vec!["4->5".to_owned()]);
    assert_eq!(report.work.round_trips, 2);
    assert_eq!(ids(&mut admin), before);
    assert_eq!(incarnation(&mut admin), g + 1);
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
    // `author` ends the table, where a fresh Store has it too.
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
    takes_an_author(&handles.history, branch, head);
}

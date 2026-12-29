//! A Store LayerFS 2.0.0 created: PostgreSQL schema 6 as that release wrote
//! it, rebuilt here from a fresh Store by taking back what schemas 7 and 8
//! changed and recording schema 6 exactly as its frozen texts say. Two
//! Commits, one with the caller `Some("dsh_x_1")` and one with none, keep
//! their identities and callers through the refusal, the upgrade and the
//! reads after it. The Store is refused at open by name and upgraded in place
//! by the chain. NOT_RUN without `LAYERFS_TEST_POSTGRES_URL`.
#![cfg(any(target_os = "macos", target_os = "linux"))]
use crate::support;

use layerfs_history::records::{CommitMeta, CommitOutcome, CommitRequest, CommitVia};
use layerfs_history::{BranchId, CommitId, HistoryCatalog};
use layerfs_persistence::internals;
use layerfs_persistence::upgrade::{
    postgresql_format, postgresql_format_evidence, upgrade_postgresql, FormatStatus,
    UpgradeOutcome, UpgradeRequest,
};
use layerfs_persistence::PostgresHandles;
use layerfs_storage::port::PersistenceError;
use std::net::ToSocketAddrs;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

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

#[test]
fn a_postgresql_schema_6_store_is_refused_upgraded_and_keeps_its_callers() {
    let Some(url) = support::pg::url() else {
        return;
    };
    let schema = support::pg::Schema::new(url, "upgrade_v6_fresh");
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
    // What a schema-6 build created: the prefix index and no unique
    // `object_id` key, version 6 in both cells and both named CHECKs, the
    // schema-6 source and its live definition.
    admin
        .batch_execute(
            "DROP INDEX object_location_object_id; \
             CREATE INDEX object_location_prefix ON object_location \
             ((('x' || encode(substring(object_id FROM 1 FOR 8), 'hex'))::bit(64)::bigint)); \
             ALTER TABLE history_meta DROP CONSTRAINT history_meta_schema_version_check; \
             ALTER TABLE store_policy DROP CONSTRAINT store_policy_schema_version_check; \
             UPDATE history_meta SET schema_version = 6; UPDATE store_policy SET schema_version = 6; \
             ALTER TABLE history_meta ADD CONSTRAINT history_meta_schema_version_check \
             CHECK (schema_version = 6); \
             ALTER TABLE store_policy ADD CONSTRAINT store_policy_schema_version_check \
             CHECK (schema_version = 6)",
        )
        .unwrap();
    let (v6_source, v6_columns) = internals::postgresql_v6_source_and_columns(acquisition);
    assert_eq!(
        schema.definition(),
        v6_columns,
        "the frozen fresh schema-6 columns"
    );
    admin
        .execute(
            "UPDATE history_meta SET schema_source = $1, schema_definition = $2",
            &[&v6_source, &v6_columns],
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
        .query("SELECT caller FROM \"commit\" ORDER BY created_ms", &[])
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
        match opened {
            Some(PersistenceError::Refused { status }) => assert!(
                status.starts_with("PostgreSQL Store schema version 6")
                    && status.contains("upgrade it in place with `layerfs store upgrade <store>`")
                    && layerfs_persistence::upgradable_store(&status)
                    && layerfs_persistence::outdated_store(&status).is_some(),
                "{status}"
            ),
            other => panic!("{other:?}"),
        }
    }
    let format = postgresql_format(&schema.url, &schema.name).unwrap();
    assert_eq!(
        (format.version, format.status),
        (Some(6), FormatStatus::Outdated)
    );
    let evidence = postgresql_format_evidence(&schema.url, &schema.name).unwrap();
    assert_eq!((evidence.raw, evidence.variant.as_deref()), (6, Some("6")));

    let request = UpgradeRequest {
        cancel: &AtomicBool::new(false),
        failpoint: None,
    };
    let report = upgrade_postgresql(&schema.url, &schema.name, &request, &mut |_| {}).unwrap();
    assert_eq!(report.outcome, UpgradeOutcome::Upgraded);
    assert_eq!((report.format_before, report.format_after), (6, 8));
    assert_eq!(report.steps, vec!["6->7".to_owned(), "7->8".to_owned()]);
    assert_eq!(report.work.round_trips, 2);
    assert_eq!(ids(&mut admin), before, "Commit ids unchanged");
    let callers_after: Vec<Option<String>> = admin
        .query("SELECT caller FROM \"commit\" ORDER BY created_ms", &[])
        .unwrap()
        .iter()
        .map(|r| r.get(0))
        .collect();
    assert_eq!(callers_after, callers_before, "caller values kept");
    assert_eq!(incarnation(&mut admin), g + 2);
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

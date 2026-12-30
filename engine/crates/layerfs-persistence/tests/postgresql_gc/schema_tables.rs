//! Exhaustive PostgreSQL compaction schema-table coverage test (#506 step 3).
//!
//! Parses every `CREATE [UNLOGGED] TABLE` across
//! `sql/postgresql/schema/{store,gc,acquisition}.sql` and, when
//! `LAYERFS_TEST_POSTGRES_URL` is set, cross-checks `information_schema.tables`
//! on a live schema. Any newly added or removed table fails this test until its
//! compaction handling in `backend/postgresql/compact/` is classified here.

use crate::support::pg::{catalog, url, Schema};
use layerfs_persistence::PostgresHandles;
use layerfs_storage::StoragePolicy;
use std::collections::BTreeSet;
use std::path::Path;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Action {
    Copied,
    Filtered,
    NotCopied(&'static str),
}

/// Every table across the PostgreSQL schema scripts, matching
/// `src/backend/postgresql/compact/{build,swap,cleanup,run}.rs` and
/// `sql/postgresql/schema/gc.sql` cascades.
const POSTGRES_TABLES: &[(&str, Action)] = &[
    ("absorbed", Action::Filtered),
    (
        "binding_hint_block",
        Action::NotCopied("cleared in cleanup.rs (DELETE FROM binding_hint_block)"),
    ),
    ("branch", Action::Filtered),
    (
        "branch_retired",
        Action::Filtered, // deleted via ON DELETE CASCADE from branch
    ),
    ("commit", Action::Filtered),
    ("commit_lineage", Action::Filtered),
    ("content_signature", Action::Filtered),
    ("file_digest", Action::Filtered),
    (
        "gc_dead",
        Action::NotCopied("transient dead-row set cleared in cleanup.rs"),
    ),
    (
        "gc_intent",
        Action::NotCopied("active GC coordination; non-done compaction intents deleted in settle"),
    ),
    (
        "gc_op",
        Action::NotCopied("active compaction state updated across phases and deleted at end"),
    ),
    (
        "history_meta",
        Action::NotCopied("kept in place; catalog_incarnation bumped on swap"),
    ),
    (
        "init_entry",
        Action::NotCopied("Init acquisition working rows; orphaned rows pruned in run.rs"),
    ),
    (
        "init_host_file",
        Action::NotCopied("Init acquisition working rows, not rebuilt"),
    ),
    (
        "init_operation",
        Action::NotCopied("Init acquisition state checked empty in run.rs, not rebuilt"),
    ),
    (
        "inode_value_block",
        Action::NotCopied("kept in place; not rewritten or filtered by PostgreSQL compaction"),
    ),
    (
        "kept_node",
        Action::NotCopied("transient mark closure cleared in cleanup.rs"),
    ),
    ("layer", Action::Filtered),
    ("layer_lineage", Action::Filtered),
    ("layer_stack", Action::Filtered),
    (
        "layer_stack_retired",
        Action::Filtered, // deleted via ON DELETE CASCADE from layer_stack
    ),
    ("object_location", Action::Copied),
    ("pack", Action::Copied),
    (
        "path_removed",
        Action::Filtered, // deleted via ON DELETE CASCADE from layer_stack
    ),
    (
        "project_epoch",
        Action::Filtered, // deleted via ON DELETE CASCADE from layer_stack
    ),
    ("reach", Action::Filtered),
    (
        "scope_allocator",
        Action::NotCopied("kept in place; monotonic allocator never shrinks"),
    ),
    (
        "store_lane",
        Action::NotCopied("kept in place; single writer coordination row"),
    ),
    (
        "store_policy",
        Action::NotCopied("kept in place; immutable policy and monotonic counters"),
    ),
    (
        "store_totals",
        Action::NotCopied("kept in place; updated in cleanup.rs with reclaimed totals"),
    ),
];

fn extract_create_tables(dir: &Path) -> BTreeSet<String> {
    let mut found = BTreeSet::new();
    for name in ["store.sql", "gc.sql", "acquisition.sql"] {
        let path = dir.join(name);
        let text = std::fs::read_to_string(&path).unwrap();
        let upper = text.to_ascii_uppercase();
        for keyword in ["CREATE TABLE", "CREATE UNLOGGED TABLE"] {
            let mut at = 0;
            while let Some(pos) = upper[at..].find(keyword) {
                let start = at + pos + keyword.len();
                let rest = text[start..].trim_start();
                let rest = rest
                    .strip_prefix("IF NOT EXISTS")
                    .or_else(|| rest.strip_prefix("if not exists"))
                    .map(str::trim_start)
                    .unwrap_or(rest);
                let table = if let Some(inner) = rest.strip_prefix('"') {
                    inner.split('"').next().unwrap_or("")
                } else {
                    rest.split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                        .next()
                        .unwrap_or("")
                };
                assert!(!table.is_empty(), "could not parse {keyword} in {path:?}");
                found.insert(table.to_owned());
                at = start;
            }
        }
    }
    found
}

fn assert_classified(actual: &BTreeSet<String>, label: &str) {
    let expected: BTreeSet<String> = POSTGRES_TABLES
        .iter()
        .map(|(n, _)| (*n).to_owned())
        .collect();
    let unclassified: Vec<&String> = actual.difference(&expected).collect();
    let stale: Vec<&String> = expected.difference(actual).collect();
    assert!(
        unclassified.is_empty() && stale.is_empty(),
        "{label}: PostgreSQL compaction table classification drifted; unclassified={unclassified:?}, stale={stale:?}"
    );
    for (name, action) in POSTGRES_TABLES {
        if let Action::NotCopied(reason) = action {
            assert!(!reason.is_empty(), "NotCopied table {name} needs a reason");
        }
    }
}

#[test]
fn every_postgresql_schema_table_has_a_compaction_classification() {
    let sql_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("sql/postgresql/schema");
    let from_sql = extract_create_tables(&sql_dir);
    assert_classified(&from_sql, "sql/postgresql/schema/*.sql");

    let Some(pg_url) = url() else { return };
    let schema = Schema::new(pg_url, "schema_tables");
    let binding = format!("schema-tables-pg-{}", std::process::id()).into_bytes();
    let handles = PostgresHandles::create(
        &schema.selection(),
        StoragePolicy::frozen_default(),
        &catalog(&binding, [7; 32], 1),
    )
    .unwrap();
    drop(handles);
    let mut admin = schema.admin();
    let live: BTreeSet<String> = admin
        .query(
            "SELECT table_name FROM information_schema.tables \
             WHERE table_schema = $1 AND table_type = 'BASE TABLE' ORDER BY table_name",
            &[&schema.name],
        )
        .unwrap()
        .into_iter()
        .map(|row| row.get::<_, String>(0))
        .collect();
    assert_classified(&live, "live information_schema.tables");
}

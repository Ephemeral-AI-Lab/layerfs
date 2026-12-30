//! Exhaustive SQLite compaction schema-table coverage test (#506 step 3).
//!
//! Parses every `CREATE TABLE` across `sql/sqlite/schema/*.sql` and queries
//! `sqlite_schema` on freshly created Stores (`Monolithic` + `Tables` and
//! `GroupRowsIndexed` + `Tables`). Any newly added or removed table fails this
//! test until its compaction rule in `backend/sqlite/compact/build.rs` is
//! explicitly classified here.

use crate::support::Temp;
use layerfs_history::HistoryCatalogConfig;
use layerfs_persistence::{
    PersistenceConfig, SqliteAcquisitionSchema, SqliteHandles, SqlitePackLayout,
    SqlitePersistenceProfile,
};
use layerfs_storage::StoragePolicy;
use std::collections::BTreeSet;
use std::path::Path;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Action {
    Copied,
    Filtered,
    NotCopied(&'static str),
}

/// Every table across all SQLite schema scripts, matching `copy_rule` and
/// `KEPT_LOCATORS` in `src/backend/sqlite/compact/build.rs`.
const SQLITE_TABLES: &[(&str, Action)] = &[
    ("absorbed", Action::Filtered),
    (
        "binding_hint_block",
        Action::NotCopied("rebuilt as empty cache/hint table (Copy::Empty)"),
    ),
    ("branch", Action::Filtered),
    ("branch_retired", Action::Filtered),
    ("commit", Action::Filtered),
    ("commit_lineage", Action::Filtered),
    ("content_signature", Action::Filtered),
    ("file_digest", Action::Filtered),
    (
        "gc_dead",
        Action::NotCopied("transient dead-row set (Copy::Empty)"),
    ),
    ("gc_intent", Action::Filtered),
    (
        "gc_op",
        Action::NotCopied("transient compaction state (Copy::Empty)"),
    ),
    ("history_meta", Action::Copied),
    (
        "init_entry",
        Action::NotCopied("transient Init acquisition rows (Copy::Empty)"),
    ),
    (
        "init_host_file",
        Action::NotCopied("transient Init host-file rows (Copy::Empty)"),
    ),
    (
        "init_operation",
        Action::NotCopied("transient Init operation rows (Copy::Empty)"),
    ),
    ("inode_value_block", Action::Filtered),
    ("kept_node", Action::Copied),
    ("layer", Action::Filtered),
    ("layer_lineage", Action::Filtered),
    ("layer_stack", Action::Filtered),
    ("layer_stack_retired", Action::Filtered),
    (
        "merge_operation",
        Action::NotCopied("transient merge scratch metadata (Copy::Empty)"),
    ),
    (
        "merge_record",
        Action::NotCopied("transient merge scratch rows (Copy::Empty)"),
    ),
    ("object_location", Action::Filtered),
    ("pack", Action::Filtered),
    ("pack_unit", Action::Filtered),
    ("path_removed", Action::Filtered),
    ("project_epoch", Action::Filtered),
    ("reach", Action::Filtered),
    ("scope_allocator", Action::Copied),
    ("store_policy", Action::Copied),
    ("store_totals", Action::Copied),
];

fn extract_create_tables(dir: &Path) -> BTreeSet<String> {
    let mut found = BTreeSet::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().and_then(|s| s.to_str()) != Some("sql") {
            continue;
        }
        let text = std::fs::read_to_string(&path).unwrap();
        let bytes = text.as_bytes();
        let upper = text.to_ascii_uppercase();
        let mut at = 0;
        while let Some(pos) = upper[at..].find("CREATE TABLE") {
            let start = at + pos + "CREATE TABLE".len();
            let rest = text[start..].trim_start();
            let rest = rest
                .strip_prefix("IF NOT EXISTS")
                .or_else(|| rest.strip_prefix("if not exists"))
                .map(str::trim_start)
                .unwrap_or(rest);
            let name = if let Some(inner) = rest.strip_prefix('"') {
                inner.split('"').next().unwrap_or("")
            } else {
                rest.split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                    .next()
                    .unwrap_or("")
            };
            assert!(
                !name.is_empty() && start <= bytes.len(),
                "could not parse CREATE TABLE in {path:?}"
            );
            found.insert(name.to_owned());
            at = start;
        }
    }
    found
}

fn live_sqlite_tables(layout: SqlitePackLayout, tag: &str) -> BTreeSet<String> {
    let temp = Temp::new(tag);
    let path = temp.join("store.sqlite");
    let config = PersistenceConfig::sqlite(&path)
        .with_sqlite_profile(SqlitePersistenceProfile::Normal)
        .with_sqlite_pack_layout(layout)
        .with_sqlite_acquisition(SqliteAcquisitionSchema::Tables);
    let handles = SqliteHandles::create(
        config,
        StoragePolicy::frozen_default(),
        &HistoryCatalogConfig {
            binding_key: format!("schema-tables-{tag}").into_bytes(),
            cursor_key: [6; 32],
            incarnation: 1,
        },
    )
    .unwrap();
    drop(handles);
    let conn = rusqlite::Connection::open(&path).unwrap();
    let mut stmt = conn
        .prepare(
            "SELECT name FROM sqlite_schema WHERE type='table' AND name NOT LIKE 'sqlite_%' ORDER BY name",
        )
        .unwrap();
    stmt.query_map([], |row| row.get::<_, String>(0))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

fn assert_classified(actual: &BTreeSet<String>, label: &str) {
    let expected: BTreeSet<String> = SQLITE_TABLES.iter().map(|(n, _)| (*n).to_owned()).collect();
    let unclassified: Vec<&String> = actual.difference(&expected).collect();
    let stale: Vec<&String> = expected.difference(actual).collect();
    assert!(
        unclassified.is_empty() && stale.is_empty(),
        "{label}: SQLite compaction table classification drifted; unclassified={unclassified:?}, stale={stale:?}"
    );
    for (name, action) in SQLITE_TABLES {
        if let Action::NotCopied(reason) = action {
            assert!(!reason.is_empty(), "NotCopied table {name} needs a reason");
        }
    }
}

#[test]
fn every_sqlite_schema_table_has_a_compaction_classification() {
    let sql_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("sql/sqlite/schema");
    let from_sql = extract_create_tables(&sql_dir);
    assert_classified(&from_sql, "sql/sqlite/schema/*.sql");

    let live_units = live_sqlite_tables(SqlitePackLayout::GroupRowsIndexed, "schema-units");
    assert_classified(&live_units, "live GroupRowsIndexed+Tables");

    let mut live_mono = live_sqlite_tables(SqlitePackLayout::Monolithic, "schema-mono");
    assert!(
        !live_mono.contains("pack_unit"),
        "Monolithic layout must not create pack_unit"
    );
    live_mono.insert("pack_unit".to_owned());
    assert_classified(&live_mono, "live Monolithic+Tables");
}

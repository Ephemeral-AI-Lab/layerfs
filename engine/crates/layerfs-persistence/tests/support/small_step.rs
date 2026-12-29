//! A small SQLite upgrade step for the tests of `store upgrade` (#804): this
//! release ships none, and its run, checks, cancel and crash safety must
//! hold for the next one.
//!
//! The made-up format 4 is format 5 without the `commit_attempt` index,
//! recorded under a source of its own; [`SmallStep`] adds the index and
//! records format 5, so what it leaves is a real format 5 Store and every
//! check of the run applies to it.
#![allow(dead_code)]
use layerfs_persistence::internals::{
    sqlite_format_evidence_through, sqlite_target_and_current_source, sqlite_upgrade_through,
    SqliteUpgradeChain, SqliteUpgradeContext, UpgradeStep,
};
use layerfs_persistence::upgrade::{FormatEvidence, UpgradeError, UpgradeReport, UpgradeRequest};
use rusqlite::Connection;
use std::path::{Path, PathBuf};

/// The `user_version` of the made-up Stores and of what the step leaves.
pub const OLD: i64 = 82;
pub const NEW: i64 = 102;
/// The statements of a whole run: `BEGIN`, the step's nine, `COMMIT`.
pub const STATEMENTS: u32 = 11;
/// The variant name the step gives the made-up Stores.
pub const VARIANT: &str = "small";

const SOURCE: &str = "format 4 of the upgrade tests";
const INDEX: &str =
    "CREATE UNIQUE INDEX commit_attempt ON \"commit\"(attempt) WHERE attempt IS NOT NULL";

type Row = (String, String, String);

/// One step, 4 -> 5.
pub struct SmallStep;

impl SqliteUpgradeChain for SmallStep {
    const FLOOR: i64 = 4;
    fn steps<'c>() -> Vec<UpgradeStep<SqliteUpgradeContext<'c>>> {
        vec![UpgradeStep {
            from: 4,
            to: 5,
            raw: &[(OLD, NEW)],
            variants: &[VARIANT],
            recognize,
            apply,
        }]
    }
    fn rows_after(before: &[Row], old: i64, new: i64) -> Option<Vec<Row>> {
        let versions = |sql: &str| {
            sql.replace(
                &format!("CHECK(schema_version={old})"),
                &format!("CHECK(schema_version={new})"),
            )
        };
        let index = ["index", "commit_attempt", INDEX].map(str::to_owned);
        let [kind, name, sql] = index;
        let mut rows: Vec<Row> = before
            .iter()
            .map(|(kind, name, sql)| (kind.clone(), name.clone(), versions(sql)))
            .chain([(kind, name, sql)])
            .collect();
        rows.sort();
        ((old, new) == (OLD, NEW)).then_some(rows)
    }
}

/// As the shipped steps' own: an interrupted statement is a stop.
fn failed(error: rusqlite::Error) -> UpgradeError {
    match error.sqlite_error_code() {
        Some(rusqlite::ErrorCode::OperationInterrupted) => UpgradeError::Stopped,
        _ => UpgradeError::Failed(error.to_string()),
    }
}

fn recognize(context: &mut SqliteUpgradeContext<'_>) -> Result<Option<&'static str>, UpgradeError> {
    let (source, definition): (String, String) = context
        .connection
        .query_row(
            "SELECT schema_source,schema_definition FROM history_meta",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .map_err(failed)?;
    let live = definition_of(context.connection).map_err(failed)?;
    Ok((source == SOURCE && definition == live).then_some(VARIANT))
}

fn apply(context: &mut SqliteUpgradeContext<'_>) -> Result<(), UpgradeError> {
    context.exec(INDEX)?;
    context.exec("PRAGMA ignore_check_constraints=ON")?;
    context.exec("PRAGMA writable_schema=ON")?;
    context.exec(&checks(OLD, NEW))?;
    context.exec("PRAGMA writable_schema=RESET")?;
    context.exec(&format!("PRAGMA user_version={NEW}"))?;
    context.exec(&format!("UPDATE store_policy SET schema_version={NEW}"))?;
    let source = sqlite_target_and_current_source(NEW).0;
    let definition = definition_of(context.connection).map_err(failed)?;
    context.exec(&meta(NEW, &source, &definition))?;
    context.exec("PRAGMA ignore_check_constraints=OFF")?;
    context.user_version = NEW;
    Ok(())
}

/// Rewrites the two version CHECKs from `old` to `new`.
fn checks(old: i64, new: i64) -> String {
    format!(
        "UPDATE sqlite_schema SET sql=replace(sql,'CHECK(schema_version={old})',\
         'CHECK(schema_version={new})') WHERE type='table' AND name IN ('store_policy','history_meta')"
    )
}

/// Records `version`, `source` and `definition` in `history_meta`.
fn meta(version: i64, source: &str, definition: &str) -> String {
    let quote = |text: &str| format!("'{}'", text.replace('\'', "''"));
    format!(
        "UPDATE history_meta SET schema_version={version},schema_source={},schema_definition={}",
        quote(source),
        quote(definition)
    )
}

/// The definition text a SQLite Store records: its live schema rows.
pub fn definition_of(connection: &Connection) -> Result<String, rusqlite::Error> {
    let mut statement = connection.prepare(
        "SELECT type,name,sql FROM sqlite_schema WHERE substr(name,1,7)!='sqlite_' ORDER BY type,name",
    )?;
    let mut text = String::new();
    let rows = statement.query_map([], |r| Ok([r.get::<_, String>(0)?, r.get(1)?, r.get(2)?]))?;
    for part in rows.collect::<Result<Vec<_>, _>>()?.into_iter().flatten() {
        text.push_str(&part);
        text.push('\n');
    }
    Ok(text)
}

/// Copies the format 5 fixture in `folder` into `dir` as `store.sqlite` and
/// takes it back to the made-up format 4.
pub fn old_copy(dir: &Path, folder: &str) -> PathBuf {
    let path = super::upgrade::sqlite_fixture_copy(dir, folder);
    let c = Connection::open(&path).unwrap();
    c.execute_batch(&format!(
        "DROP INDEX commit_attempt; PRAGMA ignore_check_constraints=ON; \
         PRAGMA writable_schema=ON; {}; PRAGMA writable_schema=RESET; \
         PRAGMA user_version={OLD}; UPDATE store_policy SET schema_version={OLD}",
        checks(NEW, OLD)
    ))
    .unwrap();
    let definition = definition_of(&c).unwrap();
    c.execute_batch(&meta(OLD, SOURCE, &definition)).unwrap();
    c.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)").unwrap();
    c.close().unwrap();
    path
}

/// `upgrade_sqlite` through [`SmallStep`].
pub fn upgrade(
    path: &Path,
    request: &UpgradeRequest<'_>,
    phase: &mut dyn FnMut(&'static str),
) -> Result<UpgradeReport, UpgradeError> {
    sqlite_upgrade_through::<SmallStep>(path, request, phase)
}

/// `sqlite_format_evidence` through [`SmallStep`].
pub fn evidence(path: &Path) -> Result<FormatEvidence, UpgradeError> {
    sqlite_format_evidence_through::<SmallStep>(path)
}

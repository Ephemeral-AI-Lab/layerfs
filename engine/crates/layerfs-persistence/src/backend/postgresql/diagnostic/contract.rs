//! Live schema objects, independently of the saved source/column fingerprint.
use crate::backend::error::BackendError;
use crate::backend::postgresql::session::transaction::Transaction;
use crate::backend::seam::Param;
use crate::diagnostic::{emit, Observation, Options, Outcome};

use super::expected::EXPECTED;
const OBJECTS: &str = include_str!("../../../../sql/postgresql/schema/live_objects.sql");

pub(super) fn check(
    tx: &Transaction<'_>,
    options: Options,
    observer: &mut dyn FnMut(Observation),
) -> Result<(), BackendError> {
    let rows = tx.query(
        "SELECT (to_regclass(current_schema()||'.init_operation') IS NOT NULL)::int::bigint,current_setting('server_version_num')::bigint",
        vec![],
    )?;
    let acquisition = rows.first().ok_or(BackendError::Integrity)?.get::<i64>(0)? != 0;
    let major = rows.first().ok_or(BackendError::Integrity)?.get::<i64>(1)? / 10000;
    let mut checked = 0u64;
    let mut incomplete = false;
    let mut failed = 0u64;
    // The expected manifest is a bounded schema-format input. Actual definition
    // text stays on the server, including maliciously oversized function bodies.
    // Checking every expected entry in one unnest join replaces ~220 sequential
    // round trips with one while preserving exact order and per-entry verdicts.
    let entries: Vec<_> = EXPECTED
        .iter()
        .copied()
        .filter(|&(_, table, _, _)| acquisition || !table.starts_with("init_"))
        .collect();
    let kinds: Vec<&str> = entries.iter().map(|e| e.0).collect();
    let tables: Vec<&str> = entries.iter().map(|e| e.1).collect();
    let names: Vec<&str> = entries.iter().map(|e| e.2).collect();
    let defs: Vec<&str> = entries.iter().map(|e| e.3).collect();
    let bound_bytes = entries
        .iter()
        .map(|&(k, t, n, d)| (k.len() + t.len() + n.len() + d.len() + 16) as u64)
        .sum();
    let sql = format!(
        "WITH expected AS (SELECT * FROM unnest($1::text[],$2::text[],$3::text[],$4::text[]) WITH ORDINALITY AS e(kind,relation,name,definition,ord)), \
         actual AS ({}) \
         SELECT count(a.kind)::bigint,COALESCE(bool_and(a.healthy<>0),false)::int::bigint,\
         COALESCE(bool_and(btrim(regexp_replace(replace(a.definition,current_schema()||'.',''), '[[:space:]]+', ' ', 'g'))=e.definition),false)::int::bigint \
         FROM expected e LEFT JOIN actual a ON a.kind=e.kind AND a.relation=e.relation AND a.name=e.name \
         GROUP BY e.ord ORDER BY e.ord",
        OBJECTS.trim().trim_end_matches(';')
    );
    options.check()?;
    let rows = tx.typed(&sql, &[&kinds, &tables, &names, &defs], bound_bytes)?;
    if rows.len() != entries.len() {
        return Err(BackendError::Integrity);
    }
    for (&(kind, table, name, _), row) in entries.iter().zip(rows) {
        options.check()?;
        let count: i64 = row.try_get(0).map_err(|_| BackendError::Integrity)?;
        let healthy: i64 = row.try_get(1).map_err(|_| BackendError::Integrity)?;
        let matches: i64 = row.try_get(2).map_err(|_| BackendError::Integrity)?;
        checked += 1;
        if count == 1 && healthy == 1 && matches != 1 && major != 17 {
            incomplete = true;
            emit(observer,"store.schema.objects",Outcome::Unknown,format!("live schema object {kind} {table}/{name} definition differs from the PostgreSQL 17 schema-4 signature; server-major {major} deparse compatibility is unverified"));
        } else if count != 1 || healthy != 1 || matches != 1 {
            failed += 1;
            emit(observer,"store.schema.objects",Outcome::Fail,format!("live schema object {kind} {table}/{name} is absent, disabled, invalid or differs from the schema-8 contract; this is a schema/authority failure, not a content-corruption claim"));
        }
    }
    emit(observer,"store.schema.objects.summary",if failed>0{Outcome::Fail}else if incomplete{Outcome::Unknown}else{Outcome::Pass},format!("{checked} live constraints, indexes, triggers and immutable-pack trigger and ancestor-list functions compared independently with the shipped schema-8 contract; {failed} differ"));
    Ok(())
}

/// Runs only the named contract kinds (`C` constraints, `I` indexes, `T`
/// triggers, `F` functions) for `tables` against the live objects visible in
/// this transaction's `search_path`, returning each mismatch as
/// `<kind> <table>/<name>`. Compaction Phase A calls it on the scratch tables
/// (constraints and indexes) and the swap calls it on the moved tables
/// (trigger and function), so the copy cannot drift from the shipped DDL.
pub(crate) fn check_table_objects(
    tx: &Transaction<'_>,
    tables: &[&str],
    kinds: &[&str],
) -> Result<Vec<String>, BackendError> {
    let sql = format!(
        "SELECT count(*)::bigint,COALESCE(bool_and(healthy<>0),false)::int::bigint,COALESCE(bool_and(btrim(regexp_replace(replace(definition,current_schema()||'.',''), '[[:space:]]+', ' ', 'g'))=$4),false)::int::bigint FROM ({}) actual WHERE kind=$1 AND relation=$2 AND name=$3",
        OBJECTS.trim().trim_end_matches(';')
    );
    let mut failures = Vec::new();
    for &(kind, table, name, definition) in EXPECTED {
        if !kinds.contains(&kind) || (table != "_" && !tables.contains(&table)) {
            continue;
        }
        let rows = tx.query(
            &sql,
            vec![kind, table, name, definition]
                .into_iter()
                .map(|value| Param::Text(value.to_owned()))
                .collect(),
        )?;
        let row = rows.first().ok_or(BackendError::Integrity)?;
        if row.get::<i64>(0)? != 1 || row.get::<i64>(1)? != 1 || row.get::<i64>(2)? != 1 {
            failures.push(format!("{kind} {table}/{name}"));
        }
    }
    Ok(failures)
}

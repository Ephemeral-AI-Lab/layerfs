//! What a role may do in a Store's schema, for the check of a
//! machine's connection and for a PostgreSQL compaction's preflight: the
//! server's version, one round trip's latency, the role, and each privilege
//! it lacks that a Sandbox's reads and writes need ([`access`]) or that a
//! compaction needs ([`compaction_missing`], which a compaction checks for
//! itself). One connection opened for the call and closed after it,
//! read-only queries only, no retry.
use crate::backend::error::BackendError;
use crate::backend::postgresql::server::status::PostgresStatusError;
use crate::backend::postgresql::session::connection::{Connector, Session};
use crate::backend::postgresql::session::driver::{Driver, Error};
use crate::backend::seam::Param;
use crate::PostgresSelection;
use layerfs_history::error::HistoryResult;
use postgres::types::ToSql;
use postgres::Row;
use std::time::{Duration, Instant};

/// What the server answered for a role and a schema.
#[derive(Debug)]
pub struct PostgresAccess {
    /// `SHOW server_version`.
    pub server_version: String,
    /// The `SHOW server_version` round trip.
    pub latency: Duration,
    /// `current_user`.
    pub role: String,
    /// Whether the database has the schema.
    pub schema: bool,
    /// Each privilege a Sandbox's reads and writes need that the role
    /// lacks, as `<privilege> on <object>`, in a fixed order: the schema's
    /// `USAGE` and `CREATE`, the database's `TEMP`, then each table's
    /// `SELECT`, `INSERT`, `UPDATE`, `DELETE` and each sequence's `USAGE`.
    /// Empty when the role has them all (or there is no schema). What only
    /// a compaction needs (`CREATE` on the database, `pg_read_all_stats`)
    /// is not asked here: a compaction checks it before it starts.
    pub missing: Vec<String>,
}

/// The role, the schema's `USAGE` and `CREATE` (NULL without the schema) and
/// the database's `TEMP` (a merge stages in temporary tables).
const ROLE: &str = "SELECT current_user::text, \
     CASE WHEN EXISTS (SELECT 1 FROM pg_namespace WHERE nspname = $1::text) \
     THEN has_schema_privilege($1::text, 'USAGE') END, \
     CASE WHEN EXISTS (SELECT 1 FROM pg_namespace WHERE nspname = $1::text) \
     THEN has_schema_privilege($1::text, 'CREATE') END, \
     has_database_privilege(current_database(), 'TEMP')";

/// Each table and sequence privilege of the schema the role lacks.
const MISSING: &str = "SELECT p.privilege || ' on ' || $1::text || '.' || c.relname \
     FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
     CROSS JOIN LATERAL unnest(CASE WHEN c.relkind = 'S' THEN ARRAY['USAGE'] \
     ELSE ARRAY['SELECT', 'INSERT', 'UPDATE', 'DELETE'] END) \
     WITH ORDINALITY AS p(privilege, at) \
     WHERE n.nspname = $1::text AND c.relkind IN ('r', 'p', 'S') \
     AND NOT CASE WHEN c.relkind = 'S' THEN has_sequence_privilege(c.oid, p.privilege) \
     ELSE has_table_privilege(c.oid, p.privilege) END \
     ORDER BY c.relkind DESC, c.relname, p.at";

/// The Store-wide privileges a compaction needs before it names or creates
/// its scratch schema, in the order [`compaction_missing`] reports a missing
/// one: the schema's `USAGE` and `CREATE`, the database's `CREATE` and `TEMP`,
/// `pg_read_all_stats`, and ownership of every Store table. `CREATE` on the
/// schema is the `ALTER TABLE ... SET SCHEMA` of Phase B; `CREATE` on the
/// database is the scratch schema itself; `pg_read_all_stats` is the recorded
/// owner's `pg_stat_activity` row and its `pg_terminate_backend` proof; the
/// tables' owner is what lets Phase B `DROP TABLE` and `ALTER TABLE ... SET
/// SCHEMA` them, and an owner has every privilege with grant option, so the
/// column checks both `pg_class.relowner` membership and the ACL form.
const COMPACTION: &str = "SELECT \
     has_schema_privilege($1::text, 'USAGE')::int, \
     has_schema_privilege($1::text, 'CREATE')::int, \
     has_database_privilege(current_database(), 'CREATE')::int, \
     has_database_privilege(current_database(), 'TEMP')::int, \
     pg_has_role('pg_read_all_stats', 'MEMBER')::int, \
     (SELECT COALESCE(bool_and( \
          pg_has_role(c.relowner, 'MEMBER') \
          AND has_table_privilege(c.oid, 'SELECT WITH GRANT OPTION') \
          AND has_table_privilege(c.oid, 'INSERT WITH GRANT OPTION') \
          AND has_table_privilege(c.oid, 'UPDATE WITH GRANT OPTION') \
          AND has_table_privilege(c.oid, 'DELETE WITH GRANT OPTION') \
          AND has_table_privilege(c.oid, 'TRUNCATE WITH GRANT OPTION') \
          AND has_table_privilege(c.oid, 'REFERENCES WITH GRANT OPTION') \
          AND has_table_privilege(c.oid, 'TRIGGER WITH GRANT OPTION')), TRUE)::int \
        FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
        WHERE n.nspname = $1::text AND c.relkind IN ('r', 'p'))";

/// The privilege named for each [`COMPACTION`] column, in its order.
const COMPACTION_NAMES: [&str; 6] = [
    "USAGE on the Store schema",
    "CREATE on the Store schema",
    "CREATE on the database",
    "TEMP on the database",
    "pg_read_all_stats",
    "ownership of the Store's tables",
];

/// The first Store-wide privilege `session`'s role lacks for a PostgreSQL
/// compaction, or `None` when it has them all: one read-only round trip,
/// taken before the mark and before the `lfs_gc_<hex>` scratch schema is
/// named or created. The caller reports the returned name as `Unsupported`
/// (AC-44).
pub(crate) fn compaction_missing(session: &Session) -> HistoryResult<Option<&'static str>> {
    session.run(false, |tx| {
        let rows = tx.query(COMPACTION, vec![Param::Text(tx.schema.to_owned())])?;
        let Some(row) = rows.first() else {
            return Err(BackendError::Integrity.into());
        };
        for (at, privilege) in COMPACTION_NAMES.iter().enumerate() {
            if row.get::<i64>(at)? == 0 {
                return Ok(Some(*privilege));
            }
        }
        Ok(None)
    })
}

/// Reads what the role `url` logs in as may do in `schema`.
pub fn access(url: &str, schema: &str) -> Result<PostgresAccess, PostgresStatusError> {
    let connector = Connector::new(&PostgresSelection::new(url, "public"), false)
        .map_err(|_| crate::backend::postgresql::server::status::unparsed())?;
    let mut client = connector.connect_status()?;
    let failed = |error: postgres::Error| PostgresStatusError::Failed(error.to_string());
    let result = read_access(schema, |sql, args| client.query(sql, args).map_err(failed));
    let _ = client.close();
    result
}

/// Reads the role and Store binding in one diagnostic connection bounded
/// by the absolute deadline, including all query replies.
pub fn access_before(
    selection: &PostgresSelection,
    deadline: Instant,
    resolver: &mut crate::diagnostic::Resolver<'_>,
) -> Result<(PostgresAccess, Option<Vec<u8>>), PostgresStatusError> {
    use crate::diagnostic::ConnectionStep;
    let mut client =
        Driver::diagnostic(selection, Some(deadline), resolver, None).map_err(|err| {
            let code = err.code().map(|code| code.code());
            let step = ConnectionStep::of_refused_connection(code);
            let message = format!("SQLSTATE {}", code.unwrap_or("unavailable"));
            match step {
                ConnectionStep::Authentication | ConnectionStep::Database => {
                    PostgresStatusError::Denied(step, message)
                }
                _ => PostgresStatusError::Unreachable(step, message),
            }
        })?;
    let failed = |error: Error| {
        let message = match &error {
            Error::Deadline { .. } => "diagnostic query deadline exceeded".to_owned(),
            Error::Database(error) if error.is_closed() => {
                "diagnostic query connection closed".to_owned()
            }
            _ => error.code().map_or_else(
                || "diagnostic query failed without a SQLSTATE".to_owned(),
                |code| format!("diagnostic query returned SQLSTATE {}", code.code()),
            ),
        };
        PostgresStatusError::Failed(message)
    };
    client
        .batch_execute("BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY")
        .map_err(failed)?;
    let mut query = |sql: &str, args: &[&(dyn ToSql + Sync)]| {
        let statement = client.prepare(sql).map_err(failed)?;
        client.query(&statement, args).map_err(failed)
    };
    let access = read_access(&selection.schema, &mut query)?;
    // information_schema hides relations the role cannot access. Preserve
    // the privilege finding instead of interpreting that view as the table set.
    let binding = if access.schema && access.missing.is_empty() {
        let rows = query(
            "SELECT table_name::text FROM information_schema.tables WHERE table_schema = $1 AND table_type = 'BASE TABLE' ORDER BY table_name",
            &[&selection.schema],
        )?;
        let names = rows
            .iter()
            .map(|row| row.try_get(0).map_err(value_error))
            .collect::<Result<Vec<String>, _>>()?;
        crate::backend::postgresql::schema::table_set(&names).map_err(|_| {
            PostgresStatusError::Failed("the database does not have the Store table set".into())
        })?;
        let table = format!("\"{}\".history_meta", selection.schema.replace('"', "\"\""));
        let sql = format!("SELECT CASE WHEN octet_length(binding_key) BETWEEN 1 AND 128 THEN binding_key END FROM {table} WHERE id=1");
        query(&sql, &[])?
            .first()
            .map(|row| row.try_get::<_, Option<Vec<u8>>>(0).map_err(value_error))
            .transpose()?
            .flatten()
    } else {
        None
    };
    client.batch_execute("COMMIT").map_err(failed)?;
    let _ = client.close();
    Ok((access, binding))
}

fn value_error(error: postgres::Error) -> PostgresStatusError {
    PostgresStatusError::Failed(error.to_string())
}

fn single(mut rows: Vec<Row>) -> Result<Row, PostgresStatusError> {
    if rows.len() != 1 {
        return Err(PostgresStatusError::Failed("expected one row".into()));
    }
    Ok(rows.remove(0))
}

fn read_access(
    schema: &str,
    mut query: impl FnMut(&str, &[&(dyn ToSql + Sync)]) -> Result<Vec<Row>, PostgresStatusError>,
) -> Result<PostgresAccess, PostgresStatusError> {
    let started = Instant::now();
    let server_version: String = single(query("SHOW server_version", &[])?)?
        .try_get(0)
        .map_err(value_error)?;
    let latency = started.elapsed();
    let row = single(query(ROLE, &[&schema])?)?;
    let role: String = row.try_get(0).map_err(value_error)?;
    let usage: Option<bool> = row.try_get(1).map_err(value_error)?;
    let create_schema: Option<bool> = row.try_get(2).map_err(value_error)?;
    let temp: bool = row.try_get(3).map_err(value_error)?;
    let mut missing = Vec::new();
    if usage == Some(false) {
        missing.push(format!("USAGE on schema {schema}"));
    }
    if create_schema == Some(false) {
        missing.push(format!("CREATE on schema {schema}"));
    }
    if !temp {
        missing.push("TEMP on the database".to_owned());
    }
    if usage == Some(true) {
        for row in query(MISSING, &[&schema])? {
            missing.push(row.try_get(0).map_err(value_error)?);
        }
    }
    Ok(PostgresAccess {
        server_version,
        latency,
        role,
        schema: usage.is_some(),
        missing,
    })
}

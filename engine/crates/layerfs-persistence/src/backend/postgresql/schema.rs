//! The PostgreSQL Store schema in one named schema, and its validation.
//!
//! Tables mirror the SQLite Store's logical rows (same names and columns)
//! with these physical differences: integers are `bigint`, BLOBs `bytea`;
//! history names collate `"C"` so ordering and paging match SQLite's byte
//! order; pack bodies are whole `bytea` values stored `EXTERNAL`
//! (uncompressed, out of line) for ranged `substring` reads; `store_lane`
//! holds the one row writers lock for the publication lane. The pack-unit
//! tables are absent: group-row layouts are SQLite physical choices. A
//! schema made by [`create`] also has Init's acquisition tables (#533 step
//! 10b, `acquisition.sql`), recorded in its schema source; one an earlier
//! release imported from SQLite has none and refuses acquisition. An open
//! migrates nothing: a schema version 2, 3, 4 or 5 Store is refused by name
//! and any other schema mismatch is `Integrity` (2.0 has no backward
//! compatibility; `store upgrade` converts versions 3, 4 and 5).
//! A merge's records never reach the server: they stay in the merging
//! process and spill to a private local file (`storage/merge_spill.rs`).
use super::session::{connection::Session, first::Ahead, transaction::Transaction};
use crate::backend::error::BackendError;
use crate::backend::seam::Param;
use crate::PostgresCheck;
use layerfs_history::{CatalogId, HistoryCatalogConfig};
use layerfs_storage::{port::PersistenceError, StoragePolicy};
use postgres::SimpleQueryRow;

#[path = "diagnostic/schema.rs"]
mod diagnostic;

pub(crate) const SCHEMA: &str = concat!(
    include_str!("../../../sql/postgresql/schema/store.sql"),
    include_str!("../../../sql/postgresql/schema/gc.sql")
);
/// Init's acquisition tables, created after [`SCHEMA`] in a new schema.
pub(crate) const HYBRID: &str = include_str!("../../../sql/postgresql/schema/hybrid.sql");
const HYBRID_TABLES: [&str; 3] = [
    "object_delta_base",
    "gc_blob_retirement_batch",
    "gc_blob_retirement_item",
];
pub(crate) fn hybrid_source() -> String {
    format!("{SCHEMA}{ACQUISITION}{HYBRID}")
}
const ACQUISITION: &str = include_str!("../../../sql/postgresql/schema/acquisition.sql");
/// The acquisition tables, in name order.
const ACQUISITION_TABLES: [&str; 3] = ["init_entry", "init_host_file", "init_operation"];
/// The engine-scoped schema version in `store_policy` and `history_meta`.
/// Version 2 kept inode values and binding hints in append-only blocks
/// (#91) and object locations in narrow rows under an 8-byte-prefix index
/// (#90). Version 3 (2.0, #758) adds each location's ancestor list
/// (`object_location.ancestors`), each pack's directory copy
/// (`pack.directory`) and the early-freeze reloptions. Version 4 (#776 R1)
/// adds each Commit's attempt (`commit.attempt`, unique when present).
/// Version 5 (#1104) adds each Commit's optional author (`commit.author`,
/// the table's last column). Version 6 renames it `commit.caller`. Version 7
/// (#389) adds the unique `object_location_object_id` key, and version 8
/// (#1417) drops the 8-byte-prefix index that key made redundant. A version
/// 7 schema is refused at open with
/// [`POSTGRES_SCHEMA_7`](crate::backend::error::POSTGRES_SCHEMA_7), a version
/// 6 schema with
/// [`POSTGRES_SCHEMA_6`](crate::backend::error::POSTGRES_SCHEMA_6), a
/// version 5 schema with
/// [`POSTGRES_SCHEMA_5`](crate::backend::records::POSTGRES_SCHEMA_5), a
/// version 4 schema with
/// [`POSTGRES_SCHEMA_4`](crate::backend::records::POSTGRES_SCHEMA_4), a
/// version 3 schema with
/// [`POSTGRES_SCHEMA_3`](crate::backend::records::POSTGRES_SCHEMA_3), a
/// version 2 schema with
/// [`POSTGRES_SCHEMA_2`](crate::backend::records::POSTGRES_SCHEMA_2) and a
/// version 1 schema as malformed; an open converts none.
pub(crate) const SCHEMA_VERSION: i64 = 8;
/// The schema version 2.0 refuses by name (D5): the Store layout before
/// 2.0's version 3.
const PRE_2_0_VERSION: i64 = 2;
/// The schema version refused by name since #776 R1: 2.0's layout before
/// [`SCHEMA_VERSION`] 4 recorded each Commit's attempt.
const PRE_ATTEMPT_VERSION: i64 = 3;
/// The schema version refused by name since #1104: 2.0's layout before
/// [`SCHEMA_VERSION`] 5 recorded each Commit's author.
const PRE_AUTHOR_VERSION: i64 = 4;
/// The schema version refused by name since the author-to-caller rename:
/// 2.0's layout before [`SCHEMA_VERSION`] 6 named each Commit's caller.
const PRE_CALLER_VERSION: i64 = 5;
/// The schema version refused by name since #389 stage A: 2.0's layout before
/// [`SCHEMA_VERSION`] 7 enforced `UNIQUE (object_id)` on `object_location`.
const PRE_OBJECT_ID_UNIQUE_VERSION: i64 = 6;
/// The schema version refused by name since #1417: 2.0's layout before
/// [`SCHEMA_VERSION`] 8 dropped the redundant `object_location_prefix` index.
const PRE_PREFIX_DROP_VERSION: i64 = 7;
/// Every table of one Store schema, in name order.
pub(crate) const TABLES: [&str; 27] = [
    "absorbed",
    "binding_hint_block",
    "branch",
    "branch_retired",
    "commit",
    "commit_lineage",
    "content_signature",
    "file_digest",
    "gc_dead",
    "gc_intent",
    "gc_op",
    "history_meta",
    "inode_value_block",
    "kept_node",
    "layer",
    "layer_lineage",
    "layer_stack",
    "layer_stack_retired",
    "object_location",
    "pack",
    "path_removed",
    "project_epoch",
    "reach",
    "scope_allocator",
    "store_lane",
    "store_policy",
    "store_totals",
];
/// The live column definition of the current schema, in one deterministic text.
pub(crate) fn definition(tx: &Transaction<'_>) -> Result<String, BackendError> {
    let rows = tx.query(COLUMNS, vec![])?;
    let mut text = String::new();
    for row in rows {
        for index in 0..4 {
            text.push_str(&row.get::<String>(index)?);
            text.push(if index == 3 { '\n' } else { ' ' });
        }
    }
    Ok(text)
}

/// [`source`], for the upgrade's schema guard.
pub(crate) fn recorded_source(acquisition: bool) -> String {
    source(acquisition)
}

/// The recorded schema source: the Store tables, then the acquisition tables
/// when the schema has them.
fn source(acquisition: bool) -> String {
    match acquisition {
        true => format!("{SCHEMA}{ACQUISITION}"),
        false => SCHEMA.to_owned(),
    }
}

/// Creates the new schema `tx.schema` with the Store and acquisition tables,
/// its policy row with one random trace salt and its catalog row, inside the
/// caller's transaction. A schema of that name that already exists is
/// refused before anything is written; nothing is merged into it.
pub(crate) fn create(
    tx: &Transaction<'_>,
    policy: StoragePolicy,
    history: &HistoryCatalogConfig,
    catalog_id: CatalogId,
) -> Result<(), PersistenceError> {
    let name = tx.schema;
    let found = tx.query(
        "SELECT 1 FROM pg_namespace WHERE nspname=$1",
        vec![Param::Text(name.to_owned())],
    )?;
    if !found.is_empty() {
        return Err(PersistenceError::Refused {
            status: "schema exists".to_owned(),
        });
    }
    let ddl = if tx.blobs.is_some() {
        hybrid_source()
    } else {
        source(true)
    };
    tx.batch(&format!(
        "CREATE SCHEMA {name}; SET LOCAL search_path TO {name}; {ddl}"
    ))?;
    let mut fields = "";
    let mut extra = "";
    if tx.blobs.is_some() {
        fields = ",blob_namespace,blob_retention_seconds";
        extra = ",$7,$8";
    }
    let mut params = vec![
        Param::I64(SCHEMA_VERSION),
        Param::I64(i64::from(policy.format_profile())),
        Param::I64(policy.small_file_threshold_bytes() as i64),
        Param::I64(i64::from(policy.whole_file_delta_max_depth())),
        Param::I64(i64::from(policy.chunk_delta_max_depth())),
        Param::I64(i64::from(policy.metadata_delta_max_depth())),
    ];
    if let Some(blobs) = tx.blobs {
        params.extend([
            Param::Text(blobs.config.namespace().into()),
            Param::I64(blobs.config.retention()),
        ]);
    }
    tx.query(
        &format!("INSERT INTO store_policy(id,schema_version,format_profile,small_file_threshold_bytes,whole_file_delta_max_depth,chunk_delta_max_depth,metadata_delta_max_depth,trace_salt{fields}) VALUES(1,$1,$2,$3,$4,$5,$6,decode(md5(random()::text||clock_timestamp()::text)||md5(clock_timestamp()::text||random()::text),'hex'){extra})"),
        params,
    )?;
    let definition = definition(tx)?;
    tx.query(
        "INSERT INTO history_meta(id,catalog_id,catalog_incarnation,binding_key,identity_format,schema_version,schema_source,schema_definition) VALUES(1,$1,$2,$3,3,$4,$5,$6)",
        vec![
            Param::Bytes(catalog_id.as_slice().to_vec()),
            Param::I64(history.incarnation as i64),
            Param::Bytes(history.binding_key.clone()),
            Param::I64(SCHEMA_VERSION),
            Param::Text(ddl),
            Param::Text(definition),
        ],
    )?;
    Ok(())
}

/// What an open's check read: the catalog's incarnation, whether the schema
/// has the acquisition tables, the recorded binding, the frozen policy and
/// the server's version.
pub(crate) struct Checked {
    pub(crate) incarnation: u64,
    pub(crate) acquisition: bool,
    pub(crate) binding: Vec<u8>,
    pub(crate) policy: StoragePolicy,
    pub(crate) server_version: String,
    /// The Store's `store_policy.trace_salt`, the keyed trace-hash salt.
    pub(crate) trace_salt: [u8; 32],
    /// The backend the check ran on: its pid and start, when visible.
    pub(crate) backend: (i64, Option<i64>),
    /// Session-affinity probe token written to `layerfs.session_probe` during a
    /// writable open check (#813); `None` for read-only and diagnostic opens.
    pub(crate) probe: Option<String>,
}

fn meta_columns(s: &str) -> String {
    meta_columns_probed(s, None, BACKEND_START)
}

/// The start of the connection's backend, in microseconds since the epoch.
const BACKEND_START: &str = "(SELECT (extract(epoch FROM a.backend_start)*1000000)::bigint \
     FROM pg_catalog.pg_stat_activity a WHERE a.pid=pg_backend_pid())";
/// In its place on a held session, whose open read it ([`serves_within`]).
const NO_START: &str = "NULL::bigint";

/// The `history_meta` columns both checks read, then the policy row, the
/// server's version and the connection's backend (its pid and `start`,
/// [`BACKEND_START`] or none; that is NULL when the session's role
/// may not see its own login's activity row); `{s}.` names the schema for a statement
/// outside the search path. `trace_salt` is read through the row's JSON form, so a Store
/// written before the column existed yields NULL instead of failing the
/// statement, and [`refuse_pre_2_0`] still names its version (#776).
/// When `probe` is given (a writable open), appends a session-scoped
/// `set_config('layerfs.session_probe', ..., false)` so a second short-lived
/// probe connection can detect a transaction pooler (#813).
fn meta_columns_probed(s: &str, probe: Option<&str>, start: &str) -> String {
    let probe_col = match probe {
        Some(nonce) => format!(",set_config('layerfs.session_probe','{nonce}',false)"),
        None => String::new(),
    };
    format!(
        "encode(h.catalog_id,'hex'),h.catalog_incarnation,encode(h.binding_key,'hex'),\
         h.identity_format,h.schema_version,p.format_profile,p.small_file_threshold_bytes,\
         p.whole_file_delta_max_depth,p.chunk_delta_max_depth,p.metadata_delta_max_depth,\
         p.schema_version,current_setting('server_version'),\
         substr(to_jsonb(p)->>'trace_salt',3),pg_backend_pid(),{start},\
         coalesce(to_jsonb(p)->>'storage_mode','0'),to_jsonb(p)->>'blob_namespace',\
         substr(to_jsonb(p)->>'store_instance_id',3),to_jsonb(p)->>'blob_retention_seconds',\
         (to_jsonb(p)->>'clone_guard'=current_database()||'/'||\
           (SELECT n.nspname FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid=c.relnamespace WHERE c.oid=p.tableoid))::int{probe_col} \
         FROM {s}history_meta h, {s}store_policy p WHERE h.id=1 AND p.id=1"
    )
}

/// Checks the schema `session` names in one unprepared round trip (#63), as
/// `check` selects ([`PostgresCheck`]). `binding`, when given, must be the
/// recorded one; with none (a reach check) the recorded binding is returned
/// for the caller to compare. Every mismatch is `Integrity`, or `Malformed`
/// for a policy row that does not validate, as the separate reads were.
/// `ahead` goes in the same message; nothing of it is used when the check
/// refuses the session.
pub(crate) fn check(
    session: &Session,
    check: PostgresCheck,
    binding: Option<&[u8]>,
    ahead: Ahead,
) -> Result<Checked, PersistenceError> {
    let s = &session.settings.schema;
    let observational = session
        .state
        .lock()
        .map_err(|_| BackendError::Unknown)
        .map(|state| matches!(state.client, super::session::driver::Driver::Diagnostic(_)))?;
    let probe = (session.writable && !observational).then(super::session::attempt::nonce);
    let (row, acquisition) = match check {
        PostgresCheck::Full if observational => diagnostic::row(session)?,
        PostgresCheck::Full => {
            let sql = format!(
                "BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY; SET LOCAL search_path TO {s}; \
                 {TABLE_NAMES}; {COLUMNS}; \
                 SELECT h.schema_source,h.schema_definition,{} ; COMMIT",
                meta_columns_probed("", probe.as_deref(), BACKEND_START)
            );
            let mut groups = session.simple(&sql, true, ahead)?;
            if groups.len() != 6 {
                return Err(BackendError::Integrity.into());
            }
            let rows = groups.swap_remove(4);
            let columns = &groups[3];
            let actual = groups[2]
                .iter()
                .map(|r| text(r, 0).map(str::to_owned))
                .collect::<Result<Vec<_>, _>>()?;
            let row = single(rows)?;
            refuse_pre_2_0(&row, 2)?;
            let acquisition = table_set(&actual)?;
            let mut definition = String::new();
            for column in columns {
                for index in 0..4 {
                    definition.push_str(text(column, index)?);
                    definition.push(if index == 3 { '\n' } else { ' ' });
                }
            }
            let expected = if session.settings.blobs.is_some() {
                hybrid_source()
            } else {
                source(acquisition)
            };
            if actual.contains(&"object_delta_base".to_owned()) != session.settings.blobs.is_some()
                || text(&row, 0)? != expected
                || text(&row, 1)? != definition
            {
                return Err(BackendError::Integrity.into());
            }
            (row, acquisition)
        }
        PostgresCheck::Light => {
            let sql = light_sql(s, probe.as_deref(), BACKEND_START);
            let groups = session.simple(&sql, false, ahead)?;
            light_row(single(groups.into_iter().next().unwrap_or_default())?)?
        }
    };
    checked(
        row,
        acquisition,
        binding,
        probe,
        session.settings.blobs.as_ref(),
    )
}

/// The Light check's one statement over schema `s`.
fn light_sql(s: &str, probe: Option<&str>, start: &str) -> String {
    let present = ACQUISITION_TABLES
        .iter()
        .map(|t| format!("(to_regclass('{s}.{t}') IS NOT NULL)::int"))
        .collect::<Vec<_>>()
        .join("+");
    format!(
        "SELECT octet_length(h.schema_source),{present},{}",
        meta_columns_probed(&format!("{s}."), probe, start)
    )
}

/// The Light check's own columns of `row`: the schema source's length and
/// the acquisition tables present.
fn light_row(row: SimpleQueryRow) -> Result<(SimpleQueryRow, bool), PersistenceError> {
    refuse_pre_2_0(&row, 2)?;
    let acquisition = match int(&row, 1)? {
        0 => false,
        3 => true,
        _ => return Err(BackendError::Integrity.into()),
    };
    let expected = if int(&row, 17)? == 1 {
        hybrid_source()
    } else {
        source(acquisition)
    };
    if int(&row, 0)? != expected.len() as i64 {
        return Err(BackendError::Integrity.into());
    }
    Ok((row, acquisition))
}

/// Whether a held session (#819 P-B) serves one more call: the Light check
/// on its connection, one round trip answered within `timeout`, reads what
/// [`check`] with [`PostgresCheck::Light`] and `binding` does, and `same`
/// takes it. False for no answer in time, a closed connection or any
/// mismatch. It runs before every call the
/// session serves and leaves out the backend's start, which the open read:
/// the server plans the activity view for longer than all the rest. The
/// call's own `first` statement travels with it ([`super::session::first`]).
pub(crate) fn serves_within(
    client: &mut super::session::driver::Driver,
    (schema, binding): (&str, &[u8]),
    blobs: Option<&super::blobs::Blobs>,
    timeout: std::time::Duration,
    first: Option<super::session::first::First>,
    same: impl FnOnce(&Checked) -> bool,
) -> bool {
    let sql = light_sql(schema, None, NO_START);
    client.serves(&sql, timeout, first, |row| {
        let checked = light_row(row)
            .and_then(|(row, acquisition)| checked(row, acquisition, Some(binding), None, blobs));
        checked.is_ok_and(|checked| same(&checked))
    })
}

/// What the check columns of `row` hold, after the two check columns,
/// compared with `binding` when given.
fn checked(
    row: SimpleQueryRow,
    acquisition: bool,
    binding: Option<&[u8]>,
    probe: Option<String>,
    blobs: Option<&super::blobs::Blobs>,
) -> Result<Checked, PersistenceError> {
    match (blobs, int(&row, 17)?) {
        (None, 0) => {}
        (Some(store), 1)
            if acquisition
                && text(&row, 18)? == store.config.namespace()
                && (store.config.retention() < 0 || int(&row, 20)? == store.config.retention())
                && int(&row, 21)? == 1 =>
        {
            store.bind(text(&row, 19)?)?
        }
        _ => {
            return Err(PersistenceError::Refused {
                status: "Hybrid Store mode, namespace, retention or clone guard mismatch".into(),
            })
        }
    }
    let at = 2; // the meta columns follow the two check columns
    let recorded = unhex(text(&row, at + 2)?)?;
    let catalog_id = CatalogId::derive(&recorded).map_err(|_| PersistenceError::Malformed)?;
    let incarnation = int(&row, at + 1)?;
    if unhex(text(&row, at)?)? != catalog_id.as_slice()
        || binding.is_some_and(|b| b != recorded)
        || incarnation <= 0
        || int(&row, at + 3)? != 3
        || int(&row, at + 4)? != SCHEMA_VERSION
    {
        return Err(BackendError::Integrity.into());
    }
    let byte = |i| u8::try_from(int(&row, at + i)?).map_err(|_| BackendError::Integrity);
    let threshold = u64::try_from(int(&row, at + 6)?).map_err(|_| BackendError::Integrity)?;
    if int(&row, at + 10)? != SCHEMA_VERSION {
        return Err(PersistenceError::Malformed);
    }
    let policy = StoragePolicy::new(byte(5)?, threshold, byte(7)?, byte(8)?)
        .with_metadata_depth(byte(9)?)
        .validated()
        .map_err(|_| PersistenceError::Malformed)?;
    let trace_salt: [u8; 32] = unhex(text(&row, at + 12)?)?
        .as_slice()
        .try_into()
        .map_err(|_| PersistenceError::Malformed)?;
    Ok(Checked {
        incarnation: incarnation as u64,
        acquisition,
        binding: recorded,
        policy,
        server_version: text(&row, at + 11)?.to_owned(),
        trace_salt,
        // A start that is NULL (hidden from the session's role) or does not
        // decode is kept as unknown, and an unknown start means a lost
        // reply's resolution never terminates the backend
        // (`Session::end_lost_backend`), so no decode error can widen it.
        backend: (int(&row, at + 13)?, int(&row, at + 14).ok()),
        probe,
    })
}

/// Refuses a schema version 2 (D5), 3 (#776 R1), 4 (#1104), 5 (the caller
/// rename), 6 (#389) or 7 (#1417) Store by name before any
/// source or table comparison, which would otherwise call it malformed:
/// `row` holds the [`meta_columns`] from column `at`.
fn refuse_pre_2_0(row: &SimpleQueryRow, at: usize) -> Result<(), BackendError> {
    match (int(row, at + 4), int(row, at + 10)) {
        (Ok(PRE_2_0_VERSION), _) | (_, Ok(PRE_2_0_VERSION)) => Err(BackendError::PostgresSchema2),
        (Ok(PRE_ATTEMPT_VERSION), _) | (_, Ok(PRE_ATTEMPT_VERSION)) => {
            Err(BackendError::PostgresSchema3)
        }
        (Ok(PRE_AUTHOR_VERSION), _) | (_, Ok(PRE_AUTHOR_VERSION)) => {
            Err(BackendError::PostgresSchema4)
        }
        (Ok(PRE_CALLER_VERSION), _) | (_, Ok(PRE_CALLER_VERSION)) => {
            Err(BackendError::PostgresSchema5)
        }
        (Ok(PRE_OBJECT_ID_UNIQUE_VERSION), _) | (_, Ok(PRE_OBJECT_ID_UNIQUE_VERSION)) => {
            Err(BackendError::PostgresSchema6)
        }
        (Ok(PRE_PREFIX_DROP_VERSION), _) | (_, Ok(PRE_PREFIX_DROP_VERSION)) => {
            Err(BackendError::PostgresSchema7)
        }
        _ => Ok(()),
    }
}

/// The names of the schema's tables, and the columns of its tables and views:
/// the rows of `information_schema.tables` and `.columns` for the role, from
/// the catalog those are views of. An open reads both; the views join a dozen
/// catalog tables for what it does not ask, a third of all that a first file
/// read cost the server.
pub(crate) const TABLE_NAMES: &str = "SELECT c.relname::text FROM pg_catalog.pg_class c \
     WHERE c.relnamespace=(SELECT oid FROM pg_catalog.pg_namespace WHERE nspname=current_schema()) \
     AND c.relkind IN ('r','p') AND (pg_has_role(c.relowner,'USAGE') \
     OR has_table_privilege(c.oid,'SELECT, INSERT, UPDATE, DELETE, TRUNCATE, REFERENCES, TRIGGER') \
     OR has_any_column_privilege(c.oid,'SELECT, INSERT, UPDATE, REFERENCES')) ORDER BY c.relname";
pub(crate) const COLUMNS: &str = "SELECT c.relname::text,a.attname::text,\
     CASE WHEN b.typelem<>0 AND b.typlen=-1 THEN 'ARRAY' \
      WHEN b.typnamespace='pg_catalog'::regnamespace THEN format_type(b.oid,NULL) \
      ELSE 'USER-DEFINED' END,\
     CASE WHEN a.attnotnull OR (t.typtype='d' AND t.typnotnull) THEN 'NO' ELSE 'YES' END \
     FROM pg_catalog.pg_class c JOIN pg_catalog.pg_attribute a ON a.attrelid=c.oid \
     JOIN pg_catalog.pg_type t ON t.oid=a.atttypid \
     JOIN pg_catalog.pg_type b ON b.oid=CASE WHEN t.typtype='d' THEN t.typbasetype ELSE t.oid END \
     WHERE c.relnamespace=(SELECT oid FROM pg_catalog.pg_namespace WHERE nspname=current_schema()) \
     AND c.relkind IN ('r','v','f','p') AND a.attnum>0 AND NOT a.attisdropped \
     AND (pg_has_role(c.relowner,'USAGE') \
     OR has_column_privilege(c.oid,a.attnum,'SELECT, INSERT, UPDATE, REFERENCES')) \
     ORDER BY c.relname,a.attnum";

fn single(rows: Vec<SimpleQueryRow>) -> Result<SimpleQueryRow, BackendError> {
    let mut rows = rows.into_iter();
    match (rows.next(), rows.next()) {
        (Some(row), None) => Ok(row),
        _ => Err(BackendError::Integrity),
    }
}
fn text(row: &SimpleQueryRow, index: usize) -> Result<&str, BackendError> {
    row.try_get(index)
        .ok()
        .flatten()
        .ok_or(BackendError::Integrity)
}
fn int(row: &SimpleQueryRow, index: usize) -> Result<i64, BackendError> {
    text(row, index)?
        .parse()
        .map_err(|_| BackendError::Integrity)
}
fn unhex(text: &str) -> Result<Vec<u8>, BackendError> {
    if text.len() % 2 != 0 {
        return Err(BackendError::Integrity);
    }
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&text[i..i + 2], 16).map_err(|_| BackendError::Integrity))
        .collect()
}

/// Refuses a schema whose tables are not exactly a LayerFS Store's, with or
/// without the acquisition tables; returns whether it has them.
fn tables(tx: &Transaction<'_>) -> Result<bool, BackendError> {
    let tables = tx.query(TABLE_NAMES, vec![])?;
    let actual: Vec<String> = tables.iter().map(|r| r.get(0)).collect::<Result<_, _>>()?;
    if tx.blobs.is_some() != actual.iter().any(|name| name == "object_delta_base") {
        return Err(BackendError::Integrity);
    }
    table_set(&actual)
}

/// Whether `actual`, the schema's table names in order, is a Store's with
/// the acquisition tables; refused when it is neither set.
pub(crate) fn table_set(actual: &[String]) -> Result<bool, BackendError> {
    if actual == TABLES {
        return Ok(false);
    }
    let mut with = [TABLES.as_slice(), ACQUISITION_TABLES.as_slice()].concat();
    if actual.iter().any(|n| n == "object_delta_base") {
        with.extend(HYBRID_TABLES);
    }
    with.sort_unstable();
    match actual == with {
        true => Ok(true),
        false => Err(BackendError::Integrity),
    }
}

/// The binding key recorded in a LayerFS schema; opening checks the rest.
pub(crate) fn binding(tx: &Transaction<'_>) -> Result<Vec<u8>, BackendError> {
    tables(tx)?;
    if let Some(store) = tx.blobs {
        let ns = tx.query(
            "SELECT blob_namespace,storage_mode::bigint,blob_retention_seconds FROM store_policy
             WHERE id=1 AND clone_guard=current_database()||'/'||current_schema()",
            vec![],
        )?;
        let row = ns.first().ok_or(BackendError::Integrity)?;
        if row.get::<String>(0)? != store.config.namespace()
            || row.get::<i64>(1)? != 1
            || (store.config.retention() >= 0 && row.get::<i64>(2)? != store.config.retention())
        {
            return Err(BackendError::Integrity);
        }
    }
    let rows = tx.query("SELECT binding_key FROM history_meta WHERE id=1", vec![])?;
    match rows.as_slice() {
        [row] => row.get(0),
        _ => Err(BackendError::Integrity),
    }
}

/// Revalidates bounded trusted schema projections in the caller's pinned view.
pub(crate) fn diagnostic_guard(tx: &Transaction<'_>) -> Result<(), BackendError> {
    diagnostic::guard(tx)
}

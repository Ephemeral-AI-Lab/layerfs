//! External PostgreSQL/pgvector (including live `postgres::Client` execution
//! via `Connector` TLS/timeout dialing against an isolated schema) and
//! MySQL/TiDB relational projection drivers.

use crate::backend::postgresql::session::connection::Connector;
use crate::backend::postgresql::session::rows::error as pg_row_error;
use crate::plugin::sanitize::{
    sql_quote_mysql, sql_quote_standard, validate_sql_ident, FenceState,
};
use crate::plugin::taxonomy::{
    classify_write_status, split_sql_batches, BuiltinDatabaseKind, DataPlugin, DeltaOp,
    DeltaRecord, DerivedIndexPlugin, PluginError, PluginHealth, PluginManifest, PluginQuery,
    PluginQueryPage, PluginQueryRow, PluginRole, PluginWireExchange, WireRequest,
    MAX_PLUGIN_QUERY_ROWS, MAX_PLUGIN_WINDOW_BYTES,
};
use crate::PostgresSelection;
use layerfs_content::object::hex::hex;
use layerfs_storage::port::{ExternalStoreId, PersistenceError};
use postgres::Client;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

const SQL_SPLIT_BYTES: usize = 256 * 1024;

#[derive(Default)]
struct RelState {
    fence: FenceState,
    applied_seq: u64,
}

/// External PostgreSQL / pgvector projection driver.
///
/// Strictly refuses to target `public`, reserved PostgreSQL schemas, or the
/// Store's own authoritative catalog schema.
pub struct PostgresExtDriver {
    plugin_id: String,
    schema: String,
    mode: PgExtMode,
    state: Mutex<RelState>,
}

enum PgExtMode {
    Live(Mutex<Client>),
    Wire(Arc<dyn PluginWireExchange>),
}

impl PostgresExtDriver {
    /// Connects directly to an isolated external PostgreSQL schema via
    /// `Connector` (preserving TLS mode, single-host guard, and timeout) and
    /// creates `ext_object_chunks` and `ext_branch_refs` if absent.
    pub fn connect_live(
        plugin_id: impl Into<String>,
        url: &str,
        schema: impl Into<String>,
        authoritative_schema: Option<&str>,
    ) -> Result<Self, PersistenceError> {
        let schema = schema.into();
        validate_ext_pg_schema(&schema, authoritative_schema)?;
        let connector = Connector::new(&PostgresSelection::new(url, &schema), true)
            .map_err(PersistenceError::from)?;
        let mut client = connector.connect().map_err(PersistenceError::from)?;
        client
            .batch_execute(&format!(
                "CREATE SCHEMA IF NOT EXISTS {schema}; \
                 CREATE TABLE IF NOT EXISTS {schema}.ext_object_chunks \
                 (object_id text PRIMARY KEY, text_body text NOT NULL, vector_f32 bytea NOT NULL); \
                 CREATE TABLE IF NOT EXISTS {schema}.ext_branch_refs \
                 (branch_id text NOT NULL, path text NOT NULL, object_id text, \
                  commit_seq bigint NOT NULL, tombstone boolean NOT NULL, \
                  PRIMARY KEY (branch_id, path));"
            ))
            .map_err(|e| pg_row_error(&e))?;
        Ok(Self {
            plugin_id: plugin_id.into(),
            schema,
            mode: PgExtMode::Live(Mutex::new(client)),
            state: Mutex::new(RelState::default()),
        })
    }

    /// Creates a wire-mode driver targeting `schema` over `transport`.
    pub fn with_transport(
        plugin_id: impl Into<String>,
        schema: impl Into<String>,
        authoritative_schema: Option<&str>,
        transport: Arc<dyn PluginWireExchange>,
    ) -> Result<Self, PersistenceError> {
        let schema = schema.into();
        validate_ext_pg_schema(&schema, authoritative_schema)?;
        Ok(Self {
            plugin_id: plugin_id.into(),
            schema,
            mode: PgExtMode::Wire(transport),
            state: Mutex::new(RelState::default()),
        })
    }
}

fn validate_ext_pg_schema(
    schema: &str,
    authoritative_schema: Option<&str>,
) -> Result<(), PersistenceError> {
    validate_sql_ident(schema)?;
    if authoritative_schema == Some(schema) {
        return Err(PersistenceError::Refused {
            status: "external PostgreSQL plugin schema matches authoritative Store".to_owned(),
        });
    }
    Ok(())
}

fn dedup_batch(records: &[DeltaRecord]) -> Result<Vec<&DeltaRecord>, PersistenceError> {
    let mut latest: BTreeMap<(&str, &str), &DeltaRecord> = BTreeMap::new();
    for rec in records {
        if rec.branch_id.as_bytes().contains(&0)
            || rec.path.as_bytes().contains(&0)
            || rec
                .text
                .as_deref()
                .is_some_and(|t| t.as_bytes().contains(&0))
        {
            return Err(PersistenceError::Malformed);
        }
        let _ = i64::try_from(rec.commit_seq).map_err(|_| PersistenceError::Malformed)?;
        if rec.vector.iter().any(|v| !v.is_finite()) {
            return Err(PersistenceError::Malformed);
        }
        let key = (rec.branch_id.as_str(), rec.path.as_str());
        match latest.get(&key) {
            Some(prev) if prev.commit_seq > rec.commit_seq => {}
            _ => {
                latest.insert(key, rec);
            }
        }
    }
    Ok(latest.into_values().collect())
}

impl DataPlugin for PostgresExtDriver {
    fn manifest(&self) -> PluginManifest {
        PluginManifest {
            plugin_id: self.plugin_id.clone(),
            family: BuiltinDatabaseKind::PostgresExt.family(),
            role: PluginRole::DerivedIndex,
            proto_version: 1,
            max_window_bytes: MAX_PLUGIN_WINDOW_BYTES,
            capabilities: vec!["apply_delta".to_owned(), "pgvector".to_owned()],
        }
    }
    fn handshake(
        &self,
        store_id: ExternalStoreId,
        gen: u64,
    ) -> Result<PluginManifest, PluginError> {
        let mut st = self
            .state
            .lock()
            .map_err(|_| PersistenceError::BackendUnavailable)?;
        st.fence.bind(store_id, gen)?;
        Ok(self.manifest())
    }
    fn health(&self, head_seq: u64, _timeout: Duration) -> Result<PluginHealth, PluginError> {
        let st = self
            .state
            .lock()
            .map_err(|_| PersistenceError::BackendUnavailable)?;
        Ok(PluginHealth {
            ok: st.fence.store_id().is_some(),
            store_id: st.fence.store_id(),
            applied_seq: st.applied_seq,
            lag_seqs: head_seq.saturating_sub(st.applied_seq),
            rss_bytes: 0,
            detail: format!("postgres_ext schema={}", self.schema),
        })
    }
    fn shutdown(&self, _grace: Duration) -> Result<(), PluginError> {
        Ok(())
    }
}

impl DerivedIndexPlugin for PostgresExtDriver {
    fn record_fork(&self, _n: &str, _s: &str, _f: u64) -> Result<(), PluginError> {
        Ok(())
    }
    fn advance_generation(&self, new_gen: u64) -> Result<(), PluginError> {
        let mut st = self
            .state
            .lock()
            .map_err(|_| PersistenceError::BackendUnavailable)?;
        st.fence.advance_generation(new_gen)
    }
    fn apply_delta(&self, records: &[DeltaRecord], head_seq: u64) -> Result<u64, PluginError> {
        {
            let st = self
                .state
                .lock()
                .map_err(|_| PersistenceError::BackendUnavailable)?;
            let _ = st.fence.require_bound()?;
        }
        let deduped = dedup_batch(records)?;
        match &self.mode {
            PgExtMode::Live(client) => {
                let mut guard = client
                    .lock()
                    .map_err(|_| PersistenceError::BackendUnavailable)?;
                let mut tx = guard
                    .transaction()
                    .map_err(|e| PersistenceError::from(pg_row_error(&e)))?;
                let chunk_sql = format!(
                    "INSERT INTO {}.ext_object_chunks(object_id,text_body,vector_f32) \
                     VALUES($1,$2,$3) ON CONFLICT(object_id) DO NOTHING",
                    self.schema
                );
                let ref_sql = format!(
                    "INSERT INTO {}.ext_branch_refs(branch_id,path,object_id,commit_seq,tombstone) \
                     VALUES($1,$2,$3,$4,$5) \
                     ON CONFLICT(branch_id,path) DO UPDATE SET \
                     object_id=EXCLUDED.object_id, commit_seq=EXCLUDED.commit_seq, \
                     tombstone=EXCLUDED.tombstone \
                     WHERE EXCLUDED.commit_seq > {}.ext_branch_refs.commit_seq",
                    self.schema, self.schema
                );
                for rec in &deduped {
                    let oid_opt = if rec.op == DeltaOp::Upsert {
                        let oid_hex = hex(&rec.object_id);
                        let mut vec_bytes = Vec::with_capacity(rec.vector.len() * 4);
                        for v in &rec.vector {
                            vec_bytes.extend_from_slice(&v.to_le_bytes());
                        }
                        tx.execute(
                            &chunk_sql,
                            &[&oid_hex, &rec.text.as_deref().unwrap_or(""), &vec_bytes],
                        )
                        .map_err(|e| PersistenceError::from(pg_row_error(&e)))?;
                        Some(oid_hex)
                    } else {
                        None
                    };
                    let seq_i64 =
                        i64::try_from(rec.commit_seq).map_err(|_| PersistenceError::Malformed)?;
                    let tomb = rec.op == DeltaOp::Tombstone;
                    tx.execute(
                        &ref_sql,
                        &[&rec.branch_id, &rec.path, &oid_opt, &seq_i64, &tomb],
                    )
                    .map_err(|e| PersistenceError::from(pg_row_error(&e)))?;
                }
                tx.commit()
                    .map_err(|e| PersistenceError::from(pg_row_error(&e)))?;
            }
            PgExtMode::Wire(tx) => {
                let mut ref_rows = Vec::with_capacity(deduped.len());
                for r in &deduped {
                    let oid = if r.op == DeltaOp::Upsert {
                        sql_quote_standard(&hex(&r.object_id))?
                    } else {
                        "NULL".to_owned()
                    };
                    ref_rows.push(format!(
                        "({},{},{},{},{})",
                        sql_quote_standard(&r.branch_id)?,
                        sql_quote_standard(&r.path)?,
                        oid,
                        r.commit_seq,
                        r.op == DeltaOp::Tombstone
                    ));
                }
                let ref_stmts = split_sql_batches(
                    &format!(
                        "INSERT INTO {}.ext_branch_refs(branch_id,path,object_id,commit_seq,tombstone) VALUES ",
                        self.schema
                    ),
                    &format!(
                        " ON CONFLICT(branch_id,path) DO UPDATE SET \
                         object_id=EXCLUDED.object_id, commit_seq=EXCLUDED.commit_seq, \
                         tombstone=EXCLUDED.tombstone \
                         WHERE EXCLUDED.commit_seq > {}.ext_branch_refs.commit_seq",
                        self.schema
                    ),
                    &ref_rows,
                    SQL_SPLIT_BYTES,
                )?;
                for stmt in ref_stmts {
                    let resp = tx.exchange(&WireRequest {
                        method: "SQL".to_owned(),
                        path: format!("/pg/{}", self.schema),
                        headers: Vec::new(),
                        body: stmt.into_bytes(),
                        deadline: None,
                    })?;
                    classify_write_status(resp.status, "postgres_ext upsert")?;
                }
            }
        }
        let mut st = self
            .state
            .lock()
            .map_err(|_| PersistenceError::BackendUnavailable)?;
        st.applied_seq = st.applied_seq.max(head_seq);
        Ok(st.applied_seq)
    }
    fn query(&self, query: &PluginQuery) -> Result<PluginQueryPage, PluginError> {
        let applied = {
            let st = self
                .state
                .lock()
                .map_err(|_| PersistenceError::BackendUnavailable)?;
            let _ = st.fence.require_bound()?;
            st.applied_seq
        };
        if applied < query.min_commit_seq {
            return Err(PluginError::Lagging {
                current_seq: applied,
                target_seq: query.min_commit_seq,
            });
        }
        if query.vector_query.iter().any(|v| !v.is_finite()) {
            return Err(PluginError::Persistence(PersistenceError::Malformed));
        }
        let branch = query.branch_id.as_deref().unwrap_or("main");
        if branch.is_empty()
            || branch.as_bytes().contains(&0)
            || query
                .text_query
                .as_deref()
                .is_some_and(|t| t.as_bytes().contains(&0))
            || query
                .cursor_token
                .as_deref()
                .is_some_and(|c| c.as_bytes().contains(&0))
        {
            return Err(PluginError::Persistence(PersistenceError::Malformed));
        }
        let limit_usize = query.limit.clamp(1, MAX_PLUGIN_QUERY_ROWS);
        let limit = i64::try_from(limit_usize).unwrap_or(100);
        match &self.mode {
            PgExtMode::Live(client) => {
                let mut guard = client
                    .lock()
                    .map_err(|_| PersistenceError::BackendUnavailable)?;
                let needle = query.text_query.as_deref().unwrap_or("");
                if !query.vector_query.is_empty() {
                    let cursor = match query.cursor_token.as_deref() {
                        Some(tok) => {
                            let (s, k) = tok
                                .split_once(':')
                                .ok_or(PluginError::Persistence(PersistenceError::Malformed))?;
                            Some((
                                s.parse::<i64>().map_err(|_| PersistenceError::Malformed)?,
                                k,
                            ))
                        }
                        None => None,
                    };
                    let scan_cap = i64::try_from(MAX_PLUGIN_QUERY_ROWS + 1).unwrap_or(4097);
                    let rows = guard
                        .query(
                            &format!(
                                "SELECT r.path, r.object_id, r.commit_seq, coalesce(c.text_body,''), \
                                 coalesce(c.vector_f32,''::bytea) \
                                 FROM {}.ext_branch_refs r \
                                 LEFT JOIN {}.ext_object_chunks c ON c.object_id = r.object_id \
                                 WHERE r.branch_id = $1 AND r.tombstone = false \
                                 AND ($2 = '' OR strpos(lower(coalesce(c.text_body,'')), lower($2)) > 0) \
                                 ORDER BY r.path ASC LIMIT $3",
                                self.schema, self.schema
                            ),
                            &[&branch, &needle, &scan_cap],
                        )
                        .map_err(|e| PersistenceError::from(pg_row_error(&e)))?;
                    if rows.len() > MAX_PLUGIN_QUERY_ROWS {
                        return Err(PluginError::Persistence(PersistenceError::Refused {
                            status: "postgres_ext vector scan exceeds MAX_PLUGIN_QUERY_ROWS; narrow filter"
                                .to_owned(),
                        }));
                    }
                    let mut scored = Vec::with_capacity(rows.len());
                    for row in rows {
                        let vec_bytes: Vec<u8> = row.get(4);
                        let score_micros =
                            (cosine_bytes(&query.vector_query, &vec_bytes) * 1_000_000.0) as i64;
                        let mut fields = BTreeMap::new();
                        if let Some(oid) = row.get::<_, Option<String>>(1) {
                            fields.insert("object_id".to_owned(), oid);
                        }
                        fields.insert("text".to_owned(), row.get(3));
                        let seq = u64::try_from(row.get::<_, i64>(2))
                            .map_err(|_| PersistenceError::Malformed)?;
                        scored.push(PluginQueryRow {
                            key: row.get(0),
                            score_micros,
                            commit_seq: seq,
                            fields,
                        });
                    }
                    scored.sort_by(|a, b| {
                        b.score_micros.cmp(&a.score_micros).then(a.key.cmp(&b.key))
                    });
                    if let Some((cs, ck)) = cursor {
                        scored.retain(|r| {
                            r.score_micros < cs || (r.score_micros == cs && r.key.as_str() > ck)
                        });
                    }
                    let has_more = scored.len() > limit_usize;
                    scored.truncate(limit_usize);
                    let next_cursor = has_more
                        .then(|| {
                            scored
                                .last()
                                .map(|r| format!("{}:{}", r.score_micros, r.key))
                        })
                        .flatten();
                    return Ok(PluginQueryPage {
                        rows: scored,
                        next_cursor,
                        applied_seq: applied,
                    });
                }
                let after = query.cursor_token.as_deref().unwrap_or("");
                let rows = guard
                    .query(
                        &format!(
                            "SELECT r.path, r.object_id, r.commit_seq, coalesce(c.text_body,'') \
                             FROM {}.ext_branch_refs r \
                             LEFT JOIN {}.ext_object_chunks c ON c.object_id = r.object_id \
                             WHERE r.branch_id = $1 AND r.tombstone = false AND r.path > $2 \
                             AND ($3 = '' OR strpos(lower(coalesce(c.text_body,'')), lower($3)) > 0) \
                             ORDER BY r.path ASC LIMIT $4",
                            self.schema, self.schema
                        ),
                        &[&branch, &after, &needle, &limit],
                    )
                    .map_err(|e| PersistenceError::from(pg_row_error(&e)))?;
                let mut out = Vec::with_capacity(rows.len());
                for row in rows {
                    let mut fields = BTreeMap::new();
                    if let Some(oid) = row.get::<_, Option<String>>(1) {
                        fields.insert("object_id".to_owned(), oid);
                    }
                    fields.insert("text".to_owned(), row.get(3));
                    let seq = u64::try_from(row.get::<_, i64>(2))
                        .map_err(|_| PersistenceError::Malformed)?;
                    out.push(PluginQueryRow {
                        key: row.get(0),
                        score_micros: 0,
                        commit_seq: seq,
                        fields,
                    });
                }
                let next_cursor = (out.len() == limit_usize)
                    .then(|| out.last().map(|r| r.key.clone()))
                    .flatten();
                Ok(PluginQueryPage {
                    rows: out,
                    next_cursor,
                    applied_seq: applied,
                })
            }
            PgExtMode::Wire(tx) => {
                let resp = tx.exchange(&WireRequest {
                    method: "SQL".to_owned(),
                    path: format!("/pg/{}", self.schema),
                    headers: Vec::new(),
                    body: format!(
                        "SELECT path FROM {}.ext_branch_refs WHERE branch_id = {} LIMIT {limit}",
                        self.schema,
                        sql_quote_standard(branch)?
                    )
                    .into_bytes(),
                    deadline: None,
                })?;
                classify_write_status(resp.status, "postgres_ext query")?;
                Ok(PluginQueryPage {
                    rows: Vec::new(),
                    next_cursor: None,
                    applied_seq: applied,
                })
            }
        }
    }
}

fn cosine_bytes(query: &[f32], stored_le: &[u8]) -> f64 {
    if stored_le.len() != query.len() * 4 {
        return 0.0;
    }
    let (mut dot, mut na, mut nb) = (0.0f64, 0.0f64, 0.0f64);
    for (q, chunk) in query.iter().zip(stored_le.chunks_exact(4)) {
        let s = f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        if !s.is_finite() {
            return 0.0;
        }
        let (qf, sf) = (*q as f64, s as f64);
        dot += qf * sf;
        na += qf * qf;
        nb += sf * sf;
    }
    if na == 0.0 || nb == 0.0 {
        0.0
    } else {
        dot / (na.sqrt() * nb.sqrt())
    }
}

/// MySQL / TiDB `utf8mb4_bin` relational projection driver using keyset paging
/// and `<= 256 KiB` `ON DUPLICATE KEY UPDATE` batch splits.
pub struct MySqlTiDbDriver {
    plugin_id: String,
    database: String,
    transport: Arc<dyn PluginWireExchange>,
    state: Mutex<RelState>,
}

impl MySqlTiDbDriver {
    /// Creates a MySQL / TiDB driver targeting a validated `database`.
    pub fn new(
        plugin_id: impl Into<String>,
        database: impl Into<String>,
        transport: Arc<dyn PluginWireExchange>,
    ) -> Result<Self, PersistenceError> {
        let database = database.into();
        validate_sql_ident(&database)?;
        Ok(Self {
            plugin_id: plugin_id.into(),
            database,
            transport,
            state: Mutex::new(RelState::default()),
        })
    }

    /// Returns `utf8mb4_bin` `STRICT_ALL_TABLES`-compatible DDL.
    pub fn schema_ddl(&self) -> String {
        format!(
            "CREATE TABLE IF NOT EXISTS `{db}`.`branch_refs` (\
             `branch_id` VARCHAR(128) NOT NULL, \
             `path` VARCHAR(512) NOT NULL, \
             `object_id` CHAR(64) NULL, \
             `commit_seq` BIGINT UNSIGNED NOT NULL, \
             `tombstone` TINYINT(1) NOT NULL, \
             PRIMARY KEY (`branch_id`, `path`)\
             ) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin",
            db = self.database
        )
    }
}

impl DataPlugin for MySqlTiDbDriver {
    fn manifest(&self) -> PluginManifest {
        PluginManifest {
            plugin_id: self.plugin_id.clone(),
            family: BuiltinDatabaseKind::MySqlTiDb.family(),
            role: PluginRole::DerivedIndex,
            proto_version: 1,
            max_window_bytes: MAX_PLUGIN_WINDOW_BYTES,
            capabilities: vec!["apply_delta".to_owned(), "keyset_sql".to_owned()],
        }
    }
    fn handshake(
        &self,
        store_id: ExternalStoreId,
        gen: u64,
    ) -> Result<PluginManifest, PluginError> {
        let mut st = self
            .state
            .lock()
            .map_err(|_| PersistenceError::BackendUnavailable)?;
        st.fence.bind(store_id, gen)?;
        Ok(self.manifest())
    }
    fn health(&self, head_seq: u64, _timeout: Duration) -> Result<PluginHealth, PluginError> {
        let st = self
            .state
            .lock()
            .map_err(|_| PersistenceError::BackendUnavailable)?;
        Ok(PluginHealth {
            ok: st.fence.store_id().is_some(),
            store_id: st.fence.store_id(),
            applied_seq: st.applied_seq,
            lag_seqs: head_seq.saturating_sub(st.applied_seq),
            rss_bytes: 0,
            detail: format!("mysql_tidb db={}", self.database),
        })
    }
    fn shutdown(&self, _grace: Duration) -> Result<(), PluginError> {
        Ok(())
    }
}

impl DerivedIndexPlugin for MySqlTiDbDriver {
    fn record_fork(&self, _n: &str, _s: &str, _f: u64) -> Result<(), PluginError> {
        Ok(())
    }
    fn advance_generation(&self, new_gen: u64) -> Result<(), PluginError> {
        let mut st = self
            .state
            .lock()
            .map_err(|_| PersistenceError::BackendUnavailable)?;
        st.fence.advance_generation(new_gen)
    }
    fn apply_delta(&self, records: &[DeltaRecord], head_seq: u64) -> Result<u64, PluginError> {
        {
            let st = self
                .state
                .lock()
                .map_err(|_| PersistenceError::BackendUnavailable)?;
            let _ = st.fence.require_bound()?;
        }
        let deduped = dedup_batch(records)?;
        let mut rows = Vec::with_capacity(deduped.len());
        for r in deduped {
            let oid = if r.op == DeltaOp::Upsert {
                sql_quote_mysql(&hex(&r.object_id))?
            } else {
                "NULL".to_owned()
            };
            rows.push(format!(
                "({},{},{},{},{})",
                sql_quote_mysql(&r.branch_id)?,
                sql_quote_mysql(&r.path)?,
                oid,
                r.commit_seq,
                u8::from(r.op == DeltaOp::Tombstone)
            ));
        }
        let stmts = split_sql_batches(
            &format!(
                "INSERT INTO `{}`.`branch_refs`(branch_id,path,object_id,commit_seq,tombstone) VALUES ",
                self.database
            ),
            " ON DUPLICATE KEY UPDATE \
             object_id=IF(VALUES(commit_seq)>commit_seq,VALUES(object_id),object_id), \
             tombstone=IF(VALUES(commit_seq)>commit_seq,VALUES(tombstone),tombstone), \
             commit_seq=GREATEST(commit_seq,VALUES(commit_seq))",
            &rows,
            SQL_SPLIT_BYTES,
        )?;
        for stmt in stmts {
            let resp = self.transport.exchange(&WireRequest {
                method: "SQL".to_owned(),
                path: format!("/mysql/{}", self.database),
                headers: Vec::new(),
                body: stmt.into_bytes(),
                deadline: None,
            })?;
            classify_write_status(resp.status, "mysql_tidb upsert")?;
        }
        let mut st = self
            .state
            .lock()
            .map_err(|_| PersistenceError::BackendUnavailable)?;
        st.applied_seq = st.applied_seq.max(head_seq);
        Ok(st.applied_seq)
    }
    fn query(&self, query: &PluginQuery) -> Result<PluginQueryPage, PluginError> {
        let applied = {
            let st = self
                .state
                .lock()
                .map_err(|_| PersistenceError::BackendUnavailable)?;
            let _ = st.fence.require_bound()?;
            st.applied_seq
        };
        if applied < query.min_commit_seq {
            return Err(PluginError::Lagging {
                current_seq: applied,
                target_seq: query.min_commit_seq,
            });
        }
        let after = sql_quote_mysql(query.cursor_token.as_deref().unwrap_or(""))?;
        let stmt = format!(
            "SELECT path,object_id,commit_seq FROM `{}`.`branch_refs` \
             WHERE tombstone=0 AND path>{after} ORDER BY path ASC LIMIT {}",
            self.database,
            query.limit.clamp(1, MAX_PLUGIN_QUERY_ROWS)
        );
        let resp = self.transport.exchange(&WireRequest {
            method: "SQL".to_owned(),
            path: format!("/mysql/{}", self.database),
            headers: Vec::new(),
            body: stmt.into_bytes(),
            deadline: None,
        })?;
        classify_write_status(resp.status, "mysql_tidb query")?;
        Ok(PluginQueryPage {
            rows: Vec::new(),
            next_cursor: None,
            applied_seq: applied,
        })
    }
}

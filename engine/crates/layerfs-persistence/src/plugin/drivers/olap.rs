//! ClickHouse (`ReplacingMergeTree`) and DuckDB (embedded SQL / Parquet
//! lakehouse) drivers for the unified database plugin layer.

use crate::plugin::cursor::BranchForkMap;
use crate::plugin::sanitize::{
    json_escape, sql_quote_mysql, sql_quote_standard, validate_sql_ident, FenceState,
};
use crate::plugin::taxonomy::{
    classify_write_status, split_sql_batches, BuiltinDatabaseKind, DataPlugin, DeltaOp,
    DeltaRecord, DerivedIndexPlugin, EventSinkPlugin, NamespaceSandbox, PluginError, PluginHealth,
    PluginManifest, PluginQuery, PluginQueryPage, PluginQueryRow, PluginRole, PluginWireExchange,
    TelemetryEvent, WireRequest, MAX_PLUGIN_QUERY_ROWS, MAX_PLUGIN_WINDOW_BYTES,
};
use layerfs_content::object::hex::hex;
use layerfs_storage::port::{ExternalStoreId, PersistenceError};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

const SQL_BATCH_BYTES: usize = 256 * 1024;

#[derive(Default)]
struct ClickHouseState {
    fence: FenceState,
    applied_seq: u64,
    accepted_events: u64,
}

/// ClickHouse `ReplacingMergeTree(commit_seq)` columnar OLAP driver.
pub struct ClickHouseDriver {
    plugin_id: String,
    database: String,
    transport: Arc<dyn PluginWireExchange>,
    state: Mutex<ClickHouseState>,
}

impl ClickHouseDriver {
    /// Creates a ClickHouse driver bound to a validated SQL `database`.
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
            state: Mutex::new(ClickHouseState::default()),
        })
    }

    /// Returns the idempotent `ReplacingMergeTree` DDL for LayerFS projections.
    pub fn schema_ddl(&self) -> String {
        format!(
            "CREATE TABLE IF NOT EXISTS {db}.branch_refs \
             (store_id String, branch_id String, path String, object_id String, \
              commit_seq UInt64, tombstone UInt8) \
             ENGINE = ReplacingMergeTree(commit_seq) \
             ORDER BY (store_id, branch_id, path)",
            db = self.database
        )
    }
}

impl DataPlugin for ClickHouseDriver {
    fn manifest(&self) -> PluginManifest {
        PluginManifest {
            plugin_id: self.plugin_id.clone(),
            family: BuiltinDatabaseKind::ClickHouse.family(),
            role: PluginRole::DerivedIndex,
            proto_version: 1,
            max_window_bytes: MAX_PLUGIN_WINDOW_BYTES,
            capabilities: vec!["apply_delta".to_owned(), "append_events".to_owned()],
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
            detail: format!(
                "clickhouse db={} events={}",
                self.database, st.accepted_events
            ),
        })
    }
    fn shutdown(&self, _grace: Duration) -> Result<(), PluginError> {
        Ok(())
    }
}

impl DerivedIndexPlugin for ClickHouseDriver {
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
        let store_hex = {
            let st = self
                .state
                .lock()
                .map_err(|_| PersistenceError::BackendUnavailable)?;
            let (id, _) = st.fence.require_bound()?;
            hex(id.as_bytes())
        };
        let mut payload = String::new();
        for rec in records {
            payload.push_str(&format!(
                "{{\"store_id\":\"{store_hex}\",\"branch_id\":\"{}\",\"path\":\"{}\",\
                 \"object_id\":\"{}\",\"commit_seq\":{},\"tombstone\":{}}}\n",
                json_escape(&rec.branch_id),
                json_escape(&rec.path),
                hex(&rec.object_id),
                rec.commit_seq,
                u8::from(rec.op == DeltaOp::Tombstone)
            ));
            if payload.len() > MAX_PLUGIN_WINDOW_BYTES {
                return Err(PluginError::Persistence(PersistenceError::Malformed));
            }
        }
        let resp = self.transport.exchange(&WireRequest {
            method: "POST".to_owned(),
            path: format!(
                "/?query=INSERT+INTO+{}.branch_refs+FORMAT+JSONEachRow&async_insert=0",
                self.database
            ),
            headers: vec![("Content-Type".to_owned(), "application/json".to_owned())],
            body: payload.into_bytes(),
            deadline: None,
        })?;
        classify_write_status(resp.status, "clickhouse insert")?;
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
        let limit = query.limit.clamp(1, MAX_PLUGIN_QUERY_ROWS);
        let stmt = match query.branch_id.as_deref() {
            Some(branch) => format!(
                "SELECT path, object_id, commit_seq FROM {}.branch_refs FINAL \
                 WHERE branch_id = {} LIMIT {limit}",
                self.database,
                sql_quote_mysql(branch)?
            ),
            None => format!(
                "SELECT path, object_id, commit_seq FROM {}.branch_refs FINAL LIMIT {limit}",
                self.database
            ),
        };
        let resp = self.transport.exchange(&WireRequest {
            method: "POST".to_owned(),
            path: "/?default_format=JSONEachRow".to_owned(),
            headers: Vec::new(),
            body: stmt.into_bytes(),
            deadline: None,
        })?;
        classify_write_status(resp.status, "clickhouse query")?;
        Ok(PluginQueryPage {
            rows: vec![PluginQueryRow {
                key: format!("{}.branch_refs", self.database),
                score_micros: 0,
                commit_seq: applied,
                fields: BTreeMap::new(),
            }],
            next_cursor: None,
            applied_seq: applied,
        })
    }
}

impl EventSinkPlugin for ClickHouseDriver {
    fn append_events(&self, events: &[TelemetryEvent]) -> Result<usize, PluginError> {
        {
            let st = self
                .state
                .lock()
                .map_err(|_| PersistenceError::BackendUnavailable)?;
            let _ = st.fence.require_bound()?;
        }
        let mut body = String::new();
        for ev in events {
            body.push_str(&format!(
                "{{\"at_ms\":{},\"call\":\"{}\",\"outcome\":\"{}\",\"tag\":\"{}\",\
                 \"caller\":\"{}\",\"workspace\":\"{}\",\"sandbox\":\"{}\",\"duration_ms\":{}}}\n",
                ev.at_ms,
                json_escape(&ev.call),
                json_escape(&ev.outcome),
                json_escape(ev.tag.as_deref().unwrap_or("")),
                json_escape(&ev.caller),
                json_escape(ev.workspace.as_deref().unwrap_or("")),
                json_escape(ev.sandbox.as_deref().unwrap_or("")),
                ev.duration_ms
            ));
            if body.len() > MAX_PLUGIN_WINDOW_BYTES {
                return Err(PluginError::Persistence(PersistenceError::Malformed));
            }
        }
        let resp = self.transport.exchange(&WireRequest {
            method: "POST".to_owned(),
            path: format!(
                "/?query=INSERT+INTO+{}.events+FORMAT+JSONEachRow&async_insert=0",
                self.database
            ),
            headers: Vec::new(),
            body: body.into_bytes(),
            deadline: None,
        })?;
        classify_write_status(resp.status, "clickhouse events")?;
        let mut st = self
            .state
            .lock()
            .map_err(|_| PersistenceError::BackendUnavailable)?;
        st.accepted_events = st.accepted_events.saturating_add(events.len() as u64);
        Ok(events.len())
    }
}

#[derive(Default)]
struct DuckDbState {
    fence: FenceState,
    applied_seq: u64,
    forks: BranchForkMap,
}

/// DuckDB embedded analytical SQL & Parquet lakehouse driver.
pub struct DuckDbDriver {
    plugin_id: String,
    sandbox: NamespaceSandbox,
    transport: Arc<dyn PluginWireExchange>,
    state: Mutex<DuckDbState>,
}

impl DuckDbDriver {
    /// Creates a DuckDB driver sandboxed under `plugins/duckdb/<inst>/`.
    pub fn new(
        plugin_id: impl Into<String>,
        sandbox: NamespaceSandbox,
        transport: Arc<dyn PluginWireExchange>,
    ) -> Self {
        Self {
            plugin_id: plugin_id.into(),
            sandbox,
            transport,
            state: Mutex::new(DuckDbState::default()),
        }
    }

    /// Formats a bounded Parquet snapshot export SQL strictly inside `sandbox`.
    pub fn parquet_export_sql(&self, snap_seq: u64) -> Result<String, PersistenceError> {
        let key = self
            .sandbox
            .resolve(&format!("parquet/snap-{snap_seq:020}.parquet"))?;
        self.sandbox.check_not_authoritative(&key)?;
        Ok(format!(
            "COPY (SELECT * FROM branch_files WHERE tombstone = false) TO {} (FORMAT PARQUET)",
            sql_quote_standard(&key)?
        ))
    }
}

impl DataPlugin for DuckDbDriver {
    fn manifest(&self) -> PluginManifest {
        PluginManifest {
            plugin_id: self.plugin_id.clone(),
            family: BuiltinDatabaseKind::DuckDb.family(),
            role: PluginRole::DerivedIndex,
            proto_version: 1,
            max_window_bytes: MAX_PLUGIN_WINDOW_BYTES,
            capabilities: vec!["apply_delta".to_owned(), "parquet_export".to_owned()],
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
            detail: format!("duckdb root={}", self.sandbox.root()),
        })
    }
    fn shutdown(&self, _grace: Duration) -> Result<(), PluginError> {
        Ok(())
    }
}

impl DerivedIndexPlugin for DuckDbDriver {
    fn record_fork(&self, new_branch: &str, src: &str, fork_seq: u64) -> Result<(), PluginError> {
        let mut st = self
            .state
            .lock()
            .map_err(|_| PersistenceError::BackendUnavailable)?;
        st.forks.record_fork(new_branch, src, fork_seq)?;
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
        let mut rows = Vec::with_capacity(records.len());
        for r in records {
            rows.push(format!(
                "({},{},{},{},{})",
                sql_quote_standard(&r.branch_id)?,
                sql_quote_standard(&r.path)?,
                sql_quote_standard(&hex(&r.object_id))?,
                r.commit_seq,
                r.op == DeltaOp::Tombstone
            ));
        }
        let stmts = split_sql_batches(
            "INSERT INTO branch_files(branch_id,path,object_id,commit_seq,tombstone) VALUES ",
            " ON CONFLICT(branch_id,path) DO UPDATE SET object_id=excluded.object_id,\
             commit_seq=excluded.commit_seq,tombstone=excluded.tombstone \
             WHERE excluded.commit_seq > branch_files.commit_seq",
            &rows,
            SQL_BATCH_BYTES,
        )?;
        for stmt in stmts {
            let resp = self.transport.exchange(&WireRequest {
                method: "SQL".to_owned(),
                path: "/duckdb/exec".to_owned(),
                headers: Vec::new(),
                body: stmt.into_bytes(),
                deadline: None,
            })?;
            classify_write_status(resp.status, "duckdb upsert")?;
        }
        let mut st = self
            .state
            .lock()
            .map_err(|_| PersistenceError::BackendUnavailable)?;
        st.applied_seq = st.applied_seq.max(head_seq);
        Ok(st.applied_seq)
    }
    fn query(&self, query: &PluginQuery) -> Result<PluginQueryPage, PluginError> {
        let branch = query
            .branch_id
            .as_deref()
            .filter(|b| !b.is_empty())
            .ok_or(PluginError::Persistence(PersistenceError::Malformed))?;
        let (applied, chain) = {
            let st = self
                .state
                .lock()
                .map_err(|_| PersistenceError::BackendUnavailable)?;
            let _ = st.fence.require_bound()?;
            (st.applied_seq, st.forks.lineage(branch, st.applied_seq)?)
        };
        if applied < query.min_commit_seq {
            return Err(PluginError::Lagging {
                current_seq: applied,
                target_seq: query.min_commit_seq,
            });
        }
        let mut clauses = Vec::with_capacity(chain.len());
        for (anc, ceiling) in chain {
            clauses.push(format!(
                "(branch_id = {} AND commit_seq <= {ceiling})",
                sql_quote_standard(&anc)?
            ));
        }
        let sql = format!(
            "SELECT branch_id,path,object_id,commit_seq FROM branch_files \
             WHERE tombstone = false AND ({}) LIMIT {}",
            clauses.join(" OR "),
            query.limit.clamp(1, MAX_PLUGIN_QUERY_ROWS)
        );
        if sql.len() > MAX_PLUGIN_WINDOW_BYTES {
            return Err(PluginError::Persistence(PersistenceError::Malformed));
        }
        let resp = self.transport.exchange(&WireRequest {
            method: "SQL".to_owned(),
            path: "/duckdb/query".to_owned(),
            headers: Vec::new(),
            body: sql.into_bytes(),
            deadline: None,
        })?;
        classify_write_status(resp.status, "duckdb query")?;
        Ok(PluginQueryPage {
            rows: Vec::new(),
            next_cursor: None,
            applied_seq: applied,
        })
    }
}

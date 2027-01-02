//! Apache Druid zero-JVM `EventSinkPlugin` driver.
//!
//! - Supports both Kafka/Supervisor HTTP-bridge streaming (`SupervisorStream`)
//!   and Kafka-free MSQ micro-batch SQL staging (`MsqMicroBatch`).
//! - Isolates Druid deep storage under `plugins/druid/<inst>/` and refuses any
//!   authoritative LayerFS PostgreSQL schema (`public` or Store catalog schema)
//!   for Druid's metadata tables.

use crate::plugin::sanitize::{json_escape, validate_sql_ident, validate_url_segment, FenceState};
use crate::plugin::taxonomy::{
    classify_write_status, BuiltinDatabaseKind, DataPlugin, EventSinkPlugin, NamespaceSandbox,
    PluginError, PluginHealth, PluginManifest, PluginRole, PluginWireExchange, TelemetryEvent,
    WireRequest, MAX_PLUGIN_QUERY_ROWS, MAX_PLUGIN_WINDOW_BYTES,
};
use layerfs_storage::port::{ExternalStoreId, PersistenceError};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Ingestion path used to ship LayerFS telemetry batches into Apache Druid.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DruidIngestMode {
    /// Push NDJSON batches to an HTTP-to-Kafka bridge feeding a Druid Supervisor.
    SupervisorStream,
    /// Stage NDJSON files under `plugins/druid/<inst>/staging/` and submit MSQ SQL.
    MsqMicroBatch,
}

/// Configuration for one Apache Druid plugin instance.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ApacheDruidConfig {
    /// Plugin instance id.
    pub plugin_id: String,
    /// Isolated deep-storage prefix (`plugins/druid/<inst>/`).
    pub sandbox: NamespaceSandbox,
    /// Validated object-storage bucket name for MSQ `EXTERN` staging URIs.
    pub deep_storage_bucket: String,
    /// Target Druid datasource name.
    pub datasource: String,
    /// Dedicated Druid PostgreSQL metadata schema (`layerfs_plugin_druid_<inst>`).
    pub metadata_schema: String,
    /// Ingestion mode.
    pub ingest_mode: DruidIngestMode,
}

impl ApacheDruidConfig {
    /// Validates identifiers, bucket segment, and metadata-schema isolation
    /// against `public` and the authoritative LayerFS catalog schema.
    pub fn validate(&self, authoritative_pg_schema: Option<&str>) -> Result<(), PersistenceError> {
        validate_url_segment(&self.deep_storage_bucket)?;
        validate_sql_ident(&self.datasource)?;
        validate_sql_ident(&self.metadata_schema)?;
        if !self.metadata_schema.starts_with("layerfs_plugin_druid_")
            || authoritative_pg_schema == Some(self.metadata_schema.as_str())
        {
            return Err(PersistenceError::Refused {
                status: "Druid metadata schema must be isolated (layerfs_plugin_druid_*)"
                    .to_owned(),
            });
        }
        Ok(())
    }
}

#[derive(Default)]
struct DruidState {
    fence: FenceState,
    next_batch_seq: u64,
    applied_seq: u64,
    accepted_events: u64,
}

/// Zero-JVM Apache Druid `EventSinkPlugin`.
pub struct ApacheDruidDriver {
    config: ApacheDruidConfig,
    transport: Arc<dyn PluginWireExchange>,
    state: Mutex<DruidState>,
}

impl ApacheDruidDriver {
    /// Creates a new Apache Druid plugin driver after validating schema isolation.
    pub fn new(
        config: ApacheDruidConfig,
        authoritative_pg_schema: Option<&str>,
        transport: Arc<dyn PluginWireExchange>,
    ) -> Result<Self, PersistenceError> {
        config.validate(authoritative_pg_schema)?;
        Ok(Self {
            config,
            transport,
            state: Mutex::new(DruidState::default()),
        })
    }

    /// Generates an MSQ `INSERT INTO ... TABLE(EXTERN(...))` statement scoped
    /// strictly inside `plugins/druid/<inst>/staging/`.
    pub fn build_msq_sql(&self, batch_name: &str) -> Result<String, PersistenceError> {
        validate_url_segment(batch_name)?;
        let key = self
            .config
            .sandbox
            .resolve(&format!("staging/{batch_name}.ndjson"))?;
        self.config.sandbox.check_not_authoritative(&key)?;
        Ok(format!(
            "INSERT INTO \"{ds}\" \
             SELECT MILLIS_TO_TIMESTAMP(\"at\") AS \"__time\", call, outcome, tag, caller, \
             workspace, sandbox, exit_code, duration_ms, round_trips, statements, blob_read_bytes \
             FROM TABLE(EXTERN('{{\"type\":\"s3\",\"uris\":[\"s3://{bucket}/{key}\"]}}',\
             '{{\"type\":\"json\"}}',\
             '[{{\"name\":\"at\",\"type\":\"long\"}},{{\"name\":\"call\",\"type\":\"string\"}},\
               {{\"name\":\"outcome\",\"type\":\"string\"}},{{\"name\":\"tag\",\"type\":\"string\"}},\
               {{\"name\":\"caller\",\"type\":\"string\"}},{{\"name\":\"workspace\",\"type\":\"string\"}},\
               {{\"name\":\"sandbox\",\"type\":\"string\"}},{{\"name\":\"exit_code\",\"type\":\"long\"}},\
               {{\"name\":\"duration_ms\",\"type\":\"long\"}},{{\"name\":\"round_trips\",\"type\":\"long\"}},\
               {{\"name\":\"statements\",\"type\":\"long\"}},{{\"name\":\"blob_read_bytes\",\"type\":\"long\"}}]')) \
             PARTITIONED BY DAY",
            ds = self.config.datasource,
            bucket = self.config.deep_storage_bucket,
        ))
    }

    /// Executes one bounded Druid SQL query against `/druid/v2/sql` using
    /// `context.sqlOuterLimit` rather than string-appending `LIMIT`.
    pub fn query_sql(&self, sql: &str, limit: usize) -> Result<Vec<u8>, PluginError> {
        {
            let st = self
                .state
                .lock()
                .map_err(|_| PersistenceError::BackendUnavailable)?;
            let _ = st.fence.require_bound()?;
        }
        let trimmed = sql.trim();
        if trimmed.is_empty()
            || trimmed.as_bytes().contains(&0)
            || trimmed.contains(';')
            || trimmed.contains("--")
            || trimmed.contains("/*")
            || trimmed.contains("*/")
        {
            return Err(PluginError::Persistence(PersistenceError::Malformed));
        }
        let outer_limit = limit.clamp(1, MAX_PLUGIN_QUERY_ROWS);
        let body = format!(
            "{{\"query\":\"{}\",\"context\":{{\"sqlOuterLimit\":{outer_limit}}}}}",
            json_escape(trimmed)
        )
        .into_bytes();
        if body.len() > MAX_PLUGIN_WINDOW_BYTES {
            return Err(PluginError::Persistence(PersistenceError::Malformed));
        }
        let resp = self.transport.exchange(&WireRequest {
            method: "POST".to_owned(),
            path: "/druid/v2/sql".to_owned(),
            headers: vec![("Content-Type".to_owned(), "application/json".to_owned())],
            body,
            deadline: None,
        })?;
        classify_write_status(resp.status, "druid sql query")?;
        Ok(resp.body)
    }
}

impl DataPlugin for ApacheDruidDriver {
    fn manifest(&self) -> PluginManifest {
        PluginManifest {
            plugin_id: self.config.plugin_id.clone(),
            family: BuiltinDatabaseKind::ApacheDruid.family(),
            role: PluginRole::EventSink,
            proto_version: 1,
            max_window_bytes: MAX_PLUGIN_WINDOW_BYTES,
            capabilities: vec!["append_events".to_owned(), "druid_sql".to_owned()],
        }
    }

    fn handshake(
        &self,
        store_id: ExternalStoreId,
        generation: u64,
    ) -> Result<PluginManifest, PluginError> {
        let mut st = self
            .state
            .lock()
            .map_err(|_| PersistenceError::BackendUnavailable)?;
        st.fence.bind(store_id, generation)?;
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
                "druid ds={} accepted={}",
                self.config.datasource, st.accepted_events
            ),
        })
    }

    fn shutdown(&self, _grace: Duration) -> Result<(), PluginError> {
        Ok(())
    }
}

impl EventSinkPlugin for ApacheDruidDriver {
    fn append_events(&self, events: &[TelemetryEvent]) -> Result<usize, PluginError> {
        {
            let st = self
                .state
                .lock()
                .map_err(|_| PersistenceError::BackendUnavailable)?;
            let _ = st.fence.require_bound()?;
        }
        if events.is_empty() {
            return Ok(0);
        }
        let mut ndjson = String::new();
        for ev in events {
            let exit_code = match ev.exit_code {
                Some(code) => code.to_string(),
                None => "null".to_owned(),
            };
            ndjson.push_str(&format!(
                "{{\"at\":{},\"call\":\"{}\",\"outcome\":\"{}\",\"tag\":\"{}\",\
                 \"caller\":\"{}\",\"workspace\":\"{}\",\"sandbox\":\"{}\",\
                 \"exit_code\":{},\"duration_ms\":{},\"round_trips\":{},\
                 \"statements\":{},\"blob_read_bytes\":{}}}\n",
                ev.at_ms,
                json_escape(&ev.call),
                json_escape(&ev.outcome),
                json_escape(ev.tag.as_deref().unwrap_or("")),
                json_escape(&ev.caller),
                json_escape(ev.workspace.as_deref().unwrap_or("")),
                json_escape(ev.sandbox.as_deref().unwrap_or("")),
                exit_code,
                ev.duration_ms,
                ev.round_trips,
                ev.statements,
                ev.blob_read_bytes
            ));
            if ndjson.len() > MAX_PLUGIN_WINDOW_BYTES {
                return Err(PluginError::Persistence(PersistenceError::Malformed));
            }
        }
        let batch_seq = {
            let mut st = self
                .state
                .lock()
                .map_err(|_| PersistenceError::BackendUnavailable)?;
            let _ = st.fence.require_bound()?;
            st.next_batch_seq = st.next_batch_seq.saturating_add(1);
            st.next_batch_seq
        };
        let batch_name = format!("batch-{batch_seq:016}");
        let (method, path) = match self.config.ingest_mode {
            DruidIngestMode::SupervisorStream => (
                "POST".to_owned(),
                format!("/ingest/{}/events", self.config.datasource),
            ),
            DruidIngestMode::MsqMicroBatch => (
                "PUT".to_owned(),
                self.config
                    .sandbox
                    .resolve(&format!("staging/{batch_name}.ndjson"))?,
            ),
        };
        let resp = self.transport.exchange(&WireRequest {
            method,
            path,
            headers: vec![("Content-Type".to_owned(), "application/x-ndjson".to_owned())],
            body: ndjson.into_bytes(),
            deadline: None,
        })?;
        classify_write_status(resp.status, "druid ingest")?;
        if self.config.ingest_mode == DruidIngestMode::MsqMicroBatch {
            let msq = self.build_msq_sql(&batch_name)?;
            let body = format!("{{\"query\":\"{}\"}}", json_escape(&msq)).into_bytes();
            if body.len() > MAX_PLUGIN_WINDOW_BYTES {
                return Err(PluginError::Persistence(PersistenceError::Malformed));
            }
            let msq_resp = self.transport.exchange(&WireRequest {
                method: "POST".to_owned(),
                path: "/druid/v2/sql/task".to_owned(),
                headers: vec![("Content-Type".to_owned(), "application/json".to_owned())],
                body,
                deadline: None,
            })?;
            classify_write_status(msq_resp.status, "druid msq submit")?;
        }
        let mut st = self
            .state
            .lock()
            .map_err(|_| PersistenceError::BackendUnavailable)?;
        st.applied_seq = st.applied_seq.max(batch_seq);
        st.accepted_events = st.accepted_events.saturating_add(events.len() as u64);
        Ok(events.len())
    }
}

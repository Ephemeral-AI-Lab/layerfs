//! Unified database plugin taxonomy, namespace sandbox and wire transport seam.
//!
//! Keeps `core/crates/layerfs-storage` completely free of external database
//! dependencies while classifying all mainstream database paradigms into three
//! non-authoritative roles:
//! - [`PluginRole::DerivedIndex`] (LanceDB, DuckDB, Qdrant, Elasticsearch,
//!   ClickHouse, External PostgreSQL/pgvector, MySQL/TiDB, MongoDB, Tantivy,
//!   Zoekt, Iceberg, DataFusion, Graph/Wide-column projections).
//! - [`PluginRole::EventSink`] (Apache Druid, ClickHouse, VictoriaLogs,
//!   Time-series / Audit streams).
//! - [`PluginRole::LocalCacheTier`] (Redis/Valkey, RocksDB, fjall, redb).

use layerfs_storage::port::{ExternalPackKey, ExternalStoreId, PersistenceError};
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

/// Maximum rows returned by any single plugin query window.
pub const MAX_PLUGIN_QUERY_ROWS: usize = 4_096;
/// Maximum bytes in any single plugin frame or query page (`4 MiB - 1`).
pub const MAX_PLUGIN_WINDOW_BYTES: usize = 4 * 1024 * 1024 - 1;

/// All mainstream engineering database paradigms managed by the plugin layer.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub enum EngineFamily {
    /// Columnar vector + multimodal tables (e.g. LanceDB / Lance).
    VectorColumnar,
    /// Real-time streaming + segment OLAP (e.g. Apache Druid, Pinot).
    RealtimeOlap,
    /// Distributed columnar log & analytical OLAP (e.g. ClickHouse, StarRocks).
    ColumnarOlap,
    /// Embedded SQL / Parquet lakehouse (e.g. DuckDB, DataFusion, Iceberg).
    EmbeddedOlap,
    /// Dedicated ANN vector search engines (e.g. Qdrant, Milvus, Weaviate).
    VectorSearch,
    /// Full-text / inverted / trigram search (e.g. Elasticsearch, OpenSearch, Tantivy, Zoekt).
    SearchIndex,
    /// Relational SQL & pgvector extensions (e.g. PostgreSQL, MySQL, TiDB).
    RelationalSql,
    /// Document databases (e.g. MongoDB, CouchDB).
    DocumentStore,
    /// Key-value & stream caches (e.g. Redis, Valkey, RocksDB, fjall, redb).
    KeyValueTier,
    /// Time-series databases (e.g. InfluxDB, TimescaleDB, VictoriaMetrics).
    TimeSeries,
    /// Wide-column stores (e.g. ScyllaDB, Cassandra, HBase).
    WideColumn,
    /// Graph databases (e.g. Neo4j, Kuzu).
    GraphStore,
    /// Arbitrary out-of-process Sidecar plugin adapter speaking the framed IPC protocol.
    CustomSidecar(String),
}

/// Non-authoritative architectural role of a database plugin.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub enum PluginRole {
    /// Rebuildable, head-pinned `O(change)` index keyed by canonical `ObjectId`.
    DerivedIndex,
    /// Append-only, bounded-spill telemetry/audit sink (never blocks commits).
    EventSink,
    /// Evictable local/remote cache tier (misses fall back to authoritative Store).
    LocalCacheTier,
}

/// The 10 mainstream database backends integrated out of the box.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub enum BuiltinDatabaseKind {
    /// LanceDB / Lance columnar vector + native FTS engine.
    LanceDb,
    /// Apache Druid zero-JVM real-time/MSQ OLAP sink.
    ApacheDruid,
    /// ClickHouse `ReplacingMergeTree` / `MergeTree` columnar OLAP engine.
    ClickHouse,
    /// DuckDB embedded/sidecar SQL + Parquet lakehouse engine.
    DuckDb,
    /// Qdrant ANN vector search + payload filter engine.
    Qdrant,
    /// Elasticsearch / OpenSearch bulk BM25 + kNN engine.
    Elasticsearch,
    /// External PostgreSQL + `pgvector` isolated schema engine.
    PostgresExt,
    /// MySQL / TiDB `utf8mb4_bin` relational projection engine.
    MySqlTiDb,
    /// MongoDB document + time-series collection engine.
    MongoDb,
    /// Redis / Valkey RESP2/RESP3 cache + stream engine.
    RedisValkey,
}

impl BuiltinDatabaseKind {
    /// Canonical lowercase plugin identifier prefix.
    pub const fn slug(self) -> &'static str {
        match self {
            Self::LanceDb => "lancedb",
            Self::ApacheDruid => "druid",
            Self::ClickHouse => "clickhouse",
            Self::DuckDb => "duckdb",
            Self::Qdrant => "qdrant",
            Self::Elasticsearch => "elasticsearch",
            Self::PostgresExt => "postgres_ext",
            Self::MySqlTiDb => "mysql_tidb",
            Self::MongoDb => "mongodb",
            Self::RedisValkey => "redis_valkey",
        }
    }

    /// Database paradigm family.
    pub const fn family(self) -> EngineFamily {
        match self {
            Self::LanceDb => EngineFamily::VectorColumnar,
            Self::ApacheDruid => EngineFamily::RealtimeOlap,
            Self::ClickHouse => EngineFamily::ColumnarOlap,
            Self::DuckDb => EngineFamily::EmbeddedOlap,
            Self::Qdrant => EngineFamily::VectorSearch,
            Self::Elasticsearch => EngineFamily::SearchIndex,
            Self::PostgresExt | Self::MySqlTiDb => EngineFamily::RelationalSql,
            Self::MongoDb => EngineFamily::DocumentStore,
            Self::RedisValkey => EngineFamily::KeyValueTier,
        }
    }

    /// Default architectural role of this database plugin.
    pub const fn primary_role(self) -> PluginRole {
        match self {
            Self::ApacheDruid => PluginRole::EventSink,
            Self::RedisValkey => PluginRole::LocalCacheTier,
            Self::LanceDb
            | Self::ClickHouse
            | Self::DuckDb
            | Self::Qdrant
            | Self::Elasticsearch
            | Self::PostgresExt
            | Self::MySqlTiDb
            | Self::MongoDb => PluginRole::DerivedIndex,
        }
    }

    /// Complete roster of all 10 integrated mainstream database backends.
    pub const ALL: [Self; 10] = [
        Self::LanceDb,
        Self::ApacheDruid,
        Self::ClickHouse,
        Self::DuckDb,
        Self::Qdrant,
        Self::Elasticsearch,
        Self::PostgresExt,
        Self::MySqlTiDb,
        Self::MongoDb,
        Self::RedisValkey,
    ];
}

/// Strictly isolated object-storage / keyspace prefix for one plugin instance.
///
/// Guarantees a plugin can never address, list or collide with authoritative
/// `<prefix>/packs/<instance_hex>/` objects or `.lfpack` keys.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NamespaceSandbox {
    store_prefix: String,
    plugin_id: String,
    instance_hex: String,
    root: String,
}

impl NamespaceSandbox {
    /// Builds a validated sandbox `<store_prefix>/plugins/<plugin_id>/<instance_hex>`.
    pub fn new(
        store_prefix: &str,
        plugin_id: &str,
        instance_hex: &str,
    ) -> Result<Self, PersistenceError> {
        let store_prefix = store_prefix.trim_matches('/');
        if !store_prefix.is_empty() {
            ExternalPackKey::validate_prefix(store_prefix)?;
        }
        if !valid_id_token(plugin_id) || !valid_instance_hex(instance_hex) {
            return Err(PersistenceError::Malformed);
        }
        let root = if store_prefix.is_empty() {
            format!("plugins/{plugin_id}/{instance_hex}")
        } else {
            format!("{store_prefix}/plugins/{plugin_id}/{instance_hex}")
        };
        ExternalPackKey::validate_prefix(&root)?;
        Ok(Self {
            store_prefix: store_prefix.to_owned(),
            plugin_id: plugin_id.to_owned(),
            instance_hex: instance_hex.to_owned(),
            root,
        })
    }

    /// Root prefix owned exclusively by this plugin instance.
    pub fn root(&self) -> &str {
        &self.root
    }

    /// Store prefix outside the plugin subtree.
    pub fn store_prefix(&self) -> &str {
        &self.store_prefix
    }

    /// Plugin identifier.
    pub fn plugin_id(&self) -> &str {
        &self.plugin_id
    }

    /// Store instance hex.
    pub fn instance_hex(&self) -> &str {
        &self.instance_hex
    }

    /// Validates that `relative` stays strictly inside this plugin sandbox and
    /// never touches authoritative `packs/` keys or `.lfpack` objects.
    pub fn resolve(&self, relative: &str) -> Result<String, PersistenceError> {
        ExternalPackKey::validate_prefix(relative)?;
        if relative.to_ascii_lowercase().ends_with(".lfpack")
            || relative.starts_with("packs/")
            || relative == "packs"
        {
            return Err(PersistenceError::Refused {
                status: "plugin sandbox refuses authoritative packs/ or .lfpack path".to_owned(),
            });
        }
        let full = format!("{}/{relative}", self.root);
        ExternalPackKey::validate_prefix(&full)?;
        Ok(full)
    }

    /// Returns an error if `candidate` targets the authoritative pack prefix
    /// or attempts traversal outside this plugin sandbox.
    pub fn check_not_authoritative(&self, candidate: &str) -> Result<(), PersistenceError> {
        let norm = candidate.trim_matches('/');
        ExternalPackKey::validate_prefix(norm)?;
        let packs_prefix = if self.store_prefix.is_empty() {
            "packs".to_owned()
        } else {
            format!("{}/packs", self.store_prefix)
        };
        if norm == packs_prefix
            || norm.starts_with(&format!("{packs_prefix}/"))
            || norm.to_ascii_lowercase().ends_with(".lfpack")
        {
            return Err(PersistenceError::Refused {
                status: format!(
                    "plugin {} denied access to authoritative prefix",
                    self.plugin_id
                ),
            });
        }
        if !norm.starts_with(&format!("{}/", self.root)) && norm != self.root {
            return Err(PersistenceError::Refused {
                status: format!("path outside plugin sandbox {}", self.root),
            });
        }
        Ok(())
    }
}

/// Logical change operation delivered to a [`DerivedIndexPlugin`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DeltaOp {
    /// Insert or replace the path's reference if `commit_seq` advances.
    Upsert,
    /// Record a tombstone for the path on this branch.
    Tombstone,
}

/// One content-addressed delta row projected asynchronously after Commit.
#[derive(Clone, Debug, PartialEq)]
pub struct DeltaRecord {
    /// Canonical 32-byte BLAKE3 object digest (shared across branches).
    pub object_id: [u8; 32],
    /// Branch identifier.
    pub branch_id: String,
    /// Logical POSIX path within the branch.
    pub path: String,
    /// Authoritative commit sequence assigned by the catalog.
    pub commit_seq: u64,
    /// Upsert or tombstone.
    pub op: DeltaOp,
    /// Optional indexed text payload (UTF-8).
    pub text: Option<String>,
    /// Optional dense embedding vector.
    pub vector: Vec<f32>,
    /// Optional scalar metadata tags.
    pub attributes: BTreeMap<String, String>,
}

/// One telemetry / audit event routed to an [`EventSinkPlugin`] (e.g. Druid).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TelemetryEvent {
    /// Event timestamp in epoch milliseconds.
    pub at_ms: i64,
    /// Call name, e.g. `workspace.exec` or `commit.publish`.
    pub call: String,
    /// Outcome word, e.g. `ok`, `committed`, `refused`.
    pub outcome: String,
    /// Optional evidence tag, e.g. `gh:layerfs-project:525`.
    pub tag: Option<String>,
    /// Caller identity.
    pub caller: String,
    /// Optional workspace handle.
    pub workspace: Option<String>,
    /// Optional sandbox name.
    pub sandbox: Option<String>,
    /// Optional exit code.
    pub exit_code: Option<i32>,
    /// Measured wall duration in milliseconds.
    pub duration_ms: u64,
    /// Database round trips counted for this call.
    pub round_trips: u64,
    /// SQL statements executed for this call.
    pub statements: u64,
    /// External payload bytes read.
    pub blob_read_bytes: u64,
}

/// Query specification issued against a derived index or OLAP plugin.
#[derive(Clone, Debug, PartialEq)]
pub struct PluginQuery {
    /// Branch scope filter (for `DerivedIndex` queries).
    pub branch_id: Option<String>,
    /// Optional SQL or native query expression.
    pub statement: Option<String>,
    /// Optional lexical search terms.
    pub text_query: Option<String>,
    /// Optional vector query embedding.
    pub vector_query: Vec<f32>,
    /// Optional keyset continuation token (never growing `OFFSET`).
    pub cursor_token: Option<String>,
    /// Maximum rows requested (`<= MAX_PLUGIN_QUERY_ROWS`).
    pub limit: usize,
    /// Minimum catalog `commit_seq` required before serving.
    pub min_commit_seq: u64,
}

/// One hit row returned from a plugin query.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PluginQueryRow {
    /// Stable row key (object hex, path, or composite id).
    pub key: String,
    /// Score in micro-units (higher = better) when ranked.
    pub score_micros: i64,
    /// Commit sequence at which this row was indexed.
    pub commit_seq: u64,
    /// Key-value payload fields.
    pub fields: BTreeMap<String, String>,
}

/// Bounded query response page.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PluginQueryPage {
    /// Rows up to `MAX_PLUGIN_QUERY_ROWS`.
    pub rows: Vec<PluginQueryRow>,
    /// Optional continuation keyset token.
    pub next_cursor: Option<String>,
    /// Catalog sequence currently reflected by the plugin.
    pub applied_seq: u64,
}

/// Static capability manifest advertised by every plugin during handshake.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PluginManifest {
    /// Unique plugin id (`[a-z0-9_-]+`, 1..=63 bytes).
    pub plugin_id: String,
    /// Database paradigm family.
    pub family: EngineFamily,
    /// Architectural role.
    pub role: PluginRole,
    /// Protocol version (`1`).
    pub proto_version: u16,
    /// Maximum single IPC frame / batch byte window.
    pub max_window_bytes: usize,
    /// Supported roles/capabilities (`apply_delta`, `append_events`, `cache`, `query`).
    pub capabilities: Vec<String>,
}

/// Health snapshot reported by a plugin to `store doctor`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PluginHealth {
    /// True when ready to accept work.
    pub ok: bool,
    /// Bound external store identity, if any.
    pub store_id: Option<ExternalStoreId>,
    /// Current applied catalog `commit_seq`.
    pub applied_seq: u64,
    /// Lag behind caller-reported head sequence.
    pub lag_seqs: u64,
    /// Self-reported resident memory in bytes (0 if unknown).
    pub rss_bytes: u64,
    /// Diagnostic detail without secrets.
    pub detail: String,
}

/// Errors emitted across the plugin boundary.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PluginError {
    /// Plugin has not yet reached `target_seq` within the caller's budget.
    Lagging {
        /// Latest sequence applied by the plugin.
        current_seq: u64,
        /// Sequence requested by the caller.
        target_seq: u64,
    },
    /// Catalog retention moved past `requested_seq`; caller must rebuild.
    CursorExpired {
        /// Oldest sequence still retained by the catalog outbox.
        oldest_seq: u64,
        /// Sequence requested by the plugin.
        requested_seq: u64,
    },
    /// Store identity or catalog generation mismatch.
    FenceMismatch(String),
    /// Remote endpoint returned HTTP 429; never retried implicitly.
    RateLimited(String),
    /// Conditional write conflict (HTTP 412 / older version).
    Conflict(String),
    /// Underlying persistence/protocol error (preserves `Uncertain`).
    Persistence(PersistenceError),
}

impl From<PersistenceError> for PluginError {
    fn from(value: PersistenceError) -> Self {
        Self::Persistence(value)
    }
}

/// Outbound HTTP/RPC request emitted by database drivers through a pluggable
/// transport seam (real socket/HTTP client or deterministic protocol endpoint).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WireRequest {
    /// Verb (`PUT`, `POST`, `GET`, `SQL`, `BULK`, `RESP`).
    pub method: String,
    /// Target path or resource URI (relative to configured endpoint).
    pub path: String,
    /// Request headers (e.g. `If-None-Match: *`, `Content-Type`).
    pub headers: Vec<(String, String)>,
    /// Raw encoded payload bytes (bounded to `MAX_PLUGIN_WINDOW_BYTES`).
    pub body: Vec<u8>,
    /// Explicit per-attempt deadline.
    pub deadline: Option<Instant>,
}

/// Response returned by a [`PluginWireExchange`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WireResponse {
    /// Status code (e.g. HTTP 200, 201, 409, 412, 429, 500).
    pub status: u16,
    /// Response headers.
    pub headers: Vec<(String, String)>,
    /// Raw response body bytes.
    pub body: Vec<u8>,
}

/// Single-attempt transport seam for database drivers (no automatic retry).
pub trait PluginWireExchange: Send + Sync {
    /// Executes exactly one bounded request with zero retries or redirects.
    fn exchange(&self, req: &WireRequest) -> Result<WireResponse, PluginError>;
}

/// Common lifecycle interface implemented by every database plugin.
pub trait DataPlugin: Send + Sync {
    /// Static capability manifest.
    fn manifest(&self) -> PluginManifest;
    /// Validates `store_id`, protocol version and sandbox prefix.
    fn handshake(
        &self,
        store_id: ExternalStoreId,
        generation: u64,
    ) -> Result<PluginManifest, PluginError>;
    /// Reports plugin liveness, cursor lag and RSS without blocking commits.
    fn health(&self, head_seq: u64, timeout: Duration) -> Result<PluginHealth, PluginError>;
    /// Requests graceful flush and shutdown within `grace`.
    fn shutdown(&self, grace: Duration) -> Result<(), PluginError>;
}

/// Derived index interface (`LanceDB`, `ClickHouse`, `DuckDB`, `Qdrant`,
/// `Elasticsearch`, `PostgresExt`, `MySqlTiDb`, `MongoDB`, etc.).
pub trait DerivedIndexPlugin: DataPlugin {
    /// Records an `O(1)` virtual branch fork without re-indexing objects.
    fn record_fork(
        &self,
        new_branch: &str,
        source_branch: &str,
        fork_seq: u64,
    ) -> Result<(), PluginError>;
    /// Accepts a compaction generation bump without rebuilding `ObjectId` data.
    fn advance_generation(&self, new_generation: u64) -> Result<(), PluginError>;
    /// Applies one bounded idempotent delta batch strictly outside catalog locks.
    fn apply_delta(&self, records: &[DeltaRecord], head_seq: u64) -> Result<u64, PluginError>;
    /// Executes one bounded, cursor-fenced query.
    fn query(&self, query: &PluginQuery) -> Result<PluginQueryPage, PluginError>;
}

/// Append-only telemetry/audit sink interface (`Apache Druid`, `ClickHouse`, etc.).
pub trait EventSinkPlugin: DataPlugin {
    /// Ships one bounded batch of telemetry events; returns accepted count.
    fn append_events(&self, events: &[TelemetryEvent]) -> Result<usize, PluginError>;
}

/// Evictable cache tier interface (`Redis`/`Valkey`, `RocksDB`, `fjall`, `redb`).
pub trait CacheTierPlugin: DataPlugin {
    /// Looks up a cached value bounded to `max_len` bytes (`None` on miss).
    fn get_cached(&self, key: &str, max_len: usize) -> Result<Option<Vec<u8>>, PluginError>;
    /// Stores a cached value with explicit TTL in milliseconds.
    fn put_cached(&self, key: &str, value: &[u8], ttl_ms: u64) -> Result<(), PluginError>;
    /// Drops all cached keys under `sub_prefix` within the plugin sandbox.
    fn drop_prefix(&self, sub_prefix: &str) -> Result<u64, PluginError>;
}

/// Maps HTTP/RPC statuses to unified [`PluginError`] preserving `Uncertain`
/// on `408`/`5xx` and `RateLimited` on `429`.
pub fn classify_write_status(status: u16, detail: &str) -> Result<(), PluginError> {
    match status {
        200..=299 => Ok(()),
        409 | 412 => Err(PluginError::Conflict(detail.to_owned())),
        429 => Err(PluginError::RateLimited(detail.to_owned())),
        408 | 500..=599 => Err(PluginError::Persistence(PersistenceError::Uncertain)),
        _ => Err(PluginError::Persistence(PersistenceError::Refused {
            status: format!("plugin status {status}: {detail}"),
        })),
    }
}

/// Splits multi-row SQL statements at `max_bytes` (clamped to `<= 256 KiB`)
/// and rejects any single row statement exceeding `MAX_PLUGIN_WINDOW_BYTES`.
pub fn split_sql_batches(
    prefix: &str,
    suffix: &str,
    row_literals: &[String],
    max_bytes: usize,
) -> Result<Vec<String>, PersistenceError> {
    if row_literals.is_empty() {
        return Ok(Vec::new());
    }
    let hard_cap = 256 * 1024;
    let limit = max_bytes
        .min(hard_cap)
        .max(prefix.len() + suffix.len() + 64);
    if limit > MAX_PLUGIN_WINDOW_BYTES {
        return Err(PersistenceError::Malformed);
    }
    let mut batches = Vec::new();
    let mut current = String::from(prefix);
    let mut count = 0usize;
    for row in row_literals {
        let single_len = prefix
            .len()
            .checked_add(row.len())
            .and_then(|v| v.checked_add(suffix.len()))
            .ok_or(PersistenceError::Malformed)?;
        if single_len > MAX_PLUGIN_WINDOW_BYTES {
            return Err(PersistenceError::Malformed);
        }
        let extra = usize::from(count > 0) + row.len();
        if count > 0 && current.len() + extra + suffix.len() > limit {
            current.push_str(suffix);
            batches.push(current);
            current = String::from(prefix);
            count = 0;
        }
        if count > 0 {
            current.push(',');
        }
        current.push_str(row);
        count += 1;
    }
    if count > 0 {
        current.push_str(suffix);
        batches.push(current);
    }
    Ok(batches)
}

fn valid_id_token(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 63
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
}

fn valid_instance_hex(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

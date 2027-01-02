//! Unified database plugin layer (`#525`):
//! - Keeps `core/crates/layerfs-storage` zero-dependency and inline backends unwrapped.
//! - Classifies all 13 mainstream database paradigms into 3 non-authoritative
//!   roles (`DerivedIndex`, `EventSink`, `LocalCacheTier`).
//! - Provides out-of-process Sidecar IPC (`UDS`/`stdio`, 4-byte length-prefixed
//!   bounded frames), monotonic `(catalog_id, store_id, gen, commit_seq)` cursors,
//!   `O(1)` virtual branch forks, lock-free `CommitWake`, `BoundedSpillOutbox`,
//!   `CircuitBreaker`, `0600` `PluginSecretBroker`, `NamespaceSandbox`, and
//!   `PluginDoctor`.
//! - Ships 10 integrated mainstream database drivers: LanceDB, Apache Druid,
//!   ClickHouse, DuckDB, Qdrant, Elasticsearch/OpenSearch, External PostgreSQL/pgvector,
//!   MySQL/TiDB, MongoDB, and Redis/Valkey.

pub mod cursor;
pub mod drivers;
pub mod runtime;
pub mod sanitize;
pub mod taxonomy;
pub mod wire;

pub use cursor::{
    check_barrier, check_cursor_retention, contiguous_hwm, BranchForkMap, PluginCursor, ReadBarrier,
};
pub use drivers::{
    deterministic_point_uuid, encode_resp_command, read_resp_reply, ApacheDruidConfig,
    ApacheDruidDriver, ClickHouseDriver, DruidIngestMode, DuckDbDriver, ElasticsearchDriver,
    LanceDbConfig, LanceDbDriver, MongoDbDriver, MySqlTiDbDriver, PostgresExtDriver, QdrantDriver,
    RedisValkeyDriver, RespValue,
};
pub use runtime::{
    probe_plugin, BoundedSpillOutbox, BreakerState, CircuitBreaker, CommitWake, PluginDoctorReport,
    PluginSecretBroker,
};
pub use sanitize::{
    composite_doc_id, format_f32_json, json_escape, sql_quote_mysql, sql_quote_standard,
    validate_sql_ident, validate_url_segment, FenceState,
};
pub use taxonomy::{
    classify_write_status, split_sql_batches, BuiltinDatabaseKind, CacheTierPlugin, DataPlugin,
    DeltaOp, DeltaRecord, DerivedIndexPlugin, EngineFamily, EventSinkPlugin, NamespaceSandbox,
    PluginError, PluginHealth, PluginManifest, PluginQuery, PluginQueryPage, PluginQueryRow,
    PluginRole, PluginWireExchange, TelemetryEvent, WireRequest, WireResponse,
    MAX_PLUGIN_QUERY_ROWS, MAX_PLUGIN_WINDOW_BYTES,
};
pub use wire::{
    decode_host_frame, decode_plugin_frame, encode_host_frame, encode_plugin_frame, read_frame,
    serve_sidecar_stream, write_frame, HostFrame, PluginFrame, UnixSidecarClient,
};

//! Tests for the unified database plugin layer (`#525`):
//! - 13 `EngineFamily` paradigms and all 10 built-in database drivers
//! - Real local `TcpListener` binary RESP2 mock (multi-command batch + `SCAN`/`DEL`)
//! - Real `UnixListener`/`UnixStream` framed Sidecar IPC hosting LanceDB and Druid
//! - `sanitize.rs`, `NamespaceSandbox`, `PluginCursor`, `contiguous_hwm`,
//!   `BranchForkMap`, `ReadBarrier`, `CommitWake`, `BoundedSpillOutbox`,
//!   `CircuitBreaker`, `PluginSecretBroker` (`0600` + symlink rejection), and `probe_plugin`.

use layerfs_persistence::plugin::{
    check_barrier, check_cursor_retention, composite_doc_id, contiguous_hwm,
    deterministic_point_uuid, encode_resp_command, format_f32_json, json_escape, probe_plugin,
    read_resp_reply, serve_sidecar_stream, sql_quote_mysql, validate_sql_ident,
    validate_url_segment, ApacheDruidConfig, ApacheDruidDriver, BoundedSpillOutbox, BranchForkMap,
    BreakerState, BuiltinDatabaseKind, CacheTierPlugin, CircuitBreaker, ClickHouseDriver,
    CommitWake, DataPlugin, DeltaOp, DeltaRecord, DerivedIndexPlugin, DruidIngestMode,
    DuckDbDriver, ElasticsearchDriver, EngineFamily, EventSinkPlugin, HostFrame, LanceDbConfig,
    LanceDbDriver, MongoDbDriver, MySqlTiDbDriver, NamespaceSandbox, PluginCursor, PluginError,
    PluginFrame, PluginManifest, PluginQuery, PluginRole, PluginSecretBroker, PluginWireExchange,
    PostgresExtDriver, QdrantDriver, ReadBarrier, RedisValkeyDriver, RespValue, TelemetryEvent,
    UnixSidecarClient, WireRequest, WireResponse,
};
use layerfs_storage::port::{ExternalStoreId, PersistenceError};
use std::{
    collections::BTreeMap,
    io::{BufRead, BufReader, Write},
    net::TcpListener,
    os::unix::{fs::PermissionsExt, net::UnixListener},
    path::PathBuf,
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(tag: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("lfs-plugin-{tag}-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn path(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[derive(Clone, Default)]
struct MockTransport {
    requests: Arc<Mutex<Vec<WireRequest>>>,
    next_status: Arc<Mutex<Option<u16>>>,
    reply_body: Arc<Mutex<Vec<u8>>>,
}

impl MockTransport {
    fn with_reply(&self, status: u16, body: &[u8]) {
        *self.next_status.lock().unwrap() = Some(status);
        *self.reply_body.lock().unwrap() = body.to_vec();
    }

    fn count(&self) -> usize {
        self.requests.lock().unwrap().len()
    }

    fn last(&self) -> WireRequest {
        self.requests.lock().unwrap().last().unwrap().clone()
    }
}

impl PluginWireExchange for MockTransport {
    fn exchange(&self, req: &WireRequest) -> Result<WireResponse, PluginError> {
        self.requests.lock().unwrap().push(req.clone());
        let status = self.next_status.lock().unwrap().take().unwrap_or(200);
        let body = std::mem::take(&mut *self.reply_body.lock().unwrap());
        Ok(WireResponse {
            status,
            headers: Vec::new(),
            body,
        })
    }
}

fn sample_delta(byte: u8, branch: &str, path: &str, seq: u64, text: &str) -> DeltaRecord {
    DeltaRecord {
        object_id: [byte; 32],
        branch_id: branch.to_owned(),
        path: path.to_owned(),
        commit_seq: seq,
        op: DeltaOp::Upsert,
        text: Some(text.to_owned()),
        vector: vec![1.0, 0.0, 0.5],
        attributes: BTreeMap::from([("lang".to_owned(), "rust".to_owned())]),
    }
}

fn sample_event(call: &str) -> TelemetryEvent {
    TelemetryEvent {
        at_ms: 1_700_000_000_000,
        call: call.to_owned(),
        outcome: "ok".to_owned(),
        tag: Some("gh:layerfs-project:525".to_owned()),
        caller: "test".to_owned(),
        workspace: Some("ws:main".to_owned()),
        sandbox: Some("sb".to_owned()),
        exit_code: Some(0),
        duration_ms: 12,
        round_trips: 2,
        statements: 3,
        blob_read_bytes: 4096,
    }
}

fn empty_query(branch: Option<&str>, text: Option<&str>) -> PluginQuery {
    PluginQuery {
        branch_id: branch.map(str::to_owned),
        statement: None,
        text_query: text.map(str::to_owned),
        vector_query: vec![1.0, 0.0, 0.5],
        cursor_token: None,
        limit: 16,
        min_commit_seq: 0,
    }
}

fn parse_resp_command<R: BufRead>(reader: &mut R) -> Option<Vec<Vec<u8>>> {
    let mut header = String::new();
    if reader.read_line(&mut header).ok()? == 0 {
        return None;
    }
    let count = header.trim().strip_prefix('*')?.parse::<usize>().ok()?;
    let mut args = Vec::with_capacity(count);
    for _ in 0..count {
        let mut len_line = String::new();
        reader.read_line(&mut len_line).ok()?;
        let len = len_line.trim().strip_prefix('$')?.parse::<usize>().ok()?;
        let mut buf = vec![0u8; len];
        reader.read_exact(&mut buf).ok()?;
        let mut crlf = [0u8; 2];
        reader.read_exact(&mut crlf).ok()?;
        args.push(buf);
    }
    Some(args)
}

#[test]
fn taxonomy_covers_all_13_families_and_10_builtin_databases() {
    let all_families = [
        EngineFamily::VectorColumnar,
        EngineFamily::RealtimeOlap,
        EngineFamily::ColumnarOlap,
        EngineFamily::EmbeddedOlap,
        EngineFamily::VectorSearch,
        EngineFamily::SearchIndex,
        EngineFamily::RelationalSql,
        EngineFamily::DocumentStore,
        EngineFamily::KeyValueTier,
        EngineFamily::TimeSeries,
        EngineFamily::WideColumn,
        EngineFamily::GraphStore,
        EngineFamily::CustomSidecar("custom-db".to_owned()),
    ];
    assert_eq!(all_families.len(), 13);
    assert_eq!(BuiltinDatabaseKind::ALL.len(), 10);
    let mut slugs = std::collections::BTreeSet::new();
    for kind in BuiltinDatabaseKind::ALL {
        assert!(slugs.insert(kind.slug()));
        let _ = kind.family();
        let _ = kind.primary_role();
    }
    assert!(slugs.contains("lancedb"));
    assert!(slugs.contains("druid"));
}

#[test]
fn sanitize_sandbox_cursor_hwm_fork_and_runtime_primitives() {
    // Sanitization primitives.
    assert_eq!(
        json_escape("a\"\\b\n\r\t\x01\x1f"),
        "a\\\"\\\\b\\n\\r\\t\\u0001\\u001f"
    );
    assert!(format_f32_json(f32::NAN).is_err());
    assert!(format_f32_json(f32::INFINITY).is_err());
    assert_eq!(format_f32_json(1.5).unwrap(), "1.5");
    assert_eq!(
        sql_quote_mysql("a\\b'c\r\n\x1a").unwrap(),
        "'a\\\\b''c\\r\\n\\Z'"
    );
    assert!(sql_quote_mysql("bad\0byte").is_err());
    assert!(validate_sql_ident("lfs_plugin_1").is_ok());
    assert!(validate_sql_ident("public").is_err());
    assert!(validate_sql_ident("pg_catalog").is_err());
    assert!(validate_sql_ident("a; DROP TABLE x").is_err());
    assert!(validate_url_segment("col_1.v2-a").is_ok());
    assert!(validate_url_segment("..").is_err());
    assert!(validate_url_segment("a/b").is_err());
    assert_ne!(composite_doc_id("a:b", "c"), composite_doc_id("a", "b:c"));

    // NamespaceSandbox case-insensitive .LFPACK and traversal refusal.
    let inst = "0123456789abcdef0123456789abcdef";
    let sb = NamespaceSandbox::new("bucket-root", "lancedb", inst).unwrap();
    assert!(sb
        .resolve("data/chunk.lance")
        .unwrap()
        .contains("plugins/lancedb/"));
    assert!(sb.resolve("").is_err());
    assert!(sb.resolve("../packs/0001.lfpack").is_err());
    assert!(sb.resolve("sub/../escape").is_err());
    assert!(sb.resolve("obj.LFPACK").is_err());
    assert!(sb.check_not_authoritative("packs/0001-aa.lfpack").is_err());
    assert!(sb.check_not_authoritative("x/y.LFPACK").is_err());

    let store_id = ExternalStoreId::for_namespace("plugin:test").unwrap();
    let mut cur = PluginCursor {
        catalog_id: [1; 32],
        external_store_id: Some(store_id),
        catalog_generation: 1,
        commit_seq: 5,
    };
    assert_eq!(
        cur.validate_and_advance(&PluginCursor {
            commit_seq: 8,
            ..cur
        }),
        Ok(true)
    );
    assert_eq!(cur.commit_seq, 8);
    assert!(matches!(
        cur.validate_and_advance(&PluginCursor {
            external_store_id: Some(ExternalStoreId::for_namespace("other").unwrap()),
            ..cur
        }),
        Err(PluginError::FenceMismatch(_))
    ));
    assert!(matches!(
        check_cursor_retention(10, 5),
        Err(PluginError::CursorExpired {
            oldest_seq: 10,
            requested_seq: 5
        })
    ));

    // In-flight tx 12 at duplicate commit_seq 2 must block advancing past 1.
    assert_eq!(contiguous_hwm(&[(10, 1), (12, 2), (11, 3)], 12), 1);
    assert_eq!(contiguous_hwm(&[(10, 1), (11, 2), (12, 2), (13, 3)], 12), 1);
    assert_eq!(contiguous_hwm(&[(10, 1), (11, 2), (12, 2), (13, 3)], 14), 3);

    // BranchForkMap lineage + cycle rejection.
    let mut forks = BranchForkMap::default();
    forks.record_fork("feat", "main", 5).unwrap();
    forks.record_fork("sub", "feat", 7).unwrap();
    assert!(forks.record_fork("main", "sub", 9).is_err());
    assert_eq!(
        forks.lineage("sub", 10).unwrap(),
        vec![
            ("sub".to_owned(), 10),
            ("feat".to_owned(), 7),
            ("main".to_owned(), 5),
        ]
    );

    assert_eq!(
        check_barrier(
            ReadBarrier::BestEffortBoundedStale { max_lag_seqs: 2 },
            10,
            || 9
        ),
        Ok(9)
    );
    assert!(matches!(
        check_barrier(
            ReadBarrier::BestEffortBoundedStale { max_lag_seqs: 2 },
            10,
            || 5
        ),
        Err(PluginError::Lagging { .. })
    ));
    assert!(matches!(
        check_barrier(
            ReadBarrier::WaitForCommitSeq {
                target_seq: 10,
                budget: Duration::from_millis(5)
            },
            10,
            || 4
        ),
        Err(PluginError::Lagging { .. })
    ));

    // Lock-free CommitWake coalescing.
    let wake = CommitWake::new();
    assert!(wake.notify(3));
    assert!(!wake.notify(7));
    assert_eq!(wake.take(), Some(7));
    assert_eq!(wake.take(), None);

    // BoundedSpillOutbox: RAM -> spill file -> partial streaming drain_spill -> drop counter.
    let dir = TempDirGuard::new("runtime");
    let spill = dir.path().join("outbox.spill");
    let mut outbox = BoundedSpillOutbox::new(spill.clone(), 64, 128);
    outbox.enqueue(vec![1u8; 48]);
    assert_eq!(outbox.ring_bytes(), 48);
    outbox.enqueue(vec![2u8; 48]);
    outbox.enqueue(vec![4u8; 48]);
    assert!(outbox.spill_bytes() > 0);
    outbox.enqueue(vec![3u8; 128]);
    assert_eq!(outbox.dropped_events(), 1);
    assert_eq!(outbox.drain_spill(1).unwrap(), vec![vec![2u8; 48]]);
    assert!(outbox.spill_bytes() > 0);
    assert_eq!(outbox.drain_spill(1).unwrap(), vec![vec![4u8; 48]]);
    assert_eq!(outbox.spill_bytes(), 0);
    assert!(outbox.pop_ring().is_some());

    // CircuitBreaker state machine: Closed -> Open -> HalfOpen -> Closed.
    let now = Instant::now();
    let mut cb = CircuitBreaker::new(2, Duration::from_secs(10));
    assert!(cb.allow(now));
    cb.record_failure(now);
    assert_eq!(cb.state(), BreakerState::Closed);
    cb.record_failure(now);
    assert!(matches!(cb.state(), BreakerState::Open { .. }));
    assert!(!cb.allow(now + Duration::from_secs(5)));
    assert!(cb.allow(now + Duration::from_secs(11)));
    assert_eq!(cb.state(), BreakerState::HalfOpen);
    cb.record_ok();
    assert_eq!(cb.state(), BreakerState::Closed);

    // PluginSecretBroker stores secrets strictly 0600 and refuses symlinks.
    let broker = PluginSecretBroker::new(dir.path());
    let secret_path = broker
        .put_secret("src", "lancedb_1", br#"{"token":"x"}"#)
        .unwrap();
    let mode = std::fs::metadata(&secret_path)
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o077, 0);
    assert_eq!(
        broker.read_secret("src", "lancedb_1").unwrap(),
        br#"{"token":"x"}"#
    );
    let link_target = dir.path().join("fake_target");
    std::fs::write(&link_target, b"nope").unwrap();
    let link_path = secret_path.with_file_name("sym_1.json");
    std::os::unix::fs::symlink(&link_target, &link_path).unwrap();
    assert!(matches!(
        broker.read_secret("src", "sym_1"),
        Err(PersistenceError::Refused { .. })
    ));
}

#[test]
fn all_10_integrated_drivers_and_doctor_probes() {
    let store_id = ExternalStoreId::for_namespace("drivers:all").unwrap();
    let inst = "0123456789abcdef0123456789abcdef";
    let dir = TempDirGuard::new("doctor");
    let broker = PluginSecretBroker::new(dir.path());
    let sec = broker.put_secret("src", "lancedb_1", b"{}").unwrap();

    // 1. LanceDB: V2 manifest, If-None-Match, object_id dedup, fork isolation, ranked cursor.
    let lance_tx = Arc::new(MockTransport::default());
    let lance_sb = NamespaceSandbox::new("b-root", "lancedb", inst).unwrap();
    let lance = LanceDbDriver::new(
        LanceDbConfig {
            plugin_id: "lancedb-1".to_owned(),
            sandbox: lance_sb.clone(),
            model_id: "bge-\"m3\"".to_owned(),
            vector_dim: 3,
        },
        lance_tx.clone(),
    );
    lance.handshake(store_id, 1).unwrap();
    assert!(lance
        .manifest_key(1)
        .unwrap()
        .contains(&format!("{:020}.manifest", u64::MAX - 1)));
    let d1 = sample_delta(0xaa, "main", "src/lib.rs", 1, "unified backend catalog");
    let d2 = sample_delta(0xaa, "feat", "src/lib.rs", 2, "unified backend catalog");
    lance.record_fork("feat", "main", 1).unwrap();
    assert_eq!(lance.apply_delta(&[d1, d2], 2).unwrap(), 2);
    assert_eq!(lance.dedup_hits(), 1);
    assert!(String::from_utf8_lossy(&lance_tx.last().body).contains("bge-\\\"m3\\\""));
    assert!(lance_tx
        .last()
        .headers
        .iter()
        .any(|(k, v)| k == "If-None-Match" && v == "*"));
    // Parent tombstone past fork_seq must NOT hide child's fork-time view.
    let parent_del = DeltaRecord {
        op: DeltaOp::Tombstone,
        commit_seq: 5,
        ..sample_delta(0xaa, "main", "src/other.rs", 5, "gone")
    };
    let parent_add = sample_delta(0xab, "main", "src/other.rs", 1, "kept on fork");
    let extra_b = sample_delta(0xac, "feat", "src/z.rs", 3, "backend extra");
    lance
        .apply_delta(&[parent_add, parent_del, extra_b], 5)
        .unwrap();
    assert!(lance.query(&empty_query(None, Some("catalog"))).is_err());
    let mut page_q = empty_query(Some("feat"), Some("backend"));
    page_q.limit = 1;
    let p1 = lance
        .query_fenced(
            &page_q,
            ReadBarrier::BestEffortBoundedStale { max_lag_seqs: 1 },
            5,
        )
        .unwrap();
    assert_eq!(p1.rows.len(), 1);
    let cursor = p1.next_cursor.clone().unwrap();
    assert!(cursor.contains(':'));
    page_q.cursor_token = Some(cursor);
    let p2 = lance.query(&page_q).unwrap();
    assert_eq!(p2.rows.len(), 1);
    assert_ne!(p1.rows[0].key, p2.rows[0].key);
    let report = probe_plugin(&lance, &lance_sb, store_id, 5, Some(&sec), true).unwrap();
    assert!(report.health.ok && report.sandbox_isolated && report.secret_mode_ok);

    // 2. Apache Druid: SupervisorStream + MsqMicroBatch + isolated schema + SQL guards.
    let druid_tx = Arc::new(MockTransport::default());
    let druid_sb = NamespaceSandbox::new("b-root", "druid", inst).unwrap();
    let bad_druid = ApacheDruidConfig {
        plugin_id: "druid-bad".to_owned(),
        sandbox: druid_sb.clone(),
        deep_storage_bucket: "druid-deep".to_owned(),
        datasource: "lfs_events".to_owned(),
        metadata_schema: "public".to_owned(),
        ingest_mode: DruidIngestMode::SupervisorStream,
    };
    assert!(matches!(
        ApacheDruidDriver::new(bad_druid, Some("store_cat"), druid_tx.clone()),
        Err(PersistenceError::Refused { .. })
    ));
    let druid_msq = ApacheDruidDriver::new(
        ApacheDruidConfig {
            plugin_id: "druid-msq".to_owned(),
            sandbox: druid_sb.clone(),
            deep_storage_bucket: "druid-deep".to_owned(),
            datasource: "lfs_events".to_owned(),
            metadata_schema: "layerfs_plugin_druid_1".to_owned(),
            ingest_mode: DruidIngestMode::MsqMicroBatch,
        },
        Some("store_cat"),
        druid_tx.clone(),
    )
    .unwrap();
    druid_msq.handshake(store_id, 1).unwrap();
    let mut ev_none = sample_event("commit.publish");
    ev_none.exit_code = None;
    assert_eq!(druid_msq.append_events(&[ev_none]).unwrap(), 1);
    assert!(druid_tx
        .requests
        .lock()
        .unwrap()
        .iter()
        .any(|r| String::from_utf8_lossy(&r.body).contains("\"exit_code\":null")));
    let sql = druid_msq.build_msq_sql("batch-001").unwrap();
    assert!(sql.contains("s3://druid-deep/b-root/plugins/druid/"));
    assert!(sql.contains("MILLIS_TO_TIMESTAMP(\"at\")"));
    assert!(sql.contains("\"name\":\"at\",\"type\":\"long\""));
    assert!(druid_msq.query_sql("SELECT 1; DROP TABLE x", 10).is_err());
    assert!(druid_msq.query_sql("SELECT 1 -- comment", 10).is_err());
    druid_msq
        .query_sql("SELECT count(*) FROM lfs_events", 10)
        .unwrap();
    assert!(String::from_utf8_lossy(&druid_tx.last().body).contains("\"sqlOuterLimit\":10"));
    assert_eq!(
        druid_msq
            .health(5, Duration::from_secs(1))
            .unwrap()
            .lag_seqs,
        4
    );
    let druid_sup = ApacheDruidDriver::new(
        ApacheDruidConfig {
            plugin_id: "druid-sup".to_owned(),
            sandbox: druid_sb,
            deep_storage_bucket: "druid-deep".to_owned(),
            datasource: "lfs_events".to_owned(),
            metadata_schema: "layerfs_plugin_druid_2".to_owned(),
            ingest_mode: DruidIngestMode::SupervisorStream,
        },
        Some("store_cat"),
        druid_tx,
    )
    .unwrap();
    druid_sup.handshake(store_id, 1).unwrap();
    assert_eq!(
        druid_sup
            .append_events(&[sample_event("workspace.exec")])
            .unwrap(),
        1
    );

    // 3. ClickHouse: validated ident + ReplacingMergeTree DDL + delta + events + query.
    let ch_tx = Arc::new(MockTransport::default());
    assert!(ClickHouseDriver::new("ch-bad", "a; DROP", ch_tx.clone()).is_err());
    let ch = ClickHouseDriver::new("ch-1", "lfs_olap", ch_tx.clone()).unwrap();
    ch.handshake(store_id, 1).unwrap();
    assert!(ch.schema_ddl().contains("ReplacingMergeTree(commit_seq)"));
    assert_eq!(
        ch.apply_delta(&[sample_delta(0x11, "main", "a\"b", 1, "hi")], 1)
            .unwrap(),
        1
    );
    assert_eq!(ch.append_events(&[sample_event("read")]).unwrap(), 1);
    assert!(ch.query(&empty_query(Some("b\\'x"), None)).is_ok());
    assert!(String::from_utf8_lossy(&ch_tx.last().body).contains("'b\\\\''x'"));

    // 4. DuckDB: O(1) fork + delta + lineage query + sandboxed Parquet export SQL.
    let duck_tx = Arc::new(MockTransport::default());
    let duck_sb = NamespaceSandbox::new("b-root", "duckdb", inst).unwrap();
    let duck = DuckDbDriver::new("duck-1", duck_sb, duck_tx.clone());
    duck.handshake(store_id, 1).unwrap();
    duck.record_fork("f1", "main", 1).unwrap();
    assert_eq!(
        duck.apply_delta(&[sample_delta(0x22, "f1", "b'c", 2, "x")], 2)
            .unwrap(),
        2
    );
    assert!(duck
        .parquet_export_sql(2)
        .unwrap()
        .contains("plugins/duckdb/"));
    assert!(duck.query(&empty_query(Some("f1"), None)).is_ok());
    assert!(String::from_utf8_lossy(&duck_tx.last().body).contains("branch_id = 'main'"));

    // 5. Qdrant: validated segment + composite point id + tombstone delete + query.
    let qd_tx = Arc::new(MockTransport::default());
    assert!(QdrantDriver::new("qd-bad", "../x", qd_tx.clone()).is_err());
    let qd = QdrantDriver::new("qdrant-1", "lfs_vecs", qd_tx.clone()).unwrap();
    qd.handshake(store_id, 1).unwrap();
    assert_eq!(deterministic_point_uuid(&[0xab; 32]).len(), 36);
    let qd_del = DeltaRecord {
        op: DeltaOp::Tombstone,
        ..sample_delta(0xab, "main", "old", 2, "")
    };
    assert_eq!(
        qd.apply_delta(&[sample_delta(0xab, "main", "c", 1, "vec"), qd_del], 2)
            .unwrap(),
        2
    );
    assert!(qd_tx.last().path.ends_with("/points/delete?wait=true"));
    assert!(qd.query(&empty_query(Some("main"), None)).is_ok());

    // 6. Elasticsearch / OpenSearch: top-level 409 -> Conflict; _bulk errors:true per-item statuses.
    let es_tx = Arc::new(MockTransport::default());
    assert!(ElasticsearchDriver::new("es-bad", "a/b", es_tx.clone()).is_err());
    let es = ElasticsearchDriver::new("es-1", "lfs_docs", es_tx.clone()).unwrap();
    es.handshake(store_id, 1).unwrap();
    es_tx.with_reply(409, b"");
    assert!(matches!(
        es.apply_delta(&[sample_delta(0x33, "main", "d", 1, "doc")], 1),
        Err(PluginError::Conflict(_))
    ));
    es_tx.with_reply(
        200,
        br#"{"errors": true, "items": [{"index": {"status": 409}}]}"#,
    );
    assert_eq!(
        es.apply_delta(&[sample_delta(0x33, "main", "d", 1, "doc")], 1)
            .unwrap(),
        1
    );
    assert_eq!(es.stale_conflicts_skipped(), 1);
    es_tx.with_reply(
        200,
        br#"{"errors": true, "items": [{"index": {"status": 429}}]}"#,
    );
    assert!(matches!(
        es.apply_delta(&[sample_delta(0x34, "main", "e", 2, "doc")], 2),
        Err(PluginError::RateLimited(_))
    ));
    let before = es_tx.count();
    es_tx.with_reply(503, b"");
    assert_eq!(
        es.apply_delta(&[sample_delta(0x35, "main", "f", 3, "doc")], 3),
        Err(PluginError::Persistence(PersistenceError::Uncertain))
    );
    assert_eq!(es_tx.count(), before + 1);

    // 7. External PostgreSQL/pgvector (wire mode) + isolated schema refusal.
    let pg_tx = Arc::new(MockTransport::default());
    assert!(
        PostgresExtDriver::with_transport("pg-bad", "public", Some("cat"), pg_tx.clone()).is_err()
    );
    assert!(
        PostgresExtDriver::with_transport("pg-bad2", "cat", Some("cat"), pg_tx.clone()).is_err()
    );
    let pg = PostgresExtDriver::with_transport("pg-1", "layerfs_plugin_pg_1", Some("cat"), pg_tx)
        .unwrap();
    pg.handshake(store_id, 1).unwrap();
    assert_eq!(
        pg.apply_delta(&[sample_delta(0x44, "main", "g", 1, "sql")], 1)
            .unwrap(),
        1
    );
    assert!(pg.query(&empty_query(Some("main"), None)).is_ok());

    // 8. MySQL / TiDB: validated ident + utf8mb4_bin DDL + dedup + escaping.
    let my_tx = Arc::new(MockTransport::default());
    assert!(MySqlTiDbDriver::new("my-bad", "mysql", my_tx.clone()).is_err());
    let my = MySqlTiDbDriver::new("mysql-1", "lfs_mysql", my_tx.clone()).unwrap();
    my.handshake(store_id, 1).unwrap();
    assert!(my.schema_ddl().contains("utf8mb4_bin"));
    assert_eq!(
        my.apply_delta(&[sample_delta(0x55, "main", "h\\i", 1, "row")], 1)
            .unwrap(),
        1
    );
    assert!(String::from_utf8_lossy(&my_tx.last().body).contains("h\\\\i"));
    assert!(my.query(&empty_query(Some("main"), None)).is_ok());

    // 9. MongoDB: validated segments + pipeline conditional update + writeErrors refusal.
    let mg_tx = Arc::new(MockTransport::default());
    assert!(MongoDbDriver::new("mg-bad", "a/b", "c", mg_tx.clone()).is_err());
    let mg = MongoDbDriver::new("mongo-1", "lfs", "refs", mg_tx.clone()).unwrap();
    mg.handshake(store_id, 1).unwrap();
    assert_eq!(
        mg.apply_delta(&[sample_delta(0x66, "main", "i", 1, "doc")], 1)
            .unwrap(),
        1
    );
    assert!(String::from_utf8_lossy(&mg_tx.last().body).contains("\"$max\""));
    mg_tx.with_reply(200, br#"{"n":0,"writeErrors":[{"code":11000}]}"#);
    assert!(mg
        .apply_delta(&[sample_delta(0x67, "main", "j", 2, "doc")], 2)
        .is_err());
    assert_eq!(mg.append_events(&[sample_event("commit")]).unwrap(), 1);
    assert!(mg.query(&empty_query(Some("main"), None)).is_ok());

    // 10. Redis / Valkey: real local TCP RESP2 mock (single-conn batch + SCAN+DEL).
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let server_store = Arc::new(Mutex::new(BTreeMap::<String, Vec<u8>>::new()));
    let store_clone = server_store.clone();
    let conn_count = Arc::new(Mutex::new(0usize));
    let conn_clone = conn_count.clone();
    let srv = thread::spawn(move || {
        // Expect 5 connections: PING, SET, GET, SCAN+DEL, single-conn XADD batch(2).
        for _ in 0..5 {
            let (mut sock, _) = listener.accept().unwrap();
            let _ = sock.set_read_timeout(Some(Duration::from_secs(3)));
            let _ = sock.set_write_timeout(Some(Duration::from_secs(3)));
            *conn_clone.lock().unwrap() += 1;
            let mut reader = BufReader::new(sock.try_clone().unwrap());
            while let Some(args) = parse_resp_command(&mut reader) {
                let cmd = String::from_utf8_lossy(&args[0]).to_ascii_uppercase();
                let reply = match cmd.as_str() {
                    "PING" => b"+PONG\r\n".to_vec(),
                    "SET" => {
                        let k = String::from_utf8_lossy(&args[1]).into_owned();
                        store_clone.lock().unwrap().insert(k, args[2].clone());
                        b"+OK\r\n".to_vec()
                    }
                    "GET" => {
                        let k = String::from_utf8_lossy(&args[1]).into_owned();
                        match store_clone.lock().unwrap().get(&k) {
                            Some(v) => {
                                let mut r = format!("${}\r\n", v.len()).into_bytes();
                                r.extend_from_slice(v);
                                r.extend_from_slice(b"\r\n");
                                r
                            }
                            None => b"$-1\r\n".to_vec(),
                        }
                    }
                    "SCAN" => {
                        let pat = String::from_utf8_lossy(&args[3]);
                        let prefix = pat.trim_end_matches('*');
                        let map = store_clone.lock().unwrap();
                        let hits: Vec<String> = map
                            .keys()
                            .filter(|k| k.starts_with(prefix))
                            .cloned()
                            .collect();
                        let mut r = format!("*2\r\n$1\r\n0\r\n*{}\r\n", hits.len()).into_bytes();
                        for h in hits {
                            r.extend_from_slice(format!("${}\r\n{h}\r\n", h.len()).as_bytes());
                        }
                        r
                    }
                    "DEL" => {
                        let mut map = store_clone.lock().unwrap();
                        let mut removed = 0usize;
                        for key_bytes in &args[1..] {
                            let k = String::from_utf8_lossy(key_bytes);
                            if map.remove(k.as_ref()).is_some() {
                                removed += 1;
                            }
                        }
                        format!(":{removed}\r\n").into_bytes()
                    }
                    "XADD" => b"$3\r\n1-0\r\n".to_vec(),
                    _ => b"-ERR unknown\r\n".to_vec(),
                };
                sock.write_all(&reply).unwrap();
            }
        }
    });
    let redis = RedisValkeyDriver::new("redis-1", inst, addr, 64).unwrap();
    let caps = redis.manifest().capabilities;
    assert!(caps.iter().any(|c| c == "resp2_subset"));
    assert!(!caps.iter().any(|c| c == "resp3"));
    redis.handshake(store_id, 1).unwrap();
    assert!(redis.health(1, Duration::from_secs(1)).unwrap().ok);
    redis.put_cached("k1", b"val1", 5000).unwrap();
    assert_eq!(redis.get_cached("k1", 64).unwrap(), Some(b"val1".to_vec()));
    assert_eq!(redis.drop_prefix("k1").unwrap(), 1);
    assert_eq!(
        redis
            .append_events(&[sample_event("cache.put"), sample_event("cache.get")])
            .unwrap(),
        2
    );
    srv.join().unwrap();
    assert_eq!(*conn_count.lock().unwrap(), 5);
    assert!(server_store.lock().unwrap().is_empty());

    // Bounded RESP2 codec unit checks.
    assert_eq!(encode_resp_command(&[b"PING"]), b"*1\r\n$4\r\nPING\r\n");
    let mut br = BufReader::new(&b"$3\r\nabc\r\n"[..]);
    assert_eq!(
        read_resp_reply(&mut br, 16).unwrap(),
        RespValue::Bulk(Some(b"abc".to_vec()))
    );
    assert_eq!(
        read_resp_reply(&mut BufReader::new(&b"$-1\r\n"[..]), 16).unwrap(),
        RespValue::Bulk(None)
    );
    assert!(read_resp_reply(&mut BufReader::new(&b"$-2\r\n"[..]), 16).is_err());
    assert!(read_resp_reply(&mut BufReader::new(&b"+bare\n"[..]), 16).is_err());
    let mut huge = vec![b'a'; 1100];
    huge.insert(0, b'+');
    huge.extend_from_slice(b"\r\n");
    assert!(read_resp_reply(&mut BufReader::new(huge.as_slice()), 16).is_err());
}

#[test]
fn unix_sidecar_ipc_hosts_lancedb_and_druid_and_poisons_on_error() {
    let dir = TempDirGuard::new("uds");
    let sock_path = dir.path().join("sidecar.sock");
    let listener = UnixListener::bind(&sock_path).unwrap();
    let store_id = ExternalStoreId::for_namespace("uds:test").unwrap();
    let inst = "0123456789abcdef0123456789abcdef";

    let lance = LanceDbDriver::new(
        LanceDbConfig {
            plugin_id: "lancedb-uds".to_owned(),
            sandbox: NamespaceSandbox::new("b-r", "lancedb", inst).unwrap(),
            model_id: "m".to_owned(),
            vector_dim: 0,
        },
        Arc::new(MockTransport::default()),
    );
    let druid = ApacheDruidDriver::new(
        ApacheDruidConfig {
            plugin_id: "druid-uds".to_owned(),
            sandbox: NamespaceSandbox::new("b-r", "druid", inst).unwrap(),
            deep_storage_bucket: "druid-b".to_owned(),
            datasource: "ds".to_owned(),
            metadata_schema: "layerfs_plugin_druid_uds".to_owned(),
            ingest_mode: DruidIngestMode::SupervisorStream,
        },
        None,
        Arc::new(MockTransport::default()),
    )
    .unwrap();
    druid.handshake(store_id, 1).unwrap();
    let manifest = lance.manifest();

    // Zero timeout must be rejected before connecting.
    assert!(UnixSidecarClient::connect_with_timeout(
        &sock_path,
        store_id,
        1,
        manifest.clone(),
        Duration::ZERO
    )
    .is_err());

    let server = thread::spawn(move || {
        // First connection: valid LanceDB + Druid session exercising real apply_delta.
        let (mut s1, _) = listener.accept().unwrap();
        let _ = s1.set_read_timeout(Some(Duration::from_secs(3)));
        let _ = s1.set_write_timeout(Some(Duration::from_secs(3)));
        serve_sidecar_stream(
            &mut s1,
            &lance,
            |seq, payload| {
                let rec = sample_delta(
                    0x91,
                    "main",
                    "uds/doc.md",
                    seq,
                    &String::from_utf8_lossy(payload),
                );
                lance.apply_delta(&[rec], seq)
            },
            |count, _payload| {
                druid
                    .append_events(&vec![sample_event("uds"); count as usize])
                    .map(|n| n as u32)
            },
        )
        .unwrap();
        // Second connection: mismatch test.
        let (mut s2, _) = listener.accept().unwrap();
        let _ = s2.set_read_timeout(Some(Duration::from_secs(3)));
        let _ = s2.set_write_timeout(Some(Duration::from_secs(3)));
        serve_sidecar_stream(&mut s2, &lance, |seq, _| Ok(seq), |c, _| Ok(c)).unwrap();
    });

    let client = UnixSidecarClient::connect_with_timeout(
        &sock_path,
        store_id,
        1,
        manifest.clone(),
        Duration::from_secs(2),
    )
    .unwrap();
    assert_eq!(
        client
            .call(
                &HostFrame::ApplyDelta {
                    head_seq: 4,
                    payload: b"delta".to_vec(),
                },
                Duration::from_secs(2),
            )
            .unwrap(),
        PluginFrame::ApplyAck { applied_seq: 4 }
    );
    assert_eq!(
        client
            .call(
                &HostFrame::AppendEvents {
                    count: 2,
                    payload: b"ev".to_vec(),
                },
                Duration::from_secs(2),
            )
            .unwrap(),
        PluginFrame::EventAck { accepted: 2 }
    );
    assert!(matches!(
        client
            .call(&HostFrame::Health { head_seq: 4 }, Duration::from_secs(2))
            .unwrap(),
        PluginFrame::HealthAck { ok: true, .. }
    ));
    let _ = client.call(&HostFrame::Shutdown, Duration::from_secs(2));
    drop(client);

    // Mismatched protocol version must fail handshake.
    let bad_manifest = PluginManifest {
        proto_version: 99,
        role: PluginRole::DerivedIndex,
        ..manifest
    };
    assert!(matches!(
        UnixSidecarClient::connect(&sock_path, store_id, 1, bad_manifest),
        Err(PluginError::FenceMismatch(_))
    ));
    server.join().unwrap();
}

#[test]
fn review_recreate_must_win_after_delete() {
    let tx = Arc::new(MockTransport::default());
    let qd = QdrantDriver::new("qdrant-1", "lfs_vecs", tx.clone()).unwrap();
    qd.handshake(ExternalStoreId::for_namespace("drivers:all").unwrap(), 1)
        .unwrap();
    let deleted = DeltaRecord {
        op: DeltaOp::Tombstone,
        ..sample_delta(0xab, "main", "file", 41, "")
    };
    let restored = sample_delta(0xcd, "main", "file", 42, "new");
    let progress = qd
        .apply_delta(&[deleted.clone(), restored.clone()], 42)
        .unwrap();
    assert_eq!(progress, 42);
    {
        let requests = tx.requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests.last().unwrap().method, "PUT");
    }

    // Reverse order: upsert at 43 followed by delete at 44 must end with DELETE.
    let tx_rev = Arc::new(MockTransport::default());
    let qd_rev = QdrantDriver::new("qdrant-2", "lfs_vecs", tx_rev.clone()).unwrap();
    qd_rev
        .handshake(ExternalStoreId::for_namespace("drivers:all").unwrap(), 1)
        .unwrap();
    let up43 = sample_delta(0x01, "main", "file", 43, "old");
    let del44 = DeltaRecord {
        op: DeltaOp::Tombstone,
        ..sample_delta(0x02, "main", "file", 44, "")
    };
    assert_eq!(qd_rev.apply_delta(&[up43, del44], 44).unwrap(), 44);
    {
        let requests = tx_rev.requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert!(requests
            .last()
            .unwrap()
            .path
            .ends_with("/points/delete?wait=true"));
    }

    // Out-of-order replay: seq 42 upsert before stale seq 41 delete keeps PUT.
    let tx_rep = Arc::new(MockTransport::default());
    let qd_rep = QdrantDriver::new("qdrant-3", "lfs_vecs", tx_rep.clone()).unwrap();
    qd_rep
        .handshake(ExternalStoreId::for_namespace("drivers:all").unwrap(), 1)
        .unwrap();
    assert_eq!(qd_rep.apply_delta(&[restored, deleted], 42).unwrap(), 42);
    {
        let reqs = tx_rep.requests.lock().unwrap();
        assert_eq!(reqs.len(), 1);
        assert_eq!(reqs[0].method, "PUT");
        assert!(String::from_utf8_lossy(&reqs[0].body).contains("\"commit_seq\":42"));
    }

    // Equal commit_seq tie-break uses later slice entry, and 3-point alternating
    // sequence emits PUT -> DELETE -> PUT runs; invalid NaN sends 0 wire requests.
    let tx_tie = Arc::new(MockTransport::default());
    let qd_tie = QdrantDriver::new("qdrant-tie", "lfs_vecs", tx_tie.clone()).unwrap();
    qd_tie
        .handshake(ExternalStoreId::for_namespace("drivers:all").unwrap(), 1)
        .unwrap();
    let tie_up = sample_delta(0x21, "main", "t", 50, "x");
    let tie_del = DeltaRecord {
        op: DeltaOp::Tombstone,
        ..sample_delta(0x22, "main", "t", 50, "")
    };
    qd_tie.apply_delta(&[tie_up, tie_del], 50).unwrap();
    assert!(tx_tie.last().path.ends_with("/points/delete?wait=true"));
    let tx_runs = Arc::new(MockTransport::default());
    let qd_runs = QdrantDriver::new("qdrant-runs", "lfs_vecs", tx_runs.clone()).unwrap();
    qd_runs
        .handshake(ExternalStoreId::for_namespace("drivers:all").unwrap(), 1)
        .unwrap();
    let r1 = sample_delta(0x31, "main", "a", 1, "a");
    let r2 = DeltaRecord {
        op: DeltaOp::Tombstone,
        ..sample_delta(0x32, "main", "b", 2, "")
    };
    let r3 = sample_delta(0x33, "main", "c", 3, "c");
    qd_runs.apply_delta(&[r1, r2, r3], 3).unwrap();
    let methods: Vec<String> = tx_runs
        .requests
        .lock()
        .unwrap()
        .iter()
        .map(|r| r.method.clone())
        .collect();
    assert_eq!(methods, vec!["PUT", "POST", "PUT"]);
    let mut bad_nan = sample_delta(0x34, "main", "nan", 4, "n");
    bad_nan.vector = vec![f32::NAN];
    let before_nan = tx_runs.count();
    assert!(qd_runs.apply_delta(&[bad_nan], 4).is_err());
    assert_eq!(tx_runs.count(), before_nan);

    // Partial failure on second run leaves applied_seq unchanged.
    #[derive(Default)]
    struct FailSecond {
        calls: Mutex<usize>,
    }
    impl PluginWireExchange for FailSecond {
        fn exchange(&self, _req: &WireRequest) -> Result<WireResponse, PluginError> {
            let mut c = self.calls.lock().unwrap();
            *c += 1;
            let status = if *c == 1 { 200 } else { 503 };
            Ok(WireResponse {
                status,
                headers: Vec::new(),
                body: Vec::new(),
            })
        }
    }
    let qd_fail =
        QdrantDriver::new("qdrant-4", "lfs_vecs", Arc::new(FailSecond::default())).unwrap();
    qd_fail
        .handshake(ExternalStoreId::for_namespace("drivers:all").unwrap(), 1)
        .unwrap();
    let rec_a = sample_delta(0x11, "main", "a", 1, "a");
    let rec_b = DeltaRecord {
        op: DeltaOp::Tombstone,
        ..sample_delta(0x12, "main", "b", 2, "")
    };
    assert_eq!(
        qd_fail.apply_delta(&[rec_a, rec_b], 2),
        Err(PluginError::Persistence(PersistenceError::Uncertain))
    );
    assert_eq!(
        qd_fail
            .health(2, Duration::from_secs(1))
            .unwrap()
            .applied_seq,
        0
    );
}

#[test]
fn review_bulk_without_item_results_must_not_advance() {
    let tx = Arc::new(MockTransport::default());
    let es = ElasticsearchDriver::new("es-1", "lfs_docs", tx.clone()).unwrap();
    es.handshake(ExternalStoreId::for_namespace("drivers:all").unwrap(), 1)
        .unwrap();
    let d1 = sample_delta(0x33, "main", "d", 1, "doc");
    let d2 = DeltaRecord {
        op: DeltaOp::Tombstone,
        ..sample_delta(0x34, "main", "e", 2, "")
    };
    let id1 = json_escape(&composite_doc_id(&d1.branch_id, &d1.path));
    let id2 = json_escape(&composite_doc_id(&d2.branch_id, &d2.path));

    // Empty, truncated, missing-items, wrong-count, wrong-action, wrong-id,
    // duplicate-key, non-UTF-8, and inconsistent errors:false responses must all fail
    // without advancing applied_seq.
    let bad_replies: Vec<(&str, &[u8])> = vec![
        ("empty", b""),
        ("truncated", br#"{"errors":false,"items":[{"index":{"status":201}}"#),
        ("missing_items", br#"{"errors":false}"#),
        ("missing_one_item", br#"{"errors":false,"items":[{"index":{"status":201}}]}"#),
        ("extra_item", br#"{"errors":false,"items":[{"index":{"status":201}},{"delete":{"status":200}},{"index":{"status":201}}]}"#),
        ("wrong_action", br#"{"errors":false,"items":[{"delete":{"status":200}},{"delete":{"status":200}}]}"#),
        ("missing_status", br#"{"errors":false,"items":[{"index":{}},{"delete":{"status":200}}]}"#),
        ("wrong_index", br#"{"errors":false,"items":[{"index":{"_index":"other","status":201}},{"delete":{"status":200}}]}"#),
        ("duplicate_key", br#"{"errors":false,"errors":false,"items":[{"index":{"status":201}},{"delete":{"status":200}}]}"#),
        ("trailing_garbage", br#"{"errors":false,"items":[{"index":{"status":201}},{"delete":{"status":200}}]} trailing"#),
        ("errors_false_with_409", br#"{"errors":false,"items":[{"index":{"status":409}},{"delete":{"status":200}}]}"#),
        ("non_utf8", &[0xff, 0xfe]),
        ("mixed_503", br#"{"errors":true,"items":[{"index":{"status":201}},{"delete":{"status":503}}]}"#),
        ("mixed_409_503", br#"{"errors":true,"items":[{"index":{"status":409}},{"delete":{"status":503}}]}"#),
        ("escaped_dup_errors", br#"{"errors":false,"\u0065rrors":false,"items":[{"index":{"status":201}},{"delete":{"status":200}}]}"#),
        ("errors_true_no_non2xx", br#"{"errors":true,"items":[{"index":{"status":201}},{"delete":{"status":200}}]}"#),
        ("leading_zero_status", br#"{"errors":false,"items":[{"index":{"status":0201}},{"delete":{"status":200}}]}"#),
        ("float_status", br#"{"errors":false,"items":[{"index":{"status":201.0}},{"delete":{"status":200}}]}"#),
        ("lone_surrogate", br#"{"errors":false,"items":[{"index":{"_id":"\uD83D","status":201}},{"delete":{"status":200}}]}"#),
        ("index_404", br#"{"errors":true,"items":[{"index":{"status":404}},{"delete":{"status":200}}]}"#),
    ];
    for (label, body) in bad_replies {
        tx.with_reply(200, body);
        let res = es.apply_delta(&[d1.clone(), d2.clone()], 2);
        assert!(res.is_err(), "expected error for {label}, got {res:?}");
        assert_eq!(
            es.health(2, Duration::from_secs(1)).unwrap().applied_seq,
            0,
            "applied_seq must not advance for {label}"
        );
    }

    // Wrong _id must fail.
    let bad_id = format!(
        "{{\"errors\":false,\"items\":[{{\"index\":{{\"_index\":\"lfs_docs\",\"_id\":\"wrong\",\"status\":201}}}},{{\"delete\":{{\"_index\":\"lfs_docs\",\"_id\":\"{id2}\",\"status\":200}}}}]}}"
    );
    tx.with_reply(200, bad_id.as_bytes());
    assert!(es.apply_delta(&[d1.clone(), d2.clone()], 2).is_err());
    assert_eq!(es.health(2, Duration::from_secs(1)).unwrap().applied_seq, 0);

    // Valid mixed [201, 409] response with matching actions, _index and _id succeeds and counts 1 skip.
    let valid_mixed = format!(
        "{{\"errors\":true,\"items\":[{{\"index\":{{\"_index\":\"lfs_docs\",\"_id\":\"{id1}\",\"status\":201}}}},{{\"delete\":{{\"_index\":\"lfs_docs\",\"_id\":\"{id2}\",\"status\":409}}}}]}}"
    );
    assert_eq!(es.stale_conflicts_skipped(), 0);
    // Live ES delete on absent doc returns 200 with item status 404 and errors:false.
    tx.with_reply(
        200,
        br#"{"errors":false,"items":[{"index":{"status":201,"result":"created"}},{"delete":{"status":404,"result":"not_found"}}]}"#,
    );
    assert_eq!(es.apply_delta(&[d1.clone(), d2.clone()], 2).unwrap(), 2);
    // Non-ASCII UTF-8 inside ignored error.reason and valid surrogate pair in _id.
    let d_utf8 = sample_delta(0x35, "main", "文档/\u{1F600}", 3, "hi");
    let reply_utf8 = br#"{"errors":false,"items":[{"index":{"_index":"lfs_docs","_id":"4:\u006dain:\u6587\u6863/\uD83D\uDE00","note":"\u6d4b\u8bd5\u4e2d\u6587","status":201}}]}"#;
    let id_utf8 = composite_doc_id(&d_utf8.branch_id, &d_utf8.path);
    let reply_exact = format!(
        "{{\"errors\":false,\"items\":[{{\"index\":{{\"_index\":\"lfs_docs\",\"_id\":\"{}\",\"note\":\"中文测试\",\"status\":201}}}}]}}",
        json_escape(&id_utf8)
    );
    tx.with_reply(200, reply_utf8);
    assert_eq!(es.apply_delta(&[d_utf8.clone()], 3).unwrap(), 3);
    tx.with_reply(200, reply_exact.as_bytes());
    assert_eq!(es.apply_delta(&[d_utf8], 3).unwrap(), 3);
    // Valid mixed [201, 409] response with matching actions, _index and _id succeeds and counts skip.
    let before_skips = es.stale_conflicts_skipped();
    tx.with_reply(200, valid_mixed.as_bytes());
    assert_eq!(es.apply_delta(&[d1, d2], 4).unwrap(), 4);
    assert_eq!(es.stale_conflicts_skipped(), before_skips + 1);
}

#[test]
fn tla_gap1_cursor_refuses_commit_seq_rewind_across_generation_bump() {
    let store_id = ExternalStoreId::for_namespace("tla:gap1").unwrap();
    let mut cur = PluginCursor {
        catalog_id: [0x11; 32],
        external_store_id: Some(store_id),
        catalog_generation: 1,
        commit_seq: 10,
    };
    let rewound = PluginCursor {
        catalog_generation: 2,
        commit_seq: 3,
        ..cur
    };
    assert!(matches!(
        cur.validate_and_advance(&rewound),
        Err(PluginError::FenceMismatch(_))
    ));
    assert_eq!(cur.catalog_generation, 1);
    assert_eq!(cur.commit_seq, 10);

    // Same commit_seq with higher generation is valid (compaction with no new commits).
    let bumped = PluginCursor {
        catalog_generation: 2,
        commit_seq: 10,
        ..cur
    };
    assert!(cur.validate_and_advance(&bumped).unwrap());
    assert_eq!(cur.catalog_generation, 2);
    assert_eq!(cur.commit_seq, 10);
}

#[test]
fn tla_gap2_circuit_breaker_epoch_blocks_stale_half_open_close_and_fail() {
    let t0 = Instant::now();
    let mut cb = CircuitBreaker::new(1, Duration::from_secs(5));
    let stale_epoch = cb.try_acquire(t0).unwrap();
    let failing_epoch = cb.try_acquire(t0).unwrap();
    assert_eq!(stale_epoch, failing_epoch);

    // Second caller fails, tripping Closed -> Open and advancing epoch.
    assert!(cb.record_failure_epoch(failing_epoch, t0));
    assert!(matches!(cb.state(), BreakerState::Open { .. }));
    assert!(cb.try_acquire(t0 + Duration::from_secs(1)).is_none());

    // After cooldown, a new probe acquires HalfOpen at a higher epoch.
    let probe_epoch = cb.try_acquire(t0 + Duration::from_secs(6)).unwrap();
    assert_ne!(probe_epoch, stale_epoch);
    assert_eq!(cb.state(), BreakerState::HalfOpen);
    assert_eq!(cb.epoch(), probe_epoch);

    // Stale pre-Open caller finishing late must NOT close HalfOpen or trip the probe.
    assert!(!cb.record_ok_epoch(stale_epoch));
    assert_eq!(cb.state(), BreakerState::HalfOpen);
    assert!(!cb.record_failure_epoch(stale_epoch, t0 + Duration::from_secs(6)));
    assert_eq!(cb.state(), BreakerState::HalfOpen);

    // Hung probe expiry: after cooldown elapses in HalfOpen, a new probe supersedes the epoch.
    let superseded_epoch = cb.try_acquire(t0 + Duration::from_secs(12)).unwrap();
    assert_ne!(superseded_epoch, probe_epoch);
    assert!(!cb.record_ok_epoch(probe_epoch));
    assert_eq!(cb.state(), BreakerState::HalfOpen);

    // Active probe success closes the breaker; stale failure afterwards is ignored.
    assert!(cb.record_ok_epoch(superseded_epoch));
    assert_eq!(cb.state(), BreakerState::Closed);
    assert!(!cb.record_failure_epoch(stale_epoch, t0 + Duration::from_secs(13)));
    assert_eq!(cb.state(), BreakerState::Closed);

    // Overflowing cooldown is clamped instead of collapsing to 0s Open.
    let mut big = CircuitBreaker::new(1, Duration::MAX);
    let e0 = big.try_acquire(t0).unwrap();
    assert!(big.record_failure_epoch(e0, t0));
    assert!(big.try_acquire(t0).is_none());
}

#[test]
fn tla_gap3_lancedb_uncertain_recovery_concurrency_gen_fence_and_fork_order() {
    use std::collections::BTreeSet;
    use std::sync::Barrier;
    let inst = "0123456789abcdef0123456789abcdef";

    // Gap 3a: S3 conditional PUT (If-None-Match: *) that persists manifest v1 but returns 503
    // (Uncertain) must NOT livelock retries on 412; next retry reserves v2 and succeeds.
    struct ConditionalS3 {
        objects: Mutex<BTreeSet<String>>,
        drop_first_reply: Mutex<bool>,
    }
    impl PluginWireExchange for ConditionalS3 {
        fn exchange(&self, req: &WireRequest) -> Result<WireResponse, PluginError> {
            let mut objs = self.objects.lock().unwrap();
            if objs.contains(&req.path) {
                return Ok(WireResponse {
                    status: 412,
                    headers: Vec::new(),
                    body: Vec::new(),
                });
            }
            objs.insert(req.path.clone());
            let mut drop_first = self.drop_first_reply.lock().unwrap();
            let status = if *drop_first {
                *drop_first = false;
                503
            } else {
                200
            };
            Ok(WireResponse {
                status,
                headers: Vec::new(),
                body: Vec::new(),
            })
        }
    }
    let store_id = ExternalStoreId::for_namespace("tla:gap3").unwrap();
    let s3 = Arc::new(ConditionalS3 {
        objects: Mutex::new(BTreeSet::new()),
        drop_first_reply: Mutex::new(true),
    });
    let lance = LanceDbDriver::new(
        LanceDbConfig {
            plugin_id: "lance-gap3".to_owned(),
            sandbox: NamespaceSandbox::new("b-gap3", "lancedb", inst).unwrap(),
            model_id: "bge-small".to_owned(),
            vector_dim: 0,
        },
        s3.clone(),
    );
    lance.handshake(store_id, 1).unwrap();
    let rec1 = sample_delta(0x11, "main", "doc.txt", 1, "alpha");
    assert_eq!(
        lance.apply_delta(&[rec1.clone()], 1),
        Err(PluginError::Persistence(PersistenceError::Uncertain))
    );
    assert_eq!(s3.objects.lock().unwrap().len(), 1);
    assert_eq!(lance.apply_delta(&[rec1], 1).unwrap(), 1);
    assert_eq!(s3.objects.lock().unwrap().len(), 2);

    // Gap 3b: Out-of-order batch records [seq=5, seq=2] keep seq=2 visible to a child forked at 3;
    // regression head_seq < applied_seq and rec.commit_seq > head_seq are refused.
    let rec5 = sample_delta(0x55, "main", "forked.txt", 5, "later five");
    let rec2 = sample_delta(0x22, "main", "forked.txt", 2, "earlier two");
    assert!(matches!(
        lance.apply_delta(&[rec5.clone()], 2),
        Err(PluginError::Persistence(PersistenceError::Malformed))
    ));
    assert_eq!(lance.apply_delta(&[rec5, rec2], 5).unwrap(), 5);
    assert!(matches!(
        lance.apply_delta(&[sample_delta(0x33, "main", "old.txt", 3, "old")], 3),
        Err(PluginError::FenceMismatch(_))
    ));
    lance.record_fork("child", "main", 3).unwrap();
    let child_page = lance
        .query(&PluginQuery {
            branch_id: Some("child".to_owned()),
            statement: None,
            text_query: Some("earlier".to_owned()),
            vector_query: Vec::new(),
            cursor_token: None,
            limit: 8,
            min_commit_seq: 0,
        })
        .unwrap();
    assert_eq!(child_page.rows.len(), 1);
    assert_eq!(child_page.rows[0].key, "forked.txt");
    assert_eq!(child_page.rows[0].commit_seq, 2);

    // Gap 3b + 3c: Concurrent overlapping apply_delta is refused with Conflict while in-flight,
    // and advance_generation mid-exchange refuses post-PUT commit with FenceMismatch.
    struct BarrierTransport {
        entered: Arc<Barrier>,
        release: Arc<Barrier>,
    }
    impl PluginWireExchange for BarrierTransport {
        fn exchange(&self, _req: &WireRequest) -> Result<WireResponse, PluginError> {
            self.entered.wait();
            self.release.wait();
            Ok(WireResponse {
                status: 200,
                headers: Vec::new(),
                body: Vec::new(),
            })
        }
    }
    let entered = Arc::new(Barrier::new(2));
    let release = Arc::new(Barrier::new(2));
    let driver = Arc::new(LanceDbDriver::new(
        LanceDbConfig {
            plugin_id: "lance-conc".to_owned(),
            sandbox: NamespaceSandbox::new("b-conc", "lancedb", inst).unwrap(),
            model_id: "bge-small".to_owned(),
            vector_dim: 0,
        },
        Arc::new(BarrierTransport {
            entered: entered.clone(),
            release: release.clone(),
        }),
    ));
    driver.handshake(store_id, 1).unwrap();
    let d_bg = driver.clone();
    let handle = thread::spawn(move || {
        d_bg.apply_delta(&[sample_delta(0x71, "main", "a.txt", 1, "one")], 1)
    });
    entered.wait();
    // Overlapping apply_delta must be rejected with Conflict (no torn ReadBarrier).
    assert!(matches!(
        driver.apply_delta(&[sample_delta(0x72, "main", "b.txt", 2, "two")], 2),
        Err(PluginError::Conflict(_))
    ));
    // Generation bump while first PUT is in flight must reject its post-PUT commit (Gap 3c).
    driver.advance_generation(2).unwrap();
    release.wait();
    assert!(matches!(
        handle.join().unwrap(),
        Err(PluginError::FenceMismatch(_))
    ));
    assert_eq!(
        driver
            .health(2, Duration::from_secs(1))
            .unwrap()
            .applied_seq,
        0
    );

    // Same-batch duplicate (branch_id, path, commit_seq) must use last-wins semantics
    // (unlink + recreate in one commit -> visible; upsert + tombstone -> tombstoned).
    let tomb6 = DeltaRecord {
        op: DeltaOp::Tombstone,
        ..sample_delta(0x61, "main", "recreated.txt", 6, "")
    };
    let rec6 = sample_delta(0x62, "main", "recreated.txt", 6, "freshly recreated");
    let up6 = sample_delta(0x63, "main", "removed.txt", 6, "short lived");
    let del6 = DeltaRecord {
        op: DeltaOp::Tombstone,
        ..sample_delta(0x64, "main", "removed.txt", 6, "")
    };
    assert_eq!(lance.apply_delta(&[tomb6, rec6, up6, del6], 6).unwrap(), 6);
    let recreated_page = lance
        .query(&PluginQuery {
            branch_id: Some("main".to_owned()),
            statement: None,
            text_query: Some("freshly".to_owned()),
            vector_query: Vec::new(),
            cursor_token: None,
            limit: 8,
            min_commit_seq: 6,
        })
        .unwrap();
    assert_eq!(recreated_page.rows.len(), 1);
    assert_eq!(recreated_page.rows[0].key, "recreated.txt");
    let removed_page = lance
        .query(&PluginQuery {
            branch_id: Some("main".to_owned()),
            statement: None,
            text_query: Some("short".to_owned()),
            vector_query: Vec::new(),
            cursor_token: None,
            limit: 8,
            min_commit_seq: 6,
        })
        .unwrap();
    assert!(removed_page.rows.is_empty());

    // After mid-exchange FenceMismatch, ApplyInFlightGuard must release the driver cleanly
    // so a follow-up apply_delta succeeds under the new generation.
    let d_ok = driver.clone();
    let follow = thread::spawn(move || {
        d_ok.apply_delta(&[sample_delta(0x73, "main", "after_gen.txt", 1, "ok")], 1)
    });
    entered.wait();
    release.wait();
    assert_eq!(follow.join().unwrap().unwrap(), 1);
    assert_eq!(
        driver
            .health(1, Duration::from_secs(1))
            .unwrap()
            .applied_seq,
        1
    );
}

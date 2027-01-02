//! Qdrant (ANN vector search) and Elasticsearch/OpenSearch (bulk BM25 + kNN)
//! drivers for the unified database plugin layer.

use crate::plugin::sanitize::{
    composite_doc_id, format_f32_json, json_escape, validate_url_segment, FenceState,
};
use crate::plugin::taxonomy::{
    classify_write_status, BuiltinDatabaseKind, DataPlugin, DeltaOp, DeltaRecord,
    DerivedIndexPlugin, PluginError, PluginHealth, PluginManifest, PluginQuery, PluginQueryPage,
    PluginRole, PluginWireExchange, WireRequest, MAX_PLUGIN_QUERY_ROWS, MAX_PLUGIN_WINDOW_BYTES,
};
use layerfs_content::object::hex::hex;
use layerfs_storage::port::{ExternalStoreId, ObjectKey, PersistenceError};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Formats the first 128 bits of a 32-byte digest into canonical UUID layout
/// (`8-4-4-4-12` lowercase hex) for deterministic Qdrant point ids.
///
/// This is a deterministic digest-prefix encoding, not a random RFC 4122 UUIDv4.
pub fn deterministic_point_uuid(digest: &[u8; 32]) -> String {
    let h = hex(&digest[..16]);
    format!(
        "{}-{}-{}-{}-{}",
        &h[0..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..32]
    )
}

fn qdrant_branch_path_point_id(branch_id: &str, path: &str) -> String {
    let comp = composite_doc_id(branch_id, path);
    let key = ObjectKey::for_bytes(comp.as_bytes());
    deterministic_point_uuid(key.as_bytes())
}

#[derive(Default)]
struct VectorSearchState {
    fence: FenceState,
    applied_seq: u64,
    skipped_conflicts: u64,
}

/// Qdrant ANN vector + payload filter `DerivedIndexPlugin`.
pub struct QdrantDriver {
    plugin_id: String,
    collection: String,
    transport: Arc<dyn PluginWireExchange>,
    state: Mutex<VectorSearchState>,
}

impl QdrantDriver {
    /// Creates a Qdrant driver targeting a validated `collection` segment.
    pub fn new(
        plugin_id: impl Into<String>,
        collection: impl Into<String>,
        transport: Arc<dyn PluginWireExchange>,
    ) -> Result<Self, PersistenceError> {
        let collection = collection.into();
        validate_url_segment(&collection)?;
        Ok(Self {
            plugin_id: plugin_id.into(),
            collection,
            transport,
            state: Mutex::new(VectorSearchState::default()),
        })
    }
}

impl DataPlugin for QdrantDriver {
    fn manifest(&self) -> PluginManifest {
        PluginManifest {
            plugin_id: self.plugin_id.clone(),
            family: BuiltinDatabaseKind::Qdrant.family(),
            role: PluginRole::DerivedIndex,
            proto_version: 1,
            max_window_bytes: MAX_PLUGIN_WINDOW_BYTES,
            capabilities: vec!["apply_delta".to_owned(), "hnsw_ann".to_owned()],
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
            detail: format!("qdrant collection={}", self.collection),
        })
    }
    fn shutdown(&self, _grace: Duration) -> Result<(), PluginError> {
        Ok(())
    }
}

impl DerivedIndexPlugin for QdrantDriver {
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
        let mut upsert_pts = Vec::new();
        let mut delete_ids = Vec::new();
        for rec in records {
            let point_id = qdrant_branch_path_point_id(&rec.branch_id, &rec.path);
            match rec.op {
                DeltaOp::Upsert => {
                    let mut vec_items = Vec::with_capacity(rec.vector.len());
                    for &v in &rec.vector {
                        vec_items.push(format_f32_json(v)?);
                    }
                    upsert_pts.push(format!(
                        "{{\"id\":\"{point_id}\",\"vector\":[{}],\"payload\":{{\"object_id\":\"{}\",\"branch\":\"{}\",\"path\":\"{}\",\"commit_seq\":{}}}}}",
                        vec_items.join(","),
                        hex(&rec.object_id),
                        json_escape(&rec.branch_id),
                        json_escape(&rec.path),
                        rec.commit_seq
                    ));
                }
                DeltaOp::Tombstone => {
                    delete_ids.push(format!("\"{point_id}\""));
                }
            }
        }
        if !upsert_pts.is_empty() {
            let body = format!("{{\"points\":[{}]}}", upsert_pts.join(",")).into_bytes();
            if body.len() > MAX_PLUGIN_WINDOW_BYTES {
                return Err(PluginError::Persistence(PersistenceError::Malformed));
            }
            let resp = self.transport.exchange(&WireRequest {
                method: "PUT".to_owned(),
                path: format!("/collections/{}/points?wait=true", self.collection),
                headers: vec![("Content-Type".to_owned(), "application/json".to_owned())],
                body,
                deadline: None,
            })?;
            classify_write_status(resp.status, "qdrant upsert")?;
        }
        if !delete_ids.is_empty() {
            let body = format!("{{\"points\":[{}]}}", delete_ids.join(",")).into_bytes();
            if body.len() > MAX_PLUGIN_WINDOW_BYTES {
                return Err(PluginError::Persistence(PersistenceError::Malformed));
            }
            let resp = self.transport.exchange(&WireRequest {
                method: "POST".to_owned(),
                path: format!("/collections/{}/points/delete?wait=true", self.collection),
                headers: vec![("Content-Type".to_owned(), "application/json".to_owned())],
                body,
                deadline: None,
            })?;
            classify_write_status(resp.status, "qdrant delete")?;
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
        let mut vec_items = Vec::with_capacity(query.vector_query.len());
        for &v in &query.vector_query {
            vec_items.push(format_f32_json(v)?);
        }
        let body = format!(
            "{{\"vector\":[{}],\"limit\":{},\"with_payload\":true}}",
            vec_items.join(","),
            query.limit.clamp(1, MAX_PLUGIN_QUERY_ROWS)
        )
        .into_bytes();
        if body.len() > MAX_PLUGIN_WINDOW_BYTES {
            return Err(PluginError::Persistence(PersistenceError::Malformed));
        }
        let resp = self.transport.exchange(&WireRequest {
            method: "POST".to_owned(),
            path: format!("/collections/{}/points/search", self.collection),
            headers: vec![("Content-Type".to_owned(), "application/json".to_owned())],
            body,
            deadline: None,
        })?;
        classify_write_status(resp.status, "qdrant search")?;
        Ok(PluginQueryPage {
            rows: Vec::new(),
            next_cursor: None,
            applied_seq: applied,
        })
    }
}

/// Elasticsearch / OpenSearch `_bulk` NDJSON driver using
/// `version = commit_seq` + `version_type = external` for idempotency.
pub struct ElasticsearchDriver {
    plugin_id: String,
    index: String,
    transport: Arc<dyn PluginWireExchange>,
    state: Mutex<VectorSearchState>,
}

impl ElasticsearchDriver {
    /// Creates an Elasticsearch / OpenSearch driver targeting a validated `index`.
    pub fn new(
        plugin_id: impl Into<String>,
        index: impl Into<String>,
        transport: Arc<dyn PluginWireExchange>,
    ) -> Result<Self, PersistenceError> {
        let index = index.into();
        validate_url_segment(&index)?;
        Ok(Self {
            plugin_id: plugin_id.into(),
            index,
            transport,
            state: Mutex::new(VectorSearchState::default()),
        })
    }

    /// Count of idempotent `409` stale-version items skipped across `_bulk`.
    pub fn stale_conflicts_skipped(&self) -> u64 {
        self.state.lock().map(|s| s.skipped_conflicts).unwrap_or(0)
    }
}

impl DataPlugin for ElasticsearchDriver {
    fn manifest(&self) -> PluginManifest {
        PluginManifest {
            plugin_id: self.plugin_id.clone(),
            family: BuiltinDatabaseKind::Elasticsearch.family(),
            role: PluginRole::DerivedIndex,
            proto_version: 1,
            max_window_bytes: MAX_PLUGIN_WINDOW_BYTES,
            capabilities: vec![
                "apply_delta".to_owned(),
                "bm25".to_owned(),
                "knn".to_owned(),
            ],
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
            detail: format!("elasticsearch index={}", self.index),
        })
    }
    fn shutdown(&self, _grace: Duration) -> Result<(), PluginError> {
        Ok(())
    }
}

impl DerivedIndexPlugin for ElasticsearchDriver {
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
        let mut bulk = String::new();
        for rec in records {
            let doc_id = json_escape(&composite_doc_id(&rec.branch_id, &rec.path));
            let action = match rec.op {
                DeltaOp::Upsert => "index",
                DeltaOp::Tombstone => "delete",
            };
            bulk.push_str(&format!(
                "{{\"{action}\":{{\"_index\":\"{}\",\"_id\":\"{doc_id}\",\"version\":{},\"version_type\":\"external\"}}}}\n",
                self.index, rec.commit_seq
            ));
            if rec.op == DeltaOp::Upsert {
                bulk.push_str(&format!(
                    "{{\"object_id\":\"{}\",\"branch\":\"{}\",\"path\":\"{}\",\"commit_seq\":{},\"text\":\"{}\"}}\n",
                    hex(&rec.object_id),
                    json_escape(&rec.branch_id),
                    json_escape(&rec.path),
                    rec.commit_seq,
                    json_escape(rec.text.as_deref().unwrap_or(""))
                ));
            }
            if bulk.len() > MAX_PLUGIN_WINDOW_BYTES {
                return Err(PluginError::Persistence(PersistenceError::Malformed));
            }
        }
        let resp = self.transport.exchange(&WireRequest {
            method: "POST".to_owned(),
            path: "/_bulk".to_owned(),
            headers: vec![("Content-Type".to_owned(), "application/x-ndjson".to_owned())],
            body: bulk.into_bytes(),
            deadline: None,
        })?;
        // Top-level HTTP 409 goes through `classify_write_status` -> `Conflict`.
        // Only per-item `409` inside a 2xx `_bulk` response is an idempotent skip.
        classify_write_status(resp.status, "elasticsearch bulk")?;
        let text = String::from_utf8_lossy(&resp.body);
        let skipped = parse_es_bulk_statuses(&text)?;
        let mut st = self
            .state
            .lock()
            .map_err(|_| PersistenceError::BackendUnavailable)?;
        st.skipped_conflicts = st.skipped_conflicts.saturating_add(skipped);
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
        let body = format!(
            "{{\"size\":{},\"query\":{{\"match\":{{\"text\":\"{}\"}}}}}}",
            query.limit.clamp(1, MAX_PLUGIN_QUERY_ROWS),
            json_escape(query.text_query.as_deref().unwrap_or(""))
        )
        .into_bytes();
        if body.len() > MAX_PLUGIN_WINDOW_BYTES {
            return Err(PluginError::Persistence(PersistenceError::Malformed));
        }
        let resp = self.transport.exchange(&WireRequest {
            method: "POST".to_owned(),
            path: format!("/{}/_search", self.index),
            headers: vec![("Content-Type".to_owned(), "application/json".to_owned())],
            body,
            deadline: None,
        })?;
        classify_write_status(resp.status, "elasticsearch search")?;
        Ok(PluginQueryPage {
            rows: Vec::new(),
            next_cursor: None,
            applied_seq: applied,
        })
    }
}

fn json_key_has_value<'a>(input: &'a str, key: &str) -> Option<&'a str> {
    let mut rest = input;
    while let Some(idx) = rest.find(key) {
        let after = rest[idx + key.len()..].trim_start();
        if let Some(val) = after.strip_prefix(':') {
            return Some(val.trim_start());
        }
        rest = &rest[idx + key.len()..];
    }
    None
}

fn parse_es_bulk_statuses(body: &str) -> Result<u64, PluginError> {
    let has_errors = json_key_has_value(body, "\"errors\"")
        .map(|v| v.starts_with("true"))
        .unwrap_or(false);
    let mut skipped = 0u64;
    let mut non_2xx = 0u64;
    let mut rest = body;
    while let Some(idx) = rest.find("\"status\"") {
        let after = rest[idx + "\"status\"".len()..].trim_start();
        rest = &rest[idx + "\"status\"".len()..];
        let Some(val) = after.strip_prefix(':') else {
            continue;
        };
        let digits: String = val
            .trim_start()
            .chars()
            .take_while(|c| c.is_ascii_digit())
            .collect();
        if digits.is_empty() {
            continue;
        }
        let status = digits
            .parse::<u16>()
            .map_err(|_| PluginError::Persistence(PersistenceError::Malformed))?;
        match status {
            200..=299 => {}
            409 => {
                non_2xx += 1;
                skipped = skipped.saturating_add(1);
            }
            429 => {
                return Err(PluginError::RateLimited(
                    "elasticsearch bulk item 429".to_owned(),
                ));
            }
            408 | 500..=599 => {
                return Err(PluginError::Persistence(PersistenceError::Uncertain));
            }
            _ => {
                return Err(PluginError::Persistence(PersistenceError::Refused {
                    status: format!("elasticsearch bulk item status {status}"),
                }));
            }
        }
    }
    if has_errors && non_2xx == 0 {
        return Err(PluginError::Persistence(PersistenceError::Refused {
            status: "elasticsearch bulk returned errors=true without item status".to_owned(),
        }));
    }
    Ok(skipped)
}

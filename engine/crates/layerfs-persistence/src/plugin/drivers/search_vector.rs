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
use std::collections::BTreeMap;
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
        // Validate every record up front and coalesce per point by highest
        // (commit_seq, index) so a stale delete never overwrites a later recreate.
        let mut winners: BTreeMap<String, (u64, usize, &DeltaRecord)> = BTreeMap::new();
        for (idx, rec) in records.iter().enumerate() {
            if rec.op == DeltaOp::Upsert {
                for &v in &rec.vector {
                    let _ = format_f32_json(v)?;
                }
            }
            let point_id = qdrant_branch_path_point_id(&rec.branch_id, &rec.path);
            let replace = match winners.get(&point_id) {
                None => true,
                Some((prev_seq, prev_idx, _)) => (rec.commit_seq, idx) >= (*prev_seq, *prev_idx),
            };
            if replace {
                winners.insert(point_id, (rec.commit_seq, idx, rec));
            }
        }
        let mut ordered: Vec<(u64, usize, String, &DeltaRecord)> = winners
            .into_iter()
            .map(|(point_id, (seq, idx, rec))| (seq, idx, point_id, rec))
            .collect();
        ordered.sort_by_key(|(seq, idx, _, _)| (*seq, *idx));

        // Emit consecutive runs of like operations in sequence order and verify
        // all request payload caps before sending the first wire request.
        enum QdrantRun {
            Upsert(Vec<String>),
            Delete(Vec<String>),
        }
        let mut runs: Vec<QdrantRun> = Vec::new();
        for (_, _, point_id, rec) in ordered {
            match rec.op {
                DeltaOp::Upsert => {
                    let mut vec_items = Vec::with_capacity(rec.vector.len());
                    for &v in &rec.vector {
                        vec_items.push(format_f32_json(v)?);
                    }
                    let encoded = format!(
                        "{{\"id\":\"{point_id}\",\"vector\":[{}],\"payload\":{{\"object_id\":\"{}\",\"branch\":\"{}\",\"path\":\"{}\",\"commit_seq\":{}}}}}",
                        vec_items.join(","),
                        hex(&rec.object_id),
                        json_escape(&rec.branch_id),
                        json_escape(&rec.path),
                        rec.commit_seq
                    );
                    if let Some(QdrantRun::Upsert(items)) = runs.last_mut() {
                        items.push(encoded);
                    } else {
                        runs.push(QdrantRun::Upsert(vec![encoded]));
                    }
                }
                DeltaOp::Tombstone => {
                    let encoded = format!("\"{point_id}\"");
                    if let Some(QdrantRun::Delete(items)) = runs.last_mut() {
                        items.push(encoded);
                    } else {
                        runs.push(QdrantRun::Delete(vec![encoded]));
                    }
                }
            }
        }
        let mut requests = Vec::with_capacity(runs.len());
        for run in runs {
            let (method, path, body, label) = match run {
                QdrantRun::Upsert(items) => (
                    "PUT",
                    format!("/collections/{}/points?wait=true", self.collection),
                    format!("{{\"points\":[{}]}}", items.join(",")).into_bytes(),
                    "qdrant upsert",
                ),
                QdrantRun::Delete(items) => (
                    "POST",
                    format!("/collections/{}/points/delete?wait=true", self.collection),
                    format!("{{\"points\":[{}]}}", items.join(",")).into_bytes(),
                    "qdrant delete",
                ),
            };
            if body.len() > MAX_PLUGIN_WINDOW_BYTES {
                return Err(PluginError::Persistence(PersistenceError::Malformed));
            }
            requests.push((method, path, body, label));
        }
        for (method, path, body, label) in requests {
            let resp = self.transport.exchange(&WireRequest {
                method: method.to_owned(),
                path,
                headers: vec![("Content-Type".to_owned(), "application/json".to_owned())],
                body,
                deadline: None,
            })?;
            classify_write_status(resp.status, label)?;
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
        if records.is_empty() {
            let mut st = self
                .state
                .lock()
                .map_err(|_| PersistenceError::BackendUnavailable)?;
            st.applied_seq = st.applied_seq.max(head_seq);
            return Ok(st.applied_seq);
        }
        let mut bulk = String::new();
        let mut expected_actions: Vec<(&'static str, String)> = Vec::with_capacity(records.len());
        for rec in records {
            let raw_doc_id = composite_doc_id(&rec.branch_id, &rec.path);
            let doc_id = json_escape(&raw_doc_id);
            let action = match rec.op {
                DeltaOp::Upsert => "index",
                DeltaOp::Tombstone => "delete",
            };
            expected_actions.push((action, raw_doc_id));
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
        if resp.body.len() > MAX_PLUGIN_WINDOW_BYTES {
            return Err(uncertain());
        }
        let text = std::str::from_utf8(&resp.body).map_err(|_| uncertain())?;
        let skipped = parse_es_bulk_statuses(text, &expected_actions, &self.index)?;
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

const MAX_BULK_JSON_DEPTH: usize = 16;

fn uncertain() -> PluginError {
    PluginError::Persistence(PersistenceError::Uncertain)
}

struct JsonCursor<'a> {
    input: &'a str,
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> JsonCursor<'a> {
    fn new(input: &'a str) -> Self {
        Self {
            input,
            bytes: input.as_bytes(),
            pos: 0,
        }
    }

    fn skip_ws(&mut self) {
        while matches!(self.bytes.get(self.pos), Some(b' ' | b'\t' | b'\r' | b'\n')) {
            self.pos += 1;
        }
    }

    fn peek(&mut self) -> Option<u8> {
        self.skip_ws();
        self.bytes.get(self.pos).copied()
    }

    fn expect_byte(&mut self, expected: u8) -> Result<(), PluginError> {
        if self.peek() == Some(expected) {
            self.pos += 1;
            Ok(())
        } else {
            Err(uncertain())
        }
    }

    fn parse_hex4(&mut self) -> Result<u16, PluginError> {
        let mut val = 0u16;
        for _ in 0..4 {
            let b = *self.bytes.get(self.pos).ok_or_else(uncertain)?;
            self.pos += 1;
            let digit = match b {
                b'0'..=b'9' => u16::from(b - b'0'),
                b'a'..=b'f' => u16::from(b - b'a' + 10),
                b'A'..=b'F' => u16::from(b - b'A' + 10),
                _ => return Err(uncertain()),
            };
            val = (val << 4) | digit;
        }
        Ok(val)
    }

    fn parse_string(&mut self) -> Result<String, PluginError> {
        self.expect_byte(b'"')?;
        let mut out = String::new();
        loop {
            let b = *self.bytes.get(self.pos).ok_or_else(uncertain)?;
            self.pos += 1;
            match b {
                b'"' => return Ok(out),
                b'\\' => {
                    let esc = *self.bytes.get(self.pos).ok_or_else(uncertain)?;
                    self.pos += 1;
                    match esc {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\u{0008}'),
                        b'f' => out.push('\u{000c}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            let code = self.parse_hex4()?;
                            let ch = if (0xD800..=0xDBFF).contains(&code) {
                                if self.bytes.get(self.pos) != Some(&b'\\')
                                    || self.bytes.get(self.pos + 1) != Some(&b'u')
                                {
                                    return Err(uncertain());
                                }
                                self.pos += 2;
                                let low = self.parse_hex4()?;
                                if !(0xDC00..=0xDFFF).contains(&low) {
                                    return Err(uncertain());
                                }
                                let combined = 0x10000
                                    + ((u32::from(code - 0xD800) << 10) | u32::from(low - 0xDC00));
                                char::from_u32(combined).ok_or_else(uncertain)?
                            } else if (0xDC00..=0xDFFF).contains(&code) {
                                return Err(uncertain());
                            } else {
                                char::from_u32(u32::from(code)).ok_or_else(uncertain)?
                            };
                            out.push(ch);
                        }
                        _ => return Err(uncertain()),
                    }
                }
                0x00..=0x1f => return Err(uncertain()),
                0x20..=0x7f => out.push(char::from(b)),
                _ => {
                    let ch = self.input[self.pos - 1..]
                        .chars()
                        .next()
                        .ok_or_else(uncertain)?;
                    self.pos += ch.len_utf8() - 1;
                    out.push(ch);
                }
            }
        }
    }

    fn parse_bool(&mut self) -> Result<bool, PluginError> {
        self.skip_ws();
        if self.bytes[self.pos..].starts_with(b"true") {
            self.pos += 4;
            Ok(true)
        } else if self.bytes[self.pos..].starts_with(b"false") {
            self.pos += 5;
            Ok(false)
        } else {
            Err(uncertain())
        }
    }

    fn parse_u16_status(&mut self) -> Result<u16, PluginError> {
        self.skip_ws();
        let start = self.pos;
        while matches!(self.bytes.get(self.pos), Some(b'0'..=b'9')) {
            self.pos += 1;
        }
        let digits = &self.bytes[start..self.pos];
        if digits.is_empty() || (digits.len() > 1 && digits[0] == b'0') {
            return Err(uncertain());
        }
        if matches!(self.bytes.get(self.pos), Some(b'.' | b'e' | b'E')) {
            return Err(uncertain());
        }
        let s = std::str::from_utf8(digits).map_err(|_| uncertain())?;
        let status = s.parse::<u16>().map_err(|_| uncertain())?;
        if status > 999 {
            return Err(uncertain());
        }
        Ok(status)
    }

    fn skip_number(&mut self) -> Result<(), PluginError> {
        self.skip_ws();
        if self.bytes.get(self.pos) == Some(&b'-') {
            self.pos += 1;
        }
        let first = *self.bytes.get(self.pos).ok_or_else(uncertain)?;
        match first {
            b'0' => self.pos += 1,
            b'1'..=b'9' => {
                while matches!(self.bytes.get(self.pos), Some(b'0'..=b'9')) {
                    self.pos += 1;
                }
            }
            _ => return Err(uncertain()),
        }
        if self.bytes.get(self.pos) == Some(&b'.') {
            self.pos += 1;
            let frac_start = self.pos;
            while matches!(self.bytes.get(self.pos), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
            if self.pos == frac_start {
                return Err(uncertain());
            }
        }
        if matches!(self.bytes.get(self.pos), Some(b'e' | b'E')) {
            self.pos += 1;
            if matches!(self.bytes.get(self.pos), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            let exp_start = self.pos;
            while matches!(self.bytes.get(self.pos), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
            if self.pos == exp_start {
                return Err(uncertain());
            }
        }
        Ok(())
    }

    fn skip_value(&mut self, depth: usize) -> Result<(), PluginError> {
        if depth > MAX_BULK_JSON_DEPTH {
            return Err(uncertain());
        }
        match self.peek().ok_or_else(uncertain)? {
            b'"' => {
                let _ = self.parse_string()?;
                Ok(())
            }
            b'{' => {
                self.pos += 1;
                if self.peek() == Some(b'}') {
                    self.pos += 1;
                    return Ok(());
                }
                loop {
                    let _ = self.parse_string()?;
                    self.expect_byte(b':')?;
                    self.skip_value(depth + 1)?;
                    match self.peek().ok_or_else(uncertain)? {
                        b',' => self.pos += 1,
                        b'}' => {
                            self.pos += 1;
                            return Ok(());
                        }
                        _ => return Err(uncertain()),
                    }
                }
            }
            b'[' => {
                self.pos += 1;
                if self.peek() == Some(b']') {
                    self.pos += 1;
                    return Ok(());
                }
                loop {
                    self.skip_value(depth + 1)?;
                    match self.peek().ok_or_else(uncertain)? {
                        b',' => self.pos += 1,
                        b']' => {
                            self.pos += 1;
                            return Ok(());
                        }
                        _ => return Err(uncertain()),
                    }
                }
            }
            b't' | b'f' => {
                let _ = self.parse_bool()?;
                Ok(())
            }
            b'n' => {
                if self.bytes[self.pos..].starts_with(b"null") {
                    self.pos += 4;
                    Ok(())
                } else {
                    Err(uncertain())
                }
            }
            b'-' | b'0'..=b'9' => self.skip_number(),
            _ => Err(uncertain()),
        }
    }

    fn parse_item_status(
        &mut self,
        expected_action: &str,
        expected_index: &str,
        expected_id: &str,
    ) -> Result<u16, PluginError> {
        self.expect_byte(b'{')?;
        let action = self.parse_string()?;
        if action != expected_action {
            return Err(uncertain());
        }
        self.expect_byte(b':')?;
        self.expect_byte(b'{')?;
        let mut status: Option<u16> = None;
        let mut seen_index = false;
        let mut seen_id = false;
        if self.peek() == Some(b'}') {
            return Err(uncertain());
        }
        loop {
            let key = self.parse_string()?;
            self.expect_byte(b':')?;
            match key.as_str() {
                "status" => {
                    if status.is_some() {
                        return Err(uncertain());
                    }
                    status = Some(self.parse_u16_status()?);
                }
                "_index" => {
                    if seen_index {
                        return Err(uncertain());
                    }
                    seen_index = true;
                    if self.parse_string()? != expected_index {
                        return Err(uncertain());
                    }
                }
                "_id" => {
                    if seen_id {
                        return Err(uncertain());
                    }
                    seen_id = true;
                    if self.parse_string()? != expected_id {
                        return Err(uncertain());
                    }
                }
                _ => self.skip_value(3)?,
            }
            match self.peek().ok_or_else(uncertain)? {
                b',' => self.pos += 1,
                b'}' => {
                    self.pos += 1;
                    break;
                }
                _ => return Err(uncertain()),
            }
        }
        self.expect_byte(b'}')?;
        status.ok_or_else(uncertain)
    }
}

fn parse_es_bulk_statuses(
    body: &str,
    expected: &[(&'static str, String)],
    expected_index: &str,
) -> Result<u64, PluginError> {
    if body.trim().is_empty() {
        return Err(uncertain());
    }
    let mut cur = JsonCursor::new(body);
    cur.expect_byte(b'{')?;
    let mut has_errors: Option<bool> = None;
    let mut statuses: Option<Vec<u16>> = None;
    if cur.peek() == Some(b'}') {
        return Err(uncertain());
    }
    loop {
        let key = cur.parse_string()?;
        cur.expect_byte(b':')?;
        match key.as_str() {
            "errors" => {
                if has_errors.is_some() {
                    return Err(uncertain());
                }
                has_errors = Some(cur.parse_bool()?);
            }
            "items" => {
                if statuses.is_some() {
                    return Err(uncertain());
                }
                cur.expect_byte(b'[')?;
                let mut parsed = Vec::with_capacity(expected.len());
                if cur.peek() != Some(b']') {
                    loop {
                        let idx = parsed.len();
                        let (expected_action, expected_id) =
                            expected.get(idx).ok_or_else(uncertain)?;
                        let st =
                            cur.parse_item_status(expected_action, expected_index, expected_id)?;
                        parsed.push(st);
                        match cur.peek().ok_or_else(uncertain)? {
                            b',' => cur.pos += 1,
                            b']' => {
                                cur.pos += 1;
                                break;
                            }
                            _ => return Err(uncertain()),
                        }
                    }
                } else {
                    cur.pos += 1;
                }
                if parsed.len() != expected.len() {
                    return Err(uncertain());
                }
                statuses = Some(parsed);
            }
            _ => cur.skip_value(1)?,
        }
        match cur.peek().ok_or_else(uncertain)? {
            b',' => cur.pos += 1,
            b'}' => {
                cur.pos += 1;
                break;
            }
            _ => return Err(uncertain()),
        }
    }
    if cur.peek().is_some() {
        return Err(uncertain());
    }
    let statuses = statuses.ok_or_else(uncertain)?;
    let mut skipped = 0u64;
    let mut non_2xx = 0u64;
    for ((action, _), status) in expected.iter().zip(statuses) {
        match status {
            200..=299 => {}
            404 if *action == "delete" => {
                skipped = skipped.saturating_add(1);
            }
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
                return Err(uncertain());
            }
            _ => {
                return Err(PluginError::Persistence(PersistenceError::Refused {
                    status: format!("elasticsearch bulk item status {status}"),
                }));
            }
        }
    }
    if has_errors == Some(true) && non_2xx == 0 {
        return Err(PluginError::Persistence(PersistenceError::Refused {
            status: "elasticsearch bulk returned errors=true without item status".to_owned(),
        }));
    }
    if has_errors == Some(false) && non_2xx > 0 {
        return Err(uncertain());
    }
    Ok(skipped)
}

//! LanceDB / Lance columnar vector + native FTS `DerivedIndexPlugin`.
//!
//! - Two-table content-addressed schema:
//!   1. `object_chunks`: keyed by 32-byte BLAKE3 `object_id` (zero duplication
//!      and zero re-embedding across Branches, capped at `MAX_RESIDENT_CHUNKS`).
//!   2. `branch_refs`: per-`(branch, path)` commit-ordered version history so
//!      parent updates/tombstones past `fork_seq` never break child forks.
//! - Uses V2 reverse-padded manifests (`_versions/{u64::MAX - v:020}.manifest`)
//!   with conditional `If-None-Match: *` creation (`412` never overwrites,
//!   `408`/`5xx`/timeout returns `Uncertain`).
//! - Uses native inverted token postings (Tantivy deprecated in LanceDB).
//! - All object paths stay strictly inside `NamespaceSandbox` (`plugins/lancedb/<inst>/`).

use crate::plugin::cursor::{check_barrier, BranchForkMap, ReadBarrier};
use crate::plugin::sanitize::{format_f32_json, json_escape, FenceState};
use crate::plugin::taxonomy::{
    classify_write_status, BuiltinDatabaseKind, DataPlugin, DeltaOp, DeltaRecord,
    DerivedIndexPlugin, NamespaceSandbox, PluginError, PluginHealth, PluginManifest, PluginQuery,
    PluginQueryPage, PluginQueryRow, PluginRole, PluginWireExchange, WireRequest,
    MAX_PLUGIN_QUERY_ROWS, MAX_PLUGIN_WINDOW_BYTES,
};
use layerfs_content::object::hex::hex;
use layerfs_storage::port::{ExternalStoreId, PersistenceError};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Upper bound on distinct `object_chunks` held in memory by one driver.
pub const MAX_RESIDENT_CHUNKS: usize = 65_536;

/// Configuration for one LanceDB plugin instance.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LanceDbConfig {
    /// Plugin instance id (e.g. `"lancedb-main"`).
    pub plugin_id: String,
    /// Bound isolated prefix (`plugins/lancedb/<inst>/`).
    pub sandbox: NamespaceSandbox,
    /// Embedding model identifier tagged onto `object_chunks`.
    pub model_id: String,
    /// Optional fixed embedding vector dimension check (`0` = unchecked).
    pub vector_dim: usize,
}

type BranchRefHistory = Vec<(u64, Option<[u8; 32]>)>;
type ChunkRow = (String, Vec<f32>, BTreeSet<String>);

#[derive(Default)]
struct LanceState {
    fence: FenceState,
    manifest_version: u64,
    next_put_version: u64,
    apply_in_flight: bool,
    applied_seq: u64,
    object_chunks: BTreeMap<[u8; 32], ChunkRow>,
    branch_refs: BTreeMap<(String, String), BranchRefHistory>,
    forks: BranchForkMap,
    dedup_hits: u64,
}

struct ApplyInFlightGuard<'a> {
    state: &'a Mutex<LanceState>,
    armed: bool,
}

impl<'a> ApplyInFlightGuard<'a> {
    fn new(state: &'a Mutex<LanceState>) -> Self {
        Self { state, armed: true }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for ApplyInFlightGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            if let Ok(mut st) = self.state.lock() {
                st.apply_in_flight = false;
            }
        }
    }
}

/// LanceDB / Lance `DerivedIndexPlugin` driver.
pub struct LanceDbDriver {
    config: LanceDbConfig,
    transport: Arc<dyn PluginWireExchange>,
    state: Mutex<LanceState>,
}

impl LanceDbDriver {
    /// Creates a new LanceDB plugin driver over `transport`.
    pub fn new(config: LanceDbConfig, transport: Arc<dyn PluginWireExchange>) -> Self {
        Self {
            config,
            transport,
            state: Mutex::new(LanceState::default()),
        }
    }

    /// Formats the Lance V2 reverse-padded manifest path inside the sandbox.
    pub fn manifest_key(&self, version: u64) -> Result<String, PersistenceError> {
        let rev = u64::MAX - version;
        self.config
            .sandbox
            .resolve(&format!("_versions/{rev:020}.manifest"))
    }

    /// Number of delta upserts skipped because `object_chunks` already held
    /// that canonical BLAKE3 `object_id`.
    pub fn dedup_hits(&self) -> u64 {
        self.state.lock().map(|s| s.dedup_hits).unwrap_or(0)
    }

    /// Executes a fenced query under an explicit [`ReadBarrier`].
    pub fn query_fenced(
        &self,
        query: &PluginQuery,
        barrier: ReadBarrier,
        head_seq: u64,
    ) -> Result<PluginQueryPage, PluginError> {
        check_barrier(barrier, head_seq, || {
            self.state.lock().map(|s| s.applied_seq).unwrap_or(0)
        })?;
        self.query(query)
    }
}

impl DataPlugin for LanceDbDriver {
    fn manifest(&self) -> PluginManifest {
        PluginManifest {
            plugin_id: self.config.plugin_id.clone(),
            family: BuiltinDatabaseKind::LanceDb.family(),
            role: PluginRole::DerivedIndex,
            proto_version: 1,
            max_window_bytes: MAX_PLUGIN_WINDOW_BYTES,
            capabilities: vec![
                "apply_delta".to_owned(),
                "vector_ann".to_owned(),
                "native_fts".to_owned(),
                "v2_manifest_cas".to_owned(),
            ],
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
                "lancedb v{} objects={} dedup_hits={}",
                st.manifest_version,
                st.object_chunks.len(),
                st.dedup_hits
            ),
        })
    }

    fn shutdown(&self, _grace: Duration) -> Result<(), PluginError> {
        Ok(())
    }
}

impl DerivedIndexPlugin for LanceDbDriver {
    fn record_fork(
        &self,
        new_branch: &str,
        source_branch: &str,
        fork_seq: u64,
    ) -> Result<(), PluginError> {
        let mut st = self
            .state
            .lock()
            .map_err(|_| PersistenceError::BackendUnavailable)?;
        st.forks.record_fork(new_branch, source_branch, fork_seq)?;
        Ok(())
    }

    fn advance_generation(&self, new_generation: u64) -> Result<(), PluginError> {
        let mut st = self
            .state
            .lock()
            .map_err(|_| PersistenceError::BackendUnavailable)?;
        st.fence.advance_generation(new_generation)
    }

    fn apply_delta(&self, records: &[DeltaRecord], head_seq: u64) -> Result<u64, PluginError> {
        let mut batch_bytes = 0usize;
        for rec in records {
            if rec.commit_seq > head_seq {
                return Err(PluginError::Persistence(PersistenceError::Malformed));
            }
            if self.config.vector_dim > 0
                && rec.op == DeltaOp::Upsert
                && !rec.vector.is_empty()
                && rec.vector.len() != self.config.vector_dim
            {
                return Err(PluginError::Persistence(PersistenceError::Malformed));
            }
            for &v in &rec.vector {
                let _ = format_f32_json(v)?;
            }
            let text_len = rec.text.as_deref().map_or(0, str::len);
            let vec_bytes = rec
                .vector
                .len()
                .checked_mul(4)
                .ok_or(PersistenceError::Malformed)?;
            batch_bytes = batch_bytes
                .checked_add(rec.branch_id.len())
                .and_then(|n| n.checked_add(rec.path.len()))
                .and_then(|n| n.checked_add(text_len))
                .and_then(|n| n.checked_add(vec_bytes))
                .ok_or(PersistenceError::Malformed)?;
            if batch_bytes > MAX_PLUGIN_WINDOW_BYTES {
                return Err(PluginError::Persistence(PersistenceError::Malformed));
            }
        }
        let (store_id, generation, next_ver, manifest_body) = {
            let mut st = self
                .state
                .lock()
                .map_err(|_| PersistenceError::BackendUnavailable)?;
            let (store_id, generation) = st.fence.require_bound()?;
            if st.apply_in_flight {
                return Err(PluginError::Conflict(
                    "lancedb apply_delta already in flight".to_owned(),
                ));
            }
            if head_seq < st.applied_seq {
                return Err(PluginError::FenceMismatch(
                    "lancedb commit_seq regression refused".to_owned(),
                ));
            }
            let mut new_chunks = 0usize;
            let mut seen_new = BTreeSet::new();
            for rec in records {
                if rec.op == DeltaOp::Upsert
                    && !st.object_chunks.contains_key(&rec.object_id)
                    && seen_new.insert(rec.object_id)
                {
                    new_chunks += 1;
                }
            }
            if st.object_chunks.len().saturating_add(new_chunks) > MAX_RESIDENT_CHUNKS {
                return Err(PluginError::Persistence(PersistenceError::Refused {
                    status: "lancedb object_chunks resident limit reached".to_owned(),
                }));
            }
            let next_ver = st
                .next_put_version
                .max(st.manifest_version)
                .checked_add(1)
                .ok_or(PersistenceError::Malformed)?;
            let body = format!(
                "{{\"store_id\":\"{}\",\"generation\":{},\"commit_seq\":{},\"model\":\"{}\",\"records\":{}}}",
                hex(store_id.as_bytes()),
                generation,
                head_seq,
                json_escape(&self.config.model_id),
                records.len()
            );
            if body.len() > MAX_PLUGIN_WINDOW_BYTES {
                return Err(PluginError::Persistence(PersistenceError::Malformed));
            }
            // Reserve the monotonic manifest version before releasing the lock so
            // an Uncertain PUT that succeeded on S3 never livelocks retries on 412.
            st.next_put_version = next_ver;
            st.apply_in_flight = true;
            (store_id, generation, next_ver, body.into_bytes())
        };
        let mut in_flight = ApplyInFlightGuard::new(&self.state);
        // Coalesce same-batch duplicate `(branch_id, path, commit_seq)` using last-wins
        // semantics (e.g. unlink + recreate within one commit), matching QdrantDriver.
        let mut winning_idx: BTreeMap<(&str, &str, u64), usize> = BTreeMap::new();
        for (idx, rec) in records.iter().enumerate() {
            winning_idx.insert(
                (rec.branch_id.as_str(), rec.path.as_str(), rec.commit_seq),
                idx,
            );
        }
        let coalesced: Vec<&DeltaRecord> = records
            .iter()
            .enumerate()
            .filter(|(idx, rec)| {
                winning_idx.get(&(rec.branch_id.as_str(), rec.path.as_str(), rec.commit_seq))
                    == Some(idx)
            })
            .map(|(_, rec)| rec)
            .collect();
        let key = self.manifest_key(next_ver)?;
        self.config.sandbox.check_not_authoritative(&key)?;
        let req = WireRequest {
            method: "PUT".to_owned(),
            path: key,
            headers: vec![
                ("If-None-Match".to_owned(), "*".to_owned()),
                ("Content-Type".to_owned(), "application/json".to_owned()),
            ],
            body: manifest_body,
            deadline: None,
        };
        let resp = self.transport.exchange(&req)?;
        classify_write_status(resp.status, "lancedb manifest conditional put")?;
        let mut st = self
            .state
            .lock()
            .map_err(|_| PersistenceError::BackendUnavailable)?;
        // Never overwrite `st.fence` after exchange; require exact (store_id, generation).
        if st.fence.require_bound()? != (store_id, generation) {
            return Err(PluginError::FenceMismatch(
                "lancedb store_id or generation changed during manifest exchange".to_owned(),
            ));
        }
        let mut post_new = BTreeSet::new();
        for rec in &coalesced {
            if rec.op == DeltaOp::Upsert && !st.object_chunks.contains_key(&rec.object_id) {
                post_new.insert(rec.object_id);
            }
        }
        if st.object_chunks.len().saturating_add(post_new.len()) > MAX_RESIDENT_CHUNKS {
            return Err(PluginError::Persistence(PersistenceError::Refused {
                status: "lancedb object_chunks resident limit reached".to_owned(),
            }));
        }
        for rec in &coalesced {
            let ref_key = (rec.branch_id.clone(), rec.path.clone());
            let already_present = st.branch_refs.get(&ref_key).is_some_and(|hist| {
                let pos = hist.partition_point(|(s, _)| *s < rec.commit_seq);
                hist.get(pos).is_some_and(|(s, _)| *s == rec.commit_seq)
            });
            if already_present {
                continue;
            }
            match rec.op {
                DeltaOp::Upsert => {
                    let chunk_count = st.object_chunks.len();
                    match st.object_chunks.entry(rec.object_id) {
                        std::collections::btree_map::Entry::Occupied(_) => {
                            st.dedup_hits = st.dedup_hits.saturating_add(1);
                        }
                        std::collections::btree_map::Entry::Vacant(slot) => {
                            if chunk_count >= MAX_RESIDENT_CHUNKS {
                                continue;
                            }
                            let text = rec.text.clone().unwrap_or_default();
                            let tokens = tokenize(&text);
                            slot.insert((text, rec.vector.clone(), tokens));
                        }
                    }
                    let hist = st.branch_refs.entry(ref_key).or_default();
                    let pos = hist.partition_point(|(s, _)| *s < rec.commit_seq);
                    hist.insert(pos, (rec.commit_seq, Some(rec.object_id)));
                }
                DeltaOp::Tombstone => {
                    let hist = st.branch_refs.entry(ref_key).or_default();
                    let pos = hist.partition_point(|(s, _)| *s < rec.commit_seq);
                    hist.insert(pos, (rec.commit_seq, None));
                }
            }
        }
        st.manifest_version = st.manifest_version.max(next_ver);
        st.applied_seq = st.applied_seq.max(head_seq);
        st.apply_in_flight = false;
        in_flight.disarm();
        Ok(st.applied_seq)
    }

    fn query(&self, query: &PluginQuery) -> Result<PluginQueryPage, PluginError> {
        let branch = query
            .branch_id
            .as_deref()
            .filter(|b| !b.is_empty())
            .ok_or(PluginError::Persistence(PersistenceError::Malformed))?;
        for &v in &query.vector_query {
            let _ = format_f32_json(v)?;
        }
        let cursor = match query.cursor_token.as_deref() {
            Some(tok) => {
                let (score_str, key) = tok
                    .split_once(':')
                    .ok_or(PluginError::Persistence(PersistenceError::Malformed))?;
                let score = score_str
                    .parse::<i64>()
                    .map_err(|_| PluginError::Persistence(PersistenceError::Malformed))?;
                Some((score, key))
            }
            None => None,
        };
        let st = self
            .state
            .lock()
            .map_err(|_| PersistenceError::BackendUnavailable)?;
        let _ = st.fence.require_bound()?;
        if st.applied_seq < query.min_commit_seq {
            return Err(PluginError::Lagging {
                current_seq: st.applied_seq,
                target_seq: query.min_commit_seq,
            });
        }
        let limit = query.limit.clamp(1, MAX_PLUGIN_QUERY_ROWS);
        let q_tokens = query.text_query.as_deref().map(tokenize);
        let chain = st.forks.lineage(branch, st.applied_seq)?;
        let mut visible: BTreeMap<String, (u64, Option<[u8; 32]>)> = BTreeMap::new();
        for (anc_branch, max_seq) in chain.into_iter().rev() {
            for ((b, path), hist) in &st.branch_refs {
                if b == &anc_branch {
                    if let Some((seq, oid)) = hist.iter().rev().find(|(s, _)| *s <= max_seq) {
                        visible.insert(path.clone(), (*seq, *oid));
                    }
                }
            }
        }
        let mut scored = Vec::new();
        for (path, (seq, oid_opt)) in visible {
            let Some(oid) = oid_opt else { continue };
            let Some((text, vec_data, tokens)) = st.object_chunks.get(&oid) else {
                continue;
            };
            let mut score = 0.0f64;
            if let Some(ref qt) = q_tokens {
                if !qt.is_empty() && qt.is_disjoint(tokens) {
                    continue;
                }
                score += qt.intersection(tokens).count() as f64;
            }
            if !query.vector_query.is_empty() && query.vector_query.len() == vec_data.len() {
                score += cosine(&query.vector_query, vec_data);
            }
            let score_micros = (score * 1_000_000.0) as i64;
            let mut fields = BTreeMap::new();
            fields.insert("object_id".to_owned(), hex(&oid));
            fields.insert("model".to_owned(), self.config.model_id.clone());
            fields.insert("preview".to_owned(), text.chars().take(128).collect());
            scored.push(PluginQueryRow {
                key: path,
                score_micros,
                commit_seq: seq,
                fields,
            });
        }
        scored.sort_by(|a, b| b.score_micros.cmp(&a.score_micros).then(a.key.cmp(&b.key)));
        if let Some((cur_score, cur_key)) = cursor {
            scored.retain(|r| {
                r.score_micros < cur_score
                    || (r.score_micros == cur_score && r.key.as_str() > cur_key)
            });
        }
        let has_more = scored.len() > limit;
        scored.truncate(limit);
        let next_cursor = has_more
            .then(|| {
                scored
                    .last()
                    .map(|r| format!("{}:{}", r.score_micros, r.key))
            })
            .flatten();
        Ok(PluginQueryPage {
            rows: scored,
            next_cursor,
            applied_seq: st.applied_seq,
        })
    }
}

fn tokenize(text: &str) -> BTreeSet<String> {
    text.split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .filter(|s| !s.is_empty())
        .map(|s| s.to_ascii_lowercase())
        .collect()
}

fn cosine(a: &[f32], b: &[f32]) -> f64 {
    let (mut dot, mut na, mut nb) = (0.0f64, 0.0f64, 0.0f64);
    for (x, y) in a.iter().zip(b.iter()) {
        let (xf, yf) = (*x as f64, *y as f64);
        dot += xf * yf;
        na += xf * xf;
        nb += yf * yf;
    }
    if na == 0.0 || nb == 0.0 {
        0.0
    } else {
        dot / (na.sqrt() * nb.sqrt())
    }
}

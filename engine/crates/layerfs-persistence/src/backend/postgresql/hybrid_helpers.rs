//! Outbox types/methods and hardened PostgreSQL helpers shared by
//! `hybrid_schema.rs` and `hybrid_publish.rs`.

use super::hybrid_schema::PostgresHybridCatalog;
use super::session::connection::Connector;
use crate::backend::error::{
    POSTGRES_SCHEMA_2, POSTGRES_SCHEMA_3, POSTGRES_SCHEMA_4, POSTGRES_SCHEMA_5, POSTGRES_SCHEMA_6,
    POSTGRES_SCHEMA_7, POSTGRES_SCHEMA_8_INLINE,
};
use crate::PostgresSelection;
use layerfs_storage::location::PackDomain;
use layerfs_storage::policy;
use layerfs_storage::port::{ExternalPackKey, ExternalStoreId, PersistenceError};
use postgres::{Client, Transaction};

/// Hard cap on one `catalog_outbox.delta_payload` row (matches `hybrid_v9.sql`).
pub(super) const MAX_OUTBOX_PAYLOAD_BYTES: usize = 4 * 1024 * 1024;
/// Fixed advisory lock domain separating outbox serialization from Store locks.
const OUTBOX_LOCK_SEED: i64 = 52_509;
/// Write lock wait bound applied with `SET LOCAL lock_timeout`.
pub(super) const WRITE_LOCK_TIMEOUT_MS: u32 = 30_000;

/// One commit-ordered outbox row emitted for downstream database plugins.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CatalogOutboxEntry {
    /// Monotonic sequence allocated inside the committing transaction.
    pub commit_seq: u64,
    /// Catalog incarnation at commit time.
    pub catalog_generation: u64,
    /// PostgreSQL `xid8` transaction id used for contiguous visibility gating.
    pub tx_xid: u64,
    /// Operation kind (`1` = commit, `2` = fork, `3` = merge, `4` = compact).
    pub op_kind: i16,
    /// Target branch id bytes.
    pub branch_id: Vec<u8>,
    /// Resulting canonical root digest.
    pub root_id: [u8; 32],
    /// Optional parent root digest.
    pub parent_id: Option<[u8; 32]>,
    /// Bounded encoded delta payload.
    pub delta_payload: Vec<u8>,
}

impl PostgresHybridCatalog {
    /// Appends one commit-ordered outbox row in its own short transaction
    /// (crash-atomic fusion with `commit_branch` head movement belongs to the
    /// history layer above `PackCatalog`).
    ///
    /// Acquires a schema-scoped advisory xact lock before allocating `commit_seq`
    /// so sequence order strictly matches transaction commit order.
    pub fn append_outbox(
        &self,
        op_kind: i16,
        branch_id: &[u8],
        root_id: [u8; 32],
        parent_id: Option<[u8; 32]>,
        delta_payload: &[u8],
    ) -> Result<u64, PersistenceError> {
        if delta_payload.len() > MAX_OUTBOX_PAYLOAD_BYTES
            || !(1..=4).contains(&op_kind)
            || branch_id.is_empty()
            || branch_id.len() > 32
        {
            return Err(PersistenceError::Malformed);
        }
        let mut guard = self
            .client
            .lock()
            .map_err(|_| PersistenceError::BackendUnavailable)?;
        let mut tx = guard.transaction().map_err(map_pg_err)?;
        begin_write_tx(&mut tx, &self.schema)?;
        self.verify_fence_tx(&mut tx)?;
        tx.execute(
            "SELECT pg_advisory_xact_lock(hashtextextended($1, $2))",
            &[&self.schema, &OUTBOX_LOCK_SEED],
        )
        .map_err(map_pg_err)?;
        let gen = i64::try_from(
            *self
                .catalog_generation
                .lock()
                .unwrap_or_else(|e| e.into_inner()),
        )
        .map_err(|_| PersistenceError::Malformed)?;
        let parent_slice = parent_id.as_ref().map(|p| p.as_slice());
        let row = tx
            .query_one(
                &format!(
                    "INSERT INTO {}.catalog_outbox\
                     (catalog_generation,op_kind,branch_id,root_id,parent_id,delta_payload) \
                     VALUES($1,$2,$3,$4,$5,$6) RETURNING commit_seq",
                    self.schema
                ),
                &[
                    &gen,
                    &op_kind,
                    &branch_id,
                    &root_id.as_slice(),
                    &parent_slice,
                    &delta_payload,
                ],
            )
            .map_err(map_pg_err)?;
        let seq = u64::try_from(row.get::<_, i64>(0)).map_err(|_| PersistenceError::Malformed)?;
        tx.commit().map_err(map_pg_err)?;
        Ok(seq)
    }

    /// Reads contiguous outbox entries strictly after `after_seq`, stopping at
    /// the first row whose `tx_xid` is still in flight or whose sequence skips
    /// ahead, and capping total returned payload bytes to `MAX_OUTBOX_PAYLOAD_BYTES`.
    pub fn poll_outbox_contiguous(
        &self,
        after_seq: u64,
        limit: usize,
    ) -> Result<Vec<CatalogOutboxEntry>, PersistenceError> {
        let after = i64::try_from(after_seq).map_err(|_| PersistenceError::Malformed)?;
        let cap = i64::try_from(limit.min(policy::READ_OBJECT_LIMIT)).unwrap_or(1024);
        if cap == 0 {
            return Ok(Vec::new());
        }
        let mut guard = self
            .client
            .lock()
            .map_err(|_| PersistenceError::BackendUnavailable)?;
        let max_bytes = MAX_OUTBOX_PAYLOAD_BYTES as i64;
        let rows = guard
            .query(
                &format!(
                    "WITH w AS ( \
                     SELECT commit_seq, catalog_generation, tx_xid::text AS xid_text, op_kind, \
                            branch_id, root_id, parent_id, delta_payload, \
                            (tx_xid < pg_snapshot_xmin(pg_current_snapshot())) AS visible, \
                            row_number() OVER (ORDER BY commit_seq ASC) AS rn, \
                            sum(octet_length(delta_payload)) OVER ( \
                                ORDER BY commit_seq ASC ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW \
                            ) AS cum_bytes \
                     FROM {}.catalog_outbox \
                     WHERE commit_seq > $1 \
                     ORDER BY commit_seq ASC \
                     LIMIT $2 \
                     ) \
                     SELECT commit_seq, catalog_generation, xid_text, op_kind, \
                            branch_id, root_id, parent_id, delta_payload, visible \
                     FROM w \
                     WHERE rn = 1 OR cum_bytes <= $3 \
                     ORDER BY commit_seq ASC",
                    self.schema
                ),
                &[&after, &cap, &max_bytes],
            )
            .map_err(map_pg_err)?;
        let mut out = Vec::with_capacity(rows.len());
        let mut total_bytes = 0usize;
        for row in rows {
            let visible: bool = row.get(8);
            if !visible {
                break;
            }
            let payload: Vec<u8> = row.get(7);
            if !out.is_empty()
                && total_bytes.saturating_add(payload.len()) > MAX_OUTBOX_PAYLOAD_BYTES
            {
                break;
            }
            total_bytes = total_bytes.saturating_add(payload.len());
            let root_vec: Vec<u8> = row.get(5);
            let root_id: [u8; 32] = root_vec
                .try_into()
                .map_err(|_| PersistenceError::Malformed)?;
            let parent_vec: Option<Vec<u8>> = row.get(6);
            let parent_id = match parent_vec {
                Some(v) => Some(v.try_into().map_err(|_| PersistenceError::Malformed)?),
                None => None,
            };
            let xid_text: String = row.get(2);
            let tx_xid = xid_text
                .parse::<u64>()
                .map_err(|_| PersistenceError::Malformed)?;
            out.push(CatalogOutboxEntry {
                commit_seq: u64::try_from(row.get::<_, i64>(0))
                    .map_err(|_| PersistenceError::Malformed)?,
                catalog_generation: u64::try_from(row.get::<_, i64>(1))
                    .map_err(|_| PersistenceError::Malformed)?,
                tx_xid,
                op_kind: row.get(3),
                branch_id: row.get(4),
                root_id,
                parent_id,
                delta_payload: payload,
            });
        }
        Ok(out)
    }

    /// Locks `history_meta` (`FOR SHARE`, blocking non-key `catalog_incarnation`
    /// updates) and `store_policy` (`FOR KEY SHARE`, keeping `reserve` updates
    /// non-blocking) under `READ COMMITTED`.
    pub(super) fn verify_fence_tx(&self, tx: &mut Transaction<'_>) -> Result<(), PersistenceError> {
        self.verify_fence_tx_for(tx, None)
    }

    pub(super) fn verify_fence_tx_for(
        &self,
        tx: &mut Transaction<'_>,
        batch_generation: Option<u64>,
    ) -> Result<(), PersistenceError> {
        let expected_gen = i64::try_from(
            *self
                .catalog_generation
                .lock()
                .unwrap_or_else(|e| e.into_inner()),
        )
        .map_err(|_| PersistenceError::Malformed)?;
        if let Some(bg) = batch_generation {
            let batch_gen = i64::try_from(bg).map_err(|_| PersistenceError::Malformed)?;
            if batch_gen != expected_gen {
                return Err(PersistenceError::Refused {
                    status: "stale CatalogPublication preparation generation".to_owned(),
                });
            }
        }
        let row = tx
            .query_one(
                &format!(
                    "SELECT h.catalog_incarnation, p.storage_mode::bigint, p.blob_namespace, \
                     p.clone_guard, current_database()||'/'||(SELECT n.nspname \
                       FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n \
                       ON n.oid=c.relnamespace WHERE c.oid=p.tableoid) \
                     FROM {}.history_meta h JOIN {}.store_policy p ON p.id=1 \
                     WHERE h.id=1 FOR SHARE OF h FOR KEY SHARE OF p",
                    self.schema, self.schema
                ),
                &[],
            )
            .map_err(map_pg_err)?;
        let got_gen: i64 = row.get(0);
        let mode: i64 = row.get(1);
        let ns: String = row.get(2);
        let rec_guard: String = row.get(3);
        let act_guard: String = row.get(4);
        if got_gen != expected_gen
            || mode != 1
            || ns != self.blob_namespace
            || rec_guard != act_guard
        {
            return Err(PersistenceError::Refused {
                status: "stale Hybrid catalog fence (generation, mode, namespace or clone_guard)"
                    .to_owned(),
            });
        }
        Ok(())
    }
}

pub(super) fn connect_pg(url: &str, schema: &str) -> Result<Client, PersistenceError> {
    let connector = Connector::new(&PostgresSelection::new(url, schema), true)
        .map_err(PersistenceError::from)?;
    connector.connect().map_err(PersistenceError::from)
}

pub(super) fn begin_write_tx(
    tx: &mut Transaction<'_>,
    schema: &str,
) -> Result<(), PersistenceError> {
    tx.batch_execute(&format!(
        "SET LOCAL search_path TO {schema}; SET LOCAL synchronous_commit TO local; \
         SET LOCAL lock_timeout TO {WRITE_LOCK_TIMEOUT_MS}"
    ))
    .map_err(map_pg_err)
}

pub(super) fn map_pg_err(err: postgres::Error) -> PersistenceError {
    super::session::rows::error(&err).into()
}

pub(super) fn valid_schema_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    (1..=63).contains(&bytes.len())
        && (bytes[0].is_ascii_lowercase() || bytes[0] == b'_')
        && !name.starts_with("pg_")
        && name != "information_schema"
        && bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'_')
}

pub(super) fn normalize_and_validate_namespace(raw: &str) -> Result<String, PersistenceError> {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return Err(PersistenceError::Malformed);
    }
    let rest = trimmed.split_once("://").map(|(_, r)| r).unwrap_or(trimmed);
    if let Some((_, prefix)) = rest.split_once('/') {
        if !prefix.is_empty() {
            ExternalPackKey::validate_prefix(prefix)?;
        }
    }
    Ok(trimmed.to_owned())
}

pub(super) fn refuse_wrong_version(h_ver: i64, p_ver: i64) -> PersistenceError {
    let status = if h_ver != p_ver {
        format!("Hybrid schema version mismatch (history_meta={h_ver}, store_policy={p_ver})")
    } else {
        match h_ver {
            2 => POSTGRES_SCHEMA_2.to_owned(),
            3 => POSTGRES_SCHEMA_3.to_owned(),
            4 => POSTGRES_SCHEMA_4.to_owned(),
            5 => POSTGRES_SCHEMA_5.to_owned(),
            6 => POSTGRES_SCHEMA_6.to_owned(),
            7 => POSTGRES_SCHEMA_7.to_owned(),
            8 => POSTGRES_SCHEMA_8_INLINE.to_owned(),
            _ => format!("PostgreSQL Store schema version {h_ver} is not a Hybrid schema-9 Store"),
        }
    };
    PersistenceError::Refused { status }
}

pub(super) fn derive_store_id(
    namespace: &str,
    instance_hex: &str,
    clone_guard: &str,
) -> Result<ExternalStoreId, PersistenceError> {
    ExternalStoreId::for_namespace(&format!(
        "hybrid-pg-v9\0{namespace}\0{instance_hex}\0{clone_guard}"
    ))
}

pub(super) fn decode_domain(raw: i64) -> Result<PackDomain, PersistenceError> {
    match raw {
        0 => Ok(PackDomain::Metadata),
        1 => Ok(PackDomain::Payload),
        _ => Err(PersistenceError::Malformed),
    }
}

pub(super) const fn encode_domain(domain: PackDomain) -> i64 {
    match domain {
        PackDomain::Metadata => 0,
        PackDomain::Payload => 1,
    }
}

pub(super) fn live_definition(tx: &mut Transaction<'_>) -> Result<String, PersistenceError> {
    let rows = tx.query(super::schema::COLUMNS, &[]).map_err(map_pg_err)?;
    let mut text = String::new();
    for row in rows {
        for index in 0..4 {
            text.push_str(&row.get::<_, String>(index));
            text.push(if index == 3 { '\n' } else { ' ' });
        }
    }
    Ok(text)
}

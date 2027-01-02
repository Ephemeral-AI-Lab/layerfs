//! Hybrid PostgreSQL schema 9 (`#525`): keeps inline PostgreSQL at schema 8
//! (`store.sql` untouched) while storing `domain = 1` payload packs externally.
//!
//! - Uses `Connector`/`Settings` TLS, single-host refusal and connect timeout.
//! - Every write transaction sets `synchronous_commit = local`, `lock_timeout`
//!   and holds `FOR SHARE` on `history_meta` and `FOR KEY SHARE` on `store_policy`.
//! - Releases all PostgreSQL locks before external object-store I/O.
//! - Persists full `publish_rows.sql`, `object_delta_base`, `attempt_binding`,
//!   inactive retirement ledger (`DisabledRetirement`) and `catalog_outbox`.

pub use super::hybrid_helpers::CatalogOutboxEntry;
use super::hybrid_helpers::{
    begin_write_tx, connect_pg, decode_domain, derive_store_id, live_definition, map_pg_err,
    normalize_and_validate_namespace, refuse_wrong_version, valid_schema_name,
    WRITE_LOCK_TIMEOUT_MS,
};
use super::hybrid_publish::{
    prepare_inline_indices, read_inode_values, read_signatures, register_tx,
};
use super::schema::{ACQUISITION_SQL_TEXT, HYBRID_SCHEMA_VERSION, SCHEMA, TABLES};
use crate::upgrade::POSTGRESQL_HYBRID_SCHEMA_VERSION;
use layerfs_content::object::hex::hex;
use layerfs_content::object::ObjectRole;
use layerfs_content::ObjectId;
use layerfs_history::{CatalogId, HistoryCatalogConfig};
use layerfs_storage::location::{
    InodeValueRow, LocatedObject, ObjectLocation, PackDomain, PackInfo, SignatureRow,
};
use layerfs_storage::policy::{self, StoragePolicy};
use layerfs_storage::port::{
    AttemptBinding, AttemptState, CatalogFence, CatalogPackLocation, CatalogPublication,
    DisabledRetirement, ExternalPackKey, ExternalStoreId, ObjectKey, OperationLookup, PackCatalog,
    PackPlacement, PersistedPack, PersistenceError, Published, Reserve, Reserved,
    WholePackReclamationEstimate,
};
use postgres::Client;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

/// DDL text appended to `SCHEMA + ACQUISITION` when creating a schema-9 Hybrid Store.
pub(crate) const HYBRID_V9_DDL: &str = include_str!("../../../sql/postgresql/schema/hybrid_v9.sql");

/// Extra tables added by Hybrid schema 9 on top of inline schema 8 + acquisition.
const HYBRID_EXTRA_TABLES: [&str; 5] = [
    "attempt_binding",
    "catalog_outbox",
    "gc_blob_retirement_batch",
    "gc_blob_retirement_item",
    "object_delta_base",
];
const ACQUISITION_TABLES: [&str; 3] = ["init_entry", "init_host_file", "init_operation"];

/// Complete creation DDL for a Hybrid PostgreSQL schema-9 catalog.
pub fn hybrid_v9_source() -> String {
    format!("{SCHEMA}{ACQUISITION_SQL_TEXT}{HYBRID_V9_DDL}")
}

/// Validated, immutable configuration for a Hybrid PostgreSQL schema-9 catalog.
#[derive(Clone, Eq, PartialEq)]
pub struct HybridPostgresConfig {
    url: String,
    schema: String,
    blob_namespace: String,
    blob_retention_seconds: i64,
}

impl std::fmt::Debug for HybridPostgresConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HybridPostgresConfig")
            .field("url", &"<redacted>")
            .field("schema", &self.schema)
            .field("blob_namespace", &self.blob_namespace)
            .field("blob_retention_seconds", &self.blob_retention_seconds)
            .finish()
    }
}

impl HybridPostgresConfig {
    /// Builds a validated Hybrid schema-9 configuration (normalizing trailing `/`
    /// and validating the namespace prefix with [`ExternalPackKey::validate_prefix`]).
    pub fn new(
        url: impl Into<String>,
        schema: impl Into<String>,
        blob_namespace: impl Into<String>,
        blob_retention_seconds: i64,
    ) -> Result<Self, PersistenceError> {
        let schema = schema.into();
        let blob_namespace = normalize_and_validate_namespace(&blob_namespace.into())?;
        if !valid_schema_name(&schema) || blob_retention_seconds < -1 {
            return Err(PersistenceError::Malformed);
        }
        Ok(Self {
            url: url.into(),
            schema,
            blob_namespace,
            blob_retention_seconds,
        })
    }

    /// Validated PostgreSQL schema name.
    pub fn schema(&self) -> &str {
        &self.schema
    }

    /// Normalized external namespace URI/prefix.
    pub fn blob_namespace(&self) -> &str {
        &self.blob_namespace
    }

    /// Retention horizon in seconds (`-1` = retain indefinitely).
    pub const fn blob_retention_seconds(&self) -> i64 {
        self.blob_retention_seconds
    }
}

/// Live PostgreSQL schema-9 Hybrid catalog implementing [`PackCatalog`].
///
/// Every method acquires `client`, executes one short transaction (releasing
/// all PostgreSQL locks before returning), and never holds a DB transaction
/// across external object-store I/O.
pub struct PostgresHybridCatalog {
    pub(super) client: Mutex<Client>,
    pub(super) schema: String,
    pub(super) blob_namespace: String,
    instance_hex: String,
    store_id: ExternalStoreId,
    pub(super) catalog_generation: Mutex<u64>,
    retirement: DisabledRetirement,
}

impl PostgresHybridCatalog {
    /// Creates a new Hybrid PostgreSQL schema-9 catalog, refusing existing
    /// schemas or invalid configuration.
    pub fn create(
        config: &HybridPostgresConfig,
        policy: StoragePolicy,
        history: &HistoryCatalogConfig,
    ) -> Result<Self, PersistenceError> {
        if !valid_schema_name(&config.schema) || config.blob_retention_seconds < -1 {
            return Err(PersistenceError::Malformed);
        }
        let ns = normalize_and_validate_namespace(&config.blob_namespace)?;
        let policy = policy
            .validated()
            .map_err(|_| PersistenceError::Malformed)?;
        history.check().map_err(|_| PersistenceError::Malformed)?;
        let catalog_id =
            CatalogId::derive(&history.binding_key).map_err(|_| PersistenceError::Malformed)?;
        let mut client = connect_pg(&config.url, &config.schema)?;
        let s = &config.schema;
        let exists = client
            .query_one(
                "SELECT EXISTS(SELECT 1 FROM pg_catalog.pg_namespace WHERE nspname = $1)",
                &[s],
            )
            .map_err(map_pg_err)?;
        if exists.get::<_, bool>(0) {
            return Err(PersistenceError::Refused {
                status: format!("schema {s} already exists"),
            });
        }
        let ddl = hybrid_v9_source();
        let mut tx = client.transaction().map_err(map_pg_err)?;
        tx.batch_execute(&format!(
            "CREATE SCHEMA {s}; SET LOCAL search_path TO {s}; \
             SET LOCAL synchronous_commit TO local; \
             SET LOCAL lock_timeout TO {WRITE_LOCK_TIMEOUT_MS}; {ddl}"
        ))
        .map_err(map_pg_err)?;
        tx.execute(
            "INSERT INTO store_policy(id,schema_version,format_profile,small_file_threshold_bytes,\
             whole_file_delta_max_depth,chunk_delta_max_depth,metadata_delta_max_depth,\
             trace_salt,blob_namespace,blob_retention_seconds) \
             VALUES(1,$1,$2,$3,$4,$5,$6,\
             decode(md5(random()::text||clock_timestamp()::text)||md5(clock_timestamp()::text||random()::text),'hex'),\
             $7,$8)",
            &[
                &POSTGRESQL_HYBRID_SCHEMA_VERSION,
                &i64::from(policy.format_profile()),
                &(policy.small_file_threshold_bytes() as i64),
                &i64::from(policy.whole_file_delta_max_depth()),
                &i64::from(policy.chunk_delta_max_depth()),
                &i64::from(policy.metadata_delta_max_depth()),
                &ns,
                &config.blob_retention_seconds,
            ],
        )
        .map_err(map_pg_err)?;
        let def = live_definition(&mut tx)?;
        tx.execute(
            "INSERT INTO history_meta(id,catalog_id,catalog_incarnation,binding_key,\
             identity_format,schema_version,schema_source,schema_definition) \
             VALUES(1,$1,$2,$3,3,$4,$5,$6)",
            &[
                &catalog_id.as_slice(),
                &i64::try_from(history.incarnation).map_err(|_| PersistenceError::Malformed)?,
                &history.binding_key,
                &POSTGRESQL_HYBRID_SCHEMA_VERSION,
                &ddl,
                &def,
            ],
        )
        .map_err(map_pg_err)?;
        let row = tx
            .query_one(
                "SELECT store_instance_id, clone_guard FROM store_policy WHERE id = 1",
                &[],
            )
            .map_err(map_pg_err)?;
        let instance_bytes: Vec<u8> = row.get(0);
        let clone_guard: String = row.get(1);
        let instance_hex = hex(&instance_bytes);
        tx.commit().map_err(map_pg_err)?;
        let store_id = derive_store_id(&ns, &instance_hex, &clone_guard)?;
        Ok(Self {
            client: Mutex::new(client),
            schema: s.clone(),
            blob_namespace: ns,
            instance_hex,
            store_id,
            catalog_generation: Mutex::new(history.incarnation),
            retirement: DisabledRetirement,
        })
    }

    /// Opens an existing Hybrid schema-9 catalog without checking `binding_key`.
    pub fn open(config: &HybridPostgresConfig) -> Result<Self, PersistenceError> {
        Self::open_checked(config, None)
    }

    /// Opens an existing Hybrid schema-9 catalog, verifying schema versions
    /// (safe under `bytea_output = 'escape'`), exact 35-table layout,
    /// `schema_source`/`schema_definition`, `catalog_id`, optional
    /// `expected_binding`, `storage_mode = 1`, `blob_namespace`, and
    /// `clone_guard`.
    pub fn open_checked(
        config: &HybridPostgresConfig,
        expected_binding: Option<&[u8]>,
    ) -> Result<Self, PersistenceError> {
        if !valid_schema_name(&config.schema) || config.blob_retention_seconds < -1 {
            return Err(PersistenceError::Malformed);
        }
        let expected_ns = normalize_and_validate_namespace(&config.blob_namespace)?;
        let mut client = connect_pg(&config.url, &config.schema)?;
        let s = &config.schema;
        let mut tx = client.transaction().map_err(map_pg_err)?;
        tx.batch_execute(&format!(
            "SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY; \
             SET LOCAL search_path TO {s}; SET LOCAL lock_timeout TO {WRITE_LOCK_TIMEOUT_MS}"
        ))
        .map_err(map_pg_err)?;
        let ver_row = tx
            .query_one(
                &format!(
                    "SELECT h.schema_version, p.schema_version \
                     FROM {s}.history_meta h JOIN {s}.store_policy p ON p.id = 1 WHERE h.id = 1"
                ),
                &[],
            )
            .map_err(map_pg_err)?;
        let h_ver: i64 = ver_row.get(0);
        let p_ver: i64 = ver_row.get(1);
        if h_ver != HYBRID_SCHEMA_VERSION || p_ver != HYBRID_SCHEMA_VERSION {
            return Err(refuse_wrong_version(h_ver, p_ver));
        }

        // Verify exact 35-table schema layout.
        let tbl_rows = tx
            .query(super::schema::TABLE_NAMES, &[])
            .map_err(map_pg_err)?;
        let actual: Vec<String> = tbl_rows.iter().map(|r| r.get(0)).collect();
        let mut expected_tables = [
            TABLES.as_slice(),
            ACQUISITION_TABLES.as_slice(),
            HYBRID_EXTRA_TABLES.as_slice(),
        ]
        .concat();
        expected_tables.sort_unstable();
        if actual != expected_tables {
            return Err(PersistenceError::Refused {
                status: "Hybrid schema-9 table set mismatch".to_owned(),
            });
        }

        let live_def = live_definition(&mut tx)?;
        let row = tx
            .query_one(
                &format!(
                    "SELECT h.catalog_id, h.catalog_incarnation, h.binding_key, h.identity_format, \
                     h.schema_source, h.schema_definition, p.storage_mode::bigint, \
                     p.blob_namespace, encode(p.store_instance_id, 'hex'), p.clone_guard, \
                     current_database()||'/'||(SELECT n.nspname FROM pg_catalog.pg_class c \
                       JOIN pg_catalog.pg_namespace n ON n.oid=c.relnamespace \
                       WHERE c.oid=p.tableoid) \
                     FROM {s}.history_meta h JOIN {s}.store_policy p ON p.id = 1 WHERE h.id = 1"
                ),
                &[],
            )
            .map_err(map_pg_err)?;
        let recorded_cid: Vec<u8> = row.get(0);
        let generation =
            u64::try_from(row.get::<_, i64>(1)).map_err(|_| PersistenceError::Malformed)?;
        let binding_key: Vec<u8> = row.get(2);
        let identity_format: i64 = row.get(3);
        let rec_source: String = row.get(4);
        let rec_def: String = row.get(5);
        let storage_mode: i64 = row.get(6);
        let ns: String = row.get(7);
        let instance_hex: String = row.get(8);
        let recorded_guard: String = row.get(9);
        let actual_guard: String = row.get(10);
        tx.commit().map_err(map_pg_err)?;

        let derived = CatalogId::derive(&binding_key).map_err(|_| PersistenceError::Malformed)?;
        if generation == 0
            || identity_format != 3
            || recorded_cid != derived.as_slice()
            || expected_binding.is_some_and(|b| b != binding_key.as_slice())
            || rec_source != hybrid_v9_source()
            || rec_def != live_def
            || storage_mode != 1
            || ns != expected_ns
            || recorded_guard != actual_guard
        {
            return Err(PersistenceError::Refused {
                status: "Hybrid schema-9 integrity, binding, namespace or clone_guard mismatch"
                    .to_owned(),
            });
        }
        let instance_hex = instance_hex.to_ascii_lowercase();
        let store_id = derive_store_id(&ns, &instance_hex, &recorded_guard)?;
        Ok(Self {
            client: Mutex::new(client),
            schema: s.clone(),
            blob_namespace: ns,
            instance_hex,
            store_id,
            catalog_generation: Mutex::new(generation),
            retirement: DisabledRetirement,
        })
    }

    /// Lowercase 32-hex instance identifier bound to this Store.
    pub fn instance_hex(&self) -> &str {
        &self.instance_hex
    }

    /// Bound schema name.
    pub fn schema(&self) -> &str {
        &self.schema
    }

    /// Current cached catalog fence.
    pub fn fence(&self) -> CatalogFence {
        let gen = *self
            .catalog_generation
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        CatalogFence {
            catalog_generation: gen,
            external_store_id: Some(self.store_id),
        }
    }

    /// Returns the hard-disabled retirement handle proving external deletion is off.
    pub fn retirement(&self) -> &DisabledRetirement {
        &self.retirement
    }

    fn key_prefix(&self) -> &str {
        let rest = self
            .blob_namespace
            .split_once("://")
            .map(|(_, r)| r)
            .unwrap_or(&self.blob_namespace);
        match rest.split_once('/') {
            Some((_, prefix)) => prefix,
            None => "",
        }
    }
}

impl PackCatalog for PostgresHybridCatalog {
    fn external_store_id(&self) -> Option<ExternalStoreId> {
        Some(self.store_id)
    }

    fn catalog_generation(&self) -> Option<u64> {
        Some(
            *self
                .catalog_generation
                .lock()
                .unwrap_or_else(|e| e.into_inner()),
        )
    }

    fn placement(&self, info: PackInfo) -> PackPlacement {
        match info.domain {
            PackDomain::Metadata => PackPlacement::Inline,
            PackDomain::Payload => PackPlacement::External,
        }
    }

    fn policy(&self) -> Result<StoragePolicy, PersistenceError> {
        let mut guard = self
            .client
            .lock()
            .map_err(|_| PersistenceError::BackendUnavailable)?;
        let row = guard
            .query_one(
                &format!(
                    "SELECT format_profile, small_file_threshold_bytes, \
                     whole_file_delta_max_depth, chunk_delta_max_depth, metadata_delta_max_depth \
                     FROM {}.store_policy WHERE id = 1",
                    self.schema
                ),
                &[],
            )
            .map_err(map_pg_err)?;
        let b = |i| u8::try_from(row.get::<_, i64>(i)).map_err(|_| PersistenceError::Malformed);
        let thr = u64::try_from(row.get::<_, i64>(1)).map_err(|_| PersistenceError::Malformed)?;
        StoragePolicy::new(b(0)?, thr, b(2)?, b(3)?)
            .with_metadata_depth(b(4)?)
            .validated()
            .map_err(|_| PersistenceError::Malformed)
    }

    fn locate(
        &self,
        ids: &[ObjectId],
        out: &mut Vec<LocatedObject>,
    ) -> Result<(), PersistenceError> {
        out.clear();
        if ids.is_empty() {
            return Ok(());
        }
        if ids.len() > policy::READ_OBJECT_LIMIT {
            return Err(PersistenceError::Malformed);
        }
        let raw_ids: Vec<&[u8]> = ids.iter().map(|id| id.as_bytes().as_slice()).collect();
        let mut guard = self
            .client
            .lock()
            .map_err(|_| PersistenceError::BackendUnavailable)?;
        let rows = guard
            .query(
                &format!(
                    "SELECT o.object_id, o.pack_id, p.domain, p.digest, p.length, \
                     o.canonical_length, o.role, o.group_number, o.record_number \
                     FROM {}.object_location o JOIN {}.pack p ON p.pack_id = o.pack_id \
                     WHERE o.object_id = ANY($1)",
                    self.schema, self.schema
                ),
                &[&raw_ids],
            )
            .map_err(map_pg_err)?;
        let mut local = Vec::with_capacity(rows.len());
        for row in rows {
            let oid: [u8; 32] = row
                .get::<_, Vec<u8>>(0)
                .try_into()
                .map_err(|_| PersistenceError::Malformed)?;
            let digest: [u8; 32] = row
                .get::<_, Vec<u8>>(3)
                .try_into()
                .map_err(|_| PersistenceError::Malformed)?;
            let domain = decode_domain(row.get(2))?;
            let length =
                usize::try_from(row.get::<_, i64>(4)).map_err(|_| PersistenceError::Malformed)?;
            let canonical_length =
                usize::try_from(row.get::<_, i32>(5)).map_err(|_| PersistenceError::Malformed)?;
            let role = ObjectRole::from_code(
                u8::try_from(row.get::<_, i16>(6)).map_err(|_| PersistenceError::Malformed)?,
            )
            .map_err(|_| PersistenceError::Malformed)?;
            local.push(LocatedObject {
                location: ObjectLocation {
                    object_id: ObjectId::from_bytes(&oid)
                        .map_err(|_| PersistenceError::Malformed)?,
                    pack_id: row.get(1),
                    canonical_length,
                    role,
                    group_number: usize::try_from(row.get::<_, i16>(7))
                        .map_err(|_| PersistenceError::Malformed)?,
                    record_number: usize::try_from(row.get::<_, i16>(8))
                        .map_err(|_| PersistenceError::Malformed)?,
                    base: None,
                },
                pack: PackInfo {
                    pack_id: row.get(1),
                    domain,
                    key: ObjectKey::from_bytes(digest),
                    length,
                },
            });
        }
        *out = local;
        Ok(())
    }

    fn locate_packs(
        &self,
        ids: &[i64],
        out: &mut Vec<(i64, CatalogPackLocation)>,
    ) -> Result<(), PersistenceError> {
        out.clear();
        if ids.is_empty() {
            return Ok(());
        }
        if ids.len() > policy::READ_OBJECT_LIMIT || ids.iter().any(|id| *id <= 0) {
            return Err(PersistenceError::Malformed);
        }
        let mut guard = self
            .client
            .lock()
            .map_err(|_| PersistenceError::BackendUnavailable)?;
        let rows = guard
            .query(
                &format!(
                    "SELECT pack_id, domain, digest, length, external_key, directory, record_index \
                     FROM {}.pack WHERE pack_id = ANY($1) ORDER BY pack_id",
                    self.schema
                ),
                &[&ids],
            )
            .map_err(map_pg_err)?;
        let mut local = Vec::with_capacity(rows.len());
        for row in rows {
            let pack_id: i64 = row.get(0);
            let domain = decode_domain(row.get(1))?;
            let digest: [u8; 32] = row
                .get::<_, Vec<u8>>(2)
                .try_into()
                .map_err(|_| PersistenceError::Malformed)?;
            let length =
                usize::try_from(row.get::<_, i64>(3)).map_err(|_| PersistenceError::Malformed)?;
            let info = PackInfo {
                pack_id,
                domain,
                key: ObjectKey::from_bytes(digest),
                length,
            };
            let ext_key: Option<String> = row.get(4);
            let dir_bytes: Vec<u8> = row.get(5);
            let rec_idx: Option<Vec<u8>> = row.get(6);
            let loc = match (domain, ext_key, rec_idx) {
                (PackDomain::Metadata, None, Some(_)) => CatalogPackLocation::Inline { info },
                (PackDomain::Payload, Some(k), Some(r)) => CatalogPackLocation::External {
                    info,
                    key: ExternalPackKey::new(k)?,
                    directory: Some(Arc::<[u8]>::from(dir_bytes)),
                    record_index: Some(Arc::<[u8]>::from(r)),
                },
                _ => return Err(PersistenceError::Malformed),
            };
            local.push((pack_id, loc));
        }
        *out = local;
        Ok(())
    }

    fn read_inline_packs(
        &self,
        ids: &[i64],
        out: &mut Vec<PersistedPack>,
    ) -> Result<(), PersistenceError> {
        out.clear();
        if ids.is_empty() {
            return Ok(());
        }
        if ids.len() > policy::READ_OBJECT_LIMIT || ids.iter().any(|id| *id <= 0) {
            return Err(PersistenceError::Malformed);
        }
        let unique: Vec<i64> = ids
            .iter()
            .copied()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let mut guard = self
            .client
            .lock()
            .map_err(|_| PersistenceError::BackendUnavailable)?;
        // Pre-check lengths before pulling inline pack bodies over the wire.
        let len_rows = guard
            .query(
                &format!(
                    "SELECT pack_id, length FROM {}.pack WHERE pack_id = ANY($1) AND body IS NOT NULL",
                    self.schema
                ),
                &[&unique],
            )
            .map_err(map_pg_err)?;
        if len_rows.len() != unique.len() {
            return Err(PersistenceError::Missing);
        }
        let mut lengths: BTreeMap<i64, usize> = BTreeMap::new();
        for row in len_rows {
            let pid: i64 = row.get(0);
            let len =
                usize::try_from(row.get::<_, i64>(1)).map_err(|_| PersistenceError::Malformed)?;
            lengths.insert(pid, len);
        }
        let mut total = 0usize;
        for id in ids {
            let len = *lengths.get(id).ok_or(PersistenceError::Missing)?;
            if ids.len() == 1 {
                if len > policy::SINGLETON_PACK_LIMIT {
                    return Err(PersistenceError::Refused {
                        status: "Capacity".to_owned(),
                    });
                }
            } else {
                total = total
                    .checked_add(len)
                    .filter(|s| *s <= policy::DEPENDENCY_PACK_CACHE_BYTES)
                    .ok_or_else(|| PersistenceError::Refused {
                        status: "Capacity".to_owned(),
                    })?;
            }
        }
        let rows = guard
            .query(
                &format!(
                    "SELECT pack_id, domain, digest, length, body \
                     FROM {}.pack WHERE pack_id = ANY($1) AND body IS NOT NULL",
                    self.schema
                ),
                &[&unique],
            )
            .map_err(map_pg_err)?;
        let mut by_id: BTreeMap<i64, PersistedPack> = BTreeMap::new();
        for row in rows {
            let pid: i64 = row.get(0);
            let digest: [u8; 32] = row
                .get::<_, Vec<u8>>(2)
                .try_into()
                .map_err(|_| PersistenceError::Malformed)?;
            let info = PackInfo {
                pack_id: pid,
                domain: decode_domain(row.get(1))?,
                key: ObjectKey::from_bytes(digest),
                length: usize::try_from(row.get::<_, i64>(3))
                    .map_err(|_| PersistenceError::Malformed)?,
            };
            let body: Vec<u8> = row.get(4);
            by_id.insert(pid, PersistedPack::authenticate(info, body)?);
        }
        let mut local = Vec::with_capacity(ids.len());
        for id in ids {
            let pack = by_id.get(id).ok_or(PersistenceError::Missing)?;
            local.push(pack.clone());
        }
        *out = local;
        Ok(())
    }

    fn inode_values(
        &self,
        ordinals: &[u32],
        out: &mut Vec<InodeValueRow>,
    ) -> Result<(), PersistenceError> {
        out.clear();
        let mut guard = self
            .client
            .lock()
            .map_err(|_| PersistenceError::BackendUnavailable)?;
        let mut tx = guard.transaction().map_err(map_pg_err)?;
        tx.batch_execute(&format!(
            "SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY; \
             SET LOCAL search_path TO {}",
            self.schema
        ))
        .map_err(map_pg_err)?;
        read_inode_values(&mut tx, &self.schema, ordinals, out)
    }

    fn signatures(&self, out: &mut Vec<SignatureRow>) -> Result<(), PersistenceError> {
        out.clear();
        let mut guard = self
            .client
            .lock()
            .map_err(|_| PersistenceError::BackendUnavailable)?;
        let mut tx = guard.transaction().map_err(map_pg_err)?;
        tx.batch_execute(&format!(
            "SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY; \
             SET LOCAL search_path TO {}",
            self.schema
        ))
        .map_err(map_pg_err)?;
        read_signatures(&mut tx, &self.schema, out)
    }

    fn reserve(&self, request: Reserve) -> Result<Reserved, PersistenceError> {
        let packs = i64::try_from(request.packs).map_err(|_| PersistenceError::Malformed)?;
        let ordinals = i64::try_from(request.ordinals)
            .ok()
            .filter(|_| request.ordinals <= u32::MAX as usize)
            .ok_or(PersistenceError::Malformed)?;
        let mut guard = self
            .client
            .lock()
            .map_err(|_| PersistenceError::BackendUnavailable)?;
        let mut tx = guard.transaction().map_err(map_pg_err)?;
        begin_write_tx(&mut tx, &self.schema)?;
        self.verify_fence_tx(&mut tx)?;
        let row = tx
            .query_one(
                &format!(
                    "UPDATE {}.store_policy SET \
                     next_pack_id = next_pack_id + $1, \
                     next_ordinal = next_ordinal + $2 \
                     WHERE id = 1 \
                     RETURNING next_pack_id - $1, next_ordinal - $2",
                    self.schema
                ),
                &[&packs, &ordinals],
            )
            .map_err(map_pg_err)?;
        let first_pack_id: i64 = row.get(0);
        let first_ordinal =
            u32::try_from(row.get::<_, i64>(1)).map_err(|_| PersistenceError::Malformed)?;
        tx.commit().map_err(map_pg_err)?;
        Ok(Reserved {
            first_pack_id,
            first_ordinal,
        })
    }

    // Standalone short tx; fusion with `commit_branch` is tracked under #525.
    fn register(&self, batch: &CatalogPublication) -> Result<Published, PersistenceError> {
        let batch_gen = batch
            .catalog_generation()
            .ok_or_else(|| PersistenceError::Refused {
                status: "CatalogPublication missing preparation catalog_generation".to_owned(),
            })?;
        let inline_indices =
            prepare_inline_indices(batch, self.publication_bytes(), self.store_id)?;
        let mut guard = self
            .client
            .lock()
            .map_err(|_| PersistenceError::BackendUnavailable)?;
        let mut tx = guard.transaction().map_err(map_pg_err)?;
        begin_write_tx(&mut tx, &self.schema)?;
        self.verify_fence_tx_for(&mut tx, Some(batch_gen))?;
        let published = register_tx(
            &mut tx,
            &self.schema,
            self.key_prefix(),
            &self.instance_hex,
            batch,
            &inline_indices,
        )?;
        tx.commit().map_err(map_pg_err)?;
        Ok(published)
    }

    // Standalone short tx; fusion with `commit_branch` is tracked under #525.
    fn bind_attempt(&self, binding: &AttemptBinding) -> Result<(), PersistenceError> {
        if binding.target.is_empty() || binding.target.len() > 255 {
            return Err(PersistenceError::Malformed);
        }
        let (state_code, commit_seq): (i16, Option<i64>) = match binding.state {
            AttemptState::Bound => (0, None),
            AttemptState::Committed { commit_seq } => (
                1,
                Some(i64::try_from(commit_seq).map_err(|_| PersistenceError::Malformed)?),
            ),
            AttemptState::Aborted => (2, None),
        };
        let mut guard = self
            .client
            .lock()
            .map_err(|_| PersistenceError::BackendUnavailable)?;
        let mut tx = guard.transaction().map_err(map_pg_err)?;
        begin_write_tx(&mut tx, &self.schema)?;
        self.verify_fence_tx(&mut tx)?;
        let existing = tx
            .query_opt(
                &format!(
                    "SELECT attempt_id, content_digest, target, state, commit_seq, \
                     (expires_at IS NOT NULL AND expires_at < now()) \
                     FROM {}.attempt_binding WHERE operation_id = $1 FOR UPDATE",
                    self.schema
                ),
                &[&binding.operation_id.as_slice()],
            )
            .map_err(map_pg_err)?;
        if let Some(row) = existing {
            let aid: Vec<u8> = row.get(0);
            let dig: Vec<u8> = row.get(1);
            let tgt: String = row.get(2);
            let prev_state: i16 = row.get(3);
            let prev_seq: Option<i64> = row.get(4);
            let expired: bool = row.get(5);
            if expired
                || aid != binding.attempt_id
                || dig != binding.content_digest
                || tgt != binding.target
            {
                return Err(PersistenceError::Malformed);
            }
            // Enforce monotonic finality: only Bound -> any; identical final state is idempotent.
            match (prev_state, state_code, prev_seq == commit_seq) {
                (0, _, _) | (1, 1, true) | (2, 2, true) => {}
                _ => return Err(PersistenceError::Malformed),
            }
            if prev_state == 0 && state_code != 0 {
                tx.execute(
                    &format!(
                        "UPDATE {}.attempt_binding SET state = $2, commit_seq = $3 \
                         WHERE operation_id = $1",
                        self.schema
                    ),
                    &[&binding.operation_id.as_slice(), &state_code, &commit_seq],
                )
                .map_err(map_pg_err)?;
            }
        } else {
            tx.execute(
                &format!(
                    "INSERT INTO {}.attempt_binding\
                     (operation_id,attempt_id,content_digest,target,state,commit_seq) \
                     VALUES($1,$2,$3,$4,$5,$6)",
                    self.schema
                ),
                &[
                    &binding.operation_id.as_slice(),
                    &binding.attempt_id.as_slice(),
                    &binding.content_digest.as_slice(),
                    &binding.target,
                    &state_code,
                    &commit_seq,
                ],
            )
            .map_err(map_pg_err)?;
        }
        tx.commit().map_err(map_pg_err)?;
        Ok(())
    }

    fn lookup_operation(
        &self,
        operation_id: [u8; 16],
    ) -> Result<OperationLookup, PersistenceError> {
        let mut guard = self
            .client
            .lock()
            .map_err(|_| PersistenceError::BackendUnavailable)?;
        let row = guard
            .query_opt(
                &format!(
                    "SELECT attempt_id, content_digest, target, state, commit_seq, \
                     (expires_at IS NOT NULL AND expires_at < now()) \
                     FROM {}.attempt_binding WHERE operation_id = $1",
                    self.schema
                ),
                &[&operation_id.as_slice()],
            )
            .map_err(map_pg_err)?;
        let Some(row) = row else {
            return Ok(OperationLookup::NotFound);
        };
        if row.get::<_, bool>(5) {
            return Ok(OperationLookup::Expired);
        }
        let state = match row.get::<_, i16>(3) {
            0 => AttemptState::Bound,
            1 => AttemptState::Committed {
                commit_seq: u64::try_from(
                    row.get::<_, Option<i64>>(4)
                        .ok_or(PersistenceError::Malformed)?,
                )
                .map_err(|_| PersistenceError::Malformed)?,
            },
            2 => AttemptState::Aborted,
            _ => return Err(PersistenceError::Malformed),
        };
        Ok(OperationLookup::Found(AttemptBinding {
            operation_id,
            attempt_id: row
                .get::<_, Vec<u8>>(0)
                .try_into()
                .map_err(|_| PersistenceError::Malformed)?,
            content_digest: row
                .get::<_, Vec<u8>>(1)
                .try_into()
                .map_err(|_| PersistenceError::Malformed)?,
            target: row.get(2),
            state,
        }))
    }

    fn estimate_reclamation(&self) -> Result<WholePackReclamationEstimate, PersistenceError> {
        let mut guard = self
            .client
            .lock()
            .map_err(|_| PersistenceError::BackendUnavailable)?;
        let row = guard
            .query_one(
                &format!(
                    "SELECT \
                     coalesce(sum(p.length) FILTER (WHERE p.domain = 1), 0)::bigint, \
                     coalesce(sum(p.length) FILTER (WHERE p.domain = 1 AND NOT EXISTS(\
                       SELECT 1 FROM {}.object_location o WHERE o.pack_id = p.pack_id)), 0)::bigint \
                     FROM {}.pack p",
                    self.schema, self.schema
                ),
                &[],
            )
            .map_err(map_pg_err)?;
        let total = u64::try_from(row.get::<_, i64>(0)).unwrap_or(0);
        let unreferenced = u64::try_from(row.get::<_, i64>(1)).unwrap_or(0);
        Ok(WholePackReclamationEstimate {
            total_external_bytes: total,
            whole_pack_reclaimable_bytes: 0,
            whole_pack_reclaimable_packs: 0,
            partial_pack_dead_raw_bytes: 0,
            partial_pack_unattributed_compressed_packs: 0,
            delta_base_only_bytes: 0,
            unconfirmed_bytes: unreferenced,
        })
    }
}

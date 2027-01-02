//! External immutable pack store types, key rules, retirement split and confirmation proof.

use super::super::{ObjectKey, PackRange, PersistenceError, PublishedPack};
use crate::encoding::codec::DecompressionWorkspace;
use crate::location::{PackDomain, PackInfo};
use crate::pack::layout;
use crate::policy;
use layerfs_content::object::hex::hex;
use std::sync::Arc;
use std::time::Instant;

/// Maximum UTF-8 byte length of an [`ExternalPackKey`].
pub const MAX_EXTERNAL_PACK_KEY_BYTES: usize = 512;

/// Maximum ASCII lowercase hex length of an instance identifier in a key.
const MAX_INSTANCE_HEX_BYTES: usize = 64;

/// Where a backend stores one immutable pack's complete bytes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PackPlacement {
    /// Bytes commit atomically inside the catalog transaction (SQLite, inline
    /// PostgreSQL, and Hybrid PostgreSQL metadata packs).
    Inline,
    /// Bytes are uploaded outside the catalog transaction via
    /// [`ExternalPackStore`] and referenced by [`ExternalPackKey`] inside the
    /// catalog transaction (Hybrid PostgreSQL payloads and Cloudflare R2).
    External,
}

/// Stable identity of one external pack namespace/bucket.
///
/// Bound into every [`ConfirmedExternalPack`] and checked by
/// [`super::CatalogBackend::new`] and [`super::CatalogPublication::validate`]
/// so a pack confirmed against external store A cannot be registered into a
/// catalog reading from external store B.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct ExternalStoreId([u8; 32]);

impl ExternalStoreId {
    /// Wraps a 32-byte store identifier.
    pub const fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    /// Derives a deterministic identifier from a non-empty backend namespace
    /// (for example bucket name + account/endpoint scope + prefix + clone guard).
    pub fn for_namespace(namespace: &str) -> Result<Self, PersistenceError> {
        if namespace.is_empty() {
            return Err(PersistenceError::Malformed);
        }
        Ok(Self(*ObjectKey::for_bytes(namespace.as_bytes()).as_bytes()))
    }

    /// Borrows the raw 32-byte store identifier.
    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

/// Validated relative object key for one immutable external pack.
///
/// Keys are bounded to [`MAX_EXTERNAL_PACK_KEY_BYTES`]. Every `/`-separated
/// segment must be non-empty, must not be `.` or `..`, must not start or end
/// with `.`, and must contain only ASCII `[A-Za-z0-9._-]` so URL- and
/// filesystem-backed object stores interpret keys identically without escaping.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct ExternalPackKey(String);

impl ExternalPackKey {
    /// Validates and wraps a relative external object key.
    pub fn new(raw: String) -> Result<Self, PersistenceError> {
        if raw.is_empty() || raw.len() > MAX_EXTERNAL_PACK_KEY_BYTES {
            return Err(PersistenceError::Malformed);
        }
        validate_segments(&raw)?;
        Ok(Self(raw))
    }

    /// Derives the canonical immutable key for `info`:
    /// `<prefix>/<instance_hex>/<pack_id_hex16>-<sha256_hex>.lfpack` (omitting
    /// `<prefix>/` when `prefix` is empty).
    pub fn for_pack(
        prefix: &str,
        instance_hex: &str,
        info: PackInfo,
    ) -> Result<Self, PersistenceError> {
        if info.pack_id <= 0
            || instance_hex.is_empty()
            || instance_hex.len() > MAX_INSTANCE_HEX_BYTES
            || !instance_hex
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err(PersistenceError::Malformed);
        }
        let digest = hex(info.key.as_bytes());
        let pack_id = u64::try_from(info.pack_id).map_err(|_| PersistenceError::Malformed)?;
        let raw = if prefix.is_empty() {
            format!("{instance_hex}/{pack_id:016x}-{digest}.lfpack")
        } else {
            validate_segments(prefix)?;
            format!("{prefix}/{instance_hex}/{pack_id:016x}-{digest}.lfpack")
        };
        Self::new(raw)
    }

    /// Validates `/`-separated ASCII path segments without leading/trailing slashes
    /// or dot-traversal segments.
    pub fn validate_prefix(prefix: &str) -> Result<(), PersistenceError> {
        if prefix.is_empty() || prefix.len() > MAX_EXTERNAL_PACK_KEY_BYTES {
            return Err(PersistenceError::Malformed);
        }
        validate_segments(prefix)
    }

    /// Borrows the validated key text.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

fn validate_segments(text: &str) -> Result<(), PersistenceError> {
    if text.starts_with('/') || text.ends_with('/') {
        return Err(PersistenceError::Malformed);
    }
    for segment in text.split('/') {
        if segment.is_empty()
            || segment == "."
            || segment == ".."
            || segment.starts_with('.')
            || segment.ends_with('.')
            || !segment
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
        {
            return Err(PersistenceError::Malformed);
        }
    }
    Ok(())
}

/// Outcome of one conditional-create request on an immutable object store.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExternalPackWrite {
    /// This attempt created the object at the key.
    Created,
    /// An object already existed at the key; the caller must read back and
    /// verify exact byte equality before referencing it in the catalog.
    AlreadyExists,
}

/// Write-once external pack storage outside the catalog transaction.
///
/// Each method issues one bounded attempt without retrying. Deletion and
/// listing are intentionally absent: reachability comes solely from the
/// catalog, and external reclamation lives behind [`ExternalPackRetirement`],
/// which stays disabled until online GC proves safety across live references,
/// pending publications, active readers, backups and retiring-key reuse.
pub trait ExternalPackStore: Send + Sync {
    /// Stable identifier of this external store namespace.
    fn store_id(&self) -> ExternalStoreId;

    /// Derives the immutable object key for `info`.
    fn pack_key(&self, info: PackInfo) -> Result<ExternalPackKey, PersistenceError>;

    /// Conditionally creates `body` at `key` only if `key` does not exist.
    ///
    /// Implementations must not overwrite an existing key, must NOT perform
    /// an internal read-back on `AlreadyExists` (the caller performs one
    /// bounded verification read), and must return
    /// [`PersistenceError::Uncertain`] when acknowledgement is lost.
    fn create_if_absent(
        &self,
        key: &ExternalPackKey,
        body: &[u8],
        deadline: Option<Instant>,
    ) -> Result<ExternalPackWrite, PersistenceError>;

    /// Reads the complete stored bytes at `key`, enforcing `expected_len`
    /// (`<= policy::SINGLETON_PACK_LIMIT`) before buffering the full response.
    ///
    /// Implementations must return [`PersistenceError::Malformed`] without
    /// allocating past `expected_len` when the stored object is shorter or
    /// longer than `expected_len`, and [`PersistenceError::Missing`] when the
    /// key does not exist.
    fn read_pack(
        &self,
        key: &ExternalPackKey,
        expected_len: usize,
        deadline: Option<Instant>,
    ) -> Result<Vec<u8>, PersistenceError>;

    /// Reads exactly `range.length` bytes (`<= policy::SINGLETON_PACK_LIMIT`)
    /// starting at `range.offset` from `key`, validating the object's total
    /// length against `expected_total_len` (for HTTP `206` + `Content-Range`).
    ///
    /// Implementations must cap the buffered reply at `range.length` and return
    /// [`PersistenceError::Malformed`] if the object store returns fewer or
    /// more bytes than requested or a mismatched total length, or
    /// [`PersistenceError::Missing`] if absent.
    fn read_range(
        &self,
        key: &ExternalPackKey,
        range: PackRange,
        expected_total_len: usize,
        deadline: Option<Instant>,
    ) -> Result<Vec<u8>, PersistenceError>;
}

impl<T: ExternalPackStore + ?Sized> ExternalPackStore for Arc<T> {
    fn store_id(&self) -> ExternalStoreId {
        (**self).store_id()
    }
    fn pack_key(&self, info: PackInfo) -> Result<ExternalPackKey, PersistenceError> {
        (**self).pack_key(info)
    }
    fn create_if_absent(
        &self,
        key: &ExternalPackKey,
        body: &[u8],
        deadline: Option<Instant>,
    ) -> Result<ExternalPackWrite, PersistenceError> {
        (**self).create_if_absent(key, body, deadline)
    }
    fn read_pack(
        &self,
        key: &ExternalPackKey,
        expected_len: usize,
        deadline: Option<Instant>,
    ) -> Result<Vec<u8>, PersistenceError> {
        (**self).read_pack(key, expected_len, deadline)
    }
    fn read_range(
        &self,
        key: &ExternalPackKey,
        range: PackRange,
        expected_total_len: usize,
        deadline: Option<Instant>,
    ) -> Result<Vec<u8>, PersistenceError> {
        (**self).read_range(key, range, expected_total_len, deadline)
    }
}

/// Fence proving a retirement deletion targets one exact retired pack version.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RetirementFence {
    /// Bound external namespace identity.
    pub store_id: ExternalStoreId,
    /// Catalog generation in which retirement was committed.
    pub catalog_generation: u64,
    /// Pack id authorized for retirement after retention expiry.
    pub pack_id: i64,
}

/// Privileged GC-only deletion capability, intentionally separate from
/// [`ExternalPackStore`] so read/write paths cannot list or delete objects.
pub trait ExternalPackRetirement: Send + Sync {
    /// Deletes one pack whose retirement fence has cleared retention and all
    /// live/pending/reader/backup references.
    fn delete_retired(
        &self,
        key: &ExternalPackKey,
        fence: RetirementFence,
        deadline: Option<Instant>,
    ) -> Result<(), PersistenceError>;
}

/// Default retirement implementation that keeps external repacking, sweeping
/// and deletion hard-disabled for `#525`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct DisabledRetirement;

impl ExternalPackRetirement for DisabledRetirement {
    fn delete_retired(
        &self,
        _key: &ExternalPackKey,
        _fence: RetirementFence,
        _deadline: Option<Instant>,
    ) -> Result<(), PersistenceError> {
        Err(PersistenceError::Refused {
            status: "external pack retirement and repacking are disabled (#525)".to_owned(),
        })
    }
}

/// Proof that an external pack passed framing and directory validation and is
/// durably confirmed at its derived [`ExternalPackKey`] in [`ExternalStoreId`].
///
/// Intentionally not `Clone` and built only by [`Self::confirm`] (or
/// [`super::CatalogBackend::prepare_publication`]) so proofs stay linear and
/// bound to the external store that verified them.
#[derive(Debug, Eq, PartialEq)]
pub struct ConfirmedExternalPack {
    store_id: ExternalStoreId,
    info: PackInfo,
    key: ExternalPackKey,
    directory: Vec<u8>,
    record_index: Vec<u8>,
}

impl ConfirmedExternalPack {
    /// Validates `pack` (including its full group directory and per-group
    /// record counts), conditionally creates its external object, and—when the
    /// key already exists—reads it back once bounded by `body.len()` to verify
    /// exact byte equality.
    ///
    /// Any write or read error propagates immediately without retry or
    /// deletion.
    pub fn confirm<E: ExternalPackStore + ?Sized>(
        store: &E,
        pack: &PublishedPack,
        deadline: Option<Instant>,
    ) -> Result<Self, PersistenceError> {
        let mut decomp = DecompressionWorkspace::new().map_err(|_| PersistenceError::Malformed)?;
        let (directory, record_index) = validate_and_index_published_pack(pack, &mut decomp)?;
        let key = store.pack_key(pack.info())?;
        Self::confirm_with_key(store, pack, key, directory, record_index, deadline)
    }

    pub(super) fn confirm_with_key<E: ExternalPackStore + ?Sized>(
        store: &E,
        pack: &PublishedPack,
        key: ExternalPackKey,
        directory: Vec<u8>,
        record_index: Vec<u8>,
        deadline: Option<Instant>,
    ) -> Result<Self, PersistenceError> {
        let info = pack.info();
        let body = pack.body();
        let store_id = store.store_id();
        match store.create_if_absent(&key, body, deadline)? {
            ExternalPackWrite::Created => Ok(Self {
                store_id,
                info,
                key,
                directory,
                record_index,
            }),
            ExternalPackWrite::AlreadyExists => {
                let existing = store.read_pack(&key, body.len(), deadline)?;
                if existing.len() != body.len() || existing.as_slice() != body.as_slice() {
                    return Err(PersistenceError::Malformed);
                }
                Ok(Self {
                    store_id,
                    info,
                    key,
                    directory,
                    record_index,
                })
            }
        }
    }

    /// Identifier of the external store that confirmed this pack.
    pub const fn store_id(&self) -> ExternalStoreId {
        self.store_id
    }

    /// Descriptor bound to the confirmed immutable bytes.
    pub const fn info(&self) -> PackInfo {
        self.info
    }

    /// Object key where the confirmed immutable bytes live.
    pub fn key(&self) -> &ExternalPackKey {
        &self.key
    }

    /// Validated pack header and group directory prefix for catalog storage.
    pub fn directory(&self) -> &[u8] {
        &self.directory
    }

    /// Validated canonical per-group record index bound to `info`.
    pub fn record_index(&self) -> &[u8] {
        &self.record_index
    }
}

pub(super) fn validate_published_pack(pack: &PublishedPack) -> Result<&[u8], PersistenceError> {
    let (info, body) = (pack.info(), pack.body());
    validate_pack_bounds(info)?;
    if body.len() != info.length {
        return Err(PersistenceError::Malformed);
    }
    let header = layout::parse_header(body).map_err(|_| PersistenceError::Malformed)?;
    if PackDomain::for_lane(header.lane) != info.domain
        || layout::declared_length(body).map_err(|_| PersistenceError::Malformed)? != info.length
    {
        return Err(PersistenceError::Malformed);
    }
    let dir = body
        .get(..header.body_offset)
        .ok_or(PersistenceError::Malformed)?;
    layout::directory_group_views(dir, header).map_err(|_| PersistenceError::Malformed)?;
    Ok(dir)
}

pub(super) fn validate_and_index_published_pack(
    pack: &PublishedPack,
    decomp: &mut DecompressionWorkspace,
) -> Result<(Vec<u8>, Vec<u8>), PersistenceError> {
    let dir = validate_published_pack(pack)?.to_vec();
    let record_index =
        super::protocol::encode_pack_record_index_with_ws(pack.info(), pack.body(), decomp)?;
    Ok((dir, record_index))
}

pub(super) fn validate_confirmed_pack(
    pack: &ConfirmedExternalPack,
) -> Result<(), PersistenceError> {
    super::protocol::verify_pack_record_index(pack.info(), pack.directory(), pack.record_index())
}

pub(super) fn validate_pack_bounds(info: PackInfo) -> Result<(), PersistenceError> {
    if info.pack_id <= 0
        || !(32..=policy::SINGLETON_PACK_LIMIT).contains(&info.length)
        || (info.domain == PackDomain::Metadata && info.length > policy::PACK_LIMIT)
    {
        return Err(PersistenceError::Malformed);
    }
    Ok(())
}

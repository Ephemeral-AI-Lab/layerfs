//! Unified catalog and immutable external-pack contract behind `PackPersistence`.
//!
//! Callers keep one publication and read path ([`PackPersistence`]). A backend
//! chooses per pack whether bytes live inline inside the catalog transaction
//! ([`PackPlacement::Inline`]) or outside it in an immutable object store
//! ([`PackPlacement::External`]).
//!
//! External packs are written once with conditional create before the catalog
//! transaction runs. An existing object at the derived key is accepted only
//! after reading it back and verifying exact byte equality. A failed or
//! uncertain upload never authorizes a catalog reference, never replays, and
//! never deletes external bytes on the writer's failure path.
//!
//! Readers resolve every pack location through the catalog; bucket listings
//! never establish reachability. Deletion stays off [`ExternalPackStore`] until
//! garbage collection rules out live references, pending publications, active
//! readers and retiring-key reuse.

use super::{
    AcquiredPackRead, BasePlace, GroupTaker, PackPersistence, PackRange, PackReadPlan,
    PersistedPack, PersistedPackRead, PersistenceError, Publication, Published, PublishedPack,
    Reserve, Reserved,
};
use crate::location::{
    InodeValueRow, LocatedChains, LocatedObject, ObjectLocation, PackDomain, PackInfo, SignatureRow,
};
use crate::pack::layout;
use crate::policy::{self, StoragePolicy};
use layerfs_content::object::hex::hex;
use layerfs_content::ObjectId;
use std::collections::BTreeSet;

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

/// Validated relative object key for one immutable external pack.
///
/// Keys are bounded to [`MAX_EXTERNAL_PACK_KEY_BYTES`], contain no leading or
/// trailing slash, no empty, `.` or `..` segments, no backslash, and no
/// whitespace or ASCII control characters.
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

    /// Borrows the validated key text.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

fn validate_segments(text: &str) -> Result<(), PersistenceError> {
    if text.starts_with('/') || text.ends_with('/') {
        return Err(PersistenceError::Malformed);
    }
    if text
        .chars()
        .any(|c| c == '\\' || c.is_whitespace() || c.is_ascii_control())
    {
        return Err(PersistenceError::Malformed);
    }
    for segment in text.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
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
/// catalog, and external reclamation stays disabled until online GC proves
/// safety across live references, pending publications, active readers and
/// retiring-key reuse.
pub trait ExternalPackStore: Send + Sync {
    /// Derives the immutable object key for `info`.
    fn pack_key(&self, info: PackInfo) -> Result<ExternalPackKey, PersistenceError>;

    /// Conditionally creates `body` at `key` only if `key` does not exist.
    ///
    /// Implementations must not overwrite an existing key and must return
    /// [`PersistenceError::Uncertain`] when acknowledgement is lost.
    fn create_if_absent(
        &self,
        key: &ExternalPackKey,
        body: &[u8],
    ) -> Result<ExternalPackWrite, PersistenceError>;

    /// Reads the complete stored bytes at `key`.
    fn read_pack(&self, key: &ExternalPackKey) -> Result<Vec<u8>, PersistenceError>;

    /// Reads exactly `range.length` bytes starting at `range.offset` from `key`.
    fn read_range(
        &self,
        key: &ExternalPackKey,
        range: PackRange,
    ) -> Result<Vec<u8>, PersistenceError>;
}

/// Proof that an external pack passed framing checks and is durably confirmed
/// at its derived [`ExternalPackKey`].
///
/// Private fields prevent constructing a catalog reference without first
/// running [`Self::confirm`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ConfirmedExternalPack {
    info: PackInfo,
    key: ExternalPackKey,
    directory: Vec<u8>,
}

impl ConfirmedExternalPack {
    /// Validates `pack`, conditionally creates its external object, and—when
    /// the key already exists—reads it back and verifies exact byte equality.
    ///
    /// Any write or read error propagates immediately without retry or
    /// deletion.
    pub fn confirm<E: ExternalPackStore + ?Sized>(
        store: &E,
        pack: &PublishedPack,
    ) -> Result<Self, PersistenceError> {
        let directory = validate_published_pack(pack)?.to_vec();
        let info = pack.info();
        let key = store.pack_key(info)?;
        let body = pack.body();
        match store.create_if_absent(&key, body)? {
            ExternalPackWrite::Created => Ok(Self {
                info,
                key,
                directory,
            }),
            ExternalPackWrite::AlreadyExists => {
                let existing = store.read_pack(&key)?;
                if existing.as_slice() != body.as_slice() {
                    return Err(PersistenceError::Malformed);
                }
                Ok(Self {
                    info,
                    key,
                    directory,
                })
            }
        }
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
}

/// Catalog-resolved storage location for one pack id.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CatalogPackLocation {
    /// The pack bytes live inside the catalog itself.
    Inline,
    /// The pack bytes live outside the catalog at `key`.
    External {
        /// Pack descriptor recorded in the catalog.
        info: PackInfo,
        /// Relative object key recorded in the catalog.
        key: ExternalPackKey,
    },
}

/// One atomic catalog registration batch after external packs are confirmed.
///
/// Inline packs carry their complete bodies into the catalog transaction;
/// external packs carry only their confirmed descriptors, keys and directories.
#[derive(Clone, Debug, Default)]
pub struct CatalogPublication {
    /// Packs whose bodies commit inside the catalog transaction.
    pub inline_packs: Vec<PublishedPack>,
    /// Packs already confirmed in [`ExternalPackStore`].
    pub external_packs: Vec<ConfirmedExternalPack>,
    /// Insert-if-absent object locators; first writer wins.
    pub objects: Vec<ObjectLocation>,
    /// Measured base placements parallel to `objects`.
    pub bases: Vec<Option<BasePlace>>,
    /// Counted delta depths parallel to `objects`.
    pub depths: Vec<u8>,
    /// New inode value rows under reserved ordinals.
    pub inode_values: Vec<InodeValueRow>,
    /// Advisory signature-ring changes published with their objects.
    pub signatures: Vec<SignatureRow>,
    /// Unused ordinal tail to rewind conditionally.
    pub release_ordinals: Option<(u32, usize)>,
}

impl CatalogPublication {
    /// Validates batch bounds, uniqueness, pack descriptors and metadata rows
    /// against `byte_limit` and the shared transaction row ceiling.
    pub fn validate(&self, byte_limit: u64) -> Result<(), PersistenceError> {
        let packs_len = self
            .inline_packs
            .len()
            .checked_add(self.external_packs.len())
            .ok_or(PersistenceError::Malformed)?;
        let mut pack_ids = BTreeSet::new();
        let mut physical_bytes = 0usize;
        for pack in &self.inline_packs {
            validate_published_pack(pack)?;
            let info = pack.info();
            if !pack_ids.insert(info.pack_id) {
                return Err(PersistenceError::Malformed);
            }
            physical_bytes = physical_bytes
                .checked_add(info.length)
                .ok_or(PersistenceError::Malformed)?;
        }
        for pack in &self.external_packs {
            validate_confirmed_pack(pack)?;
            let info = pack.info();
            if !pack_ids.insert(info.pack_id) {
                return Err(PersistenceError::Malformed);
            }
            physical_bytes = physical_bytes
                .checked_add(info.length)
                .ok_or(PersistenceError::Malformed)?;
        }
        let single_domain = if self.inline_packs.len() == 1 && self.external_packs.is_empty() {
            Some(self.inline_packs[0].info().domain)
        } else if self.inline_packs.is_empty() && self.external_packs.len() == 1 {
            Some(self.external_packs[0].info().domain)
        } else {
            None
        };
        validate_metadata_and_bounds(
            packs_len,
            physical_bytes,
            single_domain,
            &self.objects,
            &self.inode_values,
            &self.signatures,
            self.release_ordinals,
            byte_limit,
        )
    }
}

/// Authoritative catalog for heads, object locations, dependencies and inline
/// packs. Implementations enforce first-writer-wins object identity, atomic
/// location/dependency registration and expected-head/epoch/generation fences.
pub trait PackCatalog: Send + Sync {
    /// Decides whether `info` is stored inline or in [`ExternalPackStore`].
    fn placement(&self, info: PackInfo) -> PackPlacement;
    /// Reads the persisted storage policy once per handle.
    fn policy(&self) -> Result<StoragePolicy, PersistenceError>;
    /// Locates at most `READ_OBJECT_LIMIT` distinct ids; absence is omitted.
    fn locate(
        &self,
        ids: &[ObjectId],
        out: &mut Vec<LocatedObject>,
    ) -> Result<(), PersistenceError>;
    /// Optional chain-aware locate mirroring [`PackPersistence::locate_chains`].
    fn locate_chains(
        &self,
        roots: &[ObjectId],
        rows: &mut Vec<LocatedObject>,
        chains: &mut LocatedChains,
    ) -> Result<(), PersistenceError> {
        chains.chains.clear();
        chains.directories.clear();
        self.locate(roots, rows)
    }
    /// Optional chain locate with inline metadata packs.
    fn locate_chains_with_packs(
        &self,
        roots: &[ObjectId],
        _resident: &[i64],
        rows: &mut Vec<LocatedObject>,
        chains: &mut LocatedChains,
        bodies: &mut Vec<PersistedPack>,
    ) -> Result<(), PersistenceError> {
        bodies.clear();
        self.locate_chains(roots, rows, chains)
    }
    /// Optional chain locate with eligible inline packs and chunk groups.
    fn locate_chains_with_all_packs(
        &self,
        roots: &[ObjectId],
        _resident: &[i64],
        rows: &mut Vec<LocatedObject>,
        chains: &mut LocatedChains,
        bodies: &mut Vec<PersistedPack>,
        _groups: Option<GroupTaker<'_>>,
    ) -> Result<(), PersistenceError> {
        bodies.clear();
        self.locate_chains(roots, rows, chains)
    }
    /// Optional per-object chain locate mirroring [`PackPersistence::locate_chains_each`].
    fn locate_chains_each(
        &self,
        roots: &[ObjectId],
        rows: &mut Vec<LocatedObject>,
        chains: &mut LocatedChains,
        unpacked: &mut Vec<ObjectId>,
    ) -> Result<(), PersistenceError> {
        unpacked.clear();
        self.locate_chains(roots, rows, chains)
    }
    /// Resolves each pack id in `ids` to its catalog-recorded placement,
    /// returning one `(pack_id, location)` entry per request id in order.
    fn locate_packs(
        &self,
        ids: &[i64],
        out: &mut Vec<(i64, CatalogPackLocation)>,
    ) -> Result<(), PersistenceError>;
    /// Reads complete inline packs in request order.
    fn read_inline_packs(
        &self,
        ids: &[i64],
        out: &mut Vec<PersistedPack>,
    ) -> Result<(), PersistenceError>;
    /// Reads one inline pack through `plan` with whole-pack authentication.
    fn read_inline_selection(
        &self,
        _id: i64,
        _plan: &mut dyn PackReadPlan,
    ) -> Result<PersistedPackRead, PersistenceError> {
        Err(PersistenceError::BackendUnavailable)
    }
    /// Reads selected units of one inline pack for consumer authentication.
    fn read_inline_scoped(
        &self,
        _id: i64,
        _plan: &mut dyn PackReadPlan,
    ) -> Result<AcquiredPackRead, PersistenceError> {
        Err(PersistenceError::BackendUnavailable)
    }
    /// Reads stored inode values for ascending distinct ordinals.
    fn inode_values(
        &self,
        ordinals: &[u32],
        out: &mut Vec<InodeValueRow>,
    ) -> Result<(), PersistenceError>;
    /// Optional paired inode-value read mirroring [`PackPersistence::inode_values_pair`].
    fn inode_values_pair(
        &self,
        _ordinals: [&[u32]; 2],
        _out: &mut [Vec<InodeValueRow>; 2],
    ) -> Result<bool, PersistenceError> {
        Ok(false)
    }
    /// Reads the signature ring in insertion order.
    fn signatures(&self, out: &mut Vec<SignatureRow>) -> Result<(), PersistenceError>;
    /// Allocates one block of pack ids and/or pooled ordinals.
    fn reserve(&self, request: Reserve) -> Result<Reserved, PersistenceError>;
    /// Largest pack a localized read fetches whole.
    fn whole_pack_bytes(&self) -> usize {
        super::PACK_READ_PREFIX_BYTES
    }
    /// Whether the reader batches known delta-chain reads.
    fn batched_chain_reads(&self) -> bool {
        false
    }
    /// Checked catalog generation for captured immutable locator sharing.
    fn captured_locator_generation(&self) -> Option<u64> {
        None
    }
    /// Maximum canonical and physical bytes per catalog publication batch.
    fn publication_bytes(&self) -> u64 {
        policy::TRANSACTION_CANONICAL_BYTES_LIMIT
    }
    /// Prospective physical rows and submitted bytes for one pack.
    fn publication_pack_cost(
        &self,
        pack: &PublishedPack,
    ) -> Result<(usize, u64), PersistenceError> {
        Ok((1, pack.body().len() as u64))
    }
    /// Atomically registers inline bytes, confirmed external locations, object
    /// locators, dependencies, inode values, signatures and ordinal release in
    /// one catalog transaction attempt.
    fn register(&self, batch: &CatalogPublication) -> Result<Published, PersistenceError>;
}

/// Composes a [`PackCatalog`] and an [`ExternalPackStore`] behind the single
/// [`PackPersistence`] port without provider-specific logic in `Save`.
pub struct CatalogBackend<C, E> {
    catalog: C,
    external: E,
}

impl<C: PackCatalog, E: ExternalPackStore> CatalogBackend<C, E> {
    /// Combines `catalog` and `external` into one [`PackPersistence`] provider.
    pub fn new(catalog: C, external: E) -> Self {
        Self { catalog, external }
    }

    /// Borrows the authoritative catalog.
    pub fn catalog(&self) -> &C {
        &self.catalog
    }

    /// Borrows the external immutable pack store.
    pub fn external(&self) -> &E {
        &self.external
    }

    /// Validates `batch` before any upload, then confirms every pack placed
    /// externally so the resulting [`CatalogPublication`] can be registered
    /// once or carried into a fused Commit and reused on a race fallback.
    pub fn prepare_publication(
        &self,
        batch: &Publication,
    ) -> Result<CatalogPublication, PersistenceError> {
        validate_raw_publication(batch, self.catalog.publication_bytes())?;
        let mut inline_packs = Vec::new();
        let mut external_packs = Vec::new();
        for pack in &batch.packs {
            match self.catalog.placement(pack.info()) {
                PackPlacement::Inline => inline_packs.push(pack.clone()),
                PackPlacement::External => {
                    external_packs.push(ConfirmedExternalPack::confirm(&self.external, pack)?);
                }
            }
        }
        Ok(CatalogPublication {
            inline_packs,
            external_packs,
            objects: batch.objects.clone(),
            bases: batch.bases.clone(),
            depths: batch.depths.clone(),
            inode_values: batch.inode_values.clone(),
            signatures: batch.signatures.clone(),
            release_ordinals: batch.release_ordinals,
        })
    }

    fn resolve_one(&self, id: i64) -> Result<CatalogPackLocation, PersistenceError> {
        if id <= 0 {
            return Err(PersistenceError::Malformed);
        }
        let mut locs = Vec::with_capacity(1);
        self.catalog.locate_packs(&[id], &mut locs)?;
        if locs.len() != 1 || locs[0].0 != id {
            return Err(PersistenceError::Malformed);
        }
        let loc = locs.pop().ok_or(PersistenceError::Malformed)?.1;
        if let CatalogPackLocation::External { info, .. } = &loc {
            if info.pack_id != id {
                return Err(PersistenceError::Malformed);
            }
        }
        Ok(loc)
    }
}

impl<C: PackCatalog, E: ExternalPackStore> PackPersistence for CatalogBackend<C, E> {
    fn policy(&self) -> Result<StoragePolicy, PersistenceError> {
        self.catalog.policy()
    }
    fn locate(
        &self,
        ids: &[ObjectId],
        out: &mut Vec<LocatedObject>,
    ) -> Result<(), PersistenceError> {
        self.catalog.locate(ids, out)
    }
    fn locate_chains(
        &self,
        roots: &[ObjectId],
        rows: &mut Vec<LocatedObject>,
        chains: &mut LocatedChains,
    ) -> Result<(), PersistenceError> {
        self.catalog.locate_chains(roots, rows, chains)
    }
    fn locate_chains_with_packs(
        &self,
        roots: &[ObjectId],
        resident: &[i64],
        rows: &mut Vec<LocatedObject>,
        chains: &mut LocatedChains,
        bodies: &mut Vec<PersistedPack>,
    ) -> Result<(), PersistenceError> {
        self.catalog
            .locate_chains_with_packs(roots, resident, rows, chains, bodies)
    }
    fn locate_chains_with_all_packs(
        &self,
        roots: &[ObjectId],
        resident: &[i64],
        rows: &mut Vec<LocatedObject>,
        chains: &mut LocatedChains,
        bodies: &mut Vec<PersistedPack>,
        groups: Option<GroupTaker<'_>>,
    ) -> Result<(), PersistenceError> {
        self.catalog
            .locate_chains_with_all_packs(roots, resident, rows, chains, bodies, groups)
    }
    fn locate_chains_each(
        &self,
        roots: &[ObjectId],
        rows: &mut Vec<LocatedObject>,
        chains: &mut LocatedChains,
        unpacked: &mut Vec<ObjectId>,
    ) -> Result<(), PersistenceError> {
        self.catalog
            .locate_chains_each(roots, rows, chains, unpacked)
    }
    fn read_packs(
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
        let mut locs = Vec::with_capacity(ids.len());
        self.catalog.locate_packs(ids, &mut locs)?;
        if locs.len() != ids.len() {
            return Err(PersistenceError::Malformed);
        }
        let mut inline_ids = Vec::new();
        for (expected, (got, loc)) in ids.iter().zip(&locs) {
            if got != expected {
                return Err(PersistenceError::Malformed);
            }
            match loc {
                CatalogPackLocation::Inline => inline_ids.push(*expected),
                CatalogPackLocation::External { info, .. } if info.pack_id != *expected => {
                    return Err(PersistenceError::Malformed);
                }
                CatalogPackLocation::External { .. } => {}
            }
        }
        let mut inline_packs = Vec::new();
        if !inline_ids.is_empty() {
            self.catalog
                .read_inline_packs(&inline_ids, &mut inline_packs)?;
            if inline_packs.len() != inline_ids.len() {
                return Err(PersistenceError::Malformed);
            }
        }
        let mut inline_iter = inline_packs.into_iter();
        out.reserve(ids.len());
        for (id, loc) in locs {
            match loc {
                CatalogPackLocation::Inline => {
                    let pack = inline_iter.next().ok_or(PersistenceError::Malformed)?;
                    if pack.info().pack_id != id {
                        return Err(PersistenceError::Malformed);
                    }
                    out.push(pack);
                }
                CatalogPackLocation::External { info, key } => {
                    let body = self.external.read_pack(&key)?;
                    out.push(PersistedPack::authenticate(info, body)?);
                }
            }
        }
        Ok(())
    }
    fn read_pack_selection(
        &self,
        id: i64,
        plan: &mut dyn PackReadPlan,
    ) -> Result<PersistedPackRead, PersistenceError> {
        match self.resolve_one(id)? {
            CatalogPackLocation::Inline => self.catalog.read_inline_selection(id, plan),
            CatalogPackLocation::External { info, key } => {
                PersistedPackRead::acquire(info, plan, |offset, buf| {
                    read_external_slice(&self.external, &key, offset, buf)
                })
            }
        }
    }
    fn read_scoped_pack(
        &self,
        id: i64,
        plan: &mut dyn PackReadPlan,
    ) -> Result<AcquiredPackRead, PersistenceError> {
        match self.resolve_one(id)? {
            CatalogPackLocation::Inline => self.catalog.read_inline_scoped(id, plan),
            CatalogPackLocation::External { info, key } => {
                AcquiredPackRead::acquire(info, plan, |offset, buf| {
                    read_external_slice(&self.external, &key, offset, buf)
                })
            }
        }
    }
    fn inode_values(
        &self,
        ordinals: &[u32],
        out: &mut Vec<InodeValueRow>,
    ) -> Result<(), PersistenceError> {
        self.catalog.inode_values(ordinals, out)
    }
    fn inode_values_pair(
        &self,
        ordinals: [&[u32]; 2],
        out: &mut [Vec<InodeValueRow>; 2],
    ) -> Result<bool, PersistenceError> {
        self.catalog.inode_values_pair(ordinals, out)
    }
    fn signatures(&self, out: &mut Vec<SignatureRow>) -> Result<(), PersistenceError> {
        self.catalog.signatures(out)
    }
    fn reserve(&self, request: Reserve) -> Result<Reserved, PersistenceError> {
        self.catalog.reserve(request)
    }
    fn whole_pack_bytes(&self) -> usize {
        self.catalog.whole_pack_bytes()
    }
    fn batched_chain_reads(&self) -> bool {
        self.catalog.batched_chain_reads()
    }
    fn captured_locator_generation(&self) -> Option<u64> {
        self.catalog.captured_locator_generation()
    }
    fn publication_bytes(&self) -> u64 {
        self.catalog.publication_bytes()
    }
    fn publication_pack_cost(
        &self,
        pack: &PublishedPack,
    ) -> Result<(usize, u64), PersistenceError> {
        self.catalog.publication_pack_cost(pack)
    }
    fn publish(&self, batch: &Publication) -> Result<Published, PersistenceError> {
        let prepared = self.prepare_publication(batch)?;
        self.catalog.register(&prepared)
    }
}

fn read_external_slice<E: ExternalPackStore + ?Sized>(
    store: &E,
    key: &ExternalPackKey,
    offset: usize,
    buf: &mut [u8],
) -> Result<(), PersistenceError> {
    if buf.is_empty() {
        return Ok(());
    }
    offset
        .checked_add(buf.len())
        .ok_or(PersistenceError::Malformed)?;
    let bytes = store.read_range(
        key,
        PackRange {
            offset,
            length: buf.len(),
        },
    )?;
    if bytes.len() != buf.len() {
        return Err(PersistenceError::Malformed);
    }
    buf.copy_from_slice(&bytes);
    Ok(())
}

fn validate_raw_publication(batch: &Publication, byte_limit: u64) -> Result<(), PersistenceError> {
    let mut pack_ids = BTreeSet::new();
    let mut physical_bytes = 0usize;
    for pack in &batch.packs {
        validate_published_pack(pack)?;
        let info = pack.info();
        if !pack_ids.insert(info.pack_id) {
            return Err(PersistenceError::Malformed);
        }
        physical_bytes = physical_bytes
            .checked_add(info.length)
            .ok_or(PersistenceError::Malformed)?;
    }
    let single_domain = if batch.packs.len() == 1 {
        Some(batch.packs[0].info().domain)
    } else {
        None
    };
    validate_metadata_and_bounds(
        batch.packs.len(),
        physical_bytes,
        single_domain,
        &batch.objects,
        &batch.inode_values,
        &batch.signatures,
        batch.release_ordinals,
        byte_limit,
    )
}

fn validate_published_pack(pack: &PublishedPack) -> Result<&[u8], PersistenceError> {
    let (info, body) = (pack.info(), pack.body());
    if info.pack_id <= 0
        || !(32..=policy::SINGLETON_PACK_LIMIT).contains(&info.length)
        || body.len() != info.length
        || (info.domain == PackDomain::Metadata && info.length > policy::PACK_LIMIT)
    {
        return Err(PersistenceError::Malformed);
    }
    let header = layout::parse_header(body).map_err(|_| PersistenceError::Malformed)?;
    if PackDomain::for_lane(header.lane) != info.domain
        || layout::declared_length(body).map_err(|_| PersistenceError::Malformed)? != info.length
    {
        return Err(PersistenceError::Malformed);
    }
    body.get(..header.body_offset)
        .ok_or(PersistenceError::Malformed)
}

fn validate_confirmed_pack(pack: &ConfirmedExternalPack) -> Result<(), PersistenceError> {
    let info = pack.info();
    let dir = pack.directory();
    if info.pack_id <= 0
        || !(32..=policy::SINGLETON_PACK_LIMIT).contains(&info.length)
        || (info.domain == PackDomain::Metadata && info.length > policy::PACK_LIMIT)
    {
        return Err(PersistenceError::Malformed);
    }
    let header =
        layout::parse_control_header(dir, info.length).map_err(|_| PersistenceError::Malformed)?;
    if PackDomain::for_lane(header.lane) != info.domain || header.body_offset != dir.len() {
        return Err(PersistenceError::Malformed);
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn validate_metadata_and_bounds(
    packs_len: usize,
    physical_bytes: usize,
    single_pack_domain: Option<PackDomain>,
    objects: &[ObjectLocation],
    inode_values: &[InodeValueRow],
    signatures: &[SignatureRow],
    release_ordinals: Option<(u32, usize)>,
    byte_limit: u64,
) -> Result<(), PersistenceError> {
    let count = packs_len
        + objects.len()
        + inode_values.len()
        + signatures.len()
        + usize::from(release_ordinals.is_some());
    if count > policy::TRANSACTION_ROW_LIMIT as usize {
        return Err(PersistenceError::Malformed);
    }
    let canonical_bytes = objects
        .iter()
        .map(|row| row.canonical_length)
        .try_fold(0usize, |total, n| total.checked_add(n))
        .ok_or(PersistenceError::Malformed)?;
    let singleton = objects.len() == 1 && single_pack_domain == Some(PackDomain::Payload);
    let bytes = usize::try_from(byte_limit).map_err(|_| PersistenceError::Malformed)?;
    if (canonical_bytes > bytes || physical_bytes > bytes) && !singleton {
        return Err(PersistenceError::Malformed);
    }
    let mut object_ids = BTreeSet::new();
    for row in objects {
        if !object_ids.insert(row.object_id)
            || row.pack_id <= 0
            || row.canonical_length == 0
            || row.canonical_length > policy::CANONICAL_LIMIT
            || row.group_number >= policy::GROUP_COUNT_LIMIT
            || row.record_number >= policy::RECORD_COUNT_LIMIT
        {
            return Err(PersistenceError::Malformed);
        }
    }
    let mut ordinals = BTreeSet::new();
    for row in inode_values {
        if row.ordinal == 0 || !ordinals.insert(row.ordinal) {
            return Err(PersistenceError::Malformed);
        }
    }
    let mut slots = BTreeSet::new();
    for row in signatures {
        if !slots.insert(row.slot)
            || row.slot >= 8192
            || row.stamp == 0
            || row.stamp > i64::MAX as u64
            || (row.stamp - 1) % 8192 != row.slot as u64
        {
            return Err(PersistenceError::Malformed);
        }
    }
    if release_ordinals.is_some_and(|(first, count)| {
        first == 0
            || count > policy::METADATA_INDEX_VALUES
            || u64::from(first) + count as u64 > u64::from(u32::MAX) + 1
    }) {
        return Err(PersistenceError::Malformed);
    }
    Ok(())
}

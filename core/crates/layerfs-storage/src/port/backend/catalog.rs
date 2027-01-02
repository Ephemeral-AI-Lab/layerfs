//! Catalog publication batch, shared validation and `PackCatalog` port.

use super::super::{
    AcquiredPackRead, BasePlace, GroupRead, GroupReadAnswer, GroupTaker, PackReadPlan,
    PersistedPack, PersistedPackRead, PersistenceError, Publication, Published, PublishedPack,
    Reserve, Reserved,
};
use super::external::{
    validate_confirmed_pack, validate_published_pack, ConfirmedExternalPack, ExternalPackKey,
    ExternalStoreId, PackPlacement,
};
use super::protocol::{
    verify_split_pack_record, AttemptBinding, OperationLookup, WholePackReclamationEstimate,
};
use crate::location::{
    InodeValueRow, LocatedChains, LocatedObject, ObjectLocation, PackDomain, PackInfo, SignatureRow,
};
use crate::policy::{self, StoragePolicy};
use layerfs_content::ObjectId;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

/// Catalog-resolved storage location for one pack id.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CatalogPackLocation {
    /// The pack bytes live inside the catalog itself, described by `info`.
    Inline {
        /// Pack descriptor recorded in the catalog for inline authentication.
        info: PackInfo,
    },
    /// The pack bytes live outside the catalog at `key`, with an optional
    /// catalog-persisted header/group directory (`record_index`) enabling
    /// split-pack cross-batch validation without any body GET.
    External {
        /// Pack descriptor recorded in the catalog.
        info: PackInfo,
        /// Relative object key recorded in the catalog.
        key: ExternalPackKey,
        /// Persisted validated header + group directory bytes, if recorded.
        directory: Option<Arc<[u8]>>,
        /// Persisted canonical per-group record index bound to `info`, if recorded.
        record_index: Option<Arc<[u8]>>,
    },
}

impl CatalogPackLocation {
    /// Returns the catalog-recorded descriptor for either placement.
    pub const fn info(&self) -> PackInfo {
        match self {
            Self::Inline { info } | Self::External { info, .. } => *info,
        }
    }
}

/// One atomic catalog registration batch after external packs are confirmed.
///
/// Private fields prevent constructing or mutating a batch to bypass
/// validation or mix confirmed packs from different external stores.
/// Inline packs carry their complete bodies into the catalog transaction;
/// external packs carry only their confirmed descriptors, keys and directories.
#[derive(Debug)]
pub struct CatalogPublication {
    external_store_id: Option<ExternalStoreId>,
    catalog_generation: Option<u64>,
    inline_packs: Vec<PublishedPack>,
    external_packs: Vec<ConfirmedExternalPack>,
    objects: Vec<ObjectLocation>,
    bases: Vec<Option<BasePlace>>,
    depths: Vec<u8>,
    inode_values: Vec<InodeValueRow>,
    signatures: Vec<SignatureRow>,
    release_ordinals: Option<(u32, usize)>,
}

impl CatalogPublication {
    /// Constructs and validates a catalog registration batch against
    /// `byte_limit` and `expected_store_id`.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        external_store_id: Option<ExternalStoreId>,
        inline_packs: Vec<PublishedPack>,
        external_packs: Vec<ConfirmedExternalPack>,
        objects: Vec<ObjectLocation>,
        bases: Vec<Option<BasePlace>>,
        depths: Vec<u8>,
        inode_values: Vec<InodeValueRow>,
        signatures: Vec<SignatureRow>,
        release_ordinals: Option<(u32, usize)>,
        byte_limit: u64,
    ) -> Result<Self, PersistenceError> {
        Self::new_with_generation(
            external_store_id,
            None,
            inline_packs,
            external_packs,
            objects,
            bases,
            depths,
            inode_values,
            signatures,
            release_ordinals,
            byte_limit,
        )
    }

    /// Constructs and validates a catalog registration batch pinned to the
    /// preparation `catalog_generation` (required by fenced catalogs).
    #[allow(clippy::too_many_arguments)]
    pub fn new_with_generation(
        external_store_id: Option<ExternalStoreId>,
        catalog_generation: Option<u64>,
        inline_packs: Vec<PublishedPack>,
        external_packs: Vec<ConfirmedExternalPack>,
        objects: Vec<ObjectLocation>,
        bases: Vec<Option<BasePlace>>,
        depths: Vec<u8>,
        inode_values: Vec<InodeValueRow>,
        signatures: Vec<SignatureRow>,
        release_ordinals: Option<(u32, usize)>,
        byte_limit: u64,
    ) -> Result<Self, PersistenceError> {
        let batch = Self {
            external_store_id,
            catalog_generation,
            inline_packs,
            external_packs,
            objects,
            bases,
            depths,
            inode_values,
            signatures,
            release_ordinals,
        };
        batch.validate(byte_limit, external_store_id)?;
        Ok(batch)
    }

    /// Constructs a batch whose packs, objects, bindings and bounds were
    /// already validated once by [`super::CatalogBackend::prepare_publication`].
    #[allow(clippy::too_many_arguments)]
    pub(super) fn from_prevalidated(
        external_store_id: Option<ExternalStoreId>,
        catalog_generation: Option<u64>,
        inline_packs: Vec<PublishedPack>,
        external_packs: Vec<ConfirmedExternalPack>,
        objects: Vec<ObjectLocation>,
        bases: Vec<Option<BasePlace>>,
        depths: Vec<u8>,
        inode_values: Vec<InodeValueRow>,
        signatures: Vec<SignatureRow>,
        release_ordinals: Option<(u32, usize)>,
    ) -> Result<Self, PersistenceError> {
        if !external_packs.is_empty() {
            let expected = external_store_id.ok_or(PersistenceError::Malformed)?;
            if external_packs.iter().any(|p| p.store_id() != expected) {
                return Err(PersistenceError::Malformed);
            }
        }
        Ok(Self {
            external_store_id,
            catalog_generation,
            inline_packs,
            external_packs,
            objects,
            bases,
            depths,
            inode_values,
            signatures,
            release_ordinals,
        })
    }

    /// External store identity bound to [`Self::external_packs`], if any.
    pub const fn external_store_id(&self) -> Option<ExternalStoreId> {
        self.external_store_id
    }

    /// Catalog generation captured when this batch was prepared, if fenced.
    pub const fn catalog_generation(&self) -> Option<u64> {
        self.catalog_generation
    }

    /// Packs whose bodies commit inside the catalog transaction.
    pub fn inline_packs(&self) -> &[PublishedPack] {
        &self.inline_packs
    }

    /// Packs already confirmed in the bound external store.
    pub fn external_packs(&self) -> &[ConfirmedExternalPack] {
        &self.external_packs
    }

    /// Insert-if-absent object locators; first writer wins.
    pub fn objects(&self) -> &[ObjectLocation] {
        &self.objects
    }

    /// Measured base placements parallel to [`Self::objects`] (or empty).
    pub fn bases(&self) -> &[Option<BasePlace>] {
        &self.bases
    }

    /// Counted delta depths parallel to [`Self::objects`] (or empty).
    pub fn depths(&self) -> &[u8] {
        &self.depths
    }

    /// New inode value rows under reserved ordinals.
    pub fn inode_values(&self) -> &[InodeValueRow] {
        &self.inode_values
    }

    /// Advisory signature-ring changes published with their objects.
    pub fn signatures(&self) -> &[SignatureRow] {
        &self.signatures
    }

    /// Unused ordinal tail to rewind conditionally.
    pub const fn release_ordinals(&self) -> Option<(u32, usize)> {
        self.release_ordinals
    }

    /// Validates batch bounds, uniqueness, external-store binding, pack
    /// descriptors and metadata rows against `byte_limit` and the shared
    /// transaction row ceiling.
    ///
    /// Empty batches are valid (a no-op registration that writes nothing).
    pub fn validate(
        &self,
        byte_limit: u64,
        expected_store_id: Option<ExternalStoreId>,
    ) -> Result<(), PersistenceError> {
        let packs_len = self
            .inline_packs
            .len()
            .checked_add(self.external_packs.len())
            .ok_or(PersistenceError::Malformed)?;
        if self.external_store_id.is_some() && self.external_store_id != expected_store_id {
            return Err(PersistenceError::Malformed);
        }
        if !self.external_packs.is_empty() {
            let expected = expected_store_id.ok_or(PersistenceError::Malformed)?;
            if self.external_store_id != Some(expected) {
                return Err(PersistenceError::Malformed);
            }
            for pack in &self.external_packs {
                if pack.store_id() != expected {
                    return Err(PersistenceError::Malformed);
                }
            }
        }
        let mut pack_ids = BTreeSet::new();
        let mut ext_keys = BTreeSet::new();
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
        let mut ext_by_id = BTreeMap::new();
        for pack in &self.external_packs {
            validate_confirmed_pack(pack)?;
            let info = pack.info();
            if !pack_ids.insert(info.pack_id) || !ext_keys.insert(pack.key().as_str()) {
                return Err(PersistenceError::Malformed);
            }
            ext_by_id.insert(info.pack_id, pack);
            physical_bytes = physical_bytes
                .checked_add(info.length)
                .ok_or(PersistenceError::Malformed)?;
        }
        let mut seen_positions = BTreeSet::new();
        for loc in &self.objects {
            if !seen_positions.insert((loc.pack_id, loc.group_number, loc.record_number)) {
                return Err(PersistenceError::Malformed);
            }
            if let Some(ext) = ext_by_id.get(&loc.pack_id) {
                verify_split_pack_record(ext.info(), ext.directory(), ext.record_index(), loc)?;
            }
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
            &self.bases,
            &self.depths,
            &self.inode_values,
            &self.signatures,
            self.release_ordinals,
            byte_limit,
        )
    }
}

/// Validates a raw [`Publication`] against `byte_limit` and the shared
/// transaction row ceiling.
///
/// Shared by [`super::CatalogBackend::prepare_publication`] and inline
/// persistence providers so publication bounds stay in one place. Empty
/// batches are valid.
pub fn validate_publication(batch: &Publication, byte_limit: u64) -> Result<(), PersistenceError> {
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
        &batch.bases,
        &batch.depths,
        &batch.inode_values,
        &batch.signatures,
        batch.release_ordinals,
        byte_limit,
    )
}

#[allow(clippy::too_many_arguments)]
fn validate_metadata_and_bounds(
    packs_len: usize,
    physical_bytes: usize,
    single_pack_domain: Option<PackDomain>,
    objects: &[ObjectLocation],
    bases: &[Option<BasePlace>],
    depths: &[u8],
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
    if (!bases.is_empty() && bases.len() != objects.len())
        || (!depths.is_empty() && depths.len() != objects.len())
    {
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
    if let Some((first, count)) = release_ordinals {
        let end = u64::from(first)
            .checked_add(count as u64)
            .ok_or(PersistenceError::Malformed)?;
        if first == 0 || count > policy::METADATA_INDEX_VALUES || end > u64::from(u32::MAX) + 1 {
            return Err(PersistenceError::Malformed);
        }
        if ordinals
            .iter()
            .any(|ord| u64::from(*ord) >= u64::from(first) && u64::from(*ord) < end)
        {
            return Err(PersistenceError::Malformed);
        }
    }
    Ok(())
}

/// Authoritative catalog for object locations, dependencies, inline packs and
/// confirmed external pack references.
///
/// Read methods that fill an `out` slice must clear `out` before populating it
/// and leave `out` empty on error.
pub trait PackCatalog: Send + Sync {
    /// External store identifier this catalog resolves external keys against,
    /// or `None` when the catalog never accepts external packs.
    fn external_store_id(&self) -> Option<ExternalStoreId>;
    /// Current catalog incarnation/generation captured during publication
    /// preparation and re-checked inside `register` transactions.
    fn catalog_generation(&self) -> Option<u64> {
        None
    }
    /// Decides whether `info` is stored inline or in the bound external store.
    fn placement(&self, info: PackInfo) -> PackPlacement;
    /// Reads the persisted storage policy once per handle.
    fn policy(&self) -> Result<StoragePolicy, PersistenceError>;
    /// Locates at most `READ_OBJECT_LIMIT` distinct ids; clears `out`; absence
    /// is omitted.
    fn locate(
        &self,
        ids: &[ObjectId],
        out: &mut Vec<LocatedObject>,
    ) -> Result<(), PersistenceError>;
    /// Optional chain-aware locate mirroring [`super::super::PackPersistence::locate_chains`].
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
    /// Optional per-object chain locate mirroring [`super::super::PackPersistence::locate_chains_each`].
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
    /// Resolves at most `READ_OBJECT_LIMIT` distinct positive pack ids to
    /// their catalog-recorded placement and descriptor. Clears `out`; omits
    /// absent pack ids; returns at most one entry per id with
    /// `loc.info().pack_id == id`.
    fn locate_packs(
        &self,
        ids: &[i64],
        out: &mut Vec<(i64, CatalogPackLocation)>,
    ) -> Result<(), PersistenceError>;
    /// Reads complete inline packs in request order; clears `out`; enforces
    /// `DEPENDENCY_PACK_CACHE_BYTES` (or one singleton `<= SINGLETON_PACK_LIMIT`).
    fn read_inline_packs(
        &self,
        ids: &[i64],
        out: &mut Vec<PersistedPack>,
    ) -> Result<(), PersistenceError>;
    /// Reads inline groups in request order; clears `out`.
    ///
    /// Deduplicates pack ids before delegating to [`Self::read_inline_packs`]
    /// so deduplicating catalogs (like PostgreSQL) work seamlessly, and refuses
    /// ranged fallback onto whole packs exceeding `DEPENDENCY_PACK_CACHE_BYTES`
    /// so a tiny range never pulls a 16 MiB singleton into memory.
    fn read_inline_groups(
        &self,
        reads: &[GroupRead],
        out: &mut Vec<GroupReadAnswer>,
    ) -> Result<(), PersistenceError> {
        out.clear();
        let mut answers = Vec::with_capacity(reads.len());
        let mut returned_bytes = 0usize;
        let mut rest = reads;
        while !rest.is_empty() {
            let mut bytes = 0usize;
            let mut take = 0usize;
            for read in rest {
                if !read.ranges.is_empty() && read.pack.length > policy::DEPENDENCY_PACK_CACHE_BYTES
                {
                    return Err(PersistenceError::BackendUnavailable);
                }
                let next_total = returned_bytes.saturating_add(read.pack.length);
                if reads.len() > 1 && next_total > policy::DEPENDENCY_PACK_CACHE_BYTES {
                    return Err(PersistenceError::Refused {
                        status: "Capacity".to_owned(),
                    });
                }
                let next = bytes.saturating_add(read.pack.length);
                if take > 0 && next > policy::DEPENDENCY_PACK_CACHE_BYTES {
                    break;
                }
                bytes = next;
                returned_bytes = next_total;
                take += 1;
            }
            let unique: Vec<i64> = rest[..take]
                .iter()
                .map(|read| read.pack.pack_id)
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();
            let mut packs = Vec::new();
            self.read_inline_packs(&unique, &mut packs)?;
            if packs.len() != unique.len() {
                return Err(PersistenceError::Malformed);
            }
            let by_id: BTreeMap<i64, PersistedPack> =
                packs.into_iter().map(|p| (p.info().pack_id, p)).collect();
            for read in &rest[..take] {
                let pack = by_id
                    .get(&read.pack.pack_id)
                    .ok_or(PersistenceError::Malformed)?;
                if pack.info() != read.pack {
                    return Err(PersistenceError::Malformed);
                }
                answers.push(GroupReadAnswer::Whole(pack.clone()));
            }
            rest = &rest[take..];
        }
        *out = answers;
        Ok(())
    }
    /// Classified inline group read; clears `out`.
    fn read_inline_groups_classified(
        &self,
        reads: &[GroupRead],
        out: &mut Vec<Result<GroupReadAnswer, PersistenceError>>,
    ) -> Result<(), PersistenceError> {
        out.clear();
        let mut answers = Vec::new();
        self.read_inline_groups(reads, &mut answers)?;
        out.extend(answers.into_iter().map(Ok));
        Ok(())
    }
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
    /// Reads stored inode values for at most `READ_OBJECT_LIMIT` ascending
    /// distinct ordinals in ordinal order; clears `out`; absence is omitted.
    fn inode_values(
        &self,
        ordinals: &[u32],
        out: &mut Vec<InodeValueRow>,
    ) -> Result<(), PersistenceError>;
    /// Optional paired inode-value read mirroring [`super::super::PackPersistence::inode_values_pair`].
    fn inode_values_pair(
        &self,
        _ordinals: [&[u32]; 2],
        _out: &mut [Vec<InodeValueRow>; 2],
    ) -> Result<bool, PersistenceError> {
        Ok(false)
    }
    /// Reads at most 8,192 signature rows in insertion order; clears `out`.
    fn signatures(&self, out: &mut Vec<SignatureRow>) -> Result<(), PersistenceError>;
    /// Allocates one consecutive block of pack ids and/or pooled ordinals.
    fn reserve(&self, request: Reserve) -> Result<Reserved, PersistenceError>;
    /// Largest pack a localized read fetches whole.
    fn whole_pack_bytes(&self) -> usize {
        super::super::PACK_READ_PREFIX_BYTES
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
    /// Registers a captured wave before finish; defaults to [`Self::register`].
    fn register_captured(&self, batch: &CatalogPublication) -> Result<Published, PersistenceError> {
        self.register(batch)
    }
    /// Registers the final captured tail wave; defaults to [`Self::register`].
    fn register_captured_tail(
        &self,
        batch: &CatalogPublication,
    ) -> Result<Published, PersistenceError> {
        self.register(batch)
    }
    /// Optional independent catalog connection for overlapped captured waves.
    fn publication_peer(&self) -> Result<Option<Arc<dyn PackCatalog>>, PersistenceError> {
        Ok(None)
    }
    /// Persists an `operation_id -> attempt_id` binding before commit takes effect.
    fn bind_attempt(&self, _binding: &AttemptBinding) -> Result<(), PersistenceError> {
        Err(PersistenceError::BackendUnavailable)
    }
    /// Looks up a caller's `operation_id` to recover an uncertain commit reply.
    fn lookup_operation(
        &self,
        _operation_id: [u8; 16],
    ) -> Result<OperationLookup, PersistenceError> {
        Err(PersistenceError::BackendUnavailable)
    }
    /// Computes a read-only whole-pack vs partially-live waste estimate with
    /// zero external object reads.
    fn estimate_reclamation(&self) -> Result<WholePackReclamationEstimate, PersistenceError> {
        Err(PersistenceError::BackendUnavailable)
    }
}

impl<T: PackCatalog + ?Sized> PackCatalog for Arc<T> {
    fn external_store_id(&self) -> Option<ExternalStoreId> {
        (**self).external_store_id()
    }
    fn catalog_generation(&self) -> Option<u64> {
        (**self).catalog_generation()
    }
    fn placement(&self, info: PackInfo) -> PackPlacement {
        (**self).placement(info)
    }
    fn policy(&self) -> Result<StoragePolicy, PersistenceError> {
        (**self).policy()
    }
    fn locate(
        &self,
        ids: &[ObjectId],
        out: &mut Vec<LocatedObject>,
    ) -> Result<(), PersistenceError> {
        (**self).locate(ids, out)
    }
    fn locate_chains(
        &self,
        roots: &[ObjectId],
        rows: &mut Vec<LocatedObject>,
        chains: &mut LocatedChains,
    ) -> Result<(), PersistenceError> {
        (**self).locate_chains(roots, rows, chains)
    }
    fn locate_chains_with_packs(
        &self,
        roots: &[ObjectId],
        resident: &[i64],
        rows: &mut Vec<LocatedObject>,
        chains: &mut LocatedChains,
        bodies: &mut Vec<PersistedPack>,
    ) -> Result<(), PersistenceError> {
        (**self).locate_chains_with_packs(roots, resident, rows, chains, bodies)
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
        (**self).locate_chains_with_all_packs(roots, resident, rows, chains, bodies, groups)
    }
    fn locate_chains_each(
        &self,
        roots: &[ObjectId],
        rows: &mut Vec<LocatedObject>,
        chains: &mut LocatedChains,
        unpacked: &mut Vec<ObjectId>,
    ) -> Result<(), PersistenceError> {
        (**self).locate_chains_each(roots, rows, chains, unpacked)
    }
    fn locate_packs(
        &self,
        ids: &[i64],
        out: &mut Vec<(i64, CatalogPackLocation)>,
    ) -> Result<(), PersistenceError> {
        (**self).locate_packs(ids, out)
    }
    fn read_inline_packs(
        &self,
        ids: &[i64],
        out: &mut Vec<PersistedPack>,
    ) -> Result<(), PersistenceError> {
        (**self).read_inline_packs(ids, out)
    }
    fn read_inline_groups(
        &self,
        reads: &[GroupRead],
        out: &mut Vec<GroupReadAnswer>,
    ) -> Result<(), PersistenceError> {
        (**self).read_inline_groups(reads, out)
    }
    fn read_inline_groups_classified(
        &self,
        reads: &[GroupRead],
        out: &mut Vec<Result<GroupReadAnswer, PersistenceError>>,
    ) -> Result<(), PersistenceError> {
        (**self).read_inline_groups_classified(reads, out)
    }
    fn read_inline_selection(
        &self,
        id: i64,
        plan: &mut dyn PackReadPlan,
    ) -> Result<PersistedPackRead, PersistenceError> {
        (**self).read_inline_selection(id, plan)
    }
    fn read_inline_scoped(
        &self,
        id: i64,
        plan: &mut dyn PackReadPlan,
    ) -> Result<AcquiredPackRead, PersistenceError> {
        (**self).read_inline_scoped(id, plan)
    }
    fn inode_values(
        &self,
        ordinals: &[u32],
        out: &mut Vec<InodeValueRow>,
    ) -> Result<(), PersistenceError> {
        (**self).inode_values(ordinals, out)
    }
    fn inode_values_pair(
        &self,
        ordinals: [&[u32]; 2],
        out: &mut [Vec<InodeValueRow>; 2],
    ) -> Result<bool, PersistenceError> {
        (**self).inode_values_pair(ordinals, out)
    }
    fn signatures(&self, out: &mut Vec<SignatureRow>) -> Result<(), PersistenceError> {
        (**self).signatures(out)
    }
    fn reserve(&self, request: Reserve) -> Result<Reserved, PersistenceError> {
        (**self).reserve(request)
    }
    fn whole_pack_bytes(&self) -> usize {
        (**self).whole_pack_bytes()
    }
    fn batched_chain_reads(&self) -> bool {
        (**self).batched_chain_reads()
    }
    fn captured_locator_generation(&self) -> Option<u64> {
        (**self).captured_locator_generation()
    }
    fn publication_bytes(&self) -> u64 {
        (**self).publication_bytes()
    }
    fn publication_pack_cost(
        &self,
        pack: &PublishedPack,
    ) -> Result<(usize, u64), PersistenceError> {
        (**self).publication_pack_cost(pack)
    }
    fn register(&self, batch: &CatalogPublication) -> Result<Published, PersistenceError> {
        (**self).register(batch)
    }
    fn register_captured(&self, batch: &CatalogPublication) -> Result<Published, PersistenceError> {
        (**self).register_captured(batch)
    }
    fn register_captured_tail(
        &self,
        batch: &CatalogPublication,
    ) -> Result<Published, PersistenceError> {
        (**self).register_captured_tail(batch)
    }
    fn publication_peer(&self) -> Result<Option<Arc<dyn PackCatalog>>, PersistenceError> {
        (**self).publication_peer()
    }
    fn bind_attempt(&self, binding: &AttemptBinding) -> Result<(), PersistenceError> {
        (**self).bind_attempt(binding)
    }
    fn lookup_operation(
        &self,
        operation_id: [u8; 16],
    ) -> Result<OperationLookup, PersistenceError> {
        (**self).lookup_operation(operation_id)
    }
    fn estimate_reclamation(&self) -> Result<WholePackReclamationEstimate, PersistenceError> {
        (**self).estimate_reclamation()
    }
}

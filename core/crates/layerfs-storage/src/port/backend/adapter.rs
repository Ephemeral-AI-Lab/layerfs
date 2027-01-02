//! `CatalogBackend<C, E>` implementing `PackPersistence` over a catalog and
//! immutable external pack store.

use super::super::{
    previous_committed, AcquiredPackRead, GroupRead, GroupReadAnswer, GroupTaker, PackPersistence,
    PackRange, PackReadPlan, PersistedPack, PersistedPackRead, PersistenceError, Publication,
    Published, PublishedPack, Reserve, Reserved,
};
use super::catalog::{validate_publication, CatalogPackLocation, CatalogPublication, PackCatalog};
use super::external::{
    validate_and_index_published_pack, validate_pack_bounds, ConfirmedExternalPack,
    ExternalPackKey, ExternalPackStore, PackPlacement,
};
use super::protocol::verify_split_pack_record;
use crate::encoding::codec::DecompressionWorkspace;
use crate::location::{
    InodeValueRow, LocatedChains, LocatedObject, PackDomain, PackInfo, SignatureRow,
};
use crate::policy::{self, StoragePolicy};
use layerfs_content::ObjectId;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{mpsc, Arc};
use std::time::Instant;

/// Adapts a [`PackCatalog`] and [`ExternalPackStore`] to [`PackPersistence`].
pub struct CatalogBackend<C, E> {
    catalog: C,
    external: Arc<E>,
}

impl<C: PackCatalog, E: ExternalPackStore> CatalogBackend<C, E> {
    /// Builds a backend adapter, verifying that if `catalog` names an external
    /// store identity, it matches `external.store_id()`.
    pub fn new(catalog: C, external: E) -> Result<Self, PersistenceError> {
        let external = Arc::new(external);
        if let Some(expected) = catalog.external_store_id() {
            if expected != external.store_id() {
                return Err(PersistenceError::Malformed);
            }
        }
        Ok(Self { catalog, external })
    }

    /// Borrows the underlying catalog.
    pub const fn catalog(&self) -> &C {
        &self.catalog
    }

    /// Borrows the underlying external pack store.
    pub fn external(&self) -> &E {
        &self.external
    }

    /// Validates `batch` once and pre-derives all external keys before issuing
    /// any upload, then confirms each external pack via
    /// [`ConfirmedExternalPack::confirm_with_key`].
    pub fn prepare_publication(
        &self,
        batch: &Publication,
    ) -> Result<CatalogPublication, PersistenceError> {
        self.prepare_publication_with_deadline(batch, None)
    }

    /// Same as [`Self::prepare_publication`], threading an explicit per-attempt
    /// `deadline` to the external pack store.
    pub fn prepare_publication_with_deadline(
        &self,
        batch: &Publication,
        deadline: Option<Instant>,
    ) -> Result<CatalogPublication, PersistenceError> {
        let catalog_generation = self.catalog.catalog_generation();
        let byte_limit = self.catalog.publication_bytes();
        validate_publication(batch, byte_limit)?;
        let mut inline_packs = Vec::new();
        let mut pending_external: Vec<(&PublishedPack, ExternalPackKey)> = Vec::new();
        let mut batch_indices: BTreeMap<i64, (PackInfo, Vec<u8>, Vec<u8>)> = BTreeMap::new();
        let mut seen_keys = BTreeSet::new();
        let mut decomp = DecompressionWorkspace::new().map_err(|_| PersistenceError::Malformed)?;
        let catalog_store_id = self.catalog.external_store_id();
        let external_store_id = self.external.store_id();
        for pack in &batch.packs {
            let info = pack.info();
            let (directory, record_index) = validate_and_index_published_pack(pack, &mut decomp)?;
            match self.catalog.placement(info) {
                PackPlacement::Inline => {
                    inline_packs.push(pack.clone());
                }
                PackPlacement::External => {
                    if catalog_store_id != Some(external_store_id) {
                        return Err(PersistenceError::Malformed);
                    }
                    let key = self.external.pack_key(info)?;
                    if !seen_keys.insert(key.as_str().to_owned()) {
                        return Err(PersistenceError::Malformed);
                    }
                    pending_external.push((pack, key));
                }
            }
            batch_indices.insert(info.pack_id, (info, directory, record_index));
        }
        // Validate every same-batch object location before issuing any external PUT.
        let mut seen_positions = BTreeSet::new();
        for loc in &batch.objects {
            if !seen_positions.insert((loc.pack_id, loc.group_number, loc.record_number)) {
                return Err(PersistenceError::Malformed);
            }
            if let Some((info, dir, rec_idx)) = batch_indices.get(&loc.pack_id) {
                verify_split_pack_record(*info, dir, rec_idx, loc)?;
            }
        }
        let mut external_packs = Vec::with_capacity(pending_external.len());
        for (pack, key) in pending_external {
            let (_, directory, record_index) = batch_indices
                .remove(&pack.info().pack_id)
                .ok_or(PersistenceError::Malformed)?;
            external_packs.push(ConfirmedExternalPack::confirm_with_key(
                &*self.external,
                pack,
                key,
                directory,
                record_index,
                deadline,
            )?);
        }
        let bound_store_id = if external_packs.is_empty() {
            catalog_store_id
        } else {
            Some(external_store_id)
        };
        CatalogPublication::from_prevalidated(
            bound_store_id,
            catalog_generation,
            inline_packs,
            external_packs,
            batch.objects.clone(),
            batch.bases.clone(),
            batch.depths.clone(),
            batch.inode_values.clone(),
            batch.signatures.clone(),
            batch.release_ordinals,
        )
    }

    fn locate_map(
        &self,
        ids: &[i64],
    ) -> Result<BTreeMap<i64, CatalogPackLocation>, PersistenceError> {
        if ids.iter().any(|id| *id <= 0) {
            return Err(PersistenceError::Malformed);
        }
        let unique: Vec<i64> = ids
            .iter()
            .copied()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let mut map = BTreeMap::new();
        for chunk in unique.chunks(policy::READ_OBJECT_LIMIT) {
            let requested: BTreeSet<i64> = chunk.iter().copied().collect();
            let mut locs = Vec::with_capacity(chunk.len());
            self.catalog.locate_packs(chunk, &mut locs)?;
            for (got, loc) in locs {
                if !requested.contains(&got)
                    || loc.info().pack_id != got
                    || map.insert(got, loc).is_some()
                {
                    return Err(PersistenceError::Malformed);
                }
            }
        }
        Ok(map)
    }

    fn resolve_one(&self, id: i64) -> Result<CatalogPackLocation, PersistenceError> {
        if id <= 0 {
            return Err(PersistenceError::Malformed);
        }
        let mut map = self.locate_map(&[id])?;
        map.remove(&id).ok_or(PersistenceError::Missing)
    }

    fn read_external_pack(
        &self,
        info: PackInfo,
        key: &ExternalPackKey,
    ) -> Result<PersistedPack, PersistenceError> {
        validate_pack_bounds(info)?;
        let body = self.external.read_pack(key, info.length, None)?;
        if body.len() != info.length {
            return Err(PersistenceError::Malformed);
        }
        PersistedPack::authenticate(info, body)
    }

    fn read_external_group(
        &self,
        read: &GroupRead,
        key: &ExternalPackKey,
        allow_short: bool,
    ) -> Result<GroupReadAnswer, PersistenceError> {
        if read.ranges.is_empty() {
            return self
                .read_external_pack(read.pack, key)
                .map(GroupReadAnswer::Whole);
        }
        let mut bodies = Vec::with_capacity(read.ranges.len());
        let mut prev_end = 0usize;
        for range in &read.ranges {
            let end = range
                .offset
                .checked_add(range.length)
                .ok_or(PersistenceError::Malformed)?;
            if range.length == 0
                || range.length > policy::SINGLETON_PACK_LIMIT
                || range.offset < prev_end
            {
                return Err(PersistenceError::Malformed);
            }
            prev_end = end;
            if range.offset >= read.pack.length {
                if allow_short && read.short {
                    bodies.push(Vec::new());
                    continue;
                }
                return Err(PersistenceError::Malformed);
            }
            let length = if end > read.pack.length {
                if allow_short && read.short {
                    read.pack.length - range.offset
                } else {
                    return Err(PersistenceError::Malformed);
                }
            } else {
                range.length
            };
            let actual = self.external.read_range(
                key,
                PackRange {
                    offset: range.offset,
                    length,
                },
                read.pack.length,
                None,
            )?;
            if actual.len() != length {
                return Err(PersistenceError::Malformed);
            }
            bodies.push(actual);
        }
        Ok(GroupReadAnswer::Ranges(bodies))
    }
}

fn capacity_refusal() -> PersistenceError {
    PersistenceError::Refused {
        status: "Capacity".to_owned(),
    }
}

fn check_group_answer(
    read: &GroupRead,
    expected_info: PackInfo,
    answer: &GroupReadAnswer,
    allow_short: bool,
) -> Result<(), PersistenceError> {
    match answer {
        GroupReadAnswer::Whole(pack) => {
            if pack.info() != expected_info {
                return Err(PersistenceError::Malformed);
            }
            Ok(())
        }
        GroupReadAnswer::Ranges(bodies) => {
            if read.ranges.is_empty() || bodies.len() != read.ranges.len() {
                return Err(PersistenceError::Malformed);
            }
            for (range, body) in read.ranges.iter().zip(bodies) {
                let end = range
                    .offset
                    .checked_add(range.length)
                    .ok_or(PersistenceError::Malformed)?;
                let expected_len = if allow_short && read.short {
                    end.min(expected_info.length).saturating_sub(range.offset)
                } else {
                    if end > expected_info.length {
                        return Err(PersistenceError::Malformed);
                    }
                    range.length
                };
                if body.len() != expected_len {
                    return Err(PersistenceError::Malformed);
                }
            }
            Ok(())
        }
    }
}

fn requested_group_bytes(
    read: &GroupRead,
    range_budget: &mut usize,
) -> Result<usize, PersistenceError> {
    if read.pack.pack_id <= 0
        || !(32..=policy::SINGLETON_PACK_LIMIT).contains(&read.pack.length)
        || (read.pack.domain == PackDomain::Metadata && read.pack.length > policy::PACK_LIMIT)
    {
        return Err(PersistenceError::Malformed);
    }
    if read.ranges.is_empty() {
        return Ok(read.pack.length);
    }
    if read.ranges.len() > *range_budget {
        return Err(PersistenceError::Malformed);
    }
    *range_budget -= read.ranges.len();
    let mut sum = 0usize;
    let mut prev_end = 0usize;
    for range in &read.ranges {
        let end = range
            .offset
            .checked_add(range.length)
            .ok_or(PersistenceError::Malformed)?;
        if range.length == 0
            || range.length > policy::SINGLETON_PACK_LIMIT
            || range.offset < prev_end
        {
            return Err(PersistenceError::Malformed);
        }
        prev_end = end;
        sum = sum
            .checked_add(range.length)
            .ok_or(PersistenceError::Malformed)?;
    }
    Ok(sum)
}

fn read_from_whole_body(
    body: &[u8],
    offset: usize,
    buf: &mut [u8],
) -> Result<(), PersistenceError> {
    let end = offset
        .checked_add(buf.len())
        .ok_or(PersistenceError::Malformed)?;
    let slice = body.get(offset..end).ok_or(PersistenceError::Malformed)?;
    buf.copy_from_slice(slice);
    Ok(())
}

impl<C: PackCatalog, E: ExternalPackStore + 'static> PackPersistence for CatalogBackend<C, E> {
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
    fn read_groups(
        &self,
        reads: &[GroupRead],
        out: &mut Vec<GroupReadAnswer>,
    ) -> Result<(), PersistenceError> {
        out.clear();
        if reads.is_empty() {
            return Ok(());
        }
        if reads.len() > policy::READ_OBJECT_LIMIT {
            return Err(PersistenceError::Malformed);
        }
        let mut range_budget = policy::READ_OBJECT_LIMIT;
        let mut total = 0usize;
        for read in reads {
            total = total
                .checked_add(requested_group_bytes(read, &mut range_budget)?)
                .ok_or_else(capacity_refusal)?;
        }
        if total > policy::DEPENDENCY_PACK_CACHE_BYTES
            && !(reads.len() == 1 && total <= policy::SINGLETON_PACK_LIMIT)
        {
            return Err(capacity_refusal());
        }
        let ids: Vec<i64> = reads.iter().map(|read| read.pack.pack_id).collect();
        let map = self.locate_map(&ids)?;
        let mut inline_reads = Vec::new();
        for read in reads {
            let loc = map
                .get(&read.pack.pack_id)
                .ok_or(PersistenceError::Missing)?;
            if loc.info() != read.pack {
                return Err(PersistenceError::Malformed);
            }
            if matches!(loc, CatalogPackLocation::Inline { .. }) {
                inline_reads.push(read.clone());
            }
        }
        let mut inline_answers = Vec::new();
        if !inline_reads.is_empty() {
            self.catalog
                .read_inline_groups(&inline_reads, &mut inline_answers)?;
            if inline_answers.len() != inline_reads.len() {
                return Err(PersistenceError::Malformed);
            }
        }
        let mut inline_iter = inline_answers.into_iter();
        out.reserve(reads.len());
        for read in reads {
            match map.get(&read.pack.pack_id).ok_or_else(|| {
                out.clear();
                PersistenceError::Missing
            })? {
                CatalogPackLocation::Inline { info } => {
                    let answer = inline_iter.next().ok_or_else(|| {
                        out.clear();
                        PersistenceError::Malformed
                    })?;
                    if let Err(err) = check_group_answer(read, *info, &answer, true) {
                        out.clear();
                        return Err(err);
                    }
                    out.push(answer);
                }
                CatalogPackLocation::External { key, .. } => {
                    match self.read_external_group(read, key, true) {
                        Ok(answer) => out.push(answer),
                        Err(err) => {
                            out.clear();
                            return Err(err);
                        }
                    }
                }
            }
        }
        Ok(())
    }
    fn read_groups_classified(
        &self,
        reads: &[GroupRead],
        out: &mut Vec<Result<GroupReadAnswer, PersistenceError>>,
    ) -> Result<(), PersistenceError> {
        out.clear();
        if reads.is_empty() {
            return Ok(());
        }
        let max_items = policy::READ_OBJECT_LIMIT * 2;
        if reads.len() > max_items {
            return Err(PersistenceError::Malformed);
        }
        let mut range_budget = max_items;
        let mut total = 0usize;
        for read in reads {
            total = total
                .checked_add(requested_group_bytes(read, &mut range_budget)?)
                .filter(|sum| *sum <= policy::GROUP_READ_BYTES)
                .ok_or(PersistenceError::Malformed)?;
        }
        let ids: Vec<i64> = reads.iter().map(|read| read.pack.pack_id).collect();
        let map = self.locate_map(&ids)?;
        let mut inline_reads = Vec::new();
        for read in reads {
            if let Some(loc) = map.get(&read.pack.pack_id) {
                if loc.info() == read.pack && matches!(loc, CatalogPackLocation::Inline { .. }) {
                    inline_reads.push(read.clone());
                }
            }
        }
        let mut inline_answers = Vec::new();
        if !inline_reads.is_empty() {
            self.catalog
                .read_inline_groups_classified(&inline_reads, &mut inline_answers)?;
            if inline_answers.len() != inline_reads.len() {
                return Err(PersistenceError::Malformed);
            }
        }
        let mut inline_iter = inline_answers.into_iter();
        out.reserve(reads.len());
        for read in reads {
            match map.get(&read.pack.pack_id) {
                None => out.push(Err(PersistenceError::Missing)),
                Some(loc) if loc.info() != read.pack => {
                    out.push(Err(PersistenceError::Malformed));
                }
                Some(CatalogPackLocation::Inline { info }) => {
                    let answer = inline_iter.next().ok_or_else(|| {
                        out.clear();
                        PersistenceError::Malformed
                    })?;
                    let checked = answer.and_then(|item| {
                        check_group_answer(read, *info, &item, false)?;
                        Ok(item)
                    });
                    match checked {
                        Ok(item) => out.push(Ok(item)),
                        Err(err @ (PersistenceError::Missing | PersistenceError::Malformed)) => {
                            out.push(Err(err));
                        }
                        Err(err) => {
                            out.clear();
                            return Err(err);
                        }
                    }
                }
                Some(CatalogPackLocation::External { key, .. }) => {
                    match self.read_external_group(read, key, false) {
                        Ok(item) => out.push(Ok(item)),
                        Err(err @ (PersistenceError::Missing | PersistenceError::Malformed)) => {
                            out.push(Err(err));
                        }
                        Err(err) => {
                            out.clear();
                            return Err(err);
                        }
                    }
                }
            }
        }
        Ok(())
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
        let unique: Vec<i64> = ids
            .iter()
            .copied()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let map = self.locate_map(&unique)?;
        let mut total = 0usize;
        let mut inline_ids = Vec::new();
        for id in &unique {
            let loc = map.get(id).ok_or(PersistenceError::Missing)?;
            let info = loc.info();
            if !(32..=policy::SINGLETON_PACK_LIMIT).contains(&info.length)
                || (info.domain == PackDomain::Metadata && info.length > policy::PACK_LIMIT)
            {
                return Err(PersistenceError::Malformed);
            }
            total = total
                .checked_add(info.length)
                .ok_or_else(capacity_refusal)?;
            if matches!(loc, CatalogPackLocation::Inline { .. }) {
                inline_ids.push(*id);
            }
        }
        if total > policy::DEPENDENCY_PACK_CACHE_BYTES
            && !(unique.len() == 1 && total <= policy::SINGLETON_PACK_LIMIT)
        {
            return Err(capacity_refusal());
        }
        let mut fetched: BTreeMap<i64, PersistedPack> = BTreeMap::new();
        if !inline_ids.is_empty() {
            let mut inline_packs = Vec::with_capacity(inline_ids.len());
            self.catalog
                .read_inline_packs(&inline_ids, &mut inline_packs)?;
            if inline_packs.len() != inline_ids.len() {
                return Err(PersistenceError::Malformed);
            }
            for (expected_id, pack) in inline_ids.into_iter().zip(inline_packs) {
                let expected_info = map
                    .get(&expected_id)
                    .ok_or(PersistenceError::Malformed)?
                    .info();
                if pack.info() != expected_info {
                    return Err(PersistenceError::Malformed);
                }
                fetched.insert(expected_id, pack);
            }
        }
        for id in &unique {
            if let Some(CatalogPackLocation::External { info, key, .. }) = map.get(id) {
                let pack = self.read_external_pack(*info, key)?;
                fetched.insert(*id, pack);
            }
        }
        out.reserve(unique.len());
        for id in unique {
            let pack = fetched.remove(&id).ok_or(PersistenceError::Missing)?;
            out.push(pack);
        }
        Ok(())
    }
    fn read_pack_selection(
        &self,
        id: i64,
        plan: &mut dyn PackReadPlan,
    ) -> Result<PersistedPackRead, PersistenceError> {
        match self.resolve_one(id)? {
            CatalogPackLocation::Inline { .. } => self.catalog.read_inline_selection(id, plan),
            CatalogPackLocation::External { info, key, .. } => {
                validate_pack_bounds(info)?;
                // Single bounded GET instead of 256 sequential 64 KiB scan GETs.
                let body = self.external.read_pack(&key, info.length, None)?;
                if body.len() != info.length {
                    return Err(PersistenceError::Malformed);
                }
                PersistedPackRead::acquire(info, plan, |offset, buf| {
                    read_from_whole_body(&body, offset, buf)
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
            CatalogPackLocation::Inline { .. } => self.catalog.read_inline_scoped(id, plan),
            CatalogPackLocation::External { info, key, .. } => {
                AcquiredPackRead::acquire(info, plan, |offset, buf| {
                    read_external_slice(&*self.external, &key, info.length, offset, buf)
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
    fn publish_captured(&self, batch: &Publication) -> Result<Published, PersistenceError> {
        let prepared = self.prepare_publication(batch)?;
        self.catalog.register_captured(&prepared)
    }
    fn publish_captured_after(
        &self,
        batch: &Publication,
        after: Option<mpsc::Receiver<bool>>,
    ) -> Result<Published, PersistenceError> {
        // Upload external packs before waiting on the previous wave; register
        // only after the previous wave committed.
        let prepared = self.prepare_publication(batch)?;
        previous_committed(after)?;
        self.catalog.register_captured(&prepared)
    }
    fn publish_captured_tail(&self, batch: &Publication) -> Result<Published, PersistenceError> {
        let prepared = self.prepare_publication(batch)?;
        self.catalog.register_captured_tail(&prepared)
    }
    fn publication_peer(&self) -> Result<Option<Arc<dyn PackPersistence>>, PersistenceError> {
        match self.catalog.publication_peer()? {
            None => Ok(None),
            Some(peer) => {
                if peer.external_store_id() != self.catalog.external_store_id() {
                    return Err(PersistenceError::Malformed);
                }
                Ok(Some(Arc::new(CatalogBackend {
                    catalog: peer,
                    external: Arc::clone(&self.external),
                })))
            }
        }
    }
}

fn read_external_slice<E: ExternalPackStore + ?Sized>(
    store: &E,
    key: &ExternalPackKey,
    expected_total_len: usize,
    offset: usize,
    buf: &mut [u8],
) -> Result<(), PersistenceError> {
    if buf.is_empty() {
        return Ok(());
    }
    if buf.len() > policy::SINGLETON_PACK_LIMIT {
        return Err(PersistenceError::Malformed);
    }
    let end = offset
        .checked_add(buf.len())
        .ok_or(PersistenceError::Malformed)?;
    if end > expected_total_len {
        return Err(PersistenceError::Malformed);
    }
    let bytes = store.read_range(
        key,
        PackRange {
            offset,
            length: buf.len(),
        },
        expected_total_len,
        None,
    )?;
    if bytes.len() != buf.len() {
        return Err(PersistenceError::Malformed);
    }
    buf.copy_from_slice(&bytes);
    Ok(())
}

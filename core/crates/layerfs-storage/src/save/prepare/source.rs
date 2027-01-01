//! A save's bounded immutable wave view over committed physical input.
use super::super::publish::seal::Packer;
use crate::{
    encoding::delta::read::locator_key,
    error::StorageResult,
    location::{ObjectLocation, SignatureRow, Source},
    read::Fetch,
};
use layerfs_content::{inode_leaf::INODE_VALUE_BYTES, ObjectId};
use std::{cell::RefCell, collections::BTreeMap};
pub(crate) struct WaveSource<'a> {
    pub(crate) fetch: &'a Fetch,
    pub(crate) packer: &'a Packer,
    pub(crate) signatures: &'a RefCell<BTreeMap<usize, SignatureRow>>,
    /// Values this Save assigned and has not published yet, by ordinal.
    pub(crate) values: &'a BTreeMap<u32, [u8; INODE_VALUE_BYTES]>,
}
impl WaveSource<'_> {
    /// The location of `id` that this Save made and has not stored:
    /// `Some(None)` before it is sealed. Until its record is stored, `id` means
    /// that one to the Save. Another writer may have stored the object, and a
    /// read that does not see the packer (a winner's chain, a walk ahead of a
    /// read) may have kept that location: here it is neither an answer nor a
    /// chain cost (#1439).
    fn own(&self, id: ObjectId) -> StorageResult<Option<Option<ObjectLocation>>> {
        let own = match self.packer.held(id) {
            Some(place) => Some(place),
            None => self.fetch.held_location(id)?.map(Some),
        };
        if own.is_some() {
            self.fetch.unstored_met.set(true);
        }
        Ok(own)
    }
}
impl Source for WaveSource<'_> {
    fn ordered_dependencies(&self) -> bool {
        false
    }
    fn location(&self, id: ObjectId, ceiling: i64) -> StorageResult<Option<ObjectLocation>> {
        match self.own(id)? {
            Some(place) => Ok(place),
            None => self.fetch.location(id, ceiling),
        }
    }
    fn base_location(&self, id: ObjectId, ceiling: i64) -> StorageResult<Option<ObjectLocation>> {
        // A record that names an unsealed one is not this Save's.
        match self.own(id)?.flatten() {
            Some(row) => Ok(Some(row)),
            None => self.fetch.base_location(id, ceiling),
        }
    }
    fn chain_base(
        &self,
        child: &ObjectLocation,
        id: ObjectId,
        ceiling: i64,
    ) -> StorageResult<Option<ObjectLocation>> {
        match self.crosses(child, id) {
            true => self.fetch.stored_location(id),
            false => self.base_location(id, ceiling),
        }
    }
    fn crosses(&self, child: &ObjectLocation, id: ObjectId) -> bool {
        let own = |row: ObjectLocation| locator_key(&row) == locator_key(child);
        let crossed = (self.packer.holds(id) || self.fetch.held_has(&id))
            && !self.packer.location(child.object_id).is_some_and(own)
            && !self.fetch.held_row(child);
        if crossed {
            self.fetch.unstored_met.set(true);
        }
        self.fetch.crossed(crossed)
    }
    fn locate_batch(&self, ids: &[ObjectId], ceiling: i64) -> StorageResult<Vec<ObjectLocation>> {
        let mut out = Vec::with_capacity(ids.len());
        let mut missing = Vec::new();
        for id in ids {
            // Check local held maps directly without flipping `unstored_met`.
            let own = match self.packer.held(*id) {
                Some(place) => Some(place),
                None => self.fetch.held_location(*id)?.map(Some),
            };
            match own {
                Some(Some(place)) => out.push(place),
                Some(None) => {}
                None => missing.push(*id),
            }
        }
        for page in missing.chunks(crate::policy::READ_OBJECT_LIMIT) {
            self.fetch.locate(page)?;
            for &id in page {
                if let Some(place) = self.fetch.location(id, ceiling)? {
                    out.push(place);
                }
            }
        }
        Ok(out)
    }
    fn located(&self, id: ObjectId) -> bool {
        self.fetch.located_here(&id)
    }
    fn pack_bytes(&self, id: i64) -> StorageResult<Vec<u8>> {
        match self.packer.sealed(id) {
            Some(sealed) => Ok(sealed.pack.body().as_ref().clone()),
            None => self.fetch.pack_bytes(id),
        }
    }
    fn validate_cached_pack(&self, info: crate::location::PackInfo) -> StorageResult<()> {
        if let Some(sealed) = self.packer.sealed(info.pack_id) {
            if sealed.pack.info() != info {
                return Err(crate::StorageError::Integrity(
                    "private sealed descriptor changed",
                ));
            }
            Ok(())
        } else {
            self.fetch.validate_cached_pack(info)
        }
    }
    fn acquire_groups(
        &self,
        id: i64,
        groups: &[usize],
        whole_for_reuse: bool,
    ) -> StorageResult<crate::encoding::PackAcquisition> {
        if let Some(sealed) = self.packer.sealed(id) {
            return Ok(crate::encoding::PackAcquisition::Whole {
                info: Some(sealed.pack.info()),
                body: sealed.pack.body().clone(),
            });
        }
        self.fetch.acquire_groups(id, groups, whole_for_reuse)
    }
    fn acquire_groups_lending(
        &self,
        id: i64,
        groups: &[usize],
        whole_for_reuse: bool,
        lend: &mut dyn FnMut(usize) -> Option<Vec<u8>>,
    ) -> StorageResult<crate::encoding::PackAcquisition> {
        match self.packer.sealed(id) {
            Some(_) => self.acquire_groups(id, groups, whole_for_reuse),
            None => self
                .fetch
                .acquire_groups_lending(id, groups, whole_for_reuse, lend),
        }
    }
    /// This Save's unpublished values are answered from memory; the stored
    /// ones are asked for together.
    fn inode_values(&self, ordinals: &[u32]) -> StorageResult<Vec<[u8; INODE_VALUE_BYTES]>> {
        let stored: Vec<u32> = ordinals
            .iter()
            .copied()
            .filter(|ordinal| !self.values.contains_key(ordinal))
            .collect();
        let mut stored = if stored.is_empty() {
            Vec::new()
        } else {
            self.fetch.inode_values(&stored)?
        }
        .into_iter();
        ordinals
            .iter()
            .map(|ordinal| match self.values.get(ordinal) {
                Some(value) => Ok(*value),
                None => stored
                    .next()
                    .ok_or(crate::StorageError::Integrity("metadata ordinal missing")),
            })
            .collect()
    }
    fn signatures(&self) -> StorageResult<Vec<SignatureRow>> {
        self.fetch.signatures()
    }
    fn write_signatures(&self, rows: &[SignatureRow]) -> StorageResult<usize> {
        for row in rows {
            self.signatures.borrow_mut().insert(row.slot, *row);
        }
        Ok(rows.len())
    }
    fn note_pack_evictions(&self, entries: u64, bytes: u64) {
        self.fetch.note_pack_evictions(entries, bytes);
    }
    fn note_pack_directory_validation(&self, groups: usize, entries: usize) {
        self.fetch.note_pack_directory_validation(groups, entries);
    }
    fn note_pack_cache_hit(&self) {
        self.fetch.note_pack_cache_hit();
    }
    fn prefetch_chain(
        &self,
        location: &ObjectLocation,
        packs: &mut crate::encoding::PackCache,
    ) -> StorageResult<()> {
        match self.packer.location(location.object_id) {
            Some(_) => Ok(()),
            None => self.fetch.prefetch_chain(location, packs),
        }
    }
    fn locate_ahead(
        &self,
        child: &ObjectLocation,
        base: ObjectId,
        packs: &crate::encoding::PackCache,
        workspace: &mut crate::encoding::codec::DecompressionWorkspace,
    ) -> StorageResult<()> {
        match self.packer.location(child.object_id) {
            Some(_) => Ok(()),
            None => self.fetch.locate_ahead(child, base, packs, workspace),
        }
    }
    fn bind_base(&self, child: &ObjectLocation, base: Option<ObjectId>) -> StorageResult<()> {
        self.fetch.bind_base(child, base)
    }
    fn recounts(&self) -> bool {
        self.fetch.save_settles()
    }
    fn unpublished(&self, id: ObjectId) -> bool {
        self.packer.location(id).is_some() || self.fetch.unpublished(id)
    }
    fn hinted(&self, id: ObjectId) -> bool {
        self.packer.location(id).is_none() && self.fetch.hinted(id)
    }
    fn settled(&self, id: ObjectId) -> bool {
        self.packer.location(id).is_none() && self.fetch.settled(id)
    }
    fn drop_hints(&self, chain: &[ObjectId]) -> StorageResult<bool> {
        self.fetch.drop_hints(chain)
    }
}

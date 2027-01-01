//! Authenticated same-save reads from bounded pending state or sealed bytes.
use super::{state::State, Save};
use crate::{
    error::{StorageError, StorageResult},
    policy::READ_CANONICAL_BYTES_LIMIT,
    read::{CapturedLocators, LocatorMode},
    save::select::counters::LocateSite,
};
use layerfs_content::{AuthenticatedObjects, ContentResult, ObjectId};
use layerfs_telemetry::timer::TimingScope;
use std::sync::Arc;

impl Save<'_> {
    /// Reads accepted pending objects or authenticated registered canonical bytes.
    pub fn read_objects(&self, ids: &[ObjectId]) -> StorageResult<Vec<Vec<u8>>> {
        self.read_with_locators(ids, None, usize::MAX)
    }
    fn read_with_locators(
        &self,
        ids: &[ObjectId],
        locators: Option<&Arc<CapturedLocators>>,
        budget: usize,
    ) -> StorageResult<Vec<Vec<u8>>> {
        if self.terminal.get() {
            return Err(StorageError::Aborted);
        }
        let result = self.read_inner(ids, locators, budget.min(READ_CANONICAL_BYTES_LIMIT));
        if result.is_err() {
            self.terminal.set(true);
            self.state.borrow_mut().release_ahead();
        }
        result
    }
    /// Canonical lengths of `ids` (#272): this Save's own pending, deferred,
    /// resolved and sealed objects from memory, the rest from one
    /// authoritative locate, no body fetched. Nothing is sealed or
    /// reserved. `None` when one is absent; a failure makes the Save
    /// terminal, as a failed read does.
    pub fn canonical_lengths(&self, ids: &[ObjectId]) -> StorageResult<Option<Vec<usize>>> {
        if self.terminal.get() {
            return Err(StorageError::Aborted);
        }
        let result = {
            let state = self.state.borrow();
            let storage = state.storage;
            let _published = storage.source.serving_published();
            let _site = storage.source.locate_site(LocateSite::Read);
            crate::read::canonical_lengths(storage, ids, false, |id| known_length(&state, id))
        };
        if result.is_err() {
            self.terminal.set(true);
            self.state.borrow_mut().release_ahead();
        }
        result
    }
    fn read_inner(
        &self,
        ids: &[ObjectId],
        locators: Option<&Arc<CapturedLocators>>,
        limit: usize,
    ) -> StorageResult<Vec<Vec<u8>>> {
        let mut state = self.state.borrow_mut();
        let storage = state.storage;
        let _published = storage.source.serving_published();
        let _site = storage.source.locate_site(LocateSite::Read);
        let remote_capture = self.captured.get()
            && self.join_metadata_reads
            && storage.source.metadata.batched_chain_reads();
        let _compact_inodes = storage.source.compact_inode_packs(remote_capture);
        let _paired = storage.source.pairing_inode_values(remote_capture);
        let _locators = storage.source.scoped_locators(
            locators
                .filter(|_| remote_capture)
                .map(|cache| LocatorMode::Reuse(cache.clone())),
        );
        let capacities = state.storage.capacities();
        if ids.len() > capacities.read_objects {
            return Err(StorageError::CapacityExceeded {
                what: "storage.read_objects",
                limit: capacities.read_objects as u64,
                actual: ids.len() as u64,
            });
        }
        state.storage.source.begin_demand(false);
        state.check_noted(ids)?;
        // This Save's own pending and sealed objects are read from it; only
        // the rest are located in the Store.
        let (places, stored): (Vec<usize>, Vec<ObjectId>) = ids
            .iter()
            .copied()
            .enumerate()
            .filter(|(_, id)| !held_here(&state, *id))
            .unzip();
        if self.join_metadata_reads {
            storage.source.locate_for_save(&stored, &mut state.packs)?;
        } else {
            storage.source.locate(&stored)?;
        }
        if ids.iter().any(|id| state.packer.pending(*id)) {
            let required = state.packer.finish_pack_bound();
            state.reserve_packs(required)?;
            let State {
                packer,
                compression,
                next_pack,
                pack_end,
                ..
            } = &mut *state;
            packer.seal_pending(ids, compression, next_pack, *pack_end)?;
        }
        use crate::location::Source;
        let declared = ids.iter().try_fold(0usize, |bytes, id| {
            let length = match known_length(&state, *id) {
                Some(length) => length,
                None => {
                    let stored = state.storage.source.location(*id, i64::MAX)?;
                    stored
                        .ok_or(StorageError::ObjectMissing(*id))?
                        .canonical_length
                }
            };
            bytes
                .checked_add(length)
                .ok_or(StorageError::Integrity("read bytes"))
        })?;
        if declared > limit {
            return Err(StorageError::CapacityExceeded {
                what: "storage.read_canonical_bytes",
                limit: limit as u64,
                actual: declared as u64,
            });
        }
        // Stored objects a page resolved, by demand position.
        let mut paged: Vec<Option<Vec<u8>>> = vec![None; ids.len()];
        if stored.len() > 1 {
            // Walk stored chains only after the demand passes its byte limit.
            // Locate them once for this demand, including the
            // inode leaves prepared below. begin_demand(false) disables
            // hinted locators, so failures from this authoritative walk
            // propagate. Group fetching handles advisory pack hints itself.
            // Each root with its place in the demand.
            let mut roots = places
                .iter()
                .zip(&stored)
                .map(|(&place, id)| {
                    let row = state.storage.source.location(*id, i64::MAX)?;
                    Ok((place, row.ok_or(StorageError::ObjectMissing(*id))?))
                })
                .collect::<StorageResult<Vec<_>>>()?;
            // As the Reader does (#272 P1b): by physical place, one page of
            // groups (one `read_groups` of at most the pack cache's bound)
            // at a time, its chains walked and its objects resolved before
            // the next page is read. A provider that pages nothing walks
            // every chain at once and acquires pack by pack, as before.
            roots.sort_unstable_by_key(|(_, row)| {
                (row.pack_id, row.group_number, row.record_number)
            });
            let sorted: Vec<_> = roots.iter().map(|(_, row)| *row).collect();
            let ahead: Vec<ObjectId> = sorted.iter().map(|row| row.object_id).collect();
            let mut start = 0;
            while start < sorted.len() {
                let State {
                    storage,
                    packs,
                    decode,
                    groups,
                    ..
                } = &mut *state;
                // The rows the next page covers; none where nothing pages.
                let n = storage.source.page_rows(&sorted[start..], packs)?;
                let end = if n == 0 { sorted.len() } else { start + n };
                let cohort = &sorted[start..end];
                crate::read::prefetch_chains(&storage.source, cohort, packs, decode, groups)?;
                if n == 0 {
                    break;
                }
                // Each object with the rest of the sorted demand as lookahead.
                for (at, &(place, _)) in (start..end).zip(&roots[start..end]) {
                    paged[place] = Some(state.resolve_demand(ahead[at], &ahead[at..])?);
                }
                start = end;
            }
        }
        let mut out = Vec::with_capacity(ids.len());
        let mut bytes = 0usize;
        for (at, id) in ids.iter().enumerate() {
            let value = if let Some(value) = paged[at].take() {
                value
            } else if let Some(canonical) = state
                .pending
                .pending_canonical(*id)
                .or_else(|| state.deferred.canonical(*id))
            {
                canonical.to_vec()
            } else {
                state.resolve_demand(*id, &ids[at..])?
            };
            bytes = bytes
                .checked_add(value.len())
                .ok_or(StorageError::Integrity("read bytes"))?;
            if bytes > limit {
                return Err(StorageError::CapacityExceeded {
                    what: "storage.read_canonical_bytes",
                    limit: limit as u64,
                    actual: bytes as u64,
                });
            }
            out.push(value);
        }
        Ok(out)
    }
}
impl Save<'_> {
    /// Locates `ids` before their reads (#355, the merge walk's window of
    /// directory listings), on a provider whose every read is a round trip
    /// ([`crate::port::PackPersistence::batched_chain_reads`]): the locate
    /// [`Self::read_inner`] would send for them, once for all of them, one
    /// authoritative demand per `capacities().read_objects` ids, a plain
    /// locate. The reads that follow find their locators in the existing
    /// bounded cache and send no locate. Nothing is read, sealed or reserved;
    /// this Save's own objects are skipped. Elsewhere nothing: on a provider
    /// without batched chain reads a locate is a function call, and a Save
    /// that joins its metadata reads locates in its own joined and scoped
    /// form, which a plain locate ahead would not serve. A failure makes the
    /// Save terminal, as a failed read does, and is not retried.
    pub fn prelocate(&self, ids: &[ObjectId]) -> StorageResult<()> {
        if self.terminal.get() {
            return Err(StorageError::Aborted);
        }
        let result = (|| {
            let state = self.state.borrow();
            let storage = state.storage;
            if self.join_metadata_reads || !storage.source.metadata.batched_chain_reads() {
                return Ok(());
            }
            let _published = storage.source.serving_published();
            let _site = storage.source.locate_site(LocateSite::Read);
            storage.source.begin_demand(false);
            let stored: Vec<ObjectId> = ids
                .iter()
                .copied()
                .filter(|id| !held_here(&state, *id))
                .collect();
            for page in stored.chunks(storage.capacities().read_objects.max(1)) {
                storage.source.locate(page)?;
            }
            Ok(())
        })();
        if result.is_err() {
            self.terminal.set(true);
            self.state.borrow_mut().release_ahead();
        }
        result
    }
    /// Canonical reads for the captured producer, using only positive
    /// metadata from this attempt's exact Workspace reader on a complete hit,
    /// of objects whose declared canonical lengths add up to at most
    /// `budget`, refused before any fetch otherwise (#272).
    pub fn read_captured_canonical_batch(
        &self,
        ids: &[ObjectId],
        locators: Option<&Arc<CapturedLocators>>,
        budget: usize,
    ) -> ContentResult<Vec<Vec<u8>>> {
        self.read_with_locators(ids, locators, budget)
            .map_err(|error| self.content_error(error))
    }
    /// A failure's Content error; the Save keeps the original.
    fn content_error(&self, error: StorageError) -> layerfs_content::ContentError {
        let mapped = crate::error::provider_error_ref(&error);
        self.remember_failure(error);
        mapped
    }
}
/// Whether `id` is one of this Save's own pending, deferred, sealed or
/// resolved objects, read from it and never located in the Store.
fn held_here(state: &State<'_>, id: ObjectId) -> bool {
    state.packer.holds(id)
        || state.pending.pending_canonical(id).is_some()
        || state.deferred.holds(id)
        || state.resolved.holds(id)
}
/// The canonical length of one of this Save's own objects, from memory.
fn known_length(state: &State<'_>, id: ObjectId) -> Option<usize> {
    state
        .pending
        .pending_canonical(id)
        .or_else(|| state.deferred.canonical(id))
        .map(<[u8]>::len)
        .or_else(|| state.resolved.canonical_len(id))
        .or_else(|| state.packer.pending_length(id))
        .or_else(|| state.packer.location(id).map(|row| row.canonical_length))
}
impl AuthenticatedObjects for Save<'_> {
    fn read_canonical_batch(&self, ids: &[ObjectId]) -> ContentResult<Vec<Vec<u8>>> {
        self.read_captured_canonical_batch(ids, None, usize::MAX)
    }
    fn canonical_lengths(&self, ids: &[ObjectId]) -> ContentResult<Option<Vec<usize>>> {
        Save::canonical_lengths(self, ids).map_err(|error| self.content_error(error))
    }
    fn prelocate(&self, ids: &[ObjectId]) -> ContentResult<()> {
        Save::prelocate(self, ids).map_err(|error| self.content_error(error))
    }
    fn read_canonical_batch_within(
        &self,
        ids: &[ObjectId],
        bytes: usize,
        _scope: TimingScope<'_>,
    ) -> ContentResult<Vec<Vec<u8>>> {
        self.read_captured_canonical_batch(ids, None, bytes)
    }
}

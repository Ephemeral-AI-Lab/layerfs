//! C1's authenticated provider over a two-port Storage handle.

use super::{
    objects::{Decoder, ReadState},
    CapturedLocators, LocatorMode,
};
use crate::{
    error::{StorageError, StorageResult},
    policy::READ_CANONICAL_BYTES_LIMIT,
    storage::Storage,
};
use layerfs_content::{AuthenticatedObjects, ContentResult, ObjectId, VerifiedObject};
use layerfs_telemetry::timer::TimingScope;
use std::{cell::RefCell, sync::Arc};

/// The canonical bytes of each object, in order.
fn bytes(objects: Vec<VerifiedObject>) -> Vec<Vec<u8>> {
    objects
        .into_iter()
        .map(VerifiedObject::into_bytes)
        .collect()
}

/// Each object's own result, as canonical bytes.
fn bytes_each(objects: Vec<StorageResult<VerifiedObject>>) -> Vec<StorageResult<Vec<u8>>> {
    objects
        .into_iter()
        .map(|object| object.map(VerifiedObject::into_bytes))
        .collect()
}

/// One operation's decode arena and bounded group/pooled-value caches.
pub struct Reader<'a> {
    storage: &'a Storage,
    state: RefCell<(Decoder, ReadState)>,
    /// Continues the latest Save's operation (see [`Storage::reader_after_save`]).
    after_save: bool,
    /// The first storage failure answered as a Content error.
    failure: RefCell<Option<StorageError>>,
}
impl<'a> Reader<'a> {
    pub(crate) fn new(storage: &'a Storage, after_save: bool) -> StorageResult<Self> {
        let decoder = Decoder::new()?;
        let state = match after_save {
            true => ReadState::over(storage.reads.take()),
            false => ReadState::new(),
        };
        Ok(Self {
            storage,
            state: RefCell::new((decoder, state)),
            after_save,
            failure: RefCell::default(),
        })
    }
    /// Takes the original error behind the Content error that ended a walk
    /// over this reader, as [`crate::Save::take_failure`] does for a Save.
    pub fn take_failure(&self) -> Option<StorageError> {
        self.failure.borrow_mut().take()
    }
    /// A failed demand's Content error; the reader keeps the original.
    fn content_error(&self, error: StorageError) -> layerfs_content::ContentError {
        let mapped = crate::error::provider_error_ref(&error);
        self.failure.borrow_mut().get_or_insert(error);
        mapped
    }
    /// Ends a reader that continued a Save: what it holds of the Store's packs
    /// stays for the next Save of the handle ([`crate::policy::KEPT_READ_BYTES`]).
    pub fn leave(self) {
        let (packs, groups) = self.state.into_inner().1.into_reads();
        self.storage.leave_reads(packs, groups);
    }
    /// Actual pooled reconstruction work across this operation’s read demands.
    pub fn pooled_read_counters(&self) -> crate::encoding::pool::PoolReadCounters {
        self.state.borrow().1.pooled_read_counters()
    }
    /// Reconstructs and authenticates a bounded demand, in demand order.
    pub fn read_objects(&self, ids: &[ObjectId]) -> StorageResult<Vec<Vec<u8>>> {
        self.read_objects_within(ids, usize::MAX)
    }
    /// [`Self::read_objects`] of objects whose located canonical lengths
    /// add up to at most `budget`, refused before any fetch otherwise (#272).
    pub fn read_objects_within(
        &self,
        ids: &[ObjectId],
        budget: usize,
    ) -> StorageResult<Vec<Vec<u8>>> {
        Ok(bytes(self.read_objects_within_verified(ids, budget)?))
    }
    /// [`Self::read_objects_within`], each object carrying the identity its
    /// bytes were hashed to in this read, the only hash of them.
    pub fn read_objects_within_verified(
        &self,
        ids: &[ObjectId],
        budget: usize,
    ) -> StorageResult<Vec<VerifiedObject>> {
        let _serve = self
            .after_save
            .then(|| self.storage.source.serving_published());
        let capacities = self.storage.capacities();
        let source = &self.storage.source;
        let (workspace, state) = &mut *self.state.borrow_mut();
        let mut kept = match self.after_save && ids.len() <= capacities.read_objects {
            true => self.carried(ids)?,
            false => Vec::new(),
        };
        if kept.iter().all(Option::is_none) {
            return self.rebuilt(state, |state| {
                state.read(workspace, source, &capacities, ids, budget, false)
            });
        }
        let missing: Vec<ObjectId> = (ids.iter().zip(&kept))
            .filter_map(|(id, kept)| kept.is_none().then_some(*id))
            .collect();
        let held: usize = kept.iter().flatten().map(VerifiedObject::len).sum();
        let limit = budget.min(READ_CANONICAL_BYTES_LIMIT);
        // Refused with the figures of the whole demand, as without them.
        let over = |stored: u64| StorageError::CapacityExceeded {
            what: "storage.read_canonical_bytes",
            limit: limit as u64,
            actual: held as u64 + stored,
        };
        if missing.is_empty() && held > limit {
            return Err(over(0));
        }
        if !missing.is_empty() {
            let left = limit.saturating_sub(held);
            let read = self
                .rebuilt(state, |state| {
                    state.read(workspace, source, &capacities, &missing, left, false)
                })
                .map_err(|error| match error {
                    StorageError::CapacityExceeded {
                        what: "storage.read_canonical_bytes",
                        actual,
                        ..
                    } => over(actual),
                    error => error,
                })?;
            let empty = kept.iter_mut().filter(|kept| kept.is_none());
            for (slot, object) in empty.zip(read) {
                *slot = Some(object);
            }
        }
        (kept.into_iter())
            .map(|object| object.ok_or(StorageError::Integrity("read outcome")))
            .collect()
    }
    /// `read`, stopping at the chain elements the Commit carries, and leaving
    /// there those it rebuilds: a page the Save wrote is rebuilt from its own
    /// record and the base in memory.
    fn rebuilt<T>(
        &self,
        state: &mut ReadState,
        read: impl FnOnce(&mut ReadState) -> StorageResult<T>,
    ) -> StorageResult<T> {
        let memo = |state: &mut ReadState| {
            if let Some(carried) = self.storage.carried.borrow_mut().as_mut() {
                state.swap_memo(&mut carried.pool);
                carried.pages.trim(carried.pool.memo_bytes());
            }
        };
        if !self.after_save {
            return read(state);
        }
        memo(state);
        let read = read(state);
        memo(state);
        read
    }
    /// Those of `ids` the Save this reader continues had resolved, while its
    /// Commit carries them ([`Storage::carrying_pages`]), checked against
    /// their identities again; empty when it carries none.
    fn carried(&self, ids: &[ObjectId]) -> StorageResult<Vec<Option<VerifiedObject>>> {
        let mut carried = self.storage.carried.borrow_mut();
        let Some(carried) = carried.as_mut() else {
            return Ok(Vec::new());
        };
        ids.iter()
            .map(|id| {
                let page = carried.pages.get(*id);
                page.map(|bytes| VerifiedObject::verify(*id, bytes))
                    .transpose()
                    .map_err(|_| StorageError::Integrity("carried page identity"))
            })
            .collect()
    }
    /// Canonical lengths of `ids` from one authoritative locate, no body
    /// fetched (#272); `None` when one is absent here.
    pub fn canonical_lengths(&self, ids: &[ObjectId]) -> StorageResult<Option<Vec<usize>>> {
        let _serve = self
            .after_save
            .then(|| self.storage.source.serving_published());
        super::length::canonical(self.storage, ids, true, |_| None)
    }
    /// Reads a bounded window of saved regular-file lengths in demand order.
    ///
    /// Whole-file length comes from acknowledged trusted Store metadata without
    /// fetching payload. Chunked/empty files authenticate only their small state
    /// object, never the mapping or chunks. This is a metadata fact, not a payload
    /// integrity check. Missing/non-file roots fail explicitly; no fallback read.
    pub fn file_lengths(&self, ids: &[ObjectId]) -> StorageResult<Vec<u64>> {
        super::length::read(self.storage, ids, |states| self.read_objects(states))
    }
}
impl Reader<'_> {
    /// [`Self::read_objects`] in one demand with one result per requested
    /// object (#818 H5): a missing, mismatched or undecodable object, or one
    /// whose pack, chain or stored values fail, is its own result, the one
    /// its point read returns; a session, transport or bound failure fails
    /// the call.
    pub fn read_objects_each(
        &self,
        ids: &[ObjectId],
    ) -> StorageResult<Vec<StorageResult<Vec<u8>>>> {
        Ok(bytes_each(self.read_objects_each_verified(ids)?))
    }
    /// [`Self::read_objects_each`], each object carrying the identity its
    /// bytes were hashed to in this read, as [`Self::read_objects_within_verified`].
    pub fn read_objects_each_verified(
        &self,
        ids: &[ObjectId],
    ) -> StorageResult<Vec<StorageResult<VerifiedObject>>> {
        let _serve = self
            .after_save
            .then(|| self.storage.source.serving_published());
        let (workspace, state) = &mut *self.state.borrow_mut();
        state.read_each(
            workspace,
            &self.storage.source,
            &self.storage.capacities(),
            ids,
        )
    }
    /// [`Self::file_lengths`] with one result per requested object (#818 H6).
    pub fn file_lengths_each(&self, ids: &[ObjectId]) -> StorageResult<Vec<StorageResult<u64>>> {
        super::length::read_each(self.storage, ids, |states| self.read_objects_each(states))
    }
}
/// One caller's decode arena and bounded pack, group and pooled-value caches,
/// kept across that caller's demands instead of a fresh [`Reader`]'s per
/// demand. Pack ids come from a counter that never goes back and published
/// packs never change, so a kept body stays valid; every object read through
/// it is authenticated as before. The bounds are the [`Reader`]'s.
pub struct ReadCache(Decoder, KeptReads);
impl ReadCache {
    /// Empty caches and a fresh decode arena.
    pub fn new() -> StorageResult<Self> {
        Self::over(KeptReads::new())
    }
    /// The caches an earlier owner left, and a fresh decode arena.
    pub fn over(kept: KeptReads) -> StorageResult<Self> {
        Ok(Self(Decoder::new()?, kept))
    }
    /// The caches, for a later owner; the arena goes back.
    pub fn into_kept(self) -> KeptReads {
        self.1
    }
}
/// [`ReadCache`]'s pack, group and pooled-value caches without its decode
/// arena, so an owner on another thread can keep them (`Send`); each demand
/// takes a fresh arena, allocated only if it decodes.
pub struct KeptReads(ReadState);
impl KeptReads {
    /// Most bytes the caches keep without an isolated singleton pack: 2 MiB
    /// of pack bodies, 512 KiB of decoded groups and 512 KiB of pooled values.
    pub const ORDINARY_BYTES: usize = crate::policy::DEPENDENCY_PACK_CACHE_BYTES
        + crate::policy::DECODED_GROUP_CACHE_BYTES
        + crate::policy::POOLED_VALUE_CACHE_BYTES;
    /// Empty caches.
    pub fn new() -> Self {
        Self(ReadState::new())
    }
    /// Bytes the caches keep now; above [`Self::ORDINARY_BYTES`] only while
    /// an isolated singleton is kept.
    pub fn retained_bytes(&self) -> usize {
        self.0.retained_bytes()
    }
    /// Drops isolated singleton packs exceeding `DEPENDENCY_PACK_CACHE_BYTES` (`H053`)
    /// while keeping ordinary packs, decoded groups, and pooled values warm.
    pub fn trim_oversized(&mut self) {
        self.0.trim_oversized();
    }
    /// Shared access to kept encoded packs (`H049`).
    pub(super) fn packs_ref(&self) -> &crate::encoding::PackCache {
        self.0.packs()
    }
    /// Mutable access to kept encoded packs for `Scan::load_kept` (`H101`).
    pub(super) fn packs_mut(&mut self) -> &mut crate::encoding::PackCache {
        self.0.packs_mut()
    }
}
impl Default for KeptReads {
    fn default() -> Self {
        Self::new()
    }
}
impl Storage {
    /// [`Reader::read_objects_within`] through caller-kept caches.
    pub fn read_with(
        &self,
        cache: &mut ReadCache,
        ids: &[ObjectId],
        budget: usize,
    ) -> StorageResult<Vec<Vec<u8>>> {
        let ReadCache(workspace, kept) = cache;
        Ok(bytes(kept.0.read(
            workspace,
            &self.source,
            &self.capacities(),
            ids,
            budget,
            false,
        )?))
    }
    /// [`Reader::canonical_lengths`] for any reader of this Storage: it
    /// keeps no caches of its own.
    pub fn canonical_lengths(&self, ids: &[ObjectId]) -> StorageResult<Option<Vec<usize>>> {
        super::length::canonical(self, ids, true, |_| None)
            .inspect_err(|error| self.source.doubt(ids, error))
    }
    /// [`Reader::file_lengths`] through caller-kept caches, so a length's
    /// state object can come from a pack the caller's demands already hold.
    pub fn lengths_with(&self, cache: &mut ReadCache, ids: &[ObjectId]) -> StorageResult<Vec<u64>> {
        super::length::read(self, ids, |states| {
            self.read_with(cache, states, usize::MAX)
        })
    }
    /// [`Reader::read_objects_within`] through kept caches and a fresh arena.
    pub fn read_kept(
        &self,
        kept: &mut KeptReads,
        ids: &[ObjectId],
        budget: usize,
    ) -> StorageResult<Vec<Vec<u8>>> {
        Ok(bytes(self.read_kept_verified(kept, ids, budget)?))
    }
    /// [`Self::read_kept`], each object carrying the identity its bytes were
    /// hashed to in this read, as [`Reader::read_objects_within_verified`].
    /// A mount's own demand: it keeps what it is given, so these objects'
    /// locators are the first to make room for others. The chunk groups it
    /// needs may come with its locate ([`crate::port::LocatedGroups`]). No
    /// other read asks for them: a Save's session is every Workspace's.
    pub fn read_kept_verified(
        &self,
        kept: &mut KeptReads,
        ids: &[ObjectId],
        budget: usize,
    ) -> StorageResult<Vec<VerifiedObject>> {
        let objects = self.read_through(kept, ids, budget, true)?;
        self.source.spend_locators(ids, kept.0.packs());
        Ok(objects)
    }
    fn read_through(
        &self,
        kept: &mut KeptReads,
        ids: &[ObjectId],
        budget: usize,
        carries: bool,
    ) -> StorageResult<Vec<VerifiedObject>> {
        let mut workspace = Decoder::new()?;
        let read = kept.0.read(
            &mut workspace,
            &self.source,
            &self.capacities(),
            ids,
            budget,
            carries,
        );
        read.inspect_err(|error| self.source.doubt(ids, error))
    }
    /// A captured construction demand can pair two ready, bounded ordinal
    /// reads through its existing read-only Store session.
    pub fn read_captured_kept(
        &self,
        kept: &mut KeptReads,
        ids: &[ObjectId],
        locators: &Arc<CapturedLocators>,
        budget: usize,
    ) -> StorageResult<Vec<Vec<u8>>> {
        Ok(bytes(self.read_captured_kept_verified(
            kept, ids, locators, budget,
        )?))
    }
    /// [`Self::read_captured_kept`], each object carrying the identity its
    /// bytes were hashed to in this read, as [`Self::read_kept_verified`].
    pub fn read_captured_kept_verified(
        &self,
        kept: &mut KeptReads,
        ids: &[ObjectId],
        locators: &Arc<CapturedLocators>,
        budget: usize,
    ) -> StorageResult<Vec<VerifiedObject>> {
        let _paired = self.source.pairing_inode_values(true);
        let _locators = self
            .source
            .scoped_locators(Some(LocatorMode::Record(locators.clone())));
        self.read_through(kept, ids, budget, false)
    }
    /// [`Reader::file_lengths`] through kept caches and a fresh arena.
    pub fn lengths_kept(&self, kept: &mut KeptReads, ids: &[ObjectId]) -> StorageResult<Vec<u64>> {
        let lengths = super::length::read(self, ids, |states| {
            Ok(bytes(self.read_through(kept, states, usize::MAX, false)?))
        });
        lengths.inspect_err(|error| self.source.doubt(ids, error))
    }
}
impl Storage {
    /// [`Reader::read_objects_each`] through caller-kept caches.
    pub fn read_each_with(
        &self,
        cache: &mut ReadCache,
        ids: &[ObjectId],
    ) -> StorageResult<Vec<StorageResult<Vec<u8>>>> {
        let ReadCache(workspace, kept) = cache;
        Ok(bytes_each(kept.0.read_each(
            workspace,
            &self.source,
            &self.capacities(),
            ids,
        )?))
    }
    /// [`Reader::file_lengths_each`] through caller-kept caches.
    pub fn lengths_each_with(
        &self,
        cache: &mut ReadCache,
        ids: &[ObjectId],
    ) -> StorageResult<Vec<StorageResult<u64>>> {
        super::length::read_each(self, ids, |states| self.read_each_with(cache, states))
    }
    /// Per-file results through the same caches as a grouped length demand.
    pub fn lengths_each_kept(
        &self,
        kept: &mut KeptReads,
        ids: &[ObjectId],
    ) -> StorageResult<Vec<StorageResult<u64>>> {
        super::length::read_each(self, ids, |states| self.read_each_kept(kept, states))
    }
    /// [`Reader::read_objects_each`] through kept caches and a fresh arena.
    pub fn read_each_kept(
        &self,
        kept: &mut KeptReads,
        ids: &[ObjectId],
    ) -> StorageResult<Vec<StorageResult<Vec<u8>>>> {
        Ok(bytes_each(self.read_each_kept_verified(kept, ids)?))
    }
    /// [`Self::read_each_kept`], each object carrying the identity its bytes
    /// were hashed to in this read, as [`Reader::read_objects_each_verified`].
    pub fn read_each_kept_verified(
        &self,
        kept: &mut KeptReads,
        ids: &[ObjectId],
    ) -> StorageResult<Vec<StorageResult<VerifiedObject>>> {
        let mut workspace = Decoder::new()?;
        let read = (kept.0).read_each(&mut workspace, &self.source, &self.capacities(), ids);
        let objects = read.inspect_err(|error| self.source.doubt(ids, error))?;
        for (id, object) in ids.iter().zip(&objects) {
            if let Err(error) = object {
                self.source.doubt(&[*id], error);
            }
        }
        self.source.spend_locators(ids, kept.0.packs());
        Ok(objects)
    }
}
impl AuthenticatedObjects for Reader<'_> {
    fn read_canonical_batch(&self, ids: &[ObjectId]) -> ContentResult<Vec<Vec<u8>>> {
        self.read_objects(ids)
            .map_err(|error| self.content_error(error))
    }
    fn canonical_lengths(&self, ids: &[ObjectId]) -> ContentResult<Option<Vec<usize>>> {
        Reader::canonical_lengths(self, ids).map_err(|error| self.content_error(error))
    }
    fn read_canonical_batch_within(
        &self,
        ids: &[ObjectId],
        bytes: usize,
        _scope: TimingScope<'_>,
    ) -> ContentResult<Vec<Vec<u8>>> {
        self.read_objects_within(ids, bytes)
            .map_err(|error| self.content_error(error))
    }
    fn read_canonical_each(&self, ids: &[ObjectId]) -> ContentResult<Vec<ContentResult<Vec<u8>>>> {
        let each = self
            .read_objects_each(ids)
            .map_err(|error| self.content_error(error))?;
        Ok(each
            .into_iter()
            .map(|read| read.map_err(crate::error::provider_error))
            .collect())
    }
    fn reads_each_at_once(&self) -> bool {
        true
    }
    fn read_verified_batch(&self, ids: &[ObjectId]) -> ContentResult<Vec<VerifiedObject>> {
        self.read_objects_within_verified(ids, usize::MAX)
            .map_err(|error| self.content_error(error))
    }
    fn read_verified_batch_within(
        &self,
        ids: &[ObjectId],
        bytes: usize,
        _scope: TimingScope<'_>,
    ) -> ContentResult<Vec<VerifiedObject>> {
        self.read_objects_within_verified(ids, bytes)
            .map_err(|error| self.content_error(error))
    }
    fn read_verified_each(
        &self,
        ids: &[ObjectId],
    ) -> ContentResult<Vec<ContentResult<VerifiedObject>>> {
        let each = self
            .read_objects_each_verified(ids)
            .map_err(|error| self.content_error(error))?;
        Ok(each
            .into_iter()
            .map(|read| read.map_err(crate::error::provider_error))
            .collect())
    }
}

//! One pooled or control read-only session and exact unknown-outcome custody.
use crate::store::{handle::Counts, PortError, ReadAdmissionError};
use layerfs_content::{ObjectId, VerifiedObject};
use layerfs_history::{BranchId, BranchSnapshot, HistoryCatalog};
use layerfs_storage::{read::CapturedLocators, Diagnostics, KeptReads, ReadCache, Storage};
use std::{
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex, OnceLock,
    },
    time::Instant,
};

pub struct StoreReader {
    pub(crate) storage: Storage,
    pub(super) history: Arc<dyn HistoryCatalog>,
    closed: Option<Box<dyn FnOnce() + Send>>,
    usable: Option<Box<dyn Fn() -> bool + Send + Sync>>,
    reopens: bool,
}
impl StoreReader {
    pub fn new(storage: Storage, history: Arc<dyn HistoryCatalog>) -> Self {
        Self {
            storage,
            history,
            closed: None,
            usable: None,
            reopens: false,
        }
    }
    /// Says that this reader's session reopens after a lost reply (a
    /// PostgreSQL reader): a read whose reply was lost on a connection this
    /// call did not open is read again on a new one in the same call
    /// (layerfs-project#283); one still uncertain fails only that read,
    /// and its session's next one runs on a new connection.
    pub fn reopening(mut self) -> Self {
        self.reopens = true;
        self
    }
    /// Says whether an idle reader can still serve before a demand borrows it:
    /// a PostgreSQL reader whose connection closed or was quarantined, or
    /// (silent 30 s) does not answer, cannot.
    pub fn with_usable(mut self, usable: impl Fn() -> bool + Send + Sync + 'static) -> Self {
        self.usable = Some(Box::new(usable));
        self
    }
    pub(super) fn usable(&self) -> bool {
        self.usable.as_ref().is_none_or(|usable| usable())
    }
    pub fn on_close(mut self, closed: impl FnOnce() + Send + 'static) -> Self {
        self.closed = Some(Box::new(closed));
        self
    }
}
impl Drop for StoreReader {
    fn drop(&mut self) {
        if let Some(closed) = self.closed.take() {
            closed();
        }
    }
}

struct State {
    reader: Option<StoreReader>,
    /// This pooled session's storage caches, kept across the demands it serves
    /// for as long as the session stays in the pool (see [`ReadSession::cached`]).
    cache: Option<KeptReads>,
}
pub(crate) struct ReadSession {
    pub index: usize,
    state: Mutex<State>,
    counts: Arc<Counts>,
    failure: OnceLock<Arc<PortError>>,
    pub requests: AtomicU64,
    pub wait_ns: AtomicU64,
}
impl ReadSession {
    pub fn new(index: usize, reader: StoreReader, counts: Arc<Counts>) -> Self {
        Self {
            index,
            state: Mutex::new(State {
                reader: Some(reader),
                cache: None,
            }),
            counts,
            failure: OnceLock::new(),
            requests: AtomicU64::new(0),
            wait_ns: AtomicU64::new(0),
        }
    }
    fn lock(&self) -> Result<std::sync::MutexGuard<'_, State>, Arc<PortError>> {
        self.state.lock().map_err(|_| {
            self.failure
                .get_or_init(|| Arc::new(PortError::Poisoned))
                .clone()
        })
    }

    fn attempt<T>(
        &self,
        call: impl FnOnce(&StoreReader, &mut Option<KeptReads>, &Counts) -> Result<T, PortError>,
    ) -> Result<T, Arc<PortError>> {
        let before = Instant::now();
        let mut state = self.lock()?;
        let State { reader, cache } = &mut *state;
        let waited = before.elapsed();
        layerfs_telemetry::timer::waits::add(
            layerfs_telemetry::timer::waits::Wait::ReadSession,
            waited,
        );
        self.wait_ns.fetch_add(
            waited.as_nanos().min(u64::MAX as u128) as u64,
            Ordering::Relaxed,
        );
        if let Some(error) = self.failure.get() {
            return Err(error.clone());
        }
        let reader = reader
            .as_ref()
            .ok_or_else(|| Arc::new(PortError::ReadAdmission(ReadAdmissionError::Stopped)))?;
        self.requests.fetch_add(1, Ordering::Relaxed);
        let reopens = reader.reopens;
        call(reader, cache, &self.counts).map_err(|error| {
            let error = Arc::new(error);
            if uncertain(&error) && !reopens {
                self.failure.get_or_init(|| error).clone()
            } else {
                error
            }
        })
    }
    /// One object demand within `budget` canonical bytes, refused before
    /// any fetch otherwise (#272; `usize::MAX` for the Store's own bound).
    pub fn objects(
        &self,
        ids: &[ObjectId],
        captured: Option<&Arc<CapturedLocators>>,
        budget: usize,
    ) -> Result<Vec<Vec<u8>>, Arc<PortError>> {
        Ok(self
            .objects_verified(ids, captured, budget)?
            .into_iter()
            .map(VerifiedObject::into_bytes)
            .collect())
    }
    /// [`Self::objects`], each object carrying the identity its bytes were
    /// hashed to where they were read, so the caller hashes them no more.
    pub fn objects_verified(
        &self,
        ids: &[ObjectId],
        captured: Option<&Arc<CapturedLocators>>,
        budget: usize,
    ) -> Result<Vec<VerifiedObject>, Arc<PortError>> {
        self.attempt(|handle, cache, counts| {
            counts.objects.fetch_add(1, Ordering::Relaxed);
            counts
                .object_ids
                .fetch_add(ids.len() as u64, Ordering::Relaxed);
            self.cached(cache, |cache| match (cache, captured) {
                (Some(cache), Some(locators)) => handle
                    .storage
                    .read_captured_kept_verified(cache, ids, locators, budget),
                (Some(cache), None) => handle.storage.read_kept_verified(cache, ids, budget),
                (None, _) => handle
                    .storage
                    .reader()?
                    .read_objects_within_verified(ids, budget),
            })
        })
    }
    /// Each object's own result, in one demand through the mounted reader's
    /// ordinary kept pack cache, every object carrying the identity its bytes
    /// were hashed to where they were read, as [`Self::objects_verified`].
    pub fn objects_each_verified(
        &self,
        ids: &[ObjectId],
    ) -> Result<Vec<layerfs_storage::StorageResult<VerifiedObject>>, Arc<PortError>> {
        self.attempt(|handle, cache, counts| {
            counts.objects.fetch_add(1, Ordering::Relaxed);
            counts
                .object_ids
                .fetch_add(ids.len() as u64, Ordering::Relaxed);
            self.cached(cache, |cache| match cache {
                Some(cache) => handle.storage.read_each_kept_verified(cache, ids),
                None => handle.storage.reader()?.read_objects_each_verified(ids),
            })
        })
    }
    /// [`Self::objects`] through a caller's caches; the lock is held for
    /// this one demand only.
    pub fn objects_with(
        &self,
        cache: &mut ReadCache,
        ids: &[ObjectId],
        budget: usize,
    ) -> Result<Vec<Vec<u8>>, Arc<PortError>> {
        self.attempt(|handle, _, counts| {
            counts.objects.fetch_add(1, Ordering::Relaxed);
            counts
                .object_ids
                .fetch_add(ids.len() as u64, Ordering::Relaxed);
            handle
                .storage
                .read_with(cache, ids, budget)
                .map_err(PortError::Storage)
        })
    }
    /// Canonical lengths of `ids` from one authoritative locate, no body
    /// fetched (#272); `None` when one is absent. It needs no kept cache.
    pub fn canonical_lengths(
        &self,
        ids: &[ObjectId],
    ) -> Result<Option<Vec<usize>>, Arc<PortError>> {
        self.attempt(|handle, _, _| {
            handle
                .storage
                .canonical_lengths(ids)
                .map_err(PortError::Storage)
        })
    }
    /// [`Self::objects_with`] with each object's own result (#818 H5): one
    /// demand, as the batched read makes it (`Storage::read_each_with`).
    pub fn objects_each_with(
        &self,
        cache: &mut ReadCache,
        ids: &[ObjectId],
    ) -> Result<Vec<layerfs_storage::StorageResult<Vec<u8>>>, Arc<PortError>> {
        self.attempt(|handle, _, counts| {
            counts.objects.fetch_add(1, Ordering::Relaxed);
            counts
                .object_ids
                .fetch_add(ids.len() as u64, Ordering::Relaxed);
            handle
                .storage
                .read_each_with(cache, ids)
                .map_err(PortError::Storage)
        })
    }
    /// [`Self::lengths_with`] with each file's own result (#818 H6): one
    /// demand (`Storage::lengths_each_with`).
    pub fn lengths_each_with(
        &self,
        cache: &mut ReadCache,
        ids: &[ObjectId],
    ) -> Result<Vec<layerfs_storage::StorageResult<u64>>, Arc<PortError>> {
        self.attempt(|handle, _, counts| {
            counts.lengths.fetch_add(1, Ordering::Relaxed);
            counts
                .length_ids
                .fetch_add(ids.len() as u64, Ordering::Relaxed);
            handle
                .storage
                .lengths_each_with(cache, ids)
                .map_err(PortError::Storage)
        })
    }
    /// [`Self::file_lengths`] through a caller's caches (#818 R4); the lock
    /// is held for this one demand only.
    pub fn lengths_with(
        &self,
        cache: &mut ReadCache,
        ids: &[ObjectId],
    ) -> Result<Vec<u64>, Arc<PortError>> {
        self.attempt(|handle, _, counts| {
            counts.lengths.fetch_add(1, Ordering::Relaxed);
            counts
                .length_ids
                .fetch_add(ids.len() as u64, Ordering::Relaxed);
            handle
                .storage
                .lengths_with(cache, ids)
                .map_err(PortError::Storage)
        })
    }
    pub fn file_lengths(&self, ids: &[ObjectId]) -> Result<Vec<u64>, Arc<PortError>> {
        self.attempt(|handle, cache, counts| {
            counts.lengths.fetch_add(1, Ordering::Relaxed);
            counts
                .length_ids
                .fetch_add(ids.len() as u64, Ordering::Relaxed);
            self.cached(cache, |cache| match cache {
                Some(cache) => handle.storage.lengths_kept(cache, ids),
                None => handle.storage.reader()?.file_lengths(ids),
            })
        })
    }
    /// One demand through this session's kept caches. A pooled reader
    /// keeps one [`KeptReads`] while it lives in the pool, so later demands
    /// that borrow it reuse the pack bodies, decoded groups and pooled
    /// values an earlier one read instead of a fresh reader's. Its rows never
    /// change once visible and every object is authenticated as before; it
    /// keeps only what was read, never an absence. It is kept only after a
    /// demand that succeeded and left at most [`KeptReads::ORDINARY_BYTES`]
    /// (3 MiB; each demand's decode arena is its own, as before); otherwise
    /// it is dropped and the next demand starts empty. Session 0 is the
    /// Store's control reader (`ReadSet::new`), which serves every SDK call
    /// and Store-level operation: it keeps none, and each of its demands
    /// reads through a fresh reader as before.
    fn cached<T>(
        &self,
        slot: &mut Option<KeptReads>,
        read: impl FnOnce(Option<&mut KeptReads>) -> layerfs_storage::StorageResult<T>,
    ) -> Result<T, PortError> {
        if self.index == 0 {
            return read(None).map_err(PortError::Storage);
        }
        let cache = slot.get_or_insert_with(KeptReads::new);
        let result = read(Some(&mut *cache));
        if result.is_err() || cache.retained_bytes() > KeptReads::ORDINARY_BYTES {
            *slot = None;
        }
        result.map_err(PortError::Storage)
    }
    /// One Branch's snapshot with its project's name, in one read (#768).
    pub fn snapshot(
        &self,
        branch: BranchId,
    ) -> Result<Option<(BranchSnapshot, layerfs_history::HistoryName)>, Arc<PortError>> {
        self.attempt(|handle, _, _| {
            handle
                .history
                .branch_snapshot_with_stack_name(branch)
                .map_err(PortError::History)
        })
    }
    /// The snapshot of a Branch found by its project's name and its own,
    /// in one read (#64).
    pub fn snapshot_named(
        &self,
        project: &layerfs_history::HistoryName,
        branch: &layerfs_history::HistoryName,
    ) -> Result<layerfs_history::NamedSnapshot, Arc<PortError>> {
        self.attempt(|handle, _, _| {
            handle
                .history
                .branch_snapshot_named(project, branch)
                .map_err(PortError::History)
        })
    }
    /// One lookup in this reader's read-only history.
    pub fn published<T>(
        &self,
        lookup: impl FnOnce(&dyn HistoryCatalog) -> layerfs_history::HistoryResult<T>,
    ) -> Result<T, Arc<PortError>> {
        self.attempt(|handle, _, _| lookup(handle.history.as_ref()).map_err(PortError::History))
    }
    pub fn close(&self) -> Result<(), Arc<PortError>> {
        self.release().map(drop)
    }
    /// Closes this session and hands back its reader, which served without
    /// a failure; a failed or poisoned session keeps its cause and gives none.
    pub fn release(&self) -> Result<Option<StoreReader>, Arc<PortError>> {
        let mut state = self.lock()?;
        if let Some(cause) = self.failure.get() {
            return Err(cause.clone());
        }
        state.cache = None;
        Ok(state.reader.take())
    }
    /// Whether this session can serve a demand right now: not quarantined,
    /// not closed, and its underlying reader answers `usable`.
    pub fn usable(&self) -> bool {
        if self.quarantined() {
            return false;
        }
        self.lock()
            .ok()
            .and_then(|state| state.reader.as_ref().map(|reader| reader.usable()))
            .unwrap_or(false)
    }
    pub fn quarantined(&self) -> bool {
        self.failure.get().is_some() || self.state.is_poisoned()
    }
    pub fn failure(&self) -> Option<Arc<PortError>> {
        self.failure.get().cloned().or_else(|| {
            self.state.is_poisoned().then(|| {
                self.failure
                    .get_or_init(|| Arc::new(PortError::Poisoned))
                    .clone()
            })
        })
    }
    pub fn diagnostics(&self) -> Option<Diagnostics> {
        self.state
            .try_lock()
            .ok()?
            .reader
            .as_ref()
            .map(|r| r.storage.diagnostics())
    }
}
fn uncertain(error: &PortError) -> bool {
    match error {
        PortError::Storage(error) => error.is_unknown_outcome(),
        PortError::History(error) => error.unknown(),
        PortError::Poisoned => true,
        _ => false,
    }
}

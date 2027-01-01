//! One pooled or control read-only session and exact unknown-outcome custody.
use crate::store::{handle::Counts, PortError, ReadAdmissionError};
use layerfs_content::{ObjectId, ObjectRole, VerifiedObject};
use layerfs_history::{BranchId, BranchSnapshot, HistoryCatalog};
use layerfs_storage::{
    read::{CapturedLocators, Place, Scan},
    Diagnostics, KeptReads, ReadCache, Storage, StorageResult,
};
use std::{
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Condvar, Mutex, OnceLock, PoisonError,
    },
    time::{Duration, Instant},
};

pub struct StoreReader {
    pub(crate) storage: Storage,
    pub(super) history: Arc<dyn HistoryCatalog>,
    closed: Option<Box<dyn FnOnce() + Send>>,
    usable: Option<Box<dyn Fn() -> bool + Send + Sync>>,
    stop: Option<Arc<dyn Fn() + Send + Sync>>,
    reopens: bool,
}
impl StoreReader {
    pub fn new(storage: Storage, history: Arc<dyn HistoryCatalog>) -> Self {
        Self {
            storage,
            history,
            closed: None,
            usable: None,
            stop: None,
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
    /// Ends the demand this reader is running, from any thread, and every
    /// later one, by ending its connection for good (PostgreSQL). Without
    /// it a close waits as long as the running demand takes.
    pub fn with_stop(mut self, stop: impl Fn() + Send + Sync + 'static) -> Self {
        self.stop = Some(Arc::new(stop));
        self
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
    /// for as long as the session stays in the pool (see [`ReadSession::cached`]);
    /// the control reader's are those its last call left ([`ReadSession::leave`]).
    cache: Option<KeptReads>,
    /// The window this pooled session's last demand for small files read them
    /// through ([`ReadSession::small_files`]), about 2.5 MiB, kept as long.
    window: Option<Box<Scan>>,
}
/// How long a close waits for the demand its reader is running before it
/// ends that demand with its connection ([`StoreReader::with_stop`]).
const CLOSE_WAIT: Duration = Duration::from_secs(2);
/// Bytes of caches the control reader keeps between two calls at most.
const LEFT_BYTES: usize = 1024 * 1024;

/// What an object demand counts: itself and the ids it names.
fn objects(counts: &Counts) -> [&AtomicU64; 2] {
    [&counts.objects, &counts.object_ids]
}
/// What a length demand counts: itself and the ids it names.
fn lengths(counts: &Counts) -> [&AtomicU64; 2] {
    [&counts.lengths, &counts.length_ids]
}

pub(crate) struct ReadSession {
    pub index: usize,
    state: Mutex<State>,
    /// Whether a demand runs, and its end, which a close waits for. A leaf
    /// lock: nothing is taken or run while it is held.
    running: Mutex<bool>,
    ended: Condvar,
    /// The reader's own [`StoreReader::with_stop`].
    stop: Option<Arc<dyn Fn() + Send + Sync>>,
    needs_usable: bool,
    counts: Arc<Counts>,
    failure: OnceLock<Arc<PortError>>,
    /// Set for good once this session starts to close: a demand that has not
    /// begun then never does, so a close waits for at most the one demand
    /// already running. The fetches behind a mount's reads watch it too
    /// (layerfs-project#413).
    closing: Arc<AtomicBool>,
    /// Held by whoever closes this session until its reader is closed or
    /// handed on, so a second close, or the set's stop, returns only then.
    /// Taken before the session's state and the set's, never under either.
    pub(super) closer: Mutex<()>,
    pub requests: AtomicU64,
    pub wait_ns: AtomicU64,
}
impl ReadSession {
    pub fn new(index: usize, reader: StoreReader, counts: Arc<Counts>) -> Self {
        Self::with_closing(index, reader, counts, Arc::default())
    }
    /// A session whose close is driven by a flag its creator shares, such as
    /// the Store's control reader; read-ahead fetches watch the same flag.
    pub fn with_closing(
        index: usize,
        reader: StoreReader,
        counts: Arc<Counts>,
        closing: Arc<AtomicBool>,
    ) -> Self {
        Self {
            index,
            running: Mutex::new(false),
            ended: Condvar::new(),
            stop: reader.stop.clone(),
            needs_usable: reader.usable.is_some(),
            state: Mutex::new(State {
                reader: Some(reader),
                cache: None,
                window: None,
            }),
            counts,
            failure: OnceLock::new(),
            closing,
            closer: Mutex::new(()),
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

    fn attempt_state<T>(
        &self,
        call: impl FnOnce(
            &StoreReader,
            &mut Option<KeptReads>,
            &mut Option<Box<Scan>>,
            &Counts,
        ) -> Result<T, PortError>,
    ) -> Result<T, Arc<PortError>> {
        let before = Instant::now();
        let mut state = self.lock()?;
        let State {
            reader,
            cache,
            window,
        } = &mut *state;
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
        // Said before `closing` is looked at: a close that sees no demand
        // running knows that none will begin.
        let _running = Running::new(self);
        if self.closing.load(Ordering::Acquire) {
            return Err(Arc::new(PortError::ReadAdmission(
                ReadAdmissionError::Stopped,
            )));
        }
        let reader = reader
            .as_ref()
            .ok_or_else(|| Arc::new(PortError::ReadAdmission(ReadAdmissionError::Stopped)))?;
        self.requests.fetch_add(1, Ordering::Relaxed);
        let reopens = reader.reopens;
        call(reader, cache, window, &self.counts).map_err(|error| {
            let error = Arc::new(error);
            if uncertain(&error) && !reopens {
                self.failure.get_or_init(|| error).clone()
            } else {
                error
            }
        })
    }

    fn attempt<T>(
        &self,
        call: impl FnOnce(&StoreReader, &mut Option<KeptReads>, &Counts) -> Result<T, PortError>,
    ) -> Result<T, Arc<PortError>> {
        self.attempt_state(|reader, cache, _, counts| call(reader, cache, counts))
    }
    /// One demand of `ids`, counted by `counted` before it is read.
    fn demand<T>(
        &self,
        counted: fn(&Counts) -> [&AtomicU64; 2],
        ids: &[ObjectId],
        read: impl FnOnce(&StoreReader, &mut Option<KeptReads>) -> StorageResult<T>,
    ) -> Result<T, Arc<PortError>> {
        self.attempt(|handle, cache, counts| {
            let [demands, named] = counted(counts);
            demands.fetch_add(1, Ordering::Relaxed);
            named.fetch_add(ids.len() as u64, Ordering::Relaxed);
            read(handle, cache).map_err(PortError::Storage)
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
        self.demand(objects, ids, |handle, cache| {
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
    /// Where each of `ids` is, for [`Self::window`]; `None` where the Store has
    /// no range reads.
    pub fn places(&self, ids: &[ObjectId]) -> Result<Option<Vec<Option<Place>>>, Arc<PortError>> {
        self.attempt(|handle, _, counts| {
            counts.objects.fetch_add(1, Ordering::Relaxed);
            counts
                .object_ids
                .fetch_add(ids.len() as u64, Ordering::Relaxed);
            handle.storage.places(ids).map_err(PortError::Storage)
        })
    }
    /// The small whole files `ids` at `places`, in their order, as many as one
    /// `window` holds: answers how many. Their stored records are read under this
    /// session's lock and rebuilt without it, so a close waits for the former
    /// only, and each goes to `take` as its own result.
    pub fn window(
        &self,
        window: &mut Scan,
        ids: &[ObjectId],
        places: &[Option<Place>],
        take: &mut dyn FnMut(usize, layerfs_storage::StorageResult<&[u8]>),
    ) -> Result<usize, Arc<PortError>> {
        let many = self.attempt_state(|handle, cache, _, _| {
            let loaded = if self.index == 0 {
                handle.storage.load(window, ids, places)
            } else {
                let kept = cache.get_or_insert_with(KeptReads::new);
                handle.storage.load_kept(kept, window, ids, places)
            };
            loaded.map_err(PortError::Storage)
        })?;
        self.unpack_window(window, &ids[..many], many, take)?;
        Ok(many)
    }
    fn unpack_window(
        &self,
        window: &mut Scan,
        ids: &[ObjectId],
        many: usize,
        take: &mut dyn FnMut(usize, layerfs_storage::StorageResult<&[u8]>),
    ) -> Result<(), Arc<PortError>> {
        let mut each = |at: usize, payload: layerfs_storage::StorageResult<&[u8]>| {
            take(at, payload);
            true
        };
        window.unpack(0, many, &mut each);
        let failed = window.failed();
        let mut state = self.lock()?;
        let State { reader, cache, .. } = &mut *state;
        if let Some(handle) = reader.as_ref() {
            if failed {
                handle.storage.doubt_window_kept(window, cache.as_mut());
            }
            handle.storage.spend_window_locators(ids, cache.as_ref());
        }
        Ok(())
    }
    /// Small whole files for a read and those it brings with it, each object its
    /// own result. Locates, takes the session window, and loads the first chunk
    /// under a single session lock while unpacking outside it. Mixed batches
    /// keep `WholeFile` places in the window and send only non-`WholeFile`
    /// indices to `read_each_kept_verified` / `read_objects_each_verified`. Pooled readers keep the window
    /// across demands; the control reader (index 0) drops it after the call.
    pub fn small_files(
        &self,
        ids: &[ObjectId],
    ) -> Result<Vec<layerfs_storage::StorageResult<VerifiedObject>>, Arc<PortError>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        enum FirstPass {
            Done(Vec<StorageResult<VerifiedObject>>),
            Whole {
                places: Vec<Option<Place>>,
                window: Box<Scan>,
                many: usize,
            },
            Mixed {
                whole_indices: Vec<usize>,
                whole_ids: Vec<ObjectId>,
                whole_places: Vec<Option<Place>>,
                other_indices: Vec<usize>,
                other_ids: Vec<ObjectId>,
                window: Box<Scan>,
                many: usize,
            },
        }
        let pass = self.attempt_state(|handle, cache, kept_window, counts| {
            counts.objects.fetch_add(1, Ordering::Relaxed);
            counts
                .object_ids
                .fetch_add(ids.len() as u64, Ordering::Relaxed);
            let read_each = |cache: &mut Option<KeptReads>, each: &[ObjectId]| {
                self.cached(cache, |cache| match cache {
                    Some(cache) => handle.storage.read_each_kept_verified(cache, each),
                    None => handle.storage.reader()?.read_objects_each_verified(each),
                })
                .map_err(PortError::Storage)
            };
            let Some(places) = handle
                .storage
                .places_unspent(ids)
                .map_err(PortError::Storage)?
            else {
                return Ok(FirstPass::Done(read_each(cache, ids)?));
            };
            let is_whole = |place: &Option<Place>| {
                place
                    .as_ref()
                    .is_none_or(|place| place.role == ObjectRole::WholeFile)
            };
            let other_count = places.iter().filter(|place| !is_whole(place)).count();
            if other_count == ids.len() {
                return Ok(FirstPass::Done(read_each(cache, ids)?));
            }
            let taken = if self.index == 0 {
                None
            } else {
                kept_window.take()
            };
            let mut window = match taken {
                Some(window) => window,
                None => Box::new(Scan::new().map_err(PortError::Storage)?),
            };
            if other_count == 0 {
                let loaded = if self.index == 0 {
                    handle.storage.load(&mut window, ids, &places)
                } else {
                    let kept = cache.get_or_insert_with(KeptReads::new);
                    handle.storage.load_kept(kept, &mut window, ids, &places)
                };
                match loaded {
                    Ok(many) => Ok(FirstPass::Whole {
                        places,
                        window,
                        many,
                    }),
                    Err(error) => {
                        if self.index != 0 {
                            *kept_window = Some(window);
                        }
                        Err(PortError::Storage(error))
                    }
                }
            } else {
                let whole_cap = ids.len() - other_count;
                let mut whole_indices = Vec::with_capacity(whole_cap);
                let mut whole_ids = Vec::with_capacity(whole_cap);
                let mut whole_places = Vec::with_capacity(whole_cap);
                let mut other_indices = Vec::with_capacity(other_count);
                let mut other_ids = Vec::with_capacity(other_count);
                for (idx, (id, place)) in ids.iter().copied().zip(places).enumerate() {
                    if is_whole(&place) {
                        whole_indices.push(idx);
                        whole_ids.push(id);
                        whole_places.push(place);
                    } else {
                        other_indices.push(idx);
                        other_ids.push(id);
                    }
                }
                let loaded = if self.index == 0 {
                    handle.storage.load(&mut window, &whole_ids, &whole_places)
                } else {
                    let kept = cache.get_or_insert_with(KeptReads::new);
                    handle
                        .storage
                        .load_kept(kept, &mut window, &whole_ids, &whole_places)
                };
                match loaded {
                    Ok(many) => Ok(FirstPass::Mixed {
                        whole_indices,
                        whole_ids,
                        whole_places,
                        other_indices,
                        other_ids,
                        window,
                        many,
                    }),
                    Err(error) => {
                        if self.index != 0 {
                            *kept_window = Some(window);
                        }
                        Err(PortError::Storage(error))
                    }
                }
            }
        })?;
        struct WindowGuard<'a> {
            session: &'a ReadSession,
            window: Option<Box<Scan>>,
        }
        impl WindowGuard<'_> {
            fn restore(mut self) -> Result<(), Arc<PortError>> {
                if self.session.index != 0 {
                    if let Some(window) = self.window.take() {
                        let mut state = self.session.lock()?;
                        if state.reader.is_some() {
                            state.window = Some(window);
                        }
                    }
                }
                Ok(())
            }
        }
        impl Drop for WindowGuard<'_> {
            fn drop(&mut self) {
                if self.session.index == 0 {
                    return;
                }
                if let Some(window) = self.window.take() {
                    if let Ok(mut state) = self.session.state.lock() {
                        if state.reader.is_some() {
                            state.window = Some(window);
                        }
                    }
                }
            }
        }
        match pass {
            FirstPass::Done(found) => Ok(found),
            FirstPass::Whole {
                places,
                window,
                many,
            } => {
                let mut guard = WindowGuard {
                    session: self,
                    window: Some(window),
                };
                let mut found = Vec::with_capacity(ids.len());
                {
                    let window = guard.window.as_mut().expect("window present");
                    self.unpack_window(window, &ids[..many], many, &mut |at, payload| {
                        found.push(payload.and_then(|payload| {
                            VerifiedObject::scanned(ids[at], payload).map_err(Into::into)
                        }));
                    })?;
                    while found.len() < ids.len() {
                        let from = found.len();
                        let (slice_ids, slice_places) = (&ids[from..], &places[from..]);
                        self.window(window, slice_ids, slice_places, &mut |at, payload| {
                            found.push(payload.and_then(|payload| {
                                VerifiedObject::scanned(slice_ids[at], payload).map_err(Into::into)
                            }));
                        })?;
                    }
                }
                guard.restore()?;
                Ok(found)
            }
            FirstPass::Mixed {
                whole_indices,
                whole_ids,
                whole_places,
                other_indices,
                other_ids,
                window,
                many,
            } => {
                let mut guard = WindowGuard {
                    session: self,
                    window: Some(window),
                };
                let mut slots: Vec<Option<StorageResult<VerifiedObject>>> =
                    (0..ids.len()).map(|_| None).collect();
                {
                    let window = guard.window.as_mut().expect("window present");
                    self.unpack_window(window, &whole_ids[..many], many, &mut |at, payload| {
                        slots[whole_indices[at]] = Some(payload.and_then(|payload| {
                            VerifiedObject::scanned(whole_ids[at], payload).map_err(Into::into)
                        }));
                    })?;
                    let mut done = many;
                    while done < whole_ids.len() {
                        let (slice_ids, slice_places) = (&whole_ids[done..], &whole_places[done..]);
                        let base = done;
                        let step =
                            self.window(window, slice_ids, slice_places, &mut |at, payload| {
                                slots[whole_indices[base + at]] =
                                    Some(payload.and_then(|payload| {
                                        VerifiedObject::scanned(slice_ids[at], payload)
                                            .map_err(Into::into)
                                    }));
                            })?;
                        done += step;
                    }
                }
                guard.restore()?;
                let others = self.attempt(|handle, cache, _| {
                    self.cached(cache, |cache| match cache {
                        Some(cache) => handle.storage.read_each_kept_verified(cache, &other_ids),
                        None => handle
                            .storage
                            .reader()?
                            .read_objects_each_verified(&other_ids),
                    })
                    .map_err(PortError::Storage)
                })?;
                for (orig, value) in other_indices.into_iter().zip(others) {
                    slots[orig] = Some(value);
                }
                Ok(slots
                    .into_iter()
                    .map(|slot| {
                        slot.unwrap_or(Err(layerfs_storage::StorageError::Integrity(
                            "small_files slot",
                        )))
                    })
                    .collect())
            }
        }
    }
    /// [`Self::objects`] through a caller's caches; the lock is held for
    /// this one demand only.
    pub fn objects_with(
        &self,
        cache: &mut ReadCache,
        ids: &[ObjectId],
        budget: usize,
    ) -> Result<Vec<Vec<u8>>, Arc<PortError>> {
        self.demand(objects, ids, |handle, _| {
            handle.storage.read_with(cache, ids, budget)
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
    ) -> Result<Vec<StorageResult<Vec<u8>>>, Arc<PortError>> {
        self.demand(objects, ids, |handle, _| {
            handle.storage.read_each_with(cache, ids)
        })
    }
    /// [`Self::lengths_with`] with each file's own result (#818 H6): one
    /// demand (`Storage::lengths_each_with`).
    pub fn lengths_each_with(
        &self,
        cache: &mut ReadCache,
        ids: &[ObjectId],
    ) -> Result<Vec<StorageResult<u64>>, Arc<PortError>> {
        self.demand(lengths, ids, |handle, _| {
            handle.storage.lengths_each_with(cache, ids)
        })
    }
    /// [`Self::file_lengths`] through a caller's caches (#818 R4); the lock
    /// is held for this one demand only.
    pub fn lengths_with(
        &self,
        cache: &mut ReadCache,
        ids: &[ObjectId],
    ) -> Result<Vec<u64>, Arc<PortError>> {
        self.demand(lengths, ids, |handle, _| {
            handle.storage.lengths_with(cache, ids)
        })
    }
    pub fn file_lengths(&self, ids: &[ObjectId]) -> Result<Vec<u64>, Arc<PortError>> {
        self.demand(lengths, ids, |handle, cache| {
            self.cached(cache, |cache| match cache {
                Some(cache) => handle.storage.lengths_kept(cache, ids),
                None => handle.storage.reader()?.file_lengths(ids),
            })
        })
    }
    /// Each file retains its own result within one length demand.
    pub fn sibling_lengths(
        &self,
        ids: &[ObjectId],
    ) -> Result<Vec<StorageResult<u64>>, Arc<PortError>> {
        self.demand(lengths, ids, |handle, cache| {
            self.cached(cache, |cache| match cache {
                Some(cache) => handle.storage.lengths_each_kept(cache, ids),
                None => handle.storage.reader()?.file_lengths_each(ids),
            })
        })
    }
    /// One demand through this session's kept caches. A pooled reader
    /// keeps one [`KeptReads`] while it lives in the pool, so later demands
    /// that borrow it reuse the pack bodies, decoded groups and pooled
    /// values an earlier one read instead of a fresh reader's. Its rows never
    /// change once visible and every object is authenticated as before; it
    /// keeps only what was read, never an absence. Definite non-uncertain
    /// errors leave the authenticated caches intact; an unknown-outcome error
    /// drops the cached `KeptReads` slot, while retained size above
    /// [`KeptReads::ORDINARY_BYTES`] (3 MiB; each demand's decode arena is its
    /// own, as before) trims oversized entries via `KeptReads::trim_oversized`.
    /// Session 0 is the
    /// Store's control reader (`ReadSet::new`), which serves every SDK call
    /// and Store-level operation: its demands read through a fresh reader, or
    /// through the call's own caches ([`Self::objects_with`]), which one call
    /// hands to the next ([`Self::leave`]).
    fn cached<T>(
        &self,
        slot: &mut Option<KeptReads>,
        read: impl FnOnce(Option<&mut KeptReads>) -> StorageResult<T>,
    ) -> StorageResult<T> {
        if self.index == 0 {
            return read(None);
        }
        let cache = slot.get_or_insert_with(KeptReads::new);
        let result = read(Some(&mut *cache));
        let uncertain_err = matches!(&result, Err(error) if error.is_unknown_outcome());
        if uncertain_err {
            *slot = None;
        } else if cache.retained_bytes() > KeptReads::ORDINARY_BYTES {
            cache.trim_oversized();
        }
        result
    }
    /// The caches the control reader's last call left, for the call that asks
    /// first; none while another call reads, and that one starts empty.
    pub fn left(&self) -> Option<KeptReads> {
        match self.index {
            0 => self.state.try_lock().ok()?.cache.take(),
            _ => None,
        }
    }
    /// Keeps a finished call's caches for the control reader's next call, in
    /// the place of those left before: at most [`LEFT_BYTES`], and none while
    /// another call reads. What they hold never changes once visible and every
    /// object read through them is located and authenticated as before.
    pub fn leave(&self, kept: KeptReads) {
        if self.index > 0 || kept.retained_bytes() > LEFT_BYTES {
            return;
        }
        if let Ok(mut state) = self.state.try_lock() {
            if state.reader.is_some() {
                state.cache = Some(kept);
            }
        }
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
    /// It waits for the demand running now; the ones queued behind it are
    /// refused `Stopped`. A demand still running after [`CLOSE_WAIT`] ends
    /// with its reader's connection, when the reader has a stop, and that
    /// reader is closed here, not handed back. The caller holds no lock
    /// another session needs.
    pub fn release(&self) -> Result<Option<StoreReader>, Arc<PortError>> {
        self.start_close();
        let stopped = self.stop_running();
        let mut state = self.lock()?;
        if let Some(cause) = self.failure.get() {
            return Err(cause.clone());
        }
        state.cache = None;
        state.window = None;
        let reader = state.reader.take();
        drop(state);
        Ok(reader.filter(|_| !stopped))
    }
    /// Ends this session's connection while preserving any failure it holds.
    /// A quarantined pooled reader keeps its cause for reporting, but nothing
    /// keeps a live connection (and a pool slot) for the daemon's life.
    pub fn discard_connection(&self) {
        self.start_close();
        let _closer = self
            .closer
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let _ = self.stop_running();
        let mut state = match self.state.lock() {
            Ok(state) => state,
            Err(poison) => poison.into_inner(),
        };
        state.cache = None;
        state.window = None;
        let reader = state.reader.take();
        drop(state);
        drop(reader);
    }
    /// Starts to close: no demand begins from here on.
    pub fn start_close(&self) {
        self.closing.store(true, Ordering::Release);
    }
    /// Whether the running demand had to be stopped.
    fn stop_running(&self) -> bool {
        let Some(stop) = &self.stop else {
            return false;
        };
        let running = self.running.lock().unwrap_or_else(PoisonError::into_inner);
        let (running, _) = self
            .ended
            .wait_timeout_while(running, CLOSE_WAIT, |running| *running)
            .unwrap_or_else(PoisonError::into_inner);
        let late = *running;
        drop(running);
        if late {
            stop();
        }
        late
    }
    /// Whether this session can serve a demand right now: not quarantined,
    /// not closed, and its underlying reader answers `usable`.
    pub fn usable(&self) -> bool {
        if self.quarantined() || self.closing.load(Ordering::Acquire) {
            return false;
        }
        self.lock()
            .ok()
            .and_then(|state| state.reader.as_ref().map(|reader| reader.usable()))
            .unwrap_or(false)
    }
    pub(super) fn needs_usable_check(&self) -> bool {
        self.needs_usable
    }
    pub(super) fn is_quarantined_or_closing(&self) -> bool {
        self.quarantined() || self.closing.load(Ordering::Acquire)
    }
    /// Whether this session has started to close; a demand that returns
    /// now must close it instead of lending it to another mount.
    pub fn is_closing(&self) -> bool {
        self.closing.load(Ordering::Acquire)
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
/// One demand running, until it drops.
struct Running<'a>(&'a ReadSession);
impl<'a> Running<'a> {
    fn new(session: &'a ReadSession) -> Self {
        let running = Self(session);
        running.set(true);
        running
    }
    fn set(&self, running: bool) {
        *self
            .0
            .running
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = running;
    }
}
impl Drop for Running<'_> {
    fn drop(&mut self) {
        self.set(false);
        self.0.ended.notify_all();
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

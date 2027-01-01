//! One operation's original failures over batched public Store demands.
use super::{
    super::workspace::bind::{reader::ReadSession, readers::ReaderLease},
    ReadAdmissionError, Store,
};
use layerfs_content::{
    AuthenticatedObjects, ContentError, ContentResult, ObjectId, VerifiedObject,
};
use layerfs_history::{HistoryError, ReserveRequest, WorkspaceId};
use layerfs_storage::{
    read::{CapturedLocators, Place, Scan},
    StorageError,
};
use layerfs_vfs::{
    CanonicalClient, FileLengths, InodeSerials, SiblingReads, Workspace, WorkspaceError,
    WorkspaceResult,
};
use std::{
    fmt,
    ops::Deref,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
};

/// Original provider failure, retained independently from shared cache state.
#[derive(Debug)]
pub enum PortError {
    Storage(StorageError),
    History(HistoryError),
    Poisoned,
    ConcurrentDemand,
    ReadAdmission(ReadAdmissionError),
}
impl fmt::Display for PortError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Store port: {self:?}")
    }
}
impl PortError {
    /// This failure as an object demand's Content error. A missing object and
    /// a Content failure keep their own errors; every other failure is named
    /// by its kind, so a refusal says which one it was (#508).
    pub fn object_demand(&self) -> ContentError {
        use ReadAdmissionError as Admission;
        let what = match self {
            Self::Storage(StorageError::ObjectMissing(_)) => return ContentError::MissingObject,
            Self::Storage(StorageError::Content(error)) => return error.clone(),
            Self::ConcurrentDemand => "Store object demand: concurrent demand in one operation",
            Self::Poisoned => "Store object demand: operation state poisoned",
            Self::History(_) => "Store object demand: history failure",
            Self::ReadAdmission(Admission::Capacity) => "Store object demand: no reader capacity",
            Self::ReadAdmission(Admission::Stopped) => "Store object demand: Store reader stopped",
            Self::ReadAdmission(Admission::NoReaders) => "Store object demand: no Store readers",
            Self::ReadAdmission(Admission::Poisoned) => "Store object demand: reader poisoned",
            Self::Storage(StorageError::Io(_)) => "Store object demand: storage I/O failure",
            Self::Storage(StorageError::Integrity(_)) => "Store object demand: storage integrity",
            Self::Storage(StorageError::Unpublished(_)) => {
                "Store object demand: unpublished object"
            }
            Self::Storage(StorageError::VisibilityCeiling { .. }) => {
                "Store object demand: beyond the visibility ceiling"
            }
            Self::Storage(StorageError::CapacityExceeded { .. }) => {
                "Store object demand: storage capacity exceeded"
            }
            Self::Storage(_) => "Store object demand: storage failure",
        };
        ContentError::ProviderFailure { what }
    }
}
impl PortError {
    /// Whether this failure is the requested object's own (#818 H5): a
    /// storage failure the storage reader reports per object, exactly the
    /// complement of its whole-demand failures
    /// ([`layerfs_storage::read::call_failure`]: the session, transport,
    /// admission, an unknown outcome). A refused or malformed pack, a missing
    /// dependency, a collision or a bound met by one object is that
    /// object's; anything outside storage fails the demand.
    pub fn object_owned(&self) -> bool {
        match self {
            Self::Storage(error) => !layerfs_storage::read::call_failure(error),
            _ => false,
        }
    }
}
impl std::error::Error for PortError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Storage(e) => Some(e),
            Self::History(e) => Some(e),
            Self::ReadAdmission(e) => Some(e),
            Self::Poisoned | Self::ConcurrentDemand => None,
        }
    }
}
/// One object's read in a per-object demand: its bytes or its own failure.
pub type ObjectRead = Result<Vec<u8>, Arc<PortError>>;
type VerifiedRead = Result<VerifiedObject, Arc<PortError>>;
/// One regular file's length in a per-object demand, or its own failure.
pub type LengthRead = Result<u64, Arc<PortError>>;
/// Where a demand's read session is lent from: the Store's control reader,
/// or the pool while this mount incarnation's closing token stays unset.
#[derive(Clone)]
pub(crate) enum ReaderTarget {
    Control,
    Workspace(Result<Arc<AtomicBool>, ReadAdmissionError>),
}
/// One demand's borrowed session; dropping it returns a pooled reader to the pool.
pub(crate) enum SessionRef {
    Control(Arc<ReadSession>),
    Pooled(ReaderLease),
}
impl Deref for SessionRef {
    type Target = ReadSession;
    fn deref(&self) -> &ReadSession {
        match self {
            Self::Control(session) => session,
            Self::Pooled(lease) => lease,
        }
    }
}
/// Fresh demand custody for one operation, never stored in the immutable cache.
/// Each demand borrows a reader for that demand only; a closed mount's ports
/// hold a set closing token and never borrow again.
pub struct StorePorts {
    store: Arc<Store>,
    scope: ObjectId,
    target: ReaderTarget,
    /// The token read-ahead fetches watch; set when the target is closing.
    closing: Option<Arc<AtomicBool>>,
    captured_reads: Option<Arc<CapturedLocators>>,
    failure: Arc<Mutex<Option<Arc<PortError>>>>,
    /// Whether these read what their operation may turn out not to need: an
    /// object's own failure is then not the operation's.
    guesses: bool,
    attempting: AtomicBool,
}
impl Store {
    pub fn ports(self: &Arc<Self>, scope: ObjectId) -> Arc<StorePorts> {
        self.ports_in(scope, None, None)
    }
    pub fn ports_for(self: &Arc<Self>, scope: ObjectId, workspace: WorkspaceId) -> Arc<StorePorts> {
        self.ports_in(scope, Some(workspace), None)
    }
    /// [`Self::ports_for`] for a Commit that holds the publication lane. A
    /// SQLite connection opens under that same lane, so a pooled reader the
    /// Commit had to open, or a pool slot held by one that is opening, would
    /// wait for the Commit itself, for good. The control reader of such a
    /// Store has been open since the Store opened, and none of its demands
    /// waits for the lane. A PostgreSQL connection opens without the lane:
    /// there the Workspace's readers serve, and no control reader opens (#95).
    pub(crate) fn ports_in_lane(
        self: &Arc<Self>,
        scope: ObjectId,
        workspace: WorkspaceId,
    ) -> Arc<StorePorts> {
        match self.readers.open_without_lane() {
            true => self.ports_for(scope, workspace),
            false => self.ports(scope),
        }
    }
    pub(crate) fn captured_ports_for(
        self: &Arc<Self>,
        scope: ObjectId,
        workspace: WorkspaceId,
        captured_reads: Option<Arc<CapturedLocators>>,
    ) -> Arc<StorePorts> {
        self.ports_in(scope, Some(workspace), captured_reads)
    }
    fn ports_in(
        self: &Arc<Self>,
        scope: ObjectId,
        workspace: Option<WorkspaceId>,
        captured_reads: Option<Arc<CapturedLocators>>,
    ) -> Arc<StorePorts> {
        let (target, closing) = match workspace {
            None => (ReaderTarget::Control, Some(self.readers.control_closing())),
            Some(workspace) => match self.workspace_closing(workspace) {
                Ok(closing) => (ReaderTarget::Workspace(Ok(closing.clone())), Some(closing)),
                Err(error) => (ReaderTarget::Workspace(Err(error)), None),
            },
        };
        Arc::new(StorePorts {
            store: self.clone(),
            scope,
            target,
            closing,
            captured_reads,
            failure: Arc::default(),
            guesses: false,
            attempting: AtomicBool::new(false),
        })
    }
}
impl Store {
    /// One unused serial of `workspace`, refilled from `allocator` when none
    /// is left and early from `early` below this Store's low-water.
    pub(crate) fn take_serial(
        &self,
        workspace: &Workspace,
        allocator: &dyn InodeSerials,
        early: &dyn InodeSerials,
    ) -> WorkspaceResult<(u64, Option<WorkspaceError>)> {
        let low_water = self.serial_low_water.load(Ordering::Relaxed);
        workspace.next_serial_with_low_water(allocator, early, low_water)
    }
}
impl StorePorts {
    pub fn resident(&self) -> Arc<CanonicalClient> {
        self.store.resident.clone()
    }
    /// The daemon's existing decoded-page cache (`CanonicalCache::decoded`).
    pub fn decoded_pages(
        &self,
    ) -> &layerfs_content::filesystem::tree::pages::decoded::DecodedPages {
        self.store.cache.decoded_pages()
    }
    /// The daemon's write-recognizer slots.
    pub fn recognizer(&self) -> &super::Recognizer {
        &self.store.recognizer
    }
    /// Fresh demand custody over the same scope and mount liveness target. A
    /// failure in it stays there and never becomes this operation's.
    pub fn fresh(&self) -> Arc<Self> {
        self.over_the_same(Arc::default(), false)
    }
    /// Demand custody for reads ahead of what is needed first: an object's
    /// own failure is each read's answer and stops no later one. A failure
    /// of the demand itself is still this operation's.
    pub fn reading_ahead(&self) -> Arc<Self> {
        self.over_the_same(self.failure.clone(), true)
    }
    fn over_the_same(
        &self,
        failure: Arc<Mutex<Option<Arc<PortError>>>>,
        guesses: bool,
    ) -> Arc<Self> {
        Arc::new(Self {
            store: self.store.clone(),
            scope: self.scope,
            target: self.target.clone(),
            closing: self.closing.clone(),
            captured_reads: self.captured_reads.clone(),
            failure,
            guesses,
            attempting: AtomicBool::new(false),
        })
    }
    pub fn client(self: &Arc<Self>) -> Arc<CanonicalClient> {
        let client =
            CanonicalClient::with_cache(self.clone(), Some(self.clone()), self.store.cache.clone());
        Arc::new(if self.captured_reads.is_none() {
            // A stream's later read-aheads run behind the read that plans
            // them, each under fresh demand custody of its own: a failure
            // there never becomes this operation's (#413).
            // They end with the mount's closing token, or with the control
            // reader's close: once set, none demands anything more.
            let client = client.with_sibling_reads(self.clone());
            if let Some(closing) = self.closing.clone() {
                let ports = self.clone();
                client.with_fresh_source(
                    Arc::new(move || -> Arc<dyn AuthenticatedObjects + Send + Sync> {
                        ports.fresh()
                    }),
                    closing,
                )
            } else {
                client
            }
        } else {
            client
        })
    }
    /// The first exact failure; poison is itself an explicit refusal.
    pub fn failure(&self) -> Result<Option<Arc<PortError>>, PortError> {
        self.failure
            .lock()
            .map(|first| first.clone())
            .map_err(|_| PortError::Poisoned)
    }
    fn attempt<T>(
        &self,
        call: impl FnOnce() -> Result<T, Arc<PortError>>,
    ) -> Result<T, Arc<PortError>> {
        self.attempt_keeping(call, |error| !(self.guesses && error.object_owned()))
    }
    /// [`Self::attempt`], retaining as this operation's failure only the
    /// failures `retain` names.
    fn attempt_keeping<T>(
        &self,
        call: impl FnOnce() -> Result<T, Arc<PortError>>,
        retain: impl FnOnce(&PortError) -> bool,
    ) -> Result<T, Arc<PortError>> {
        self.attempting
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .map_err(|_| Arc::new(PortError::ConcurrentDemand))?;
        let _attempt = Attempt(&self.attempting);
        if let Some(error) = self.failure().map_err(Arc::new)? {
            return Err(error);
        }
        call().inspect_err(|error| {
            if !retain(error) {
                return;
            }
            // Retain this original failure even if an earlier observer poisoned
            // the mutex. Subsequent access still reports the poison explicitly.
            let mut first = self
                .failure
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            *first = Some(error.clone());
        })
    }
    /// One unused serial for a create. An early refill below the Store's
    /// low-water is made in a custody scope of its own: its failure is
    /// returned beside the serial and never becomes this operation's.
    pub fn take_serial(
        &self,
        workspace: &Workspace,
    ) -> WorkspaceResult<(u64, Option<WorkspaceError>)> {
        self.store.take_serial(workspace, self, &EarlyRefill(self))
    }
    fn reader(&self) -> Result<SessionRef, Arc<PortError>> {
        self.store.borrow_reader(&self.target)
    }
    /// Bounded grouped metadata demand, with original cardinality/order.
    pub fn file_lengths(&self, ids: &[ObjectId]) -> Result<Vec<u64>, Arc<PortError>> {
        self.attempt(|| {
            let reader = self.reader()?;
            reader.file_lengths(ids)
        })
    }
}
impl StorePorts {
    /// The control reader, if this operation reads through it and it is open.
    fn control_reader(&self) -> Option<Arc<ReadSession>> {
        match self.target {
            ReaderTarget::Control => self.store.readers.open_control(),
            ReaderTarget::Workspace(_) => None,
        }
    }
    /// The caches the control reader's last call left, else empty ones
    /// ([`ReadSession::left`]). A pooled reader keeps its own.
    pub fn left(&self) -> layerfs_storage::KeptReads {
        let left = self.control_reader().and_then(|reader| reader.left());
        left.unwrap_or_default()
    }
    /// Leaves this call's caches with the control reader
    /// ([`ReadSession::leave`]).
    pub fn leave(&self, kept: layerfs_storage::KeptReads) {
        if let Some(reader) = self.control_reader() {
            reader.leave(kept);
        }
    }
    /// One object demand through caches the caller keeps across its demands,
    /// under this operation's custody (#352 F-035).
    /// The demand's canonical bytes are at most `budget`, refused before
    /// any fetch otherwise (#272).
    pub fn objects_with(
        &self,
        cache: &mut layerfs_storage::ReadCache,
        ids: &[ObjectId],
        budget: usize,
    ) -> Result<Vec<Vec<u8>>, Arc<PortError>> {
        self.attempt(|| self.reader()?.objects_with(cache, ids, budget))
    }
    /// Canonical lengths of `ids`, no body fetched (#272); `None` when one
    /// is absent. A failure is this operation's, as a demand's is.
    pub fn canonical_lengths(
        &self,
        ids: &[ObjectId],
    ) -> Result<Option<Vec<usize>>, Arc<PortError>> {
        self.attempt(|| self.reader()?.canonical_lengths(ids))
    }
    /// Each object's own result, in request order (#818 H5), in one demand
    /// (`Storage::read_each_with`, the batched read's calls): an object's own
    /// failure ([`PortError::object_owned`]) is returned for it and is not
    /// retained as this operation's failure, so the other objects and the
    /// operation's later demands go on; a failure of the demand, or any other
    /// failure an object meets, fails the call and is retained, as
    /// [`Self::objects_with`] retains it.
    pub fn objects_each_with(
        &self,
        cache: &mut layerfs_storage::ReadCache,
        ids: &[ObjectId],
    ) -> Result<Vec<ObjectRead>, Arc<PortError>> {
        self.attempt(|| each(ids.len(), self.reader()?.objects_each_with(cache, ids)?))
    }
    /// [`ReadSession::places`].
    pub fn places(&self, ids: &[ObjectId]) -> Result<Option<Vec<Option<Place>>>, Arc<PortError>> {
        self.attempt(|| self.reader()?.places(ids))
    }
    /// [`ReadSession::window`]. What only its files are to blame for
    /// ([`PortError::object_owned`]) is no failure of this operation: the page
    /// that asks may end before them.
    pub fn window(
        &self,
        window: &mut Scan,
        ids: &[ObjectId],
        places: &[Option<Place>],
        take: &mut dyn FnMut(usize, layerfs_storage::StorageResult<&[u8]>),
    ) -> Result<usize, Arc<PortError>> {
        self.attempt_keeping(
            || self.reader()?.window(window, ids, places, take),
            |error| !error.object_owned(),
        )
    }
    /// Whether the Store pays a round trip per demand and reads a grouped
    /// demand in one (PostgreSQL; `Store::batched_reads`).
    pub fn batched_reads(&self) -> bool {
        self.store.batched_reads()
    }
    /// Whether [`Self::objects_each_with`] and [`Self::lengths_each_with`]
    /// read their objects in one demand: the storage reader does.
    pub fn reads_each_at_once(&self) -> bool {
        true
    }
    /// [`Self::file_lengths`] through the same caller-kept caches (#818 R4).
    pub fn lengths_with(
        &self,
        cache: &mut layerfs_storage::ReadCache,
        ids: &[ObjectId],
    ) -> Result<Vec<u64>, Arc<PortError>> {
        self.attempt(|| self.reader()?.lengths_with(cache, ids))
    }
    /// Each regular file's length or its own failure (#818 H6), in one
    /// demand (`Storage::lengths_each_with`), kept as
    /// [`Self::objects_each_with`] keeps an object's.
    pub fn lengths_each_with(
        &self,
        cache: &mut layerfs_storage::ReadCache,
        ids: &[ObjectId],
    ) -> Result<Vec<LengthRead>, Arc<PortError>> {
        self.attempt(|| each(ids.len(), self.reader()?.lengths_each_with(cache, ids)?))
    }
}
/// A per-object demand's results for `requested` objects: each object's own
/// failure stays its own; the first failure that is not an object's fails
/// the demand.
fn each<T>(
    requested: usize,
    results: Vec<layerfs_storage::StorageResult<T>>,
) -> Result<Vec<Result<T, Arc<PortError>>>, Arc<PortError>> {
    if results.len() != requested {
        return Err(Arc::new(PortError::Storage(StorageError::Integrity(
            "per-object demand cardinality",
        ))));
    }
    results
        .into_iter()
        .map(|result| match result.map_err(PortError::Storage) {
            Ok(value) => Ok(Ok(value)),
            Err(error) if error.object_owned() => Ok(Err(Arc::new(error))),
            Err(error) => Err(Arc::new(error)),
        })
        .collect()
}
impl StorePorts {
    fn objects(&self, ids: &[ObjectId], budget: usize) -> ContentResult<Vec<Vec<u8>>> {
        self.attempt(|| {
            let reader = self.reader()?;
            reader.objects(ids, self.captured_reads.as_ref(), budget)
        })
        .map_err(|error| error.object_demand())
    }
    /// [`Self::objects`] with each object carrying the identity its bytes
    /// were hashed to where Storage read them.
    fn objects_verified(
        &self,
        ids: &[ObjectId],
        budget: usize,
    ) -> ContentResult<Vec<VerifiedObject>> {
        self.attempt(|| {
            let reader = self.reader()?;
            reader.objects_verified(ids, self.captured_reads.as_ref(), budget)
        })
        .map_err(|error| error.object_demand())
    }
}
impl AuthenticatedObjects for StorePorts {
    fn read_canonical_batch(&self, ids: &[ObjectId]) -> ContentResult<Vec<Vec<u8>>> {
        self.objects(ids, usize::MAX)
    }
    fn canonical_lengths(&self, ids: &[ObjectId]) -> ContentResult<Option<Vec<usize>>> {
        StorePorts::canonical_lengths(self, ids).map_err(|error| error.object_demand())
    }
    fn read_canonical_batch_within(
        &self,
        ids: &[ObjectId],
        bytes: usize,
        _scope: layerfs_telemetry::timer::TimingScope<'_>,
    ) -> ContentResult<Vec<Vec<u8>>> {
        self.objects(ids, bytes)
    }
    fn read_verified_batch(&self, ids: &[ObjectId]) -> ContentResult<Vec<VerifiedObject>> {
        self.objects_verified(ids, usize::MAX)
    }
    fn read_verified_batch_within(
        &self,
        ids: &[ObjectId],
        bytes: usize,
        _scope: layerfs_telemetry::timer::TimingScope<'_>,
    ) -> ContentResult<Vec<VerifiedObject>> {
        self.objects_verified(ids, bytes)
    }
}
impl SiblingReads for StorePorts {
    fn read_ahead_verified(
        &self,
        ids: &[ObjectId],
    ) -> ContentResult<Vec<layerfs_content::object::AheadResult<VerifiedObject>>> {
        let results = self.sibling_objects(ids)?;
        Ok(results
            .into_iter()
            .map(|result| {
                result.map_err(|cause| {
                    let failure = self.failure.clone();
                    let guesses = self.guesses;
                    let raise: layerfs_content::object::DeferredError = Box::new(move || {
                        if !guesses {
                            failure
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .get_or_insert_with(|| cause.clone());
                        }
                        cause.object_demand()
                    });
                    raise
                })
            })
            .collect())
    }

    fn guessing(&self) -> Option<Arc<CanonicalClient>> {
        Some(self.reading_ahead().client())
    }
    fn read_siblings(&self, ids: &[ObjectId]) -> ContentResult<Vec<ContentResult<Vec<u8>>>> {
        Ok(self
            .read_siblings_verified(ids)?
            .into_iter()
            .map(|result| result.map(VerifiedObject::into_bytes))
            .collect())
    }
    fn read_siblings_verified(
        &self,
        ids: &[ObjectId],
    ) -> ContentResult<Vec<ContentResult<VerifiedObject>>> {
        let results = self.sibling_objects(ids)?;
        Ok(results
            .into_iter()
            .map(|result| result.map_err(|error| error.object_demand()))
            .collect())
    }
}
impl StorePorts {
    fn sibling_objects(&self, ids: &[ObjectId]) -> ContentResult<Vec<VerifiedRead>> {
        self.attempt(|| {
            let results = each(ids.len(), self.reader()?.small_files(ids)?)?;
            if let Some(Err(cause)) = results.first() {
                return Err(cause.clone());
            }
            Ok(results)
        })
        .map_err(|error| error.object_demand())
    }
}
impl FileLengths for StorePorts {
    fn sibling_lengths(
        &self,
        ids: &[ObjectId],
        requested: ObjectId,
    ) -> WorkspaceResult<Vec<Option<u64>>> {
        self.attempt(|| {
            let values = each(ids.len(), self.reader()?.sibling_lengths(ids)?)?;
            ids.iter()
                .zip(values)
                .map(|(&id, value)| {
                    if id == requested {
                        value.map(Some)
                    } else {
                        Ok(value.ok())
                    }
                })
                .collect()
        })
        .map_err(|e| WorkspaceError::Service(Box::new(e)))
    }
    fn file_length(&self, id: ObjectId) -> WorkspaceResult<u64> {
        let values = self
            .file_lengths(&[id])
            .map_err(|e| WorkspaceError::Service(Box::new(e)))?;
        if values.len() != 1 {
            return Err(ContentError::BatchCardinality {
                requested: 1,
                returned: values.len(),
            }
            .into());
        }
        Ok(values[0])
    }
    fn file_lengths(&self, ids: &[ObjectId]) -> WorkspaceResult<Vec<u64>> {
        let values = StorePorts::file_lengths(self, ids)
            .map_err(|e| WorkspaceError::Service(Box::new(e)))?;
        if values.len() != ids.len() {
            return Err(ContentError::BatchCardinality {
                requested: ids.len(),
                returned: values.len(),
            }
            .into());
        }
        Ok(values)
    }
}
impl InodeSerials for StorePorts {
    fn reserve(&self, count: u64) -> WorkspaceResult<(u64, u64)> {
        self.reserve_block(count, count)
    }
}
/// Serials one catalog reservation takes for the Store's pool (#352 F-025
/// fix 4): an SDK file call the pool can serve opens no writer transaction.
const POOL_BLOCK: u64 = 4096;
impl StorePorts {
    /// `count` serials of this scope for an SDK file call: from the Store's
    /// pool when it holds them (memory only), else one catalog reservation of
    /// `POOL_BLOCK`, whose rest becomes the pool. Mounted Workspaces keep
    /// their own windows ([`InodeSerials::reserve`]). One attempt; serials
    /// stay consumed whether used or not, as every reservation's do.
    pub fn reserve_pooled(&self, count: u64) -> WorkspaceResult<(u64, u64)> {
        if let Some(range) = self.store.pooled_serials(self.scope, count) {
            return Ok(range);
        }
        self.reserve_block(count, count.max(POOL_BLOCK))
    }
    /// One catalog reservation of `block` serials; the first `count` are the
    /// answer and any rest becomes the Store's pool for this scope.
    fn reserve_block(&self, count: u64, block: u64) -> WorkspaceResult<(u64, u64)> {
        self.attempt(|| {
            self.store.counts.serials.fetch_add(1, Ordering::Relaxed);
            let range = self
                .store
                .history
                .reserve_inodes(&ReserveRequest {
                    scope: self.scope,
                    count: block,
                })
                .map_err(|error| Arc::new(PortError::History(error)))?;
            if range.scope != self.scope || range.count != block {
                return Err(Arc::new(PortError::History(HistoryError::Integrity(
                    "inode reservation identity",
                ))));
            }
            let end = range
                .end()
                .map_err(|error| Arc::new(PortError::History(error)))?;
            if block > count {
                self.store
                    .pool_serials(self.scope, range.start + count, end);
            }
            Ok((range.start, count))
        })
        .map_err(|e| WorkspaceError::Service(Box::new(e)))
    }
}
/// Fresh ports over the same scope, created only when the attempt is made.
struct EarlyRefill<'a>(&'a StorePorts);
impl InodeSerials for EarlyRefill<'_> {
    fn reserve(&self, count: u64) -> WorkspaceResult<(u64, u64)> {
        let ports = self.0;
        ports.fresh().reserve(count)
    }
}

struct Attempt<'a>(&'a AtomicBool);
impl Drop for Attempt<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

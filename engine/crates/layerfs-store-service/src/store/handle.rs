//! Opened provider ownership and the daemon's pooled Store readers.
use super::{
    super::workspace::bind::readers::ReadSet,
    ports::{ReaderTarget, SessionRef},
    PortError, ReadAdmissionError, ReadServiceWork, ReaderFactory, StoreReader,
};
use layerfs_content::ObjectId;
use layerfs_history::{HistoryCatalog, WorkspaceId};
use layerfs_storage::{encoding::delta::select::DeltaCounters, save::PoolCounters, WriteOutcome};
use layerfs_storage::{
    port::PackPersistence, ReservationBlocks, Storage, StorageError, StoragePolicy, StorageResult,
};
use layerfs_vfs::{CanonicalCache, CanonicalClient, ClientWork};
use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering},
    Arc, Mutex,
};

/// Exact adapter demand counts. They do not substitute for provider work receipts.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct StoreWork {
    pub object_batches: u64,
    pub object_ids: u64,
    pub length_batches: u64,
    pub length_ids: u64,
    pub serial_reservations: u64,
}
/// Fixed per-call handles made and reused (#352 F-025 fix 4).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ReuseWork {
    /// Workspace readers opened from the factory, and pooled borrows of
    /// already-open idle readers.
    pub readers_opened: u64,
    pub readers_reused: u64,
    /// Producer Storage handles made (each reads the policy and hints).
    pub producers: u64,
    /// Idle readers opened after readiness (#64), and such opens that failed.
    pub readers_prefilled: u64,
    pub prefill_failures: u64,
}
#[derive(Default)]
pub(crate) struct Counts {
    pub objects: AtomicU64,
    pub object_ids: AtomicU64,
    pub lengths: AtomicU64,
    pub length_ids: AtomicU64,
    pub serials: AtomicU64,
    pub readers_opened: AtomicU64,
    pub readers_reused: AtomicU64,
    pub producers: AtomicU64,
    pub readers_prefilled: AtomicU64,
    pub prefill_failures: AtomicU64,
}
/// Delta selection outcomes of every Save this daemon finished, payload and
/// pooled metadata: stored depths and why candidates were refused.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct SaveCounters {
    pub delta: DeltaCounters,
    pub pool: PoolCounters,
    pub merge: MergeCounters,
}
/// How every merge that reached path naming named its changed inodes (#352):
/// from recorded bindings, or by the breadth-first walk (`fallbacks`), with
/// the naming work summed over both sides.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct MergeCounters {
    pub merges: u64,
    pub fallbacks: u64,
    /// In-lane steps after the head moved again, the paths they decided,
    /// and those refused as too large (#355).
    pub lane_steps: u64,
    pub lane_paths: u64,
    pub lane_refused: u64,
    pub naming: layerfs_content::compare::NamingWork,
}
/// One global Store binding, with a daemon-wide reader pool and a shared immutable cache.
/// Opened providers must belong to the same validated authority. Application
/// composition owns that selection; this adapter knows only the public ports.
pub struct Store {
    writer: Option<Arc<dyn PackPersistence>>,
    pub(crate) history: Arc<dyn HistoryCatalog>,
    pub(crate) readers: Arc<ReadSet>,
    policy: StoragePolicy,
    reservations: ReservationBlocks,
    pub(crate) cache: Arc<CanonicalCache>,
    /// Reads objects already in `cache` and nothing else: no reader, no I/O.
    pub(crate) resident: Arc<CanonicalClient>,
    pub(super) counts: Arc<Counts>,
    /// Unconsumed local serials below which a create refills early.
    pub(super) serial_low_water: AtomicU64,
    /// In-memory write-side metadata delta retention mode (#1601); default `KeepAll`.
    metadata_delta_mode: Mutex<layerfs_storage::encoding::delta::retention::MetadataDeltaMode>,
    /// The write recognizer's fixed slots, shared by every Workspace.
    pub(crate) recognizer: super::Recognizer,
    saves: Mutex<SaveCounters>,
    /// One idle producer handle any Workspace may take (#352 F-025 fix 4).
    pub(crate) idle_producer: super::super::workspace::commit::producer::Producer,
    /// Reserved, unhanded serials per scope, `(next, end)` (#352 F-025 fix 4).
    serial_pool: Mutex<std::collections::HashMap<ObjectId, (u64, u64)>>,
    /// Where this Store's merges spill past their resident bound: the folder
    /// of this process's overlay template, set once by application assembly
    /// ([`Self::set_merge_scratch`]). Unset, a merge past the bound is refused.
    merge_scratch: std::sync::OnceLock<layerfs_persistence::MergeScratch>,
    /// Merge record work of every merge so far, including spill files.
    merge_work: Mutex<layerfs_persistence::MergeRecordsWork>,
    /// The writer session's fused Commit (#768 stage 2); a Store without one
    /// makes every Commit on the separate path.
    pub(super) committer: Option<layerfs_persistence::Committer>,
    /// Fused Commits made, and fused attempts refused by a race that went on
    /// the separate path.
    pub(crate) fused: super::super::workspace::commit::fused::FusedCounts,
    /// A mount reads its snapshot on the writer, not its Workspace reader
    /// (#768 step B, PostgreSQL): with its admission and markers it is then
    /// two writer messages and no reader round trip.
    pub(crate) mount_on_writer: bool,
    /// The recorded logical size of the node any of this Store's
    /// Workspaces last read or published (#818 W3), so a Workspace bound
    /// to the Commit another one just published reads none. A node's
    /// recorded size never changes. Bound: one `(NodeId, u64)`; a poisoned
    /// slot keeps nothing.
    pub(crate) last_logical: Mutex<Option<(layerfs_history::NodeId, u64)>>,
    /// A Store with no writer whose read session pays a round trip per
    /// demand (#819's PostgreSQL read-only open): its reads plan as a
    /// PostgreSQL writer's Store plans them (#818).
    read_session_batches: bool,
    /// The Store's small fixed pool of long-lived construct threads: started
    /// lazily as concurrent Commits need them and joined when the Store drops.
    pub(crate) construct_pool: super::super::workspace::commit::pipeline::ConstructPool,
    /// Dropped after the readers so SQLite can clean up WAL and SHM on its
    /// last writable close. Keep it the last field: fields drop in
    /// declaration order.
    sqlite_writer: Option<Arc<layerfs_persistence::DeferredSqliteWriter>>,
}
impl Store {
    /// Takes the control reader and a mount-time factory under explicit capacity.
    pub fn new(
        writer: Arc<dyn PackPersistence>,
        history: Arc<dyn HistoryCatalog>,
        control: StoreReader,
        factory: ReaderFactory,
        cache_bytes: usize,
        reservations: ReservationBlocks,
        workspace_capacity: usize,
    ) -> StorageResult<Self> {
        let policy = writer.policy()?.validated()?;
        if control.storage.policy() != policy {
            return Err(StorageError::Integrity("Store reader policy"));
        }
        let mut store = Self::with_control_reader(
            history,
            control,
            factory,
            cache_bytes,
            reservations,
            workspace_capacity,
        )?;
        store.writer = Some(writer);
        Ok(store)
    }

    /// Builds over an already validated control reader without a writer.
    pub(crate) fn with_control_reader(
        history: Arc<dyn HistoryCatalog>,
        control: StoreReader,
        factory: ReaderFactory,
        cache_bytes: usize,
        reservations: ReservationBlocks,
        workspace_capacity: usize,
    ) -> StorageResult<Self> {
        let reservations = reservations.validate()?;
        let policy = control.storage.policy();
        if workspace_capacity == 0 {
            return Err(StorageError::Integrity("empty Workspace reader capacity"));
        }
        let counts = Arc::new(Counts::default());
        let readers = ReadSet::new(
            Some(control),
            factory,
            counts.clone(),
            (workspace_capacity, policy, false),
        );
        Self::with_readers(
            None,
            history,
            (readers, counts, policy),
            cache_bytes,
            reservations,
        )
    }
    /// [`Self::new`] with shared readers (#64), as a PostgreSQL Store opens:
    /// no control reader opens until its first use, and pooled readers open
    /// lazily per demand (plus one prefill after readiness), independent of
    /// mounted Workspace count.
    pub fn with_shared_readers(
        writer: Arc<dyn PackPersistence>,
        history: Arc<dyn HistoryCatalog>,
        factory: ReaderFactory,
        cache_bytes: usize,
        reservations: ReservationBlocks,
        workspace_capacity: usize,
    ) -> StorageResult<Self> {
        let reservations = reservations.validate()?;
        let policy = writer.policy()?.validated()?;
        if workspace_capacity == 0 {
            return Err(StorageError::Integrity("Store reader capacity or policy"));
        }
        let counts = Arc::new(Counts::default());
        let readers = ReadSet::new(
            None,
            factory,
            counts.clone(),
            (workspace_capacity, policy, true),
        );
        Self::with_readers(
            Some(writer),
            history,
            (readers, counts, policy),
            cache_bytes,
            reservations,
        )
    }
    fn with_readers(
        writer: Option<Arc<dyn PackPersistence>>,
        history: Arc<dyn HistoryCatalog>,
        (readers, counts, policy): (Arc<ReadSet>, Arc<Counts>, StoragePolicy),
        cache_bytes: usize,
        reservations: ReservationBlocks,
    ) -> StorageResult<Self> {
        let cache = Arc::new(CanonicalCache::new(cache_bytes));
        Ok(Self {
            writer,
            history,
            readers,
            policy,
            reservations,
            resident: Arc::new(CanonicalClient::resident(cache.clone())),
            cache,
            counts,
            serial_low_water: AtomicU64::new(0),
            metadata_delta_mode: Mutex::new(
                layerfs_storage::encoding::delta::retention::MetadataDeltaMode::KeepAll,
            ),
            recognizer: super::Recognizer::new(),
            saves: Mutex::default(),
            idle_producer: Default::default(),
            serial_pool: Mutex::default(),
            merge_scratch: std::sync::OnceLock::new(),
            merge_work: Mutex::default(),
            committer: None,
            fused: Default::default(),
            mount_on_writer: false,
            last_logical: Mutex::default(),
            read_session_batches: false,
            construct_pool: Default::default(),
            sqlite_writer: None,
        })
    }
    pub(crate) fn with_deferred_sqlite_writer(
        mut self,
        writer: Arc<layerfs_persistence::DeferredSqliteWriter>,
    ) -> Self {
        self.sqlite_writer = Some(writer);
        self
    }

    /// Marks a writerless Store whose read session batches demands.
    pub(crate) fn with_batched_read_session(mut self, batches: bool) -> Self {
        self.read_session_batches = batches;
        self
    }

    pub(crate) fn prepare_history_write(&self) -> layerfs_history::HistoryResult<()> {
        if let Some(writer) = &self.sqlite_writer {
            writer.prepare_history_write()?;
        }
        Ok(())
    }

    pub(crate) fn committer(&self) -> Option<&layerfs_persistence::Committer> {
        match &self.sqlite_writer {
            Some(writer) => writer.get().map(|writer| &writer.committer),
            None => self.committer.as_ref(),
        }
    }

    /// Makes each Workspace Commit over an unmoved head in one write
    /// transaction of the writer session (#768 stage 2).
    #[must_use]
    pub fn with_committer(mut self, committer: layerfs_persistence::Committer) -> Self {
        self.committer = Some(committer);
        self
    }
    /// Reads each mount's snapshot on the writer session (#768 step B): a
    /// PostgreSQL Store, whose writer registers the mount and reads its
    /// markers in one more message.
    #[must_use]
    pub fn with_mount_on_writer(mut self) -> Self {
        self.mount_on_writer = true;
        self
    }
    /// Calls `paused` once whenever the read-aheads behind its Workspaces'
    /// reads have paused ([`CanonicalCache::on_read_pause`]). Application
    /// assembly calls this once, before any Workspace is served; a later
    /// call changes nothing.
    pub fn on_read_pause(&self, paused: impl Fn() + Send + Sync + 'static) {
        self.cache.on_read_pause(paused);
    }
    /// Where this Store's merges spill past their resident bound: a private,
    /// local, disk-backed folder, the one holding this process's overlay
    /// template. Application assembly calls this once, before any call is
    /// served; a later call changes nothing.
    pub fn set_merge_scratch(&self, scratch: layerfs_persistence::MergeScratch) {
        let _ = self.merge_scratch.set(scratch);
    }
    /// The folder merges spill to, when one was set and is usable; `None`
    /// means a merge past its resident bound is refused. A host names it in
    /// its reports, and its assembly can check that the Store spills beside
    /// its overlay template, on the disk it chose.
    pub fn merge_spill_directory(&self) -> Option<&std::path::Path> {
        self.merge_scratch.get()?.directory()
    }
    /// Explicit configuration. Application assembly calls this once, before
    /// any Workspace is served; nothing else in the product calls it. Zero,
    /// the value until then, makes no early attempt.
    pub fn set_serial_low_water(&self, serials: u64) {
        self.serial_low_water.store(serials, Ordering::Relaxed);
    }
    /// Sets the in-memory write-side metadata delta retention mode for new
    /// producer handles on this Store (#1601); default is `KeepAll`.
    pub fn set_metadata_delta_mode(
        &self,
        mode: layerfs_storage::encoding::delta::retention::MetadataDeltaMode,
    ) {
        *self
            .metadata_delta_mode
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = mode;
    }
    /// Whether the opened writer reads known chains in one wave (#816: a
    /// PostgreSQL writer). A Store with no opened writer provider plans no
    /// batched reads: SQLite's deferred writer (whose provider keeps the
    /// default `false`) and a one-shot read, which binds no Workspace.
    pub(crate) fn batched_chain_reads(&self) -> bool {
        self.writer
            .as_ref()
            .is_some_and(|writer| writer.batched_chain_reads())
    }
    /// Independent mutable producer state over the same opened write provider.
    /// No shared Save or whole-Commit ownership is acquired here.
    pub fn producer(&self) -> StorageResult<Storage> {
        let writer: Arc<dyn PackPersistence> = match &self.sqlite_writer {
            Some(writer) => writer.start()?.storage.clone(),
            None => self
                .writer
                .clone()
                .ok_or(layerfs_storage::port::PersistenceError::BackendUnavailable)?,
        };
        self.counts.producers.fetch_add(1, Ordering::Relaxed);
        let mode = *self
            .metadata_delta_mode
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let storage = Storage::with_reservations(writer, self.reservations)?;
        let storage =
            if mode != layerfs_storage::encoding::delta::retention::MetadataDeltaMode::KeepAll {
                storage.with_metadata_delta_mode(mode)
            } else {
                storage
            };
        // A Save over a PostgreSQL writer (batched chain reads) may spill the
        // packs it drops from memory into this process's merge spill folder,
        // so it reads them back there instead of from the Store (#414). A
        // Store without the folder, or a SQLite Store (it reads its packs
        // locally), Saves as before.
        let spills = self
            .merge_scratch
            .get()
            .filter(|_| self.batched_chain_reads())
            .and_then(layerfs_persistence::MergeScratch::pack_spills);
        Ok(match spills {
            Some(spills) => storage.spilling_packs(spills),
            None => storage,
        })
    }
    /// Runs one merge over fresh build records, kept by this process and
    /// spilled past their resident bound to a private file in the merge
    /// spill folder, never to the Store; they go when `body` returns.
    /// Returns the records' first failure with the body's result, so a
    /// refused merge reports the cause.
    pub fn merge_records<T>(
        &self,
        body: impl FnOnce(&mut layerfs_persistence::MergeRecords) -> T,
    ) -> Result<
        (T, Option<layerfs_storage::port::PersistenceError>),
        layerfs_storage::port::PersistenceError,
    > {
        // A SQLite Store's writer starts first, as before: a writer another
        // process holds refuses the merge `Busy` before any of its work.
        if let Some(writer) = &self.sqlite_writer {
            writer.start()?;
        }
        let mut records = match self.merge_scratch.get() {
            Some(scratch) => scratch.begin(),
            None => layerfs_persistence::MergeScratch::default().begin(),
        };
        let value = body(&mut records);
        let failure = records.failure().cloned();
        let work = records.end();
        if let Ok(mut total) = self.merge_work.lock() {
            total.add(work);
        }
        Ok((value, failure))
    }
    /// Merge record work of every merge so far: jobs and spill files.
    pub fn merge_record_work(&self) -> layerfs_persistence::MergeRecordsWork {
        self.merge_work
            .lock()
            .map_or_else(|poison| *poison.into_inner(), |work| *work)
    }
    pub const fn policy(&self) -> StoragePolicy {
        self.policy
    }
    pub fn history(&self) -> &dyn HistoryCatalog {
        self.history.as_ref()
    }
    /// One lookup in published history, through the control reader's
    /// read-only session, so it never queues behind a Commit holding the
    /// publication lane (#352 F-018). It sees what is published when it runs,
    /// and the reader's admission, stop and failure custody apply to it.
    pub fn published<T>(
        &self,
        lookup: impl FnOnce(&dyn HistoryCatalog) -> layerfs_history::HistoryResult<T>,
    ) -> Result<T, Arc<PortError>> {
        self.readers.control()?.published(lookup)
    }
    /// Adds one finished Save's selection counts to the daemon's totals.
    pub fn note_save(&self, saved: &WriteOutcome) {
        if let Ok(mut saves) = self.saves.lock() {
            saves.delta.accumulate(&saved.delta);
            saves.pool.accumulate(&saved.pool);
        }
    }
    /// `count` serials of `scope` from the pool, when it holds that many.
    pub(super) fn pooled_serials(&self, scope: ObjectId, count: u64) -> Option<(u64, u64)> {
        let mut pool = self.serial_pool.lock().ok()?;
        let (next, end) = pool.get_mut(&scope)?;
        if *end - *next < count {
            return None;
        }
        let start = *next;
        *next += count;
        Some((start, count))
    }
    /// Makes `[next, end)` the pool of `scope`; what it held before stays
    /// consumed.
    pub(super) fn pool_serials(&self, scope: ObjectId, next: u64, end: u64) {
        if let Ok(mut pool) = self.serial_pool.lock() {
            pool.insert(scope, (next, end));
        }
    }
    /// Adds one merge's path naming to the totals; a merge that ended before
    /// naming (one side unchanged) adds nothing.
    pub fn note_merge(&self, merged: &layerfs_content::merge::MergeOutcome) {
        let named = merged.naming;
        if !merged.hinted && named.inodes == 0 {
            return;
        }
        if let Ok(mut saves) = self.saves.lock() {
            saves.merge.merges += 1;
            saves.merge.fallbacks += u64::from(!merged.hinted);
            saves.merge.naming.add(&named);
        }
    }
    /// Counts one in-lane merge step: its decided paths, or a refusal.
    pub fn note_lane(&self, paths: Option<usize>) {
        if let Ok(mut saves) = self.saves.lock() {
            match paths {
                Some(paths) => {
                    saves.merge.lane_steps += 1;
                    saves.merge.lane_paths += paths as u64;
                }
                None => saves.merge.lane_refused += 1,
            }
        }
    }
    /// The selection counts of every Save this daemon finished.
    pub fn save_counters(&self) -> SaveCounters {
        self.saves.lock().map(|saves| *saves).unwrap_or_default()
    }
    pub fn read_handles(&self) -> usize {
        self.readers.work().readers
    }
    pub fn cache_work(&self) -> layerfs_content::ContentResult<ClientWork> {
        self.cache.diagnostics()
    }
    pub fn recognizer_work(&self) -> super::RecognizerWork {
        self.recognizer.work()
    }
    pub fn work(&self) -> StoreWork {
        StoreWork {
            object_batches: self.counts.objects.load(Ordering::Relaxed),
            object_ids: self.counts.object_ids.load(Ordering::Relaxed),
            length_batches: self.counts.lengths.load(Ordering::Relaxed),
            length_ids: self.counts.length_ids.load(Ordering::Relaxed),
            serial_reservations: self.counts.serials.load(Ordering::Relaxed),
        }
    }
    pub fn reuse_work(&self) -> ReuseWork {
        ReuseWork {
            readers_opened: self.counts.readers_opened.load(Ordering::Relaxed),
            readers_reused: self.counts.readers_reused.load(Ordering::Relaxed),
            producers: self.counts.producers.load(Ordering::Relaxed),
            readers_prefilled: self.counts.readers_prefilled.load(Ordering::Relaxed),
            prefill_failures: self.counts.prefill_failures.load(Ordering::Relaxed),
        }
    }
    /// Opens one idle Store reader ahead of the first mount, once, on a
    /// Store with shared readers (PostgreSQL); the reader set's `prefill`.
    /// The daemon calls it after it reported ready, on a thread of its own.
    pub fn prefill_reader(&self) -> Option<Result<(), Arc<PortError>>> {
        self.readers.prefill()
    }
    /// Whether the Store's provider pays a round trip per demand and reads
    /// a grouped demand in one (PostgreSQL): a planned read pays only there
    /// (#818 W6). The opened writer answers; a writerless Store answers for
    /// its read session (#819: SQLite's deferred writer plans none).
    pub(crate) fn batched_reads(&self) -> bool {
        self.batched_chain_reads() || self.read_session_batches
    }
    pub fn mount_reader(&self, workspace: WorkspaceId) -> Result<(), Arc<PortError>> {
        self.readers.mount(workspace, false)
    }
    pub fn close_reader(&self, workspace: WorkspaceId) -> Result<(), Arc<PortError>> {
        self.readers.close(workspace)
    }
    /// Sets `workspace`'s closing token: no later demand borrows and its
    /// read-ahead fetches start no further demands; its close is still to come.
    pub(crate) fn start_close_reader(&self, workspace: WorkspaceId) {
        self.readers.start_close(workspace);
    }
    pub(crate) fn workspace_closing(
        &self,
        workspace: WorkspaceId,
    ) -> Result<Arc<AtomicBool>, ReadAdmissionError> {
        self.readers.closing_token(workspace)
    }
    pub(crate) fn borrow_reader(
        &self,
        target: &ReaderTarget,
    ) -> Result<SessionRef, Arc<PortError>> {
        match target {
            ReaderTarget::Control => self.readers.control().map(SessionRef::Control),
            ReaderTarget::Workspace(Ok(closing)) => {
                self.readers.borrow(closing).map(SessionRef::Pooled)
            }
            ReaderTarget::Workspace(Err(error)) => Err(Arc::new(PortError::ReadAdmission(*error))),
        }
    }
    pub fn read_work(&self) -> ReadServiceWork {
        self.readers.work()
    }
    /// One nonblocking Storage-counter snapshot of an opened reader identity.
    /// A contended or unavailable reader returns None without acquisition.
    pub fn reader_storage_diagnostics(&self, index: usize) -> Option<layerfs_storage::Diagnostics> {
        self.readers.storage_diagnostics(index)
    }
    pub fn reader_failures(&self) -> Vec<(usize, Arc<PortError>)> {
        self.readers.failures()
    }
    /// Closes every reader, for a caller that is done with the whole Store.
    /// Only tests call it: a daemon that ends closes its Workspaces
    /// ([`Self::close_workspaces`]), and its other readers go with the Store.
    pub fn stop_reads(&self) {
        self.readers.stop();
    }
}

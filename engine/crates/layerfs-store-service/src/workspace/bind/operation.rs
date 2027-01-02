//! Fresh operation custody over shared Workspace identity, base and serial
//! ranges, and the logical history sizes reused by incremental canonical
//! accounting.
use crate::history::gc_admission::{release_owner, Release};
use crate::store::{ports::ReaderTarget, PortError, Recognizer, Store, StorePorts};
use crate::OwnerClient;
use layerfs_content::ObjectId;
use layerfs_history::{BranchSnapshot, HistoryError, HistoryResult, NodeId, WorkspaceId};
use layerfs_storage::read::CapturedLocators;
use layerfs_vfs::{CanonicalClient, InodeSerials, Workspace, WorkspaceError, WorkspaceResult};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex, OnceLock, PoisonError,
};

pub struct BoundWorkspace {
    pub(crate) store: Arc<Store>,
    pub(crate) owner: OwnerClient,
    pub(crate) snapshot: Mutex<BranchSnapshot>,
    pub(crate) identity: WorkspaceId,
    pub(crate) workspace: Arc<Workspace>,
    /// The mount admission intent this Workspace must delete on unmount.
    pub(crate) gc_op: Option<layerfs_history::WriterLabel>,
    /// Remains true until terminal close starts to release admission.
    pub(crate) admitted: Option<Arc<AtomicBool>>,
    pub(crate) committing: AtomicBool,
    /// Only the intent delete remains after a definite Busy refusal. Commit
    /// admission stays closed, including while a retry owns the delete.
    pub(crate) pending_release: AtomicBool,
    /// The publishing backend may still be running after a lost reply or unwind.
    pub(crate) lost_publication: AtomicBool,
    pub(crate) producer: super::super::commit::producer::Producer,
    /// A conflicted merge installed locally and not yet committed.
    pub(crate) pending: Mutex<Option<super::super::commit::merge::PendingMerge>>,
    /// The logical size of one history node, the last one this Workspace
    /// read or published (`statistics.rs`): a Commit's `logical.known`.
    pub(super) logical: Mutex<Option<(layerfs_history::NodeId, u64)>>,
    /// The whiteout facts of one node this Workspace knows without a read
    /// while its mount admission excludes marker changes (`removal.rs`).
    pub(crate) removals: Mutex<Option<crate::history::whiteout::KnownRemovals>>,
    /// While a mounted Workspace's Commit runs: what it tells the kernel
    /// before its install (`commit/live.rs`).
    pub(crate) notices: Mutex<Option<Arc<dyn KernelNotices>>>,
}
/// The notifications a Commit sends to the kernel before its install.
pub trait KernelNotices: Send + Sync {
    /// Drops the cached binding of `name` in a folder, after every LOOKUP
    /// answer on its way there.
    fn entry(&self, parent: u64, name: &[u8]) -> std::io::Result<()>;
    /// As [`Self::entry`], but the kernel keeps the binding, its file and the
    /// pages, and looks the name up before it uses them again.
    fn expire(&self, parent: u64, name: &[u8]) -> std::io::Result<()>;
    /// Returns once the kernel took in every LOOKUP answer of the folder.
    fn answered(&self, folder: u64) -> std::io::Result<()>;
    /// Drops the cached attributes of a folder, not its listing.
    fn attributes(&self, serial: u64) -> std::io::Result<()>;
}
pub struct StoreOperation {
    workspace: Workspace,
    ports: Arc<StorePorts>,
    client: Arc<CanonicalClient>,
    owner: OwnerClient,
}
/// One kernel request over its bound Workspace. The request reads the Store
/// through an operation of its own, made at its first such read: one that the
/// overlay and the daemon's memory answer makes none.
pub struct RequestScope {
    bound: Arc<BoundWorkspace>,
    operation: OnceLock<StoreOperation>,
}
impl BoundWorkspace {
    /// Fence new publications for this binding. This neither releases the
    /// mount admission nor cancels a transaction already authorized.
    pub fn revoke_publication(&self) {
        self.owner.retire_maintenance();
    }

    /// A definite writer refusal left only this binding's intent to release.
    pub fn release_pending(&self) -> bool {
        self.pending_release.load(Ordering::Acquire)
    }

    /// A positive observation after revocation requires deferred cleanup.
    /// A negative one does not establish that all daemon callers have left.
    pub fn cleanup_may_block(&self) -> bool {
        // After Commit exits a lost publisher can still hold the Store lane.
        // Its backend fence must never run on the reserved recovery connection.
        (self.committing.load(Ordering::Acquire) && !self.pending_release.load(Ordering::Acquire))
            || self.lost_publication.load(Ordering::Acquire)
            || self.owner.cleanup_may_block()
    }

    /// A successful load authorizes exactly one dispatch. Overflow and
    /// fallback must pass here again, even with the same attempt ID.
    pub(crate) fn authorize_publication(&self) -> Result<(), crate::store::CommitError> {
        if self.owner.retired() {
            Err(crate::store::CommitError::Context("mount revoked"))
        } else {
            Ok(())
        }
    }

    /// Runs `run` with `notices` available to its merged install, then
    /// removes them: they are held for this call only.
    pub fn with_kernel_notices<T>(
        &self,
        notices: Option<Arc<dyn KernelNotices>>,
        run: impl FnOnce() -> T,
    ) -> T {
        if let Ok(mut slot) = self.notices.lock() {
            *slot = notices;
        }
        let result = run();
        if let Ok(mut slot) = self.notices.lock() {
            *slot = None;
        }
        result
    }
    /// Terminal local close, then release of this Workspace's mount token in
    /// the Store's reader pool, then the mount admission intent on the writer.
    /// Pooled readers belong to the daemon: a quarantined one stays with the
    /// pool (`Store::reader_failures`) and does not fail this close, which
    /// reports `CloseError::Reader` only if the pool state itself is poisoned.
    /// A borrowed demand is ended: a reader with a stop (PostgreSQL) is
    /// stopped after the reader close grace; one without a stop (SQLite) is
    /// waited for until its demand returns. No other Workspace's reader is
    /// stopped.
    ///
    /// Close consumes the same admission as Commit. A live publisher keeps
    /// its producer, reader and mount intent. An unknown result is never
    /// retried, and a poisoned reader pool keeps compaction excluded.
    pub fn close(&self) -> Result<(), crate::store::CloseError> {
        if self.pending_release.swap(false, Ordering::AcqRel) {
            return layerfs_persistence::one_call(|| self.release_intent(false, release_owner));
        }
        self.admit_close()?;
        layerfs_persistence::one_call(|| self.close_once(false, release_owner))
    }
    fn admit_close(&self) -> Result<(), crate::store::CloseError> {
        self.committing
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .map_err(|_| crate::store::CloseError::Owner(crate::OwnerError::InvalidAdmission))?;
        self.revoke_publication();
        Ok(())
    }
    /// [`Self::close`] of a call's private Workspace once the call is over: no
    /// mount and no other call can use it, so it gives everything back even
    /// when its overlay fails to close, and then reports that failure. The
    /// caller retires the overlay, and says how the intent is released.
    pub(crate) fn close_private(&self, release: Release) -> Result<(), crate::store::CloseError> {
        self.admit_close()?;
        layerfs_persistence::one_call(|| self.close_once(true, release))
    }
    fn close_once(&self, private: bool, release: Release) -> Result<(), crate::store::CloseError> {
        let mut overlay = self.owner.close(self.route());
        // A broken Workspace refuses its logical close, and nothing can use it
        // again: it is given back as a private one is, and its file goes when
        // the caller retires its namespace.
        if overlay.is_err() && !private && self.broken().is_some() {
            overlay = Ok(());
        }
        let overlay = overlay.map_err(crate::store::CloseError::Owner);
        if overlay.is_err() {
            // A Workspace that stays bound keeps its idle producer handle,
            // but returns its kept ordinals first, as it would at a close
            // that finds the Store's idle slot taken (#768).
            self.producer.release_ordinals();
            if !private {
                return overlay;
            }
        }
        if let Some(admitted) = &self.admitted {
            admitted.store(false, Ordering::Release);
        }
        self.producer.hand_to(&self.store.idle_producer);
        self.store
            .close_reader(self.identity)
            .map_err(crate::store::CloseError::Reader)?;
        self.release_intent(private, release)?;
        overlay
    }
    fn release_intent(
        &self,
        private: bool,
        release: Release,
    ) -> Result<(), crate::store::CloseError> {
        let intent = match self.gc_op {
            Some(op) => {
                let history = self.store.history();
                // Private calls already fence a lost backend in Service::gave_up.
                // For a mount, writer reopen alone can leave old backends alive.
                // Prove them gone before normal release gives up session keys.
                if !private && self.lost_publication.load(Ordering::Acquire) {
                    history
                        .pass_publication_lane()
                        .and_then(|()| release(history, &op.op))
                } else {
                    release(history, &op.op)
                }
            }
            None => Ok(()),
        };
        if !private && matches!(&intent, Err(error) if matches!(error.cause(), HistoryError::Busy))
        {
            self.pending_release.store(true, Ordering::Release);
        }
        intent.map_err(crate::store::CloseError::Intent)
    }
    pub fn operation(&self) -> WorkspaceResult<StoreOperation> {
        let ports = self.store.ports_for(self.scope()?, self.identity);
        self.operation_with_ports(ports)
    }
    pub(crate) fn captured_operation(
        &self,
        reads: Option<Arc<CapturedLocators>>,
    ) -> WorkspaceResult<StoreOperation> {
        let ports = self
            .store
            .captured_ports_for(self.scope()?, self.identity, reads);
        self.operation_with_ports(ports)
    }
    fn operation_with_ports(&self, ports: Arc<StorePorts>) -> WorkspaceResult<StoreOperation> {
        let client = ports.client();
        let workspace = self.workspace.scoped(client.clone())?;
        Ok(StoreOperation {
            workspace,
            ports,
            client,
            owner: self.owner.clone(),
        })
    }
    pub fn snapshot(&self) -> WorkspaceResult<BranchSnapshot> {
        self.snapshot
            .lock()
            .map(|snapshot| snapshot.clone())
            .map_err(|_| WorkspaceError::BindingPoisoned)
    }
    fn scope(&self) -> WorkspaceResult<ObjectId> {
        self.snapshot
            .lock()
            .map(|snapshot| snapshot.scope)
            .map_err(|_| WorkspaceError::BindingPoisoned)
    }
    pub const fn identity(&self) -> WorkspaceId {
        self.identity
    }
    pub fn route(&self) -> layerfs_vfs::Route {
        self.workspace.route()
    }
    /// Why this Workspace is broken, if it is (`OwnerClient::broken`).
    pub fn broken(&self) -> Option<String> {
        self.owner.broken(self.route())
    }
    /// Only the serials of this window that have a lookup row.
    pub fn kernel_lookup_serials(&self, serials: Vec<u64>) -> Result<Vec<u64>, crate::OwnerError> {
        self.owner.kernel_lookup_serials(self.route(), serials)
    }
    /// Wait outside the owner job for any outstanding LOOKUP answers,
    /// before invalidating these serials. Both sides of the install use
    /// this walk, with a fresh set of barriers for each pass.
    pub fn kernel_lookups<E>(
        &self,
        serials: Vec<u64>,
        answers: &mut layerfs_overlay::KernelAnswers,
        answered: impl FnMut(u64) -> Result<(), E>,
        error: impl Fn(crate::OwnerError) -> E,
    ) -> Result<Vec<u64>, E> {
        let route = self.route();
        let known = self.owner.kernel_lookups(route, serials).map_err(&error)?;
        answers.wait(
            known,
            |after, end| {
                self.owner
                    .kernel_parent_page(route, after, end)
                    .map_err(&error)
            },
            answered,
        )
    }
    /// One lookup in published history on a pooled reader borrowed for this
    /// lookup while this mount stays live (#394). It sees what is published
    /// when it runs.
    pub(crate) fn published<T>(
        &self,
        lookup: impl FnOnce(&dyn layerfs_history::HistoryCatalog) -> layerfs_history::HistoryResult<T>,
    ) -> Result<T, Arc<crate::store::PortError>> {
        let closing = self
            .store
            .workspace_closing(self.identity)
            .map_err(|error| Arc::new(PortError::ReadAdmission(error)))?;
        self.store
            .borrow_reader(&ReaderTarget::Workspace(Ok(closing)))?
            .published(lookup)
    }
    /// The `history_serial` of one Commit or Layer, for `remove_file`
    /// visibility in operator reads; absent is 0, as the resolver reports.
    pub fn node_serial(&self, node: layerfs_history::NodeId) -> u64 {
        match self
            .store
            .published(|history| history.node_history_serial(node))
        {
            Ok(Some(serial)) => serial,
            _ => 0,
        }
    }
}
impl StoreOperation {
    pub const fn workspace(&self) -> &Workspace {
        &self.workspace
    }
    pub fn client(&self) -> &CanonicalClient {
        &self.client
    }
    /// The Store's memory-only client, for base facts read inside an owner job.
    pub fn resident(&self) -> Arc<CanonicalClient> {
        self.ports.resident()
    }
    pub fn ports(&self) -> &StorePorts {
        &self.ports
    }
    pub const fn overlay(&self) -> &OwnerClient {
        &self.owner
    }
}

impl RequestScope {
    /// Refuses a poisoned binding at once, as making an operation does.
    pub fn new(bound: &Arc<BoundWorkspace>) -> WorkspaceResult<Self> {
        if bound.snapshot.is_poisoned() || bound.workspace.poisoned() {
            return Err(WorkspaceError::BindingPoisoned);
        }
        Ok(Self {
            bound: bound.clone(),
            operation: OnceLock::new(),
        })
    }
    /// The bound Workspace itself: its base reads through no operation.
    pub fn workspace(&self) -> &Workspace {
        &self.bound.workspace
    }
    pub fn overlay(&self) -> &OwnerClient {
        &self.bound.owner
    }
    /// What keeps the bound Workspace alive for a reply that outlives this
    /// request.
    pub fn bound(&self) -> &Arc<BoundWorkspace> {
        &self.bound
    }
    /// The Store's memory-only client, for base facts read inside an owner job.
    pub fn resident(&self) -> Arc<CanonicalClient> {
        self.bound.store.resident.clone()
    }
    /// The daemon's write-recognizer slots.
    pub fn recognizer(&self) -> &Recognizer {
        &self.bound.store.recognizer
    }
    /// This request's own operation, with fresh failure custody over the
    /// Workspace's opened reader.
    pub fn operation(&self) -> WorkspaceResult<&StoreOperation> {
        if let Some(operation) = self.operation.get() {
            return Ok(operation);
        }
        let operation = self.bound.operation()?;
        Ok(self.operation.get_or_init(|| operation))
    }
    /// The first failure of a Store read this request made.
    pub fn failure(&self) -> Result<Option<Arc<PortError>>, PortError> {
        match self.operation.get() {
            Some(operation) => operation.ports.failure(),
            None => Ok(None),
        }
    }
    /// One unused serial for a create, as [`StorePorts::take_serial`]: only a
    /// refill reaches the Store.
    pub fn take_serial(&self) -> WorkspaceResult<(u64, Option<WorkspaceError>)> {
        self.bound
            .store
            .take_serial(&self.bound.workspace, self, &EarlyRefill(self))
    }
}
impl InodeSerials for RequestScope {
    fn reserve(&self, count: u64) -> WorkspaceResult<(u64, u64)> {
        self.operation()?.ports.reserve(count)
    }
}
/// Fresh ports over the request's operation, created only when the attempt
/// is made.
struct EarlyRefill<'a>(&'a RequestScope);
impl InodeSerials for EarlyRefill<'_> {
    fn reserve(&self, count: u64) -> WorkspaceResult<(u64, u64)> {
        self.0.operation()?.ports.fresh().reserve(count)
    }
}

/// Workspaces an orderly end closes at the same time.
const CLOSERS: usize = 16;
impl Store {
    /// Closes every one of `workspaces`, at most [`CLOSERS`] at once, as a
    /// daemon does when it ends, and then releases the Store's producer
    /// ([`Self::release_producer`], after every close handed its own to it).
    /// Every Workspace's closing token is set before the first is waited for,
    /// so no later demand borrows and its read-ahead fetches start no further
    /// demands, and each close ends the demands its mount borrowed: a reader
    /// with a stop is ended after the close grace, while one without a stop
    /// is waited for until its demand returns. A close that takes time holds no
    /// other Workspace's close: those give their mount intents back meanwhile.
    /// This returns once every one has closed. A failed close is not repeated.
    pub fn close_workspaces(&self, mut workspaces: Vec<Arc<BoundWorkspace>>) {
        workspaces.retain(|workspace| workspace.admit_close().is_ok());
        for workspace in &workspaces {
            self.start_close_reader(workspace.identity);
        }
        let helpers = workspaces.len().min(CLOSERS).saturating_sub(1);
        let left = Mutex::new(workspaces.into_iter());
        let close = || loop {
            let next = (left.lock().unwrap_or_else(PoisonError::into_inner)).next();
            let Some(workspace) = next else { return };
            let _ = layerfs_persistence::one_call(|| workspace.close_once(false, release_owner));
        };
        std::thread::scope(|scope| {
            for _ in 0..helpers {
                // One that cannot start leaves its share to the others.
                let _ = std::thread::Builder::new()
                    .name("layerfs-close".into())
                    .spawn_scoped(scope, close);
            }
            close();
        });
        self.release_producer();
    }
}

// Logical history facts reused by incremental canonical accounting.
impl Store {
    pub fn logical_size(&self, node: NodeId) -> HistoryResult<u64> {
        match node {
            NodeId::Commit(id) => self
                .history()
                .commit(id)?
                .map(|record| record.meta.statistics.logical),
            NodeId::Layer(id) => self.history().layer(id)?.map(|record| record.logical),
        }
        .ok_or(HistoryError::Integrity("logical history node"))
    }
}
impl BoundWorkspace {
    /// The logical size of `node`, a Commit's `logical.known`. A node's
    /// recorded size never changes, so the one this Workspace, or else any
    /// Workspace of its Store (#818 W3), last read or published is answered
    /// from memory; any other node is read once ([`Store::logical_size`])
    /// and kept in its place. The bind snapshot carries no size, so the
    /// first Commit after a mount over a node no Workspace of this Store
    /// read or published reads it.
    pub(crate) fn known_logical(&self, node: NodeId) -> HistoryResult<u64> {
        let known = |slot: &Mutex<Option<(NodeId, u64)>>| {
            let kept = slot.lock().ok()?;
            kept.filter(|(known, _)| *known == node)
        };
        if let Some((_, logical)) = known(&self.logical).or_else(|| known(&self.store.last_logical))
        {
            return Ok(logical);
        }
        let logical = self.store.logical_size(node)?;
        self.remember_logical(node, logical);
        Ok(logical)
    }
    /// Keeps `node`'s recorded size, in this Workspace and in its Store:
    /// one this Workspace read, or the statistics of a Commit it published.
    /// A poisoned slot keeps nothing, and the next Commit reads.
    pub(crate) fn remember_logical(&self, node: NodeId, logical: u64) {
        for slot in [&self.logical, &self.store.last_logical] {
            if let Ok(mut kept) = slot.lock() {
                *kept = Some((node, logical));
            }
        }
    }
}

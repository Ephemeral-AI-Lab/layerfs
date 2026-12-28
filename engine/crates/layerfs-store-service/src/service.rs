//! One opened global Store and the overlay owner its file-changing calls
//! construct through: what a Store call needs, and nothing of a Sandbox.
//! The owner and its template file start at the first file-changing call,
//! so a process that only reads never creates them (#819).
//!
//! A file-changing call (`file.write`, `file.apply`, ...) binds one private
//! Workspace, changes it, commits it once and closes it. The binding is this
//! call's alone: it is never listed, mounted or shared. A call whose Commit
//! has an uncertain outcome is answered `Unknown` and nothing is resent. Its
//! Workspace is kept here with the original failure, unless the Commit is known
//! to be published, or PostgreSQL lost its reply, the backend is proven gone and
//! the mount intent was released: then it is closed.
use crate::history::gc_admission::{release_or_give_up, release_or_mark, Release};
use crate::store::kernel_guard::{self, Unsupported};
use crate::store::open::{open_sqlite_for_calls, open_store_observed, OpenedStore};
use crate::store::{
    BindRefusal, BindRequest, BindSuccess, BoundWorkspace, CommitFailure, NamedBindRequest, Store,
};
use crate::{Owner, OwnerClient, OwnerConfig};
use layerfs_history::{BranchId, WorkspaceId};
use layerfs_overlay::ProfileConfig;
use layerfs_persistence::{PersistenceConfig, SqlitePersistenceProfile};
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use layerfs_storage::ReservationBlocks;
use layerfs_telemetry::timer::{Active, TimingScope};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

/// A private Workspace whose Commit outcome is uncertain, kept with its cause.
pub struct Retained {
    pub workspace: Arc<BoundWorkspace>,
    pub failure: Box<CommitFailure>,
}

/// Why [`StoreService::bind_named`] bound no Workspace.
#[derive(Debug)]
pub enum NamedBindFailure {
    /// Refused before any read: the overlay owner did not start or the call
    /// capacity is full.
    Admission(String),
    /// The bind itself refused: no such project or Branch, a read or a
    /// later bind step. `looked_up` is false when it refused before it read
    /// the project and Branch (its reader did not open), so the caller's
    /// own lookups still answer first.
    Bind {
        refusal: Box<BindRefusal>,
        looked_up: bool,
    },
}

/// Private Workspaces one open Store's calls may bind at once: the admission
/// of the SDK binding, whose Node front end runs a thread per call.
pub const CALLS: usize = 64;
/// The Store's shared immutable-object cache, sized to enable VFS sequential
/// read-ahead (`READ_AHEAD_CACHE = 16 MiB`) while bounding pooled worker RSS.
pub const CACHE_BYTES: usize = 16 * 1024 * 1024;
/// Each private overlay's page cache, as a daemon's: 4 MiB, four 4 KiB pages
/// per byte of one write window's payload, so a window's transaction does not
/// spill half way through it.
const PAGER_KIB: u32 = 4096;

/// Why a Store could not be opened directly.
#[derive(Debug)]
pub enum OpenRefusal {
    /// The kernel guard refused this setup, before any file was opened.
    Unsupported(Unsupported),
    /// The Store file is absent: no Sandbox installed it into the volume yet.
    Missing(String),
    /// Another writer held the Store at open, before any effect. The call is
    /// a definite refusal the caller may repeat; nothing was changed.
    Busy(String),
    /// The Store is of an older schema version that this release neither
    /// reads nor migrates (#776): the persistence refusal's own status,
    /// which names the version. Nothing was opened or changed.
    Outdated(String),
    /// The Store or the overlay template failed to open.
    Failed(String),
}

/// The refusal for a Store open that failed: a Busy open is a definite
/// pre-effect refusal, a Store of an older schema version is [`Outdated`]
/// with its status, every other open failure is not.
///
/// [`Outdated`]: OpenRefusal::Outdated
fn open_refusal(error: layerfs_storage::StorageError) -> OpenRefusal {
    if let Some(status) = outdated(&error) {
        return OpenRefusal::Outdated(status.to_owned());
    }
    let reason = format!("Store open: {error}");
    match error {
        layerfs_storage::StorageError::Busy => OpenRefusal::Busy(reason),
        _ => OpenRefusal::Failed(reason),
    }
}

/// The status of a persistence refusal of an older-format Store, carried
/// as the storage error's I/O source (`From<PersistenceError>`).
fn outdated(error: &layerfs_storage::StorageError) -> Option<&'static str> {
    let layerfs_storage::StorageError::Io(io) = error else {
        return None;
    };
    match io.get_ref()?.downcast_ref()? {
        layerfs_storage::port::PersistenceError::Refused { status } => {
            layerfs_persistence::outdated_store(status).filter(|known| known == status)
        }
        _ => None,
    }
}

/// The Store and overlay owner of this process's Store calls.
pub struct StoreService {
    pub opened: OpenedStore,
    pub store: Arc<Store>,
    /// The overlay owner, or where the first `bind` starts it.
    overlay: Mutex<Overlay>,
    capacity: usize,
    bound: Arc<AtomicUsize>,
    retained: Mutex<Vec<Retained>>,
}

/// One call's hold on the service's Workspace-call capacity. The admission is
/// given back when the bound Workspace closes, and when a call unwinds before it
/// closes: a panic between a successful bind and the close must not keep the
/// admission, or the capacity fills and every later write of the service is
/// refused (#1659).
pub struct Admission {
    bound: Arc<AtomicUsize>,
}

impl Admission {
    fn new(bound: Arc<AtomicUsize>) -> Self {
        Self { bound }
    }
}

impl Drop for Admission {
    fn drop(&mut self) {
        self.bound.fetch_sub(1, Ordering::AcqRel);
    }
}

/// A service's overlay owner: not started yet (the template it starts
/// over), or started, by the service (`owned`) or by its caller.
enum Overlay {
    ReadOnly,
    Later(PathBuf),
    Started {
        owned: Option<Owner>,
        client: OwnerClient,
    },
}

impl StoreService {
    /// Serves Store calls over `opened`, constructing through `owner`.
    pub fn new(opened: OpenedStore, owner: &Owner) -> Self {
        let overlay = Overlay::Started {
            owned: None,
            client: owner.client(),
        };
        Self::serving(opened, overlay, owner.configuration().namespaces)
    }

    /// Serves Store calls over `opened`; the overlay owner starts over
    /// `template` when the first file-changing call needs it. Merges spill
    /// past their resident bound to the template's folder, this process's
    /// own (never the Store).
    fn later(opened: OpenedStore, template: &Path) -> Self {
        if let Some(folder) = template.parent() {
            opened
                .store
                .set_merge_scratch(layerfs_persistence::MergeScratch::local(
                    folder.to_path_buf(),
                ));
        }
        Self::serving(opened, Overlay::Later(template.to_path_buf()), CALLS)
    }

    fn serving(opened: OpenedStore, overlay: Overlay, capacity: usize) -> Self {
        Self {
            store: opened.store.clone(),
            opened,
            overlay: Mutex::new(overlay),
            capacity,
            bound: Arc::new(AtomicUsize::new(0)),
            retained: Mutex::new(Vec::new()),
        }
    }

    /// Opens the installed Store at `store` for this process's Store calls.
    /// The kernel guard runs first, before any file is opened; then the
    /// control reader, with Normal selected explicitly. The writer starts
    /// on the first mutation. The overlay template at `template` is created
    /// by the first file-changing call.
    pub fn open_direct(
        store: &Path,
        binding: &[u8],
        cursor_key: [u8; 32],
        template: &Path,
    ) -> Result<Self, OpenRefusal> {
        kernel_guard::check(store).map_err(OpenRefusal::Unsupported)?;
        if !store.is_file() {
            return Err(OpenRefusal::Missing(format!(
                "no installed Store at {}",
                store.display()
            )));
        }
        let opened = open_sqlite_for_calls(
            PersistenceConfig::sqlite(store).with_sqlite_profile(SqlitePersistenceProfile::Normal),
            binding,
            cursor_key,
            CALLS,
            CACHE_BYTES,
            ReservationBlocks::default(),
        )
        .map_err(open_refusal)?;
        Ok(Self::later(opened, template))
    }

    /// Opens a PostgreSQL Store (#506) for this process's Store calls, with
    /// the overlay template at `template`. No kernel guard runs: the Store
    /// is no file shared through one kernel but a server every opener
    /// reaches over its own connection.
    pub fn open_postgres(
        selection: &layerfs_persistence::PostgresSelection,
        binding: &[u8],
        cursor_key: [u8; 32],
        template: &Path,
    ) -> Result<Self, OpenRefusal> {
        let opened = open_store_observed(
            selection.clone(),
            binding,
            cursor_key,
            CALLS,
            CACHE_BYTES,
            ReservationBlocks::default(),
        )
        .map_err(open_refusal)?;
        // #818 W4 / #274: defer `prepare_sdk_writes()` to `owner()` when the
        // first file-changing call starts the private overlay owner, so
        // metadata-only writes (`branch.*`, `project.hide_path`) and fallback
        // reads pay zero unused statement prepares at open.
        Ok(Self::later(opened, template))
    }

    /// Whether this held PostgreSQL service can serve another call, checked
    /// in one round trip ([`OpenedStore::postgres_session_current`]) that
    /// also brings what `next`, the call's method and arguments, reads
    /// first. `None` for a SQLite service.
    pub fn postgres_session_current(&self, next: Option<(&str, &SdkValue)>) -> Option<bool> {
        let first = next.and_then(|(method, args)| crate::families::args::first_read(method, args));
        self.opened.postgres_session_current(first.as_ref())
    }

    /// Opens the CLI's PostgreSQL read path over one Full-checked session:
    /// one call's (P-A), or a host worker's held read session (P-B), which
    /// checks [`Self::postgres_session_current`] before each later call. There
    /// is no writer or private Workspace. The open's check brings what `next`,
    /// the method and arguments of the call it is opened for, reads first.
    pub fn open_postgres_read_only(
        selection: &layerfs_persistence::PostgresSelection,
        binding: &[u8],
        cursor_key: [u8; 32],
        next: Option<(&str, &SdkValue)>,
    ) -> Result<Self, OpenRefusal> {
        let first = next.and_then(|(method, args)| crate::families::args::first_read(method, args));
        let opened = crate::store::open::open_postgres_read_only(
            selection,
            binding,
            cursor_key,
            CACHE_BYTES,
            first,
        )
        .map_err(open_refusal)?;
        Ok(Self::serving(opened, Overlay::ReadOnly, 0))
    }

    /// The overlay owner, started over the template by the first call that
    /// needs it. A start that fails fails that call alone; nothing is retried
    /// for it. It leaves no template behind, so a later call can start again.
    fn owner(&self) -> Result<OwnerClient, String> {
        let mut overlay = self.overlay.lock().unwrap_or_else(|e| e.into_inner());
        let template = match &*overlay {
            Overlay::ReadOnly => return Err("one-shot read has no overlay owner".to_owned()),
            Overlay::Started { client, .. } => return Ok(client.clone()),
            Overlay::Later(template) => template,
        };
        // Prepare PostgreSQL SDK write statements once, right before the first
        // file-changing call binds a private Workspace (#818 W4 / #274).
        self.opened
            .prepare_sdk_writes()
            .map_err(|error| format!("prepare sdk writes: {error}"))?;
        let profile = ProfileConfig {
            pager_kib: PAGER_KIB,
            max_pages: None,
        };
        let owned = Owner::start(template, profile, OwnerConfig { namespaces: CALLS })
            .map_err(|error| format!("overlay template: {error}"))?;
        let client = owned.client();
        *overlay = Overlay::Started {
            owned: Some(owned),
            client: client.clone(),
        };
        Ok(client)
    }

    /// Returns the Store's idle producer handle's kept ordinals
    /// ([`Store::release_producer`]), then stops the overlay owner this
    /// service started. Private Workspaces kept with an uncertain Commit stay
    /// with it until then.
    pub fn close(self) -> Result<(), String> {
        self.store.release_producer();
        let overlay = self.overlay.into_inner().unwrap_or_else(|e| e.into_inner());
        match overlay {
            Overlay::Started {
                owned: Some(owner), ..
            } => owner.stop().map_err(|error| error.to_string()),
            _ => Ok(()),
        }
    }

    /// One private Workspace on `branch` for one file-changing call. An
    /// admission refusal keeps its code and names what holds the Branch
    /// ([`crate::lookup::bind_admission`]); any other failure is `Failed`.
    pub fn bind(
        &self,
        workspace: WorkspaceId,
        branch: BranchId,
        timing: &TimingScope<'_, Active>,
    ) -> Result<Arc<BoundWorkspace>, SdkRefusal> {
        let (owner, admission) = self.admit().map_err(crate::lookup::failed)?;
        let bound = crate::telemetry::phase(timing, "store.bind", || {
            self.store
                .bind_private(owner, BindRequest { workspace, branch })
        });
        self.bound_or_released(bound, admission).map_err(|refusal| {
            crate::lookup::bind_admission(&refusal)
                .unwrap_or_else(|| crate::lookup::failed(refusal))
        })
    }

    /// [`Self::bind`] of Branch `branch` of `project` by name: the bind
    /// finds both with its snapshot in one read (#818 W2).
    pub fn bind_named(
        &self,
        workspace: WorkspaceId,
        project: &str,
        branch: &str,
        timing: &TimingScope<'_, Active>,
    ) -> Result<Arc<BoundWorkspace>, NamedBindFailure> {
        let (owner, admission) = self.admit().map_err(NamedBindFailure::Admission)?;
        let request = NamedBindRequest {
            workspace,
            project: project.to_owned(),
            branch: branch.to_owned(),
        };
        let looked_up = std::cell::Cell::new(false);
        let bound = crate::telemetry::phase(timing, "store.bind", || {
            (self.store).bind_named_private(owner, request, &looked_up)
        });
        self.bound_or_released(bound, admission)
            .map_err(|refusal| NamedBindFailure::Bind {
                refusal: Box::new(refusal),
                looked_up: looked_up.get(),
            })
    }

    /// Admits one more private Workspace, before any read: starts the
    /// overlay owner if no call has yet, then refuses while the call capacity
    /// is full. A start that fails refuses this call alone. Each Workspace has
    /// an overlay file of its own, so one that broke refuses no other call.
    fn admit(&self) -> Result<(OwnerClient, Admission), String> {
        let owner = self.owner()?;
        let admitted = self
            .bound
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                (n < self.capacity).then_some(n + 1)
            });
        if admitted.is_err() {
            return Err("Capacity: Store call Workspace capacity".to_owned());
        }
        Ok((owner, Admission::new(self.bound.clone())))
    }

    /// The bound Workspace carrying its admission, or the refusal with the
    /// admission given back when this returns.
    fn bound_or_released(
        &self,
        bound: Result<BindSuccess, BindRefusal>,
        admission: Admission,
    ) -> Result<Arc<BoundWorkspace>, BindRefusal> {
        bound.map(|success| {
            let mut workspace = success.workspace;
            workspace.admission = Some(admission);
            Arc::new(workspace)
        })
    }

    /// Closes a private Workspace, gives its admission back and retires its
    /// overlay namespace. Its call is over and nobody else has it, so it ends
    /// whatever failed: a broken overlay is closed and its file deleted too.
    /// The first failure is reported after all of it. Nothing releases its
    /// mount intent again, so one whose release is lost is given up.
    pub fn release(&self, workspace: &BoundWorkspace) -> Result<(), String> {
        self.release_with(workspace, release_or_give_up)
    }

    fn release_with(&self, workspace: &BoundWorkspace, release: Release) -> Result<(), String> {
        let closed = workspace
            .close_private(release)
            .map_err(|error| format!("{error:?}"));
        let retired = self.owner().and_then(|owner| {
            owner
                .retire_namespace(workspace.route().namespace())
                .map_err(|error| error.to_string())
        });
        closed.and(retired)
    }

    /// Keeps a private Workspace whose Commit outcome is uncertain, with its
    /// failure, or closes it when the Commit is known to be published or
    /// nothing depends on it any more ([`Self::gave_up`]), and answers the
    /// call `Unknown` either way. The answer carries the
    /// evidence that decides the outcome later, outside this process (§8.5):
    /// the Commit's attempt, unique in the Store, with the head it expected
    /// and the root it would publish, so a holder of the answer can keep it
    /// beyond this Workspace.
    pub fn retain(
        &self,
        workspace: Arc<BoundWorkspace>,
        failure: Box<CommitFailure>,
    ) -> SdkRefusal {
        use layerfs_protocol::sdk::hex;
        let intent = failure.intent.as_ref();
        let mut refusal = SdkRefusal {
            code: "Unknown".to_owned(),
            message: failure.to_string(),
            detail: SdkValue::map([
                (
                    "workspace",
                    SdkValue::text(hex(&workspace.identity().to_bytes())),
                ),
                ("namespace", SdkValue::Int(workspace.route().namespace())),
                ("phase", SdkValue::text(failure.phase.as_str())),
                ("published", SdkValue::Bool(failure.published.is_some())),
                (
                    "attempt",
                    SdkValue::opt_text(
                        intent
                            .and_then(|intent| intent.meta.attempt)
                            .map(|attempt| hex(attempt.as_slice())),
                    ),
                ),
                (
                    "expected_head",
                    SdkValue::opt_text(
                        intent
                            .and_then(|intent| intent.expected_head)
                            .map(|head| hex(&head.to_bytes())),
                    ),
                ),
                (
                    "candidate_root",
                    SdkValue::opt_text(intent.map(|intent| hex(intent.candidate_root.as_bytes()))),
                ),
            ]),
        };
        if failure.published.is_some() {
            // The outcome is known: nothing depends on the Workspace.
            refusal.message = format!(
                "the change is on the Branch; do not call again ({})",
                refusal.message
            );
            let _ = self.release(&workspace);
            return refusal;
        }
        if self.gave_up(&workspace) {
            // Nothing depends on the Workspace any more, and its intent has
            // had its one try.
            let _ = self.release_with(&workspace, release_or_mark);
            return refusal;
        }
        self.retained
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(Retained { workspace, failure });
        refusal
    }

    /// Gives up the mount intent of a Commit PostgreSQL did not answer, once
    /// the backend that ran it is proven gone: nothing reads the Workspace
    /// again, and the intent would refuse the Branch's removal. One attempt;
    /// `false` leaves the row live, which a later removal can settle once this
    /// process has ended (Linux): the close's own release would mark it
    /// uncertain, which only an operator settles.
    fn gave_up(&self, workspace: &BoundWorkspace) -> bool {
        (workspace.gc_op).is_some_and(|op| self.store.history().gc_release_lost(&op).is_ok())
    }

    /// How many private Workspaces this service has admitted and not yet
    /// given back: a call's admission lives from its bind until its Workspace
    /// closes or drops, so a call that unwinds before its close still gives
    /// its admission back (#1659).
    pub fn bound(&self) -> usize {
        self.bound.load(Ordering::Acquire)
    }

    /// How many private Workspaces were kept with an uncertain Commit.
    pub fn retained(&self) -> usize {
        self.retained
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len()
    }
}

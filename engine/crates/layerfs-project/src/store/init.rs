//! Host Init and original handoff/failure custody.
use crate as layerfs_project;
use layerfs_history::{
    error::NameTakenState, BranchId, BranchSnapshot, HistoryCatalogConfig, HistoryError,
    HistoryName, LayerStackId,
};
use layerfs_persistence::{PersistenceConfig, SealedStore};
use layerfs_project::{InitCounters, Initialized, ProjectError};
use layerfs_protocol::provision::manifest::StoreManifest;
use layerfs_storage::{port::PersistenceError, StorageError, StoragePolicy};
use layerfs_telemetry::timer::{Active, TimingScope};
use std::{fmt, path::PathBuf, sync::Arc, time::Instant};
#[cfg(unix)]
use {
    layerfs_history::{HistoryCatalog, InitStatistics},
    layerfs_persistence::{SqliteAcquisitionSchema, SqliteHandles, SqlitePersistenceProfile},
    layerfs_project::InitStep,
    layerfs_protocol::provision::manifest::{check_destination, ProviderKind, StoreProfile},
    layerfs_storage::Storage,
};

/// One host Project Init. The Store is created once with acquisition tables.
#[derive(Debug)]
pub struct InitRequest {
    /// Complete source directory, with no Git-ignore filtering.
    pub source: PathBuf,
    /// New host output, explicit profile and pack layout; must not already exist.
    pub store: PersistenceConfig,
    /// Store placement inside the daemon's filesystem after installation.
    pub locator: String,
    /// Frozen content/storage policy for this Store.
    pub policy: StoragePolicy,
    /// Original catalog authority and cursor key.
    pub catalog: HistoryCatalogConfig,
    /// New LayerStack identity.
    pub stack: LayerStackId,
    /// Checked LayerStack name.
    pub stack_name: HistoryName,
    /// New first Branch identity.
    pub branch: BranchId,
    /// Checked first Branch name.
    pub branch_name: HistoryName,
    /// Filesystem inode allocation scope seed.
    pub scope_seed: [u8; 32],
    /// Explicit Init deadline; it does not apply to future Exec commands.
    pub deadline: Instant,
}
/// Closed host output. It owns no database session, Reader, Save or service.
#[derive(Debug)]
pub struct SealedProject {
    /// One checked closed file ready for bounded streaming.
    pub store: SealedStore,
    /// Installation metadata; the daemon version is absent until installation.
    pub manifest: StoreManifest,
    /// Original acknowledged import and its count diagnostics.
    pub initialized: Initialized,
    /// Original acknowledged first Branch.
    pub branch: BranchSnapshot,
}
/// Original failure, without cleanup, retry or an inferred history result.
#[derive(Debug)]
pub struct InitFailure {
    /// Exact inputs needed to identify retained output and authority.
    pub request: InitRequest,
    /// Deciding failure in its original typed carrier.
    pub error: InitError,
    /// Original acknowledged Init, if it completed before the failure.
    pub initialized: Option<Initialized>,
    /// Original acknowledged fork, if it completed before seal failed.
    pub branch: Option<BranchSnapshot>,
}
/// The original failing boundary of one Init-and-seal operation.
#[derive(Debug)]
pub enum InitError {
    /// Before-effect provisioning metadata refusal.
    Manifest(&'static str),
    /// Store creation or final seal.
    Persistence(PersistenceError),
    /// Storage construction.
    Storage(StorageError),
    /// Complete host import, including original acquisition custody.
    Project(ProjectError),
    /// First Branch publication.
    History(HistoryError),
    /// Adding a project (#506): the Store still holds that project name.
    /// It is `NameTaken` whether the holder is live, retired or deleted;
    /// nothing was written.
    NameTaken(Box<NameTakenState>),
    /// Adding a project (#506): the Store was made without the acquisition
    /// tables (schema versions 16 to 18), refused before anything was
    /// scanned or written. LayerFS adds no tables to an existing Store.
    NoAcquisition,
    /// Adding a project (#506): another add is still working in this Store
    /// (its acquisition rows remain); nothing was begun.
    Busy,
}
impl fmt::Display for InitFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Project Init: {:?}", self.error)
    }
}
impl std::error::Error for InitFailure {}

// Windows may add an empty project to a live Store. Refuse the full host
// import before creating a destination for it.
#[cfg(not(unix))]
pub(crate) fn initialize(
    request: InitRequest,
    _timer: &TimingScope<'_, Active>,
    _counters: Arc<InitCounters>,
) -> Result<SealedProject, Box<InitFailure>> {
    Err(Box::new(InitFailure {
        request,
        error: InitError::Project(ProjectError::Unsupported),
        initialized: None,
        branch: None,
    }))
}

#[cfg(unix)]
/// Builds and seals one complete Store. It never opens that Store again and
/// returns no data-serving runtime. On failure, output and original known
/// outcomes remain owned by the caller; no file deletion or replay occurs.
pub(crate) fn initialize(
    request: InitRequest,
    timer: &TimingScope<'_, Active>,
    counters: Arc<InitCounters>,
) -> Result<SealedProject, Box<InitFailure>> {
    let started = Instant::now();
    let mut initialized = None;
    let mut branch = None;
    let result = (|| {
        if !request.store.sqlite_profile.permitted() {
            return Err(InitError::Manifest(
                "explicit Normal Store profile required",
            ));
        }
        check_destination(
            &request.locator,
            &request.catalog.binding_key,
            request.catalog.cursor_key,
        )
        .map_err(InitError::Manifest)?;
        let config = request
            .store
            .clone()
            .with_sqlite_acquisition(SqliteAcquisitionSchema::Tables);
        let handles = SqliteHandles::create(config, request.policy, &request.catalog)
            .map_err(InitError::Persistence)?;
        let storage = Storage::new(handles.storage.clone()).map_err(InitError::Storage)?;
        let (imported, first) = crate::init::import(
            &storage,
            &handles.history,
            layerfs_project::InitRequest {
                source: &request.source,
                acquisition: &handles.acquisition,
                stack: request.stack,
                name: request.stack_name.clone(),
                scope_seed: request.scope_seed,
                deadline: request.deadline,
            },
            crate::init::ImportControl::default(),
            timer,
            Arc::clone(&counters),
            |stack, holder| {
                handles.history.initialize_project_with_holder(
                    stack,
                    request.branch,
                    request.branch_name.clone(),
                    holder,
                )
            },
        )
        .map_err(InitError::Project)?;
        counters.step(InitStep::Seal);
        initialized = Some(imported);
        branch = Some(first);
        let totals = handles.history.statistics().map_err(InitError::History)?;
        let counts = counters.read();
        handles
            .history
            .record_init(&InitStatistics {
                entries: initialized.as_ref().expect("acknowledged Init").entries,
                files: counts.files,
                bytes: counts.bytes,
                canonical: totals.canonical,
                stored: totals.stored,
                metadata: totals.metadata,
                millis: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
            })
            .map_err(InitError::History)?;
        drop(storage);
        let sealed = handles.seal().map_err(InitError::Persistence)?;
        Ok(sealed)
    })();
    match result {
        Ok(store) => {
            let manifest = StoreManifest {
                provider: ProviderKind::Sqlite,
                locator: request.locator.clone(),
                profile: match request.store.sqlite_profile {
                    SqlitePersistenceProfile::Durable => StoreProfile::Durable,
                    SqlitePersistenceProfile::Normal => StoreProfile::Normal,
                },
                binding: request.catalog.binding_key.clone(),
                cursor_key: request.catalog.cursor_key,
                stack: request.stack.to_bytes(),
                branch: request.branch.to_bytes(),
                root: initialized
                    .as_ref()
                    .expect("acknowledged Init")
                    .root
                    .to_bytes(),
                bytes: store.bytes,
                host_sqlite: store.sqlite_version.clone(),
                daemon_sqlite: None,
            };
            Ok(SealedProject {
                store,
                manifest,
                initialized: initialized.expect("acknowledged Init"),
                branch: branch.expect("acknowledged Branch"),
            })
        }
        Err(error) => Err(Box::new(InitFailure {
            request,
            error,
            initialized,
            branch,
        })),
    }
}

/// Host Project Init/seal/install and authenticated fork/history organization.
/// The facade retains no Store handle. Each method delegates one operation.
#[derive(Clone, Copy, Debug, Default)]
pub struct ProjectApi;
impl ProjectApi {
    /// Creates the stateless public Project facade.
    pub fn new() -> Self {
        Self
    }
    /// Imports the complete supported host tree, publishes genesis/Branch and seals.
    /// An explicit Normal profile is required before any Store creation.
    pub fn init(
        &self,
        request: InitRequest,
        timer: &TimingScope<'_, Active>,
    ) -> Result<SealedProject, Box<InitFailure>> {
        initialize(request, timer, Arc::new(InitCounters::new()))
    }
    /// As [`ProjectApi::init`], updating `counters` while it runs so another
    /// thread can show how far it has come; the last step, Seal, covers the
    /// first Branch and sealing.
    pub fn init_observed(
        &self,
        request: InitRequest,
        timer: &TimingScope<'_, Active>,
        counters: Arc<InitCounters>,
    ) -> Result<SealedProject, Box<InitFailure>> {
        initialize(request, timer, counters)
    }
    /// Creates and seals one Store holding no project yet, with the
    /// acquisition tables projects are added through (#506).
    pub fn create_store(
        &self,
        request: super::live::CreateRequest,
    ) -> Result<SealedStore, InitError> {
        super::live::create(request)
    }
    /// Creates the PostgreSQL schema `request.store` selects
    /// ([`PersistenceConfig::postgresql`]), which must not exist, as an
    /// empty Store with the acquisition tables projects are added through
    /// (#533 step 10b), in one transaction. An existing schema is refused
    /// `Persistence(Refused { status: "schema exists" })` with nothing
    /// written.
    pub fn create_postgresql_store(
        &self,
        request: super::live::CreateRequest,
    ) -> Result<(), InitError> {
        let selection: layerfs_persistence::StoreSelection = request.store.clone();
        super::live_open::create_postgresql(&selection, request.policy, &request.catalog)
    }
    /// Imports a folder as a new project of the live Store (#506), through
    /// its admission and writer lane; the Store is neither sealed nor
    /// replaced. `request.store` is a SQLite file or a
    /// PostgreSQL schema made by
    /// [`ProjectApi::create_postgresql_store`] (#533 step 10b).
    /// `counters` follow it as for [`ProjectApi::init_observed`].
    pub fn add_project(
        &self,
        request: super::live::AddRequest,
        timer: &TimingScope<'_, Active>,
        counters: Arc<InitCounters>,
    ) -> Result<super::live::AddedProject, Box<super::live::AddFailure>> {
        super::live::add(request, timer, counters)
    }

    /// [`ProjectApi::add_project`] with an optional cooperative stop flag.
    pub fn add_project_with_stop(
        &self,
        request: super::live::AddRequest,
        stop: Option<Arc<std::sync::atomic::AtomicBool>>,
        timer: &TimingScope<'_, Active>,
        counters: Arc<InitCounters>,
    ) -> Result<super::live::AddedProject, Box<super::live::AddFailure>> {
        super::live::add_with_stop(request, stop, timer, counters)
    }
}

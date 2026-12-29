//! Stores that hold many projects (#506): a new empty Store, a project
//! added to a live Store, and the projects a Store holds.
//!
//! A project is a named LayerStack. Adding one runs the same namespace Init
//! as a new Store, over a writable session on the live Store: its Saves and
//! history writes go through that Store's admission and writer lane, one
//! short job at a time, while daemons and SDK processes keep using it. It
//! never seals or replaces the Store. Init statistics are recorded once per
//! Store, by its first Init, so an added project records none.
//!
//! The Store is a SQLite file or a PostgreSQL
//! schema (#533 step 10b); its selection decides which. The Init
//! is the same on both: only the opened handles differ.
use crate::init::init_unknown_state;
use crate::store::{live_open::Opened, InitError};
use crate::{CommandUser, InitCounters, InitStep, Initialized, ProjectError};
use layerfs_history::{
    BranchId, BranchSnapshot, ForkRequest, ForkSource, HistoryCatalog, HistoryCatalogConfig,
    HistoryError, HistoryName, HistoryResult, LayerStackId, LayerStackRecord, Page,
};
use layerfs_persistence::{SealedStore, SqliteAcquisitionSchema, SqliteHandles, StoreSelection};
use layerfs_storage::port::{acquisition::AcquisitionError, PersistenceError};
use layerfs_storage::{Storage, StoragePolicy};
use layerfs_telemetry::timer::{Active, TimingScope};
use std::{
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Instant,
};

/// A new Store with no project yet, created with the acquisition tables so
/// projects can be added to it later.
#[derive(Debug)]
pub struct CreateRequest {
    /// New Store file, explicit Normal profile; must not exist. For
    /// [`super::ProjectApi::create_postgresql_store`], the PostgreSQL
    /// selection whose schema must not exist.
    pub store: StoreSelection,
    /// Frozen content/storage policy every project of the Store shares.
    pub policy: StoragePolicy,
    /// The Store's catalog authority and cursor key.
    pub catalog: HistoryCatalogConfig,
}

/// One project added to a live Store.
#[derive(Debug)]
pub struct AddRequest {
    /// Complete source directory, with no Git-ignore filtering.
    /// Windows currently accepts only a separate, empty local directory.
    pub source: PathBuf,
    /// The live Store: a SQLite file with the explicit Normal profile,
    /// or a PostgreSQL schema ([`StoreSelection::Postgres`]).
    pub store: StoreSelection,
    /// The Store's binding key.
    pub binding: Vec<u8>,
    /// The Store's cursor key in this home.
    pub cursor_key: [u8; 32],
    /// New LayerStack identity.
    pub stack: LayerStackId,
    /// The project's name, not yet taken in the Store.
    pub stack_name: HistoryName,
    /// New first Branch identity.
    pub branch: BranchId,
    /// Checked first Branch name.
    pub branch_name: HistoryName,
    /// Filesystem inode allocation scope seed.
    pub scope_seed: [u8; 32],
    /// The user the project's mounts show as every file's owner, which a git
    /// index is imported with.
    pub commands: CommandUser,
    /// Explicit Init deadline.
    pub deadline: Instant,
}

/// An acknowledged added project. The Store stays open elsewhere and closed here.
#[derive(Debug)]
pub struct AddedProject {
    /// Original acknowledged import and its count diagnostics.
    pub initialized: Initialized,
    /// Original acknowledged first Branch.
    pub branch: BranchSnapshot,
    /// The SQLite version of this session; for a PostgreSQL Store,
    /// `postgresql <server version>`.
    pub sqlite_version: String,
}

/// Original failure of an add, without cleanup, retry or an inferred result.
#[derive(Debug)]
pub struct AddFailure {
    /// Exact inputs, to identify retained working state.
    pub request: AddRequest,
    /// Deciding failure in its original typed carrier.
    pub error: InitError,
    /// Original acknowledged Init, if it completed before the failure.
    pub initialized: Option<Initialized>,
}

impl std::fmt::Display for AddFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "add project: {:?}", self.error)
    }
}
impl std::error::Error for AddFailure {}

/// The profile rule (Normal only) applies to a SQLite
/// Store only; a PostgreSQL Store has no SQLite profile and passes.
fn normal_profile(store: &StoreSelection) -> Result<(), InitError> {
    let StoreSelection::Sqlite(store) = store else {
        return Ok(());
    };
    if !store.sqlite_profile.permitted() {
        return Err(InitError::Manifest(
            "explicit Normal Store profile required",
        ));
    }
    Ok(())
}

/// Creates and seals one Store holding no project.
pub(crate) fn create(request: CreateRequest) -> Result<SealedStore, InitError> {
    normal_profile(&request.store)?;
    let StoreSelection::Sqlite(config) = request.store else {
        return Err(InitError::Manifest("a Store file selection required"));
    };
    let config = config.with_sqlite_acquisition(SqliteAcquisitionSchema::Tables);
    let handles = SqliteHandles::create(config, request.policy, &request.catalog)
        .map_err(InitError::Persistence)?;
    handles.seal().map_err(InitError::Persistence)
}

/// Imports `request.source` as a new project of the live Store.
pub(crate) fn add(
    request: AddRequest,
    timer: &TimingScope<'_, Active>,
    counters: Arc<InitCounters>,
) -> Result<AddedProject, Box<AddFailure>> {
    add_with_stop(request, None, timer, counters)
}

/// A host without the import metadata contract must refuse before opening
/// a live Store, registering acquisition or inspecting the source.
#[cfg(not(any(unix, windows)))]
pub(crate) fn add_with_stop(
    request: AddRequest,
    stop: Option<Arc<AtomicBool>>,
    _timer: &TimingScope<'_, Active>,
    _counters: Arc<InitCounters>,
) -> Result<AddedProject, Box<AddFailure>> {
    let error = if stop
        .as_ref()
        .is_some_and(|flag| flag.load(Ordering::Acquire))
    {
        InitError::History(HistoryError::Stopped)
    } else {
        InitError::Project(ProjectError::Unsupported)
    };
    Err(Box::new(AddFailure {
        request,
        error,
        initialized: None,
    }))
}

#[cfg(any(unix, windows))]
pub(crate) fn add_with_stop(
    request: AddRequest,
    stop: Option<Arc<AtomicBool>>,
    timer: &TimingScope<'_, Active>,
    counters: Arc<InitCounters>,
) -> Result<AddedProject, Box<AddFailure>> {
    let mut initialized = None;
    let result = (|| {
        if stop
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::Acquire))
        {
            return Err(InitError::History(HistoryError::Stopped));
        }
        normal_profile(&request.store)?;
        #[cfg(unix)]
        let source = request.commands;
        #[cfg(windows)]
        let source = crate::import::windows::Empty::open(&request).map_err(InitError::Project)?;
        let handles = Opened::writable(&request.store, &request.binding, request.cursor_key)?;
        let history = handles.history();
        // A held name (live, retired or deleted) is refused before the folder
        // is scanned or any object written. The publication re-checks it, so
        // a collision that appears meanwhile is refused the same way.
        if let Some(state) = history
            .layer_stack_name_taken(&request.stack_name)
            .map_err(|error| {
                InitError::History(
                    error.with_unknown(init_unknown_state(request.stack_name.as_str(), None)),
                )
            })?
        {
            return Err(InitError::NameTaken(Box::new(state)));
        }
        #[cfg(windows)]
        {
            // A new session has no operation of its own. An entry in this
            // bounded page might be live. Refuse without claiming or
            // discarding it. This also refuses a pre-acquisition schema.
            if !handles
                .acquisition()
                .abandoned(None, 1)
                .map_err(|e| refused_acquisition(ProjectError::Acquisition(e)))?
                .is_empty()
            {
                return Err(InitError::Busy);
            }
        }
        let storage = Storage::new(handles.storage()).map_err(InitError::Storage)?;
        let imported = crate::import::run::init_observed_stoppable(
            &storage,
            history,
            crate::InitRequest {
                source: &request.source,
                acquisition: handles.acquisition(),
                stack: request.stack,
                name: request.stack_name.clone(),
                scope_seed: request.scope_seed,
                deadline: request.deadline,
            },
            source,
            stop,
            timer,
            Arc::clone(&counters),
        )
        .map_err(refused_acquisition)?;
        counters.step(InitStep::Seal);
        let source = ForkSource::Layer(imported.stack.head_layer);
        initialized = Some(imported);
        let branch = history
            .fork(&ForkRequest {
                stack: request.stack,
                branch: request.branch,
                name: request.branch_name.clone(),
                source,
            })
            .map_err(|error| {
                InitError::History(
                    error.with_unknown(init_unknown_state(request.stack_name.as_str(), None)),
                )
            })?;
        let sqlite_version = handles.version();
        drop(storage);
        handles.close();
        Ok((branch, sqlite_version))
    })();
    match result {
        Ok((branch, sqlite_version)) => Ok(AddedProject {
            initialized: initialized.expect("acknowledged Init"),
            branch,
            sqlite_version,
        }),
        Err(error) => Err(Box::new(AddFailure {
            request,
            error,
            initialized,
        })),
    }
}

/// A Store without the acquisition tables refuses the first acquisition
/// unit, before anything is scanned or written: that is [`InitError::NoAcquisition`].
/// Another add still working in the same Store holds its rows: [`InitError::Busy`].
fn refused_acquisition(error: ProjectError) -> InitError {
    match &error {
        ProjectError::Acquisition(AcquisitionError::Persistence(
            PersistenceError::BackendUnavailable,
        )) => InitError::NoAcquisition,
        ProjectError::Acquisition(AcquisitionError::Persistence(PersistenceError::Refused {
            status,
        })) if status == "acquisition working rows remain" => InitError::Busy,
        // The catalog's collision query read the holder (live, retired or
        // deleted) and wrote nothing: keep its typed state for the SDK.
        ProjectError::History(HistoryError::NameTaken(state)) => {
            InitError::NameTaken(state.clone())
        }
        _ => InitError::Project(error),
    }
}

/// Every project of the Store `catalog`, in name order.
pub fn projects(catalog: &dyn HistoryCatalog) -> HistoryResult<Vec<LayerStackRecord>> {
    let mut out = Vec::new();
    let mut page = Page {
        cursor: None,
        limit: layerfs_history::MAXIMUM_PAGE_RECORDS,
    };
    loop {
        let result = catalog.layer_stacks(&page)?;
        out.extend(result.records);
        match result.continuation {
            Some(cursor) => page.cursor = Some(cursor),
            None => return Ok(out),
        }
    }
}

//! Scan, construct/save, consume inode identities and publish one genesis stack.
use crate::import::observe::InitCounters;
#[cfg(unix)]
use crate::import::observe::{ImportProgress, InitStep};
#[cfg(unix)]
use crate::{
    error::storage,
    files,
    import::{
        git_index::{CommandUser, GitIndexes},
        publish::record_bindings,
        rows::Rows,
        tree::build_tree,
    },
    scan,
};
use crate::{ProjectError, ProjectResult};
#[cfg(unix)]
use layerfs_content::filesystem::{profile_id, scope_for_seed, FilesystemObjects};
use layerfs_content::ObjectId;
use layerfs_history::records::GcScopeKind;
use layerfs_history::{
    HistoryCatalog, HistoryName, LayerStackId, LayerStackRecord, UnknownOutcomeState,
};
#[cfg(unix)]
use layerfs_history::{ReserveRequest, StackInitialization};
#[cfg(unix)]
use layerfs_storage::Save;
use layerfs_storage::{read::Diagnostics, Storage};
use layerfs_telemetry::timer::{Active, TimingScope};
use std::{
    fmt::Write as _,
    path::Path,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Instant,
};
/// Explicit host authority and inputs for one namespace Init.
pub struct InitRequest<'a> {
    /// Host-visible regular directory, checked before construction.
    pub source: &'a Path,
    /// The folder of a Store that is a file on this host: `source` must not
    /// be it or hold it, through any path alias, for the import writes there
    /// while it reads. Copies of git indexes go there too, in a file without
    /// a name; without a Store folder they go to the temporary one.
    pub store_folder: Option<&'a Path>,
    /// LayerStack authority identity selected by the application.
    pub stack: LayerStackId,
    /// Checked portable name for the new LayerStack.
    pub name: HistoryName,
    /// Explicit seed for the canonical inode allocation scope.
    pub scope_seed: [u8; 32],
    /// Fixed operation deadline, shared by construction workers.
    pub deadline: Instant,
}
/// Acknowledged namespace initialization and its actual storage counts.
#[derive(Debug)]
pub struct Initialized {
    /// Genesis LayerStack acknowledged by C5.
    pub stack: LayerStackRecord,
    /// Canonical filesystem root saved through C2.
    pub root: ObjectId,
    /// First serial consumed in the namespace's allocation scope.
    pub root_serial: u64,
    /// Number of scanned source entries, including the root directory.
    pub entries: u64,
    /// Cumulative actual storage counts for the supplied handle; diagnostics.
    pub diagnostics: Diagnostics,
    /// Counts of the entries and the memory their rows took; not a
    /// whole-importer bound.
    pub namespace_work: crate::NamespaceWork,
}
/// Initializes one directory through the supplied ports, without an engine dependency.
///
/// As [`init_observed`] with counters nobody reads.
pub fn init(
    store: &Storage,
    catalog: &dyn HistoryCatalog,
    request: InitRequest<'_>,
    timer: &TimingScope<'_, Active>,
) -> ProjectResult<Initialized> {
    init_observed(
        store,
        catalog,
        request,
        timer,
        Arc::new(InitCounters::new()),
    )
}

/// Initializes one directory, updating `counters` as it runs so another
/// thread can show how far it has come.
///
/// What it notes of each entry stays in this process's memory, about 120
/// bytes a file. A source that needs more than 1 GB of it is refused as
/// [`ProjectError::TooManyEntries`]. The Store gets only finished objects,
/// then the names, then the history that publishes them.
#[cfg(unix)]
pub fn init_observed(
    store: &Storage,
    catalog: &dyn HistoryCatalog,
    request: InitRequest<'_>,
    timer: &TimingScope<'_, Active>,
    counters: Arc<InitCounters>,
) -> ProjectResult<Initialized> {
    import(
        store,
        catalog,
        request,
        ImportControl::default(),
        timer,
        counters,
        |stack, holder| {
            let held = holder.map(|op| catalog.held(op)).transpose()?;
            let publisher = held.as_deref().unwrap_or(catalog);
            Ok((publisher.initialize_layerstack(stack)?, ()))
        },
    )
    .map(|(initialized, ())| initialized)
}

#[cfg(unix)]
#[derive(Default)]
pub(crate) struct ImportControl {
    pub user: CommandUser,
    pub stop: Option<Arc<AtomicBool>>,
}

/// The namespace-only port publishes a stack. Store Init also publishes its
/// first Branch in that transaction, before releasing the shared admission.
#[cfg(unix)]
pub(crate) fn import<T>(
    store: &Storage,
    catalog: &dyn HistoryCatalog,
    request: InitRequest<'_>,
    ImportControl { user, stop }: ImportControl,
    timer: &TimingScope<'_, Active>,
    counters: Arc<InitCounters>,
    publish: impl FnOnce(
        &StackInitialization,
        Option<[u8; 16]>,
    ) -> layerfs_history::HistoryResult<(LayerStackRecord, T)>,
) -> ProjectResult<(Initialized, T)> {
    if stop
        .as_ref()
        .is_some_and(|flag| flag.load(Ordering::Acquire))
    {
        return Err(ProjectError::History(
            layerfs_history::HistoryError::Stopped,
        ));
    }
    // Admission: an Init shares the project scope with removals and is
    // visible as a holder until it finishes or fails.
    let op = admission_op_id(request.stack);
    let (runtime, boot) = owner_tokens(op);
    let intent = layerfs_history::records::GcIntent::shared(
        op,
        layerfs_history::records::GcIntentKind::Init,
        layerfs_history::records::GcScopeKind::Project,
        request.stack.as_slice(),
    )
    .named(Some(request.name.as_str()), None)
    .with_phase(Some("init"))
    .owned(Some(&runtime), Some(&boot));
    let admitted = match catalog.gc_register(&intent) {
        Ok(()) => true,
        // A catalog without admission cannot exclude a removal; Init still
        // proceeds, as it did before #41 T6. A real provider's own
        // `Unsupported` (a pooled connection) refuses Init (#776 C1).
        Err(error) if error.no_admission() => false,
        Err(error) => {
            return Err(ProjectError::History(
                error.with_unknown(init_unknown_state(request.name.as_str(), Some(op))),
            ))
        }
    };
    let mut admission = InitAdmission {
        catalog,
        op_id: op,
        admitted,
        released: false,
    };
    counters.step(InitStep::Scan);
    let mut progress = ImportProgress::observed_with_stop(request.deadline, stop, counters);
    progress.tick()?;
    let source = scan::check_root(request.source)?;
    if let Some(folder) = request.store_folder {
        super::source::outside_source(&source, folder)?;
    }
    let beside = (request.store_folder).map_or_else(std::env::temp_dir, Path::to_owned);
    let indexes = GitIndexes::new(request.source, user, beside);
    let scope = scope_for_seed(request.scope_seed);
    let mut rows = Rows::new(request.source);
    let built = build(
        store,
        catalog,
        &request,
        op,
        &source,
        &mut rows,
        indexes,
        &mut progress,
        timer,
    )?;
    progress.work.rows_bytes = rows.most_bytes();
    progress.counters.step(InitStep::Publish);
    progress.tick()?;
    timer
        .child("history.finish_tree_save")
        .run(|_| built.save.finish().map_err(storage))?;
    progress.tick()?;
    // The logical bytes the file construction summed from the scan: each
    // regular identity's length once per path, as `logical_size` counts the
    // built root (#818 I1), without reading the roots back.
    let logical = u64::try_from(built.logical).map_err(|_| {
        ProjectError::Content(layerfs_content::ContentError::InvalidRecord(
            "logical byte overflow",
        ))
    })?;
    // The binding hints, the publication and the release below run after
    // `request.name` moves into the Stack; name the project and operation now
    // (F43R4-2, F43R5-1).
    let unknown = init_unknown_state(request.name.as_str(), Some(op));
    timer.child("history.record_bindings").run(|_| {
        record_bindings(catalog, built.root_serial, &rows).map_err(|error| match error {
            ProjectError::History(error) => {
                ProjectError::History(error.with_unknown(unknown.clone()))
            }
            other => other,
        })
    })?;
    let entries = u64::from(rows.len());
    drop(rows);
    let (stack, first) = timer.child("history.initialize_layerstack").run(|_| {
        let created = StackInitialization {
            stack: request.stack,
            name: request.name,
            scope: scope.object(),
            profile: profile_id(),
            genesis_root: built.root,
            logical,
        };
        publish(&created, admission.admitted.then_some(op))
            .map_err(|error| ProjectError::History(error.with_unknown(unknown.clone())))
    })?;
    admission
        .release()
        .map_err(|error| ProjectError::History(error.with_unknown(unknown)))?;
    Ok((
        Initialized {
            stack,
            root: built.root,
            root_serial: built.root_serial,
            entries,
            diagnostics: store.diagnostics(),
            namespace_work: progress.work,
        },
        first,
    ))
}

/// Each of an import's two Saves: of the files and of the tree. They publish
/// through the provider's fenced flight where eligible: one message per
/// publication on PostgreSQL, with the ordinary publication's custody (#818
/// I3c), and have an import's bounds.
#[cfg(unix)]
pub(crate) fn begin_save(store: &Storage) -> ProjectResult<Save<'_>> {
    Ok(store.begin_save().map_err(storage)?.for_import())
}

/// A tree whose save its caller finishes.
#[cfg(unix)]
struct Built<'a> {
    root: ObjectId,
    root_serial: u64,
    /// Bytes of the regular files, once for each of their names.
    logical: u128,
    save: Save<'a>,
}

/// Scans the source into `rows`, constructs each file once, consumes serials
/// and builds the tree. One Save takes the link targets and the files. The
/// tree has its own: the serials are reserved between them, in the lane a
/// Save has given back once it is finished.
// Nine arguments: the run's op id is already `init_observed`'s, but the
// `reserve_inodes` failure here needs it for the retained Unknown state
// (F43R6-1), so it is passed beside the request it names.
#[cfg(unix)]
#[allow(clippy::too_many_arguments)]
fn build<'a>(
    store: &'a Storage,
    catalog: &dyn HistoryCatalog,
    request: &InitRequest<'_>,
    op: [u8; 16],
    source: &std::fs::Metadata,
    rows: &mut Rows,
    mut indexes: GitIndexes,
    progress: &mut ImportProgress,
    timer: &TimingScope<'_, Active>,
) -> ProjectResult<Built<'a>> {
    let provider = store.reader().map_err(storage)?;
    let save = begin_save(store)?;
    let scanned = timer.child("history.import_scan").run(|_| {
        let mut sink = save.sink();
        let mut objects = FilesystemObjects::new(&provider, &mut sink);
        scan::scan(
            request.source,
            source,
            rows,
            &mut objects,
            &mut indexes,
            progress,
        )
    });
    match save.take_failure() {
        Some(error) => Err(storage(error)),
        None => scanned,
    }?;
    progress.tick()?;
    let logical = timer
        .child("history.import_files")
        .run(|_| files::save_files(rows, store, &save, &indexes, progress))?;
    progress.tick()?;
    timer
        .child("history.import_finish_save")
        .run(|_| save.finish().map_err(storage))?;
    progress.counters.step(InitStep::Tree);
    let scope = scope_for_seed(request.scope_seed);
    let reservation = timer.child("history.reserve_inodes").run(|_| {
        catalog
            .reserve_inodes(&ReserveRequest {
                scope: scope.object(),
                count: u64::from(rows.len()),
            })
            .map_err(|error| {
                ProjectError::History(
                    error.with_unknown(init_unknown_state(request.name.as_str(), Some(op))),
                )
            })
    })?;
    let serials = (scope, reservation.start);
    let provider = store.reader().map_err(storage)?;
    let (root, save) = timer
        .child("history.import_tree")
        .run(|_| build_tree(store, &provider, serials, rows, indexes, progress))?;
    Ok(Built {
        root,
        root_serial: reservation.start,
        logical,
        save,
    })
}

/// Refuses host Init where the required Unix metadata contract is unavailable.
#[cfg(not(unix))]
pub fn init_observed(
    _storage: &Storage,
    _catalog: &dyn HistoryCatalog,
    _request: InitRequest<'_>,
    _timer: &TimingScope<'_, Active>,
    _counters: Arc<InitCounters>,
) -> ProjectResult<Initialized> {
    Err(ProjectError::Unsupported)
}

/// This process's owner evidence for one Init: its pid/start and PID
/// namespace, and this boot. The boot token carries the operation so two
/// shared intents of one project from one process stay distinct.
fn owner_tokens(op: [u8; 16]) -> (String, String) {
    let pid = std::process::id();
    let mut suffix = String::with_capacity(op.len() * 2);
    for byte in op {
        let _ = write!(suffix, "{byte:02x}");
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        // An unreadable start is recorded as 0 and an unreadable boot as
        // `unknown`; admission reads either as missing evidence, never as
        // proof that the owner is gone (#776 G2).
        let start = layerfs_os::process::stat(pid)
            .map(|stat| stat.start)
            .unwrap_or(0);
        let boot = layerfs_os::process::boot()
            .map_or_else(|_| "unknown".to_owned(), |boot| format!("{boot:032x}"));
        let namespace = layerfs_os::process::pid_namespace()
            .map(|inode| format!("@ns:{inode}"))
            .unwrap_or_default();
        (
            format!("pid:{pid}@{start}{namespace}"),
            format!("boot:{boot}:op:{suffix}"),
        )
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        (format!("pid:{pid}"), format!("boot:unknown:op:{suffix}"))
    }
}

/// One fresh 16-byte Init admission identity.
fn admission_op_id(stack: LayerStackId) -> [u8; 16] {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos());
    let mut seed = Vec::with_capacity(56);
    seed.extend_from_slice(stack.as_slice());
    seed.extend_from_slice(&std::process::id().to_le_bytes());
    seed.extend_from_slice(&now.to_le_bytes());
    seed.extend_from_slice(&NEXT.fetch_add(1, Ordering::Relaxed).to_le_bytes());
    let identity = ObjectId::for_bytes(&seed);
    let mut op = [0u8; 16];
    op.copy_from_slice(&identity.as_bytes()[..16]);
    op
}

/// The A6 context of an Init history answer that was lost: the project being
/// initialized, the Init phase and the durable operation, when one is known.
pub(crate) fn init_unknown_state(name: &str, op: Option<[u8; 16]>) -> UnknownOutcomeState {
    UnknownOutcomeState::new(
        GcScopeKind::Project,
        name,
        Some("init".to_owned()),
        op.as_ref().map(|op| layerfs_protocol::sdk::hex(op)),
    )
}

/// Releases one Init's admission intent on success, and on drop after a
/// failure (best effort: the original failure is the reported one).
struct InitAdmission<'a> {
    catalog: &'a dyn HistoryCatalog,
    op_id: [u8; 16],
    admitted: bool,
    released: bool,
}

impl InitAdmission<'_> {
    /// Releases the intent of an Init that is published: only a release whose
    /// outcome is unknown is reported, as the project exists either way.
    fn release(&mut self) -> Result<(), layerfs_history::HistoryError> {
        self.released = true;
        if !self.admitted {
            return Ok(());
        }
        match self.catalog.gc_release(&self.op_id) {
            Ok(()) | Err(layerfs_history::HistoryError::Unsupported(_)) => Ok(()),
            Err(error) => {
                // The owner cannot settle its row; mark it uncertain so a
                // later call reports `Unresolved` and its owner can adopt it.
                let _ = self.catalog.gc_mark_uncertain(&self.op_id);
                if error.unknown() {
                    Err(error)
                } else {
                    Ok(())
                }
            }
        }
    }
}

impl Drop for InitAdmission<'_> {
    fn drop(&mut self) {
        if !self.released && self.admitted && self.catalog.gc_release(&self.op_id).is_err() {
            let _ = self.catalog.gc_mark_uncertain(&self.op_id);
        }
    }
}

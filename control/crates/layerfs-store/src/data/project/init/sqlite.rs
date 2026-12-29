//! A project added to a live SQLite Store (`project.init` into a shared
//! Store): its entry in the home and the add through the Store's writer lane.
use crate::admin::open::args::OpenArgs;
use crate::admin::record::identity::{identity, sqlite_only, store_dir, Identity};
use crate::data::project::record::discovery;
use crate::data::project::record::discovery::Project;
use crate::data::project::record::project::ProjectRecord;
use layerfs_history::error::{HolderKind, HolderState, NameHolder, NameSource, NameTakenState};
use layerfs_history::records::GcScopeKind;
use layerfs_history::{BranchId, HistoryName, LayerStackId};
use layerfs_home::disk::paths;
use layerfs_home::names::StoreName;
use layerfs_home::record::token::random;
use layerfs_home::reply::outcome::{failed, refused, shell_word, with_fix, Outcome};
use layerfs_persistence::{PersistenceConfig, SealedStore, SqlitePersistenceProfile};
use layerfs_project::store::{AddRequest, InitError, ProjectApi};
use layerfs_project::{CommandUser, InitCounters, ProjectError};
use layerfs_protocol::provision::manifest::{ProviderKind, StoreManifest, StoreProfile};
use layerfs_protocol::sdk::hex;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use layerfs_store_service::lookup;
use std::path::{Path, PathBuf};
use std::sync::{atomic::AtomicBool, Arc};

type Result<T> = std::result::Result<T, SdkRefusal>;

/// A project entry's manifest for project `stack` of the SQLite Store
/// `identity` at `store`, as if installed by `sqlite` there.
pub fn manifest(
    identity: &Identity,
    store: &Path,
    stack: LayerStackId,
    branch: BranchId,
    root: [u8; 32],
    sqlite: &str,
) -> Result<(StoreManifest, StoreManifest)> {
    let bytes = std::fs::metadata(store).map_err(failed)?.len();
    let manifest = StoreManifest {
        provider: ProviderKind::Sqlite,
        locator: crate::data::project::init::worker::LOCATOR.into(),
        profile: StoreProfile::Normal,
        binding: identity.binding.clone(),
        cursor_key: identity.cursor_key,
        stack: stack.to_bytes(),
        branch: branch.to_bytes(),
        root,
        bytes,
        host_sqlite: sqlite.to_owned(),
        daemon_sqlite: None,
    };
    let mut installed = manifest.clone();
    installed.daemon_sqlite = Some(sqlite.to_owned());
    Ok((manifest, installed))
}

/// Saves a project entry `entry` (made by the caller) for an installed project.
pub fn save_entry(
    entry: &Path,
    (manifest, installed): (StoreManifest, StoreManifest),
) -> Result<()> {
    let project = Project {
        store: SealedStore {
            path: entry.join("sealed.sqlite"),
            profile: SqlitePersistenceProfile::Normal,
            sqlite_version: manifest.host_sqlite.clone(),
            bytes: manifest.bytes,
        },
        manifest,
        installed: Some(installed),
    };
    discovery::save_project(entry, &project)
}

/// Makes the entry of project `name` of the shared Store `store` once,
/// owner-only, with its parents: `<home>/store/<store>/project/<name>/`.
/// Claiming a name requires a new directory, even for concurrent calls in one process.
pub fn make_entry(home: &Path, store: &str, name: &str) -> Result<PathBuf> {
    let directory = store_dir(home, store)?;
    layerfs_home::disk::private_dir(&directory.join("project"))?;
    let entry = layerfs_home::disk::paths::project_dir(home, store, name);
    if let Err(error) = std::fs::create_dir(&entry) {
        if error.kind() != std::io::ErrorKind::AlreadyExists {
            return Err(failed(error));
        }
        return Err(home_name_taken(home, store, name));
    }
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&entry, std::fs::Permissions::from_mode(0o700)).map_err(failed)?;
    Ok(entry)
}

fn worker_entry(home: &Path, store: &str, name: &str) -> Result<PathBuf> {
    let directory = store_dir(home, store)?;
    layerfs_home::disk::private_dir(&directory.join("project"))?;
    let entry = paths::project_dir(home, store, name);
    layerfs_home::disk::private_dir(&entry)?;
    let meta = std::fs::symlink_metadata(&entry).map_err(failed)?;
    if meta.file_type().is_symlink() {
        return Err(refused(
            "Unauthorized",
            format!("{} must be owned by this user and private", entry.display()),
        ));
    }
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&entry, std::fs::Permissions::from_mode(0o700)).map_err(failed)?;
    discovery::private(&entry, true)?;
    Ok(entry)
}

/// A project name the caller's home already records: `NameTaken` with its
/// `home` source, decided before the Store is asked anything. An entry
/// with no record is not a project: its refusal carries the `project
/// delete` line that removes the leftover. A record that cannot be read
/// gets no line (the entry is on record and this call cannot say what it
/// needs).
pub(crate) fn home_name_taken(home: &Path, store: &str, name: &str) -> SdkRefusal {
    let state = NameTakenState::new(
        NameHolder::new(HolderKind::Project, name, HolderState::Live),
        NameSource::Home,
    );
    let refusal = lookup::refuse(
        "NameTaken",
        format!("project {name} exists in Store {store}"),
        lookup::name_taken_detail(&state),
    );
    let entry = paths::project_dir(home, store, name);
    let folder = std::fs::symlink_metadata(&entry)
        .is_ok_and(|meta| meta.is_dir() && !meta.file_type().is_symlink());
    match ProjectRecord::read(home, store, name) {
        Ok(None) if folder => with_fix(
            refusal,
            format!(
                "layerfs project delete {}",
                shell_word(&format!("{store}/{name}"))
            ),
        ),
        _ => refusal,
    }
}

/// `project.init`'s add of folder `source` as the new project `name` of
/// Store `store` in `home` (the caller's, or a worker's root), whose file is
/// `<home>/store/<store>/store.sqlite`.
#[derive(Clone, Debug)]
pub struct ProjectAdd {
    /// The home, or a worker's root.
    pub home: PathBuf,
    /// The Store.
    pub store: StoreName,
    /// The new project's name.
    pub name: String,
    /// The folder.
    pub source: PathBuf,
    /// Init's time limit in milliseconds ([`deadline`](super::init::deadline)).
    pub timeout_ms: Option<i64>,
    /// The Store's record, sent to a worker with the call.
    pub store_record: Option<SdkValue>,
}

impl ProjectAdd {
    /// What opens the Store: its home, name, file and record.
    pub fn open(&self) -> OpenArgs {
        OpenArgs::in_root(&self.home, &self.store, self.store_record.clone())
    }

    /// The Store's file.
    pub fn store_file(&self) -> PathBuf {
        paths::store_file(&self.home, &self.store)
    }
}

/// Inits the folder as the new project of the live SQLite Store, through
/// its admission and writer lane, then records its entry. A Store policy is
/// the Store's own; a project added to it has none.
pub fn add_project(request: &ProjectAdd) -> Outcome {
    add_project_stoppable(request, None)
}

/// [`add_project`], checking `stop` between phases and per 8 MiB chunk.
pub fn add_project_stoppable(request: &ProjectAdd, stop: Option<Arc<AtomicBool>>) -> Outcome {
    install(request, stop, None)
}

pub(super) fn new_stack() -> Result<LayerStackId> {
    Ok(LayerStackId::from_authority(
        crate::data::project::init::worker::sixteen(random()?),
    ))
}

/// A claimed local Init publishes both manifests with its final record.
/// A direct add or a worker still publishes its own entry here.
pub(super) fn install(
    request: &ProjectAdd,
    stop: Option<Arc<AtomicBool>>,
    requested: Option<(LayerStackId, &layerfs_home::record::intent::Op)>,
) -> Outcome {
    let (store, name) = (request.store.as_str(), request.name.as_str());
    let source = request.source.clone();
    let deadline = crate::data::project::init::worker::deadline(request.timeout_ms)?;
    let open = request.open();
    let store_file = request.store_file();
    layerfs_store_service::store::kernel_guard::check(&store_file)
        .map_err(|reason| refused("Unsupported", reason.0))?;
    let identity = identity(&open)?;
    sqlite_only(&identity, "adding a project")?;
    if !store_file.is_file() {
        return Err(refused(
            "NoStore",
            format!("no Store file at {}", store_file.display()),
        ));
    }
    let home = discovery::home_of(Some(&request.home))?;
    let worker_route = request.store_record.is_some();
    let (entry, _local_guard) = if !worker_route {
        let entry = if requested.is_some() {
            paths::project_dir(&home, store, name)
        } else {
            make_entry(&home, store, name)?
        };
        let guard = discovery::guard(&entry)?;
        (Some(entry), Some(guard))
    } else {
        (None, None)
    };
    let history = |text: &str| HistoryName::new(text).map_err(failed);
    let stack = match requested {
        Some((stack, _)) => stack,
        None => new_stack()?,
    };
    let branch = BranchId::from_authority(crate::data::project::init::worker::sixteen(random()?));
    let request = AddRequest {
        source,
        store: PersistenceConfig::sqlite(&store_file)
            .with_sqlite_profile(SqlitePersistenceProfile::Normal)
            .into(),
        binding: identity.binding.clone(),
        cursor_key: identity.cursor_key,
        stack,
        stack_name: history(name)?,
        branch,
        branch_name: history("main")?,
        scope_seed: random()?,
        // A Sandbox on this Mac runs its commands as this user.
        commands: match worker_route || !cfg!(target_os = "macos") {
            true => CommandUser::default(),
            false => CommandUser {
                uid: layerfs_home::lock::flock::euid(),
                gid: layerfs_home::lock::flock::egid(),
            },
        },
        deadline,
    };
    let counters = Arc::new(InitCounters::new());
    let (added, _) = layerfs_telemetry::timer::Timing::disabled("store.add_project", |timer| {
        ProjectApi::new().add_project_with_stop(request, stop, timer, counters)
    });
    let added = match added {
        Ok(added) => added,
        Err(failure) => {
            // Claimed entries are retired only by the matching Init under the home lock.
            if let (Some((_, claim)), InitError::Project(ProjectError::Unreadable { .. })) =
                (requested, &failure.error)
            {
                let ended =
                    crate::data::project::record::intent::abandon(&home, store, name, claim);
                let error = add_failure(failure.error, None, name, store);
                return Err(crate::admin::record::intent::with_settle(error, ended));
            }
            let direct = entry.as_deref().filter(|_| requested.is_none());
            return Err(add_failure(failure.error, direct, name, store));
        }
    };
    let root = added.initialized.root.to_bytes();
    let (manifest, installed) = manifest(
        &identity,
        &store_file,
        stack,
        branch,
        root,
        &added.sqlite_version,
    )?;
    let manifest_bytes = manifest.encode().map_err(failed)?;
    let installed_bytes = installed.encode().map_err(failed)?;
    let (entry, _worker_guard) = match entry {
        Some(entry) => (entry, None),
        None => {
            // Store commit succeeded; reuse an existing empty dir on the worker instead of refusing `NameTaken`.
            let entry = worker_entry(&home, store, name)?;
            let guard = discovery::guard(&entry)?;
            (entry, Some(guard))
        }
    };
    if requested.is_none() {
        save_entry(&entry, (manifest, installed))?;
    }
    Ok(SdkValue::map([
        ("kind", SdkValue::text("Initialized")),
        ("project", SdkValue::text(name)),
        ("store", SdkValue::text(store)),
        ("stack", SdkValue::text(hex(&stack.to_bytes()))),
        (
            "layer",
            SdkValue::text(hex(added.branch.branch.base_layer.as_slice())),
        ),
        (
            "root",
            SdkValue::text(hex(added.branch.effective_root.as_bytes())),
        ),
        (
            "storePath",
            SdkValue::text(store_file.display().to_string()),
        ),
        ("manifest", SdkValue::Bytes(manifest_bytes)),
        ("installed", SdkValue::Bytes(installed_bytes)),
    ]))
}

/// An add's refusal. One that published nothing in the Store (the name taken,
/// no acquisition tables, another add working, or a source entry refused or
/// not readable) removes the entry this call made, if any; any other keeps it for
/// diagnosis.
pub fn add_failure(error: InitError, entry: Option<&Path>, name: &str, store: &str) -> SdkRefusal {
    let refusal = match &error {
        InitError::NameTaken(state) => lookup::refuse(
            "NameTaken",
            format!("Store {store} already has a project named {name}"),
            lookup::name_taken_detail(state),
        ),
        InitError::NoAcquisition => refused(
            "Unsupported",
            format!(
                "Store {store} was made without the acquisition tables a project is added \
                 through; LayerFS adds no tables to an existing Store"
            ),
        ),
        InitError::Busy => refused(
            "Busy",
            format!("another project is being added to Store {store}; add {name} after it ends"),
        ),
        InitError::Project(ProjectError::InvalidInput { reason, path }) => refused(
            "InvalidInput",
            format!("adding {name} refused {}: {reason}", path.display()),
        ),
        // the words of the copy to another machine (`send.rs` `io`)
        InitError::Project(error @ ProjectError::Unreadable { .. }) => {
            refused("Failed", crate::words::project_error(error))
        }
        // A history refusal from Init is the call's own: `Busy`/
        // `MountsActive`/`Unresolved` keeps its code and detail, and an
        // `Unknown` keeps spec §10 A6's entity, phase and operation instead
        // of becoming `Failed` with a null detail (F43R4-2). The entry may
        // lie behind a project the Store already holds, so it stays for the
        // retry or for diagnosis.
        InitError::Project(ProjectError::History(error)) | InitError::History(error) => {
            // A bare `UnknownOutcome` from a history call that did not attach
            // its context still knows the call: name the project and Init
            // phase, with no durable operation (F43R5-1).
            return lookup::history_in(
                error.clone(),
                GcScopeKind::Project,
                name,
                Some("init"),
                None,
            );
        }
        // The acquisition retains an unknown outcome as
        // `ProjectError::Uncertain { cause, .. }` (`backing.settle`). A
        // history cause is still the call's own: `lookup::history_in` keeps
        // spec §10 A6's entity, phase and operation (F43R6-1), while a
        // definite history cause keeps its code.
        InitError::Project(ProjectError::Uncertain { cause, .. }) => match cause.as_ref() {
            ProjectError::History(error) => {
                return lookup::history_in(
                    error.clone(),
                    GcScopeKind::Project,
                    name,
                    Some("init"),
                    None,
                );
            }
            _ => return failed(added(name, store, &error)),
        },
        _ => return failed(added(name, store, &error)),
    };
    if let Some(entry) = entry {
        let _ = std::fs::remove_dir_all(entry);
        layerfs_home::record::generation::moved_above(entry);
    }
    refusal
}

/// Why adding project `name` to Store `store` failed, in plain words.
fn added(name: &str, store: &str, error: &InitError) -> String {
    format!(
        "project {name} could not be added to Store {store}: {}",
        crate::words::init_error(error)
    )
}

//! Native project import and verified reuse of installed history.
use super::{invalid, private, selection, Local, Result, MACHINE, ROUTE};
use layerfs_history::{
    BranchId, HistoryCatalog, HistoryName, LayerId, LayerStackId, NamedSnapshot,
};
use layerfs_home::{
    disk::{self, paths},
    names::ProjectRef,
    record::token::random,
    reply::{
        outcome::{refused, with_next, Outcome},
        time,
    },
};
use layerfs_os::windows_store::{Directory, Record};
use layerfs_persistence::{SqliteHandles, StoreSelection};
use layerfs_project::{
    store::{AddRequest, InitError, ProjectApi},
    CommandUser, InitCounters, ProjectError,
};
use layerfs_protocol::{
    provision::manifest::{ProviderKind, StoreManifest, StoreProfile},
    sdk::{hex, SdkValue},
    DaemonStore,
};
use layerfs_telemetry::timer::Timing;
use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

fn name(s: &str) -> Result<HistoryName> {
    HistoryName::new(s).map_err(|_| invalid())
}

fn nonce() -> Result<[u8; 16]> {
    let mut id = [0; 16];
    id.copy_from_slice(&random()?[..16]);
    Ok(id)
}

struct Ready {
    manifest: StoreManifest,
    layer: LayerId,
    folder: String,
    created: i64,
}

fn bytes<'a>(v: &'a SdkValue, key: &str) -> Result<&'a [u8]> {
    match v.get(key) {
        Some(SdkValue::Bytes(b)) => Ok(b),
        _ => Err(invalid()),
    }
}

impl Ready {
    fn load(home: &Path, project: &ProjectRef, local: &Local) -> Result<Self> {
        Self::load_pinned(home, project, local).map(|(ready, _)| ready)
    }
    fn load_pinned(home: &Path, project: &ProjectRef, local: &Local) -> Result<(Self, Record)> {
        let path = paths::project_record(home, project.store.as_str(), project.project.as_str());
        let pin = Record::pin(&path).map_err(private)?;
        let record = disk::read_record(&path)?.ok_or_else(invalid)?;
        if record.get_int("v") != Some(disk::RECORD_VERSION)
            || record.get_text("store") != Some(project.store.as_str())
            || record.get_text("name") != Some(project.project.as_str())
            || record.get_text("route") != Some(ROUTE)
            || record.get("op").is_some()
        {
            return Err(invalid());
        }
        let layer = LayerId::from_slice(bytes(&record, "layer")?).map_err(|_| invalid())?;
        let manifest =
            StoreManifest::decode(bytes(&record, "installed")?).map_err(|_| invalid())?;
        let mut expected = manifest.clone();
        expected.daemon_sqlite = None;
        // A live local add writes both versions from the same engine.
        // Verify the redundant history lookup key too.
        if manifest.profile != StoreProfile::Normal
            || manifest.daemon_sqlite.as_ref() != Some(&manifest.host_sqlite)
            || record.get_text("stack") != Some(hex(&manifest.stack).as_str())
            || manifest.binding != local.binding
            || manifest.cursor_key != local.cursor
            || Some(manifest.locator.as_str()) != local.file.to_str()
            || expected.encode().map_err(|_| invalid())? != bytes(&record, "manifest")?
        {
            return Err(invalid());
        }
        // File length was observed at Init. It is not an identity for a live
        // database. Check the catalog, main and genesis through a fresh reader.
        let StoreSelection::Sqlite(config) = selection(&local.file) else {
            return Err(invalid());
        };
        let handles = SqliteHandles::open_read_only(config, &local.binding, local.cursor)
            .map_err(|_| refused("Unavailable", "could not open the private NTFS Store"))?;
        let catalog = &handles.history;
        let NamedSnapshot::Found(snapshot) = catalog
            .branch_snapshot_named(&name(project.project.as_str())?, &name("main")?)
            .map_err(|_| refused("Unavailable", "cannot verify project history"))?
        else {
            return Err(invalid());
        };
        let first = catalog
            .layer(layer)
            .map_err(|_| refused("Unavailable", "cannot verify the initial Layer"))?
            .ok_or_else(invalid)?;
        if first.parent.is_some()
            || first.stack != snapshot.branch.stack
            || snapshot.branch.stack.to_bytes() != manifest.stack
            || snapshot.branch.id.to_bytes() != manifest.branch
            || first.root.to_bytes() != manifest.root
        {
            return Err(invalid());
        }
        Ok((
            Self {
                manifest,
                layer,
                folder: record.get_text("folder").ok_or_else(invalid)?.to_owned(),
                created: record.get_int("created").ok_or_else(invalid)?,
            },
            pin,
        ))
    }

    fn record(&self, project: &ProjectRef) -> Result<SdkValue> {
        let mut original = self.manifest.clone();
        original.daemon_sqlite = None;
        Ok(SdkValue::map([
            ("store", SdkValue::text(project.store.as_str())),
            ("name", SdkValue::text(project.project.as_str())),
            ("route", SdkValue::text(ROUTE)),
            ("folder", SdkValue::text(&self.folder)),
            ("created", SdkValue::Int(self.created)),
            ("layer", SdkValue::Bytes(self.layer.as_slice().to_vec())),
            ("stack", SdkValue::text(hex(&self.manifest.stack))),
            (
                "manifest",
                SdkValue::Bytes(original.encode().map_err(|_| invalid())?),
            ),
            (
                "installed",
                SdkValue::Bytes(self.manifest.encode().map_err(|_| invalid())?),
            ),
        ]))
    }

    fn answer(&self, project: &ProjectRef, unchanged: bool) -> SdkValue {
        SdkValue::map([
            ("commit", SdkValue::text(hex(self.layer.as_slice()))),
            ("unchanged", SdkValue::Bool(unchanged)),
            (
                "outcome",
                SdkValue::text(if unchanged { "unchanged" } else { "created" }),
            ),
            ("project", SdkValue::text(project.to_string())),
            ("store", SdkValue::text(project.store.as_str())),
            ("engine", SdkValue::text("sqlite")),
            ("machine", SdkValue::text(MACHINE)),
            ("created_at", SdkValue::text(time::iso(self.created))),
            ("root", SdkValue::text(hex(&self.manifest.root))),
        ])
    }
}

/// Resolve a private existing project to a daemon setup. The result
/// contains catalog authority and must never be logged or put on argv.
pub fn installed(home: &Path, project: &ProjectRef) -> Result<DaemonStore> {
    installed_with_custody(home, project).map(|(store, _)| store)
}

/// Keep the Store and its private records pinned for this session.
pub fn installed_with_custody(
    home: &Path,
    project: &ProjectRef,
) -> Result<(DaemonStore, super::MountCustody)> {
    let local = Local::open(home, &project.store)?;
    let (ready, pin) = Ready::load_pinned(home, project, &local)?;
    let custody = super::MountCustody {
        local,
        project: project.project.as_str().to_owned(),
        stack: ready.manifest.stack,
        _record: pin,
    };
    Ok((
        DaemonStore::Sqlite {
            locator: ready.manifest.locator.clone(),
            install: Some(ready.manifest),
        },
        custody,
    ))
}

pub(super) fn verify(home: &Path, project: &ProjectRef, local: &Local) -> Result<()> {
    Ready::load(home, project, local).map(drop)
}

// The local Store and its record already pin the controller ancestors.
// Resolve only after pinning the source without following reparse points.
// Keep the source chain until Init returns, including project recording.
fn pin_input(local: &Local, home: &Path, source: &Path) -> Result<Vec<std::fs::File>> {
    let unavailable = || refused("Unavailable", "cannot read the project source or Store");
    let pins = local.store.pin_init_source(source).map_err(|error| {
        if error.kind() == std::io::ErrorKind::InvalidInput {
            refused(
                "Unsupported",
                "use a local source folder on the Store drive",
            )
        } else {
            unavailable()
        }
    })?;
    // Session records are siblings of Home in the current layout.
    // A legacy home named directly is its own protected directory.
    let controller = home
        .parent()
        .filter(|parent| disk::root::home_in(parent) == home)
        .unwrap_or(home);
    let protected = std::fs::canonicalize(controller).map_err(|_| unavailable())?;
    let input = std::fs::canonicalize(source).map_err(|_| unavailable())?;
    if input.starts_with(&protected) || protected.starts_with(&input) {
        return Err(refused(
            "Unsupported",
            "keep the project source and the private LayerFS root separate",
        ));
    }
    Ok(pins)
}

/// Add a stable local Windows directory as a new local project. Reopening
/// requires the same source spelling and verified project history.
pub fn init(home: &Path, project: &ProjectRef, folder: &str, timeout: Option<i64>) -> Outcome {
    let deadline = timeout.unwrap_or(3_600_000);
    let deadline = u64::try_from(deadline)
        .ok()
        .filter(|ms| *ms != 0)
        .and_then(|ms| Instant::now().checked_add(Duration::from_millis(ms)))
        .ok_or_else(|| refused("InvalidInput", "timeout must be positive milliseconds"))?;
    let source = PathBuf::from(folder);
    if !source.is_absolute() {
        return Err(refused(
            "InvalidInput",
            "use an absolute path to a local directory",
        ));
    }
    let local = Local::open(home, &project.store)?;
    let dir = paths::project_dir(home, project.store.as_str(), project.project.as_str());
    let projects = dir.parent().ok_or_else(invalid)?;
    let _projects = match Directory::check(projects) {
        Ok(guard) => Some(guard),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(private(e)),
    };
    let existing = if _projects.is_some() {
        match std::fs::symlink_metadata(&dir) {
            Ok(_) => true,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
            Err(e) => return Err(private(e)),
        }
    } else {
        false
    };
    if existing {
        let ready = Ready::load(home, project, &local)?;
        if folder == ready.folder {
            return Ok(ready.answer(project, true));
        }
        return Err(refused(
            "Exists",
            "this project already has a different source",
        ));
    }
    let _pinned = pin_input(&local, home, &source)?;
    let request = AddRequest {
        source,
        store: selection(&local.file),
        binding: local.binding.clone(),
        cursor_key: local.cursor,
        stack: LayerStackId::from_authority(nonce()?),
        stack_name: name(project.project.as_str())?,
        branch: BranchId::from_authority(nonce()?),
        branch_name: name("main")?,
        scope_seed: random()?,
        commands: CommandUser::default(),
        deadline,
    };
    let result = Timing::disabled("project.init", |timer| {
        ProjectApi::new().add_project(request, timer, Arc::new(InitCounters::new()))
    })
    .0;
    let added = result.map_err(|e| {
        if e.initialized.is_some() {
            return refused(
                "Unresolved",
                "genesis was published but the main Branch was not confirmed",
            );
        }
        match e.error {
            InitError::Busy => refused("Busy", "another acquisition owns this Store"),
            InitError::NameTaken(_) => refused("Exists", "the project name is held in this Store"),
            InitError::NoAcquisition => {
                refused("Unsupported", "the Store lacks acquisition tables")
            }
            InitError::Project(ProjectError::Deadline) => {
                refused("Timeout", "project initialization deadline")
            }
            InitError::Project(
                ProjectError::Unsupported
                | ProjectError::BackingInsideSource
                | ProjectError::InvalidInput { .. },
            ) => refused(
                "Unsupported",
                "use a separate, stable NTFS folder with single-link files and no reparse points",
            ),
            InitError::Project(ProjectError::Io(_) | ProjectError::Unreadable { .. }) => {
                refused("Unavailable", "cannot read the project source or Store")
            }
            _ => refused(
                "Unresolved",
                "project initialization failed. Inspect the Store before further operations",
            ),
        }
    })?;
    let layer = added.branch.branch.base_layer;
    let save = || -> Result<Ready> {
        let _home = layerfs_home::lock::home::take(home)?;
        if _projects.is_none() {
            disk::private_dir(projects)?;
        }
        let _dir = Directory::create(&dir).map_err(private)?;
        let manifest = StoreManifest {
            provider: ProviderKind::Sqlite,
            locator: local.file.to_str().ok_or_else(invalid)?.to_owned(),
            profile: StoreProfile::Normal,
            binding: local.binding.clone(),
            cursor_key: local.cursor,
            stack: added.branch.branch.stack.to_bytes(),
            branch: added.branch.branch.id.to_bytes(),
            root: added.branch.effective_root.to_bytes(),
            bytes: std::fs::metadata(&local.file).map_err(private)?.len(),
            host_sqlite: added.sqlite_version.clone(),
            daemon_sqlite: Some(added.sqlite_version.clone()),
        };
        let ready = Ready {
            layer,
            manifest,
            folder: folder.to_owned(),
            created: disk::now_ms(),
        };
        let file = dir.join("record.json");
        let _fresh = Directory::fresh(&file).map_err(private)?;
        disk::write_entity(&file, &ready.record(project)?)?;
        let _record = Record::pin(&file).map_err(private)?;
        Ok(ready)
    };
    let ready = save().map_err(|_| {
        let failure = refused(
            "Unresolved",
            "the project and main Branch were published but their home record is unconfirmed. Preserve the Store",
        );
        with_next(failure, "commit", SdkValue::text(hex(layer.as_slice())))
    })?;
    Ok(ready.answer(project, false))
}

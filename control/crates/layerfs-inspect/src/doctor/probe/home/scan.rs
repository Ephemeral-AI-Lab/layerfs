//! Every record of a current-layout home, read once (from `home/scan.rs`):
//! whether it parses, whether an entity record has `"v": 1`, and the modes
//! of the home's folders (0700, or 0701 where a namespaces Sandbox passes
//! through; a Store's own folder is 0700 like the daemon's rule) and record
//! files (0600). A project folder with no Store record, or with no record of
//! its own, and a command record that does not read are reported here too.
//!
//! Only errors are findings (`home.record`). What interrupted operations
//! leave (a leftover run root, a Workspace folder with no record, a stale
//! command record) is not: LayerFS sweeps it.
use super::records::{Finding, Findings};
use layerfs_home::disk::{paths, read_record, RECORD_VERSION};
use layerfs_home::reply::outcome::failed;
use layerfs_machine::record::machine::MachineRecord;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use layerfs_sandbox::record::SandboxRecord;
use layerfs_store::admin::record::store::StoreRecord;
use std::collections::BTreeSet;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

type Result<T> = std::result::Result<T, SdkRefusal>;

/// Why no call repairs a mode.
const MODE: &str = "no proven remedy (D6): no LayerFS call changes the mode of a home's folder or record; set it by hand";
/// Why no call repairs a link.
const LINK: &str = "no proven remedy (D6): no LayerFS call replaces a symlink with the real 0700 folder it should be; a chmod through it would change what it points at";
/// Why no call repairs an unreadable record.
const PARSE: &str = "no proven remedy (D6): no LayerFS call reads or rewrites a record that does not parse; repair or remove it by hand";
/// Why no call repairs a record of another version.
const VERSION: &str =
    "no proven remedy (D6): a record of another version is read by the LayerFS build that wrote it";

/// What the scan read.
#[derive(Default)]
pub(super) struct Scanned {
    /// Machines whose record parses.
    pub(super) machines: Vec<MachineRecord>,
    /// Machines with a record file, parsing or not.
    pub(super) machine_names: BTreeSet<String>,
    /// Stores whose record parses.
    pub(super) stores: Vec<StoreRecord>,
    /// Stores with a record file, parsing or not.
    pub(super) store_names: BTreeSet<String>,
    /// Sandboxes whose record parses.
    pub(super) sandboxes: Vec<SandboxRecord>,
}

fn names(dir: &Path) -> Result<Vec<String>> {
    paths::names(dir).map_err(failed)
}

/// The Store names under `home/store`: a real folder, and a link to one,
/// which the scan reports (the Store guard refuses a link where it wants
/// the Store's own directory) rather than skipping it as [`paths::names`]
/// does.
fn store_names(dir: &Path) -> Result<Vec<String>> {
    let mut names = Vec::new();
    let entries = match std::fs::read_dir(dir) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(names),
        other => other.map_err(failed)?,
    };
    for entry in entries {
        let entry = entry.map_err(failed)?;
        let kind = entry.file_type().map_err(failed)?;
        if !kind.is_dir() && !kind.is_symlink() {
            continue;
        }
        if let Some(name) = entry.file_name().to_str() {
            if !name.starts_with('.') {
                names.push(name.to_owned());
            }
        }
    }
    names.sort();
    Ok(names)
}

/// Reads the home's records and modes. `Err`: a folder of the home could
/// not be listed.
pub(super) fn scan(home: &Path, findings: &mut Findings) -> Result<Scanned> {
    let mut scanned = Scanned::default();
    let shown = home.display().to_string();
    folder(home, ("home", &shown), findings);
    file_mode(&home.join("layerfs.json"), ("home", &shown), findings);
    for top in ["machine", "store", "sandbox", "backup"] {
        folder(&home.join(top), ("home", &shown), findings);
    }
    for name in names(&home.join("machine"))? {
        let entity = ("machine", name.as_str());
        folder(&paths::machine_dir(home, &name), entity, findings);
        let path = paths::machine_record(home, &name);
        if path.exists() {
            scanned.machine_names.insert(name.clone());
        }
        if let Some(value) = record(&path, entity, true, findings) {
            let machine = MachineRecord::from_record(&name, value);
            scanned.machines.push(machine);
        }
        record(&paths::worker_record(home, &name), entity, false, findings);
    }
    for name in store_names(&home.join("store"))? {
        store(home, &name, &mut scanned, findings)?;
    }
    for name in names(&home.join("sandbox"))? {
        sandbox(home, &name, &mut scanned, findings)?;
    }
    for name in names(&home.join("backup"))? {
        let entity = ("bucket", name.as_str());
        let path = paths::bucket_record(home, &name);
        folder(path.parent().unwrap_or(home), entity, findings);
        record(&path, entity, true, findings);
    }
    Ok(scanned)
}

/// One Store's folder: its record and its projects'.
fn store(home: &Path, name: &str, scanned: &mut Scanned, findings: &mut Findings) -> Result<()> {
    let entity = ("store", name);
    if store_folder(&paths::store_dir(home, name), entity, findings) {
        return Ok(());
    }
    let path = paths::store_record(home, name);
    let has_record = path.exists();
    if has_record {
        scanned.store_names.insert(name.to_owned());
    }
    if let Some(value) = record(&path, entity, true, findings) {
        scanned.stores.push(StoreRecord::from_record(name, value));
    }
    let projects = paths::store_dir(home, name).join("project");
    folder(&projects, entity, findings);
    for project in names(&projects)? {
        let full = format!("{name}/{project}");
        let entity = ("project", full.as_str());
        folder(&projects.join(&project), entity, findings);
        let path = paths::project_record(home, name, &project);
        record(&path, entity, true, findings);
        if !has_record {
            let message = format!(
                "project {full} is in store/{name}, which has no Store record; no call reads it"
            );
            let reason = "no proven remedy (D6): restoring the Store's record or deleting the folder is done by hand";
            findings.add(Finding::new(entity, message, reason));
        } else if !path.exists() {
            // a real folder with no record is not a project: the leftover
            // of an Init that never reached the Store, or of a delete from
            // another home; `project delete` removes it
            let message = format!(
                "project {full} has no record in {}, so no call reads it",
                paths::project_dir(home, name, &project).display()
            );
            let reason = "no proven remedy (D6): `project delete` removes the entry, and no proof test covers it yet";
            let finding = Finding::new(entity, message, reason).candidate(
                "project.delete_unrecorded",
                "project.delete",
                "project",
                &full,
            );
            findings.add(finding);
        }
    }
    Ok(())
}

/// One Sandbox's folder: its record, its daemons' records and keys (records
/// layout 4: `daemon/<store>/`, one per Store its record names) and its
/// Workspace and command records.
fn sandbox(home: &Path, name: &str, scanned: &mut Scanned, findings: &mut Findings) -> Result<()> {
    let entity = ("sandbox", name);
    let directory = paths::sandbox_dir(home, name);
    folder(&directory, entity, findings);
    if let Some(value) = record(&paths::sandbox_record(home, name), entity, true, findings) {
        let sandbox = SandboxRecord::from_record(name, value);
        for store in sandbox.stores() {
            let daemon = layerfs_sandbox::record::discovery::daemon_dir(&directory, &store);
            record(&daemon.join("record.json"), entity, false, findings);
            record(&daemon.join("control.json"), entity, false, findings);
        }
        scanned.sandboxes.push(sandbox);
    }
    let workspaces = paths::workspace_dir(home, name);
    folder(&workspaces, entity, findings);
    let entries = match std::fs::read_dir(&workspaces) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        other => other.map_err(failed)?,
    };
    let mut files: Vec<_> = (entries.filter_map(|e| e.ok()))
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "json"))
        .filter(|p| {
            !p.file_name()
                .is_some_and(|n| n.to_string_lossy().starts_with('.'))
        })
        .collect();
    files.sort();
    for file in files {
        let id = file.file_stem().unwrap_or_default().to_string_lossy();
        let workspace = format!("{name}:{id}");
        record(&file, ("workspace", &workspace), true, findings);
    }
    execs(&workspaces, name, findings)
}

/// The command records of Sandbox `name`'s Workspaces (R12,
/// `workspace/<id>/exec/<exec id>.json`, layerfs-project#113): each must
/// read as one. A stale one, and a Workspace folder with no Workspace
/// record beside it, are leftovers LayerFS sweeps, not findings.
fn execs(workspaces: &Path, name: &str, findings: &mut Findings) -> Result<()> {
    let folders = match std::fs::read_dir(workspaces) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        other => other.map_err(failed)?,
    };
    let mut folders: Vec<_> = (folders.filter_map(|e| e.ok()))
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    folders.sort();
    for folder in folders {
        let id = folder.file_name().unwrap_or_default().to_string_lossy();
        let workspace = format!("{name}:{id}");
        self::folder(&folder, ("workspace", &workspace), findings);
        let root = workspaces.parent().unwrap_or(workspaces);
        let records = match layerfs_sandbox::record::exec::listed(root, Some(&id)) {
            Ok(records) => records,
            Err(refusal) => {
                let message = format!(
                    "a command record under {} does not read: {}",
                    folder.display(),
                    refusal.message
                );
                findings.add(Finding::new(("workspace", &workspace), message, PARSE));
                continue;
            }
        };
        for (file, found) in records {
            let entity = format!("{workspace}/{}", found.id);
            record(&file, ("exec", &entity), true, findings);
        }
    }
    Ok(())
}

/// The record at `path`, if it is there and parses; a record that does not
/// parse, or (`versioned`) whose `v` is not this build's, is an error, and
/// so is a mode other than 0600.
fn record(
    path: &Path,
    entity: (&str, &str),
    versioned: bool,
    findings: &mut Findings,
) -> Option<SdkValue> {
    file_mode(path, entity, findings);
    let value = match read_record(path) {
        Ok(value) => value?,
        Err(refusal) => {
            let message = format!("{} does not parse: {}", path.display(), refusal.message);
            findings.add(Finding::new(entity, message, PARSE));
            return None;
        }
    };
    if versioned && value.get_int("v") != Some(RECORD_VERSION) {
        // an arbitrary value is never echoed: it may be anything
        let v = match value.get("v") {
            None => "none".to_owned(),
            Some(SdkValue::Int(n)) => n.to_string(),
            Some(_) => "non-integer".to_owned(),
        };
        let message = format!(
            "{} has \"v\" {v}; this build reads \"v\": {RECORD_VERSION}",
            path.display()
        );
        findings.add(Finding::new(entity, message, VERSION));
    }
    Some(value)
}

/// The mode bits of `path` itself, if it is there.
fn mode(path: &Path) -> Option<u32> {
    let metadata = std::fs::symlink_metadata(path).ok()?;
    Some(metadata.permissions().mode() & 0o7777)
}

/// Reports `path` when it is a symbolic link and says whether it did: a
/// link's own mode (0777) is not the folder's, and a `chmod` through the
/// link changes what it points at, so neither describes the folder. The
/// Store guard likewise refuses a link where it wants the Store's own
/// directory.
fn link(path: &Path, entity: (&str, &str), findings: &mut Findings) -> bool {
    let Ok(metadata) = std::fs::symlink_metadata(path) else {
        return false;
    };
    if !metadata.file_type().is_symlink() {
        return false;
    }
    let message = format!("{} is a symlink, not a folder", path.display());
    findings.add(Finding::new(entity, message, LINK));
    true
}

/// A folder others may list or change, or its group may use, is an error;
/// others may pass through: 0700, or 0701 on the run root's ancestors
/// under the namespaces backend (`home::traversable`), are both right.
fn folder(path: &Path, entity: (&str, &str), findings: &mut Findings) {
    if link(path, entity, findings) {
        return;
    }
    if let Some(mode) = mode(path).filter(|mode| mode & 0o076 != 0) {
        let message = format!(
            "{} has mode {mode:04o}; the home's folders are 0700, or 0701 where a Sandbox's commands pass through",
            path.display()
        );
        findings.add(Finding::new(entity, message, MODE));
    }
}

/// A Store's own folder is held to the daemon's rule (kernel_guard): no
/// group or other bits at all, not even pass-through, so a folder the
/// doctor calls fine is one the daemon opens. Returns whether `path` is a
/// symlink (already reported, so the caller stops descending into it).
fn store_folder(path: &Path, entity: (&str, &str), findings: &mut Findings) -> bool {
    if link(path, entity, findings) {
        return true;
    }
    if let Some(mode) = mode(path).filter(|mode| mode & 0o077 != 0) {
        let message = format!(
            "{} has mode {mode:04o}; a Store's folder is 0700",
            path.display()
        );
        findings.add(Finding::new(entity, message, MODE));
    }
    false
}

/// A record file others or its group may read is an error.
fn file_mode(path: &Path, entity: (&str, &str), findings: &mut Findings) {
    if let Some(mode) = mode(path).filter(|mode| mode & 0o077 != 0) {
        let message = format!(
            "{} has mode {mode:04o}; the home's records are 0600",
            path.display()
        );
        findings.add(Finding::new(entity, message, MODE));
    }
}

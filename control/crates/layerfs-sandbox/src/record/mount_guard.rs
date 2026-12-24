//! In-flight mount placeholder records (`workspace/<id>.mounting`):
//! written under a short Sandbox guard so concurrent mounts serialize on
//! name uniqueness and capacity without holding `serve.lock` across
//! daemon bind or kernel mount. Finalized `workspace/<id>.json` (and its
//! post-mount `.unmount` record) is authoritative once written; only
//! pre-finalization dead admitted placeholders release their daemon entry.

use crate::internal::workspace;
use crate::record::WorkspaceRecord;
use crate::route::daemon::refusal;
use crate::route::machine::Host;
use crate::OperationCause;
use layerfs_history::WorkspaceId;
use layerfs_home::disk::{private_dir, read_record, write_entity};
use layerfs_home::record::process::{identity, recorded_alive};
use layerfs_home::reply::outcome::{failed, refused};
use layerfs_protocol::daemon::ControlCode;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

type Result<T> = std::result::Result<T, SdkRefusal>;

const VERSION: i64 = 1;
const EXTENSION: &str = "mounting";

/// One in-flight Workspace mount reservation (`<sandbox>/workspace/<id>.mounting`).
#[derive(Clone, Debug, PartialEq)]
pub struct MountingRecord {
    /// 64-hex Workspace id reserved for the in-flight mount.
    pub id: String,
    /// Store name the mount targets.
    pub store: String,
    /// Requested Workspace name inside the Sandbox, if named.
    pub name: Option<String>,
    /// Project name within the Store.
    pub project: String,
    /// Requested Branch name, if known.
    pub branch: Option<String>,
    /// Whether this mount passed the Sandbox capacity check and is binding/attaching.
    pub admitted: bool,
    /// Process identity (`pid`, `pid_start`, `pid_boot`) of the reserving mount caller.
    pub owner: SdkValue,
    /// Creation timestamp (seconds since UNIX epoch).
    pub created: i64,
}

fn owner_value() -> SdkValue {
    SdkValue::Map(
        identity()
            .into_iter()
            .map(|(k, v)| (k.to_owned(), v))
            .collect(),
    )
}

impl MountingRecord {
    /// New placeholder owned by this process for an in-flight mount.
    pub fn new(
        id: String,
        store: String,
        name: Option<String>,
        project: String,
        branch: Option<String>,
    ) -> Self {
        let created = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
            .unwrap_or(0);
        Self {
            id,
            store,
            name,
            project,
            branch,
            admitted: false,
            owner: owner_value(),
            created,
        }
    }

    /// Encodes this placeholder record as an [`SdkValue`] map.
    pub fn encode(&self) -> SdkValue {
        let mut fields = vec![
            ("v".to_owned(), SdkValue::Int(VERSION)),
            ("id".to_owned(), SdkValue::text(&self.id)),
            ("store".to_owned(), SdkValue::text(&self.store)),
            ("project".to_owned(), SdkValue::text(&self.project)),
            ("admitted".to_owned(), SdkValue::Bool(self.admitted)),
            ("owner".to_owned(), self.owner.clone()),
            ("created".to_owned(), SdkValue::Int(self.created)),
        ];
        if let Some(name) = &self.name {
            fields.push(("name".to_owned(), SdkValue::text(name)));
        }
        if let Some(branch) = &self.branch {
            fields.push(("branch".to_owned(), SdkValue::text(branch)));
        }
        SdkValue::Map(fields)
    }

    /// Decodes a [`MountingRecord`] from persistence JSON, if well-formed.
    pub fn decode(value: &SdkValue) -> Option<Self> {
        Some(Self {
            id: value.get_text("id")?.to_owned(),
            store: value.get_text("store")?.to_owned(),
            project: value.get_text("project").unwrap_or_default().to_owned(),
            branch: value.get_text("branch").map(str::to_owned),
            name: value.get_text("name").map(str::to_owned),
            admitted: value.get_bool("admitted"),
            owner: value.get("owner").cloned().unwrap_or(SdkValue::Null),
            created: value.get_int("created").unwrap_or(0),
        })
    }

    /// Whether the process recorded as owning this placeholder still runs.
    pub fn owner_alive(&self) -> bool {
        recorded_alive(&self.owner)
    }
}

/// Path to `<directory>/workspace/<id>.mounting`.
pub fn path(directory: &Path, id: &str) -> PathBuf {
    directory
        .join("workspace")
        .join(format!("{id}.{EXTENSION}"))
}

/// RAII handle owning one `<directory>/workspace/<id>.mounting` file;
/// deletes it on failure/abort unless explicitly finalized via [`Guard::remove`].
pub struct Guard {
    path: Option<PathBuf>,
}

impl Guard {
    /// Marks `record` admitted for capacity accounting and updates its placeholder.
    pub fn mark_admitted(&self, record: &mut MountingRecord) -> Result<()> {
        record.admitted = true;
        if let Some(file) = &self.path {
            write_entity(file, &record.encode())?;
        }
        Ok(())
    }

    /// Removes the placeholder file explicitly (called after saving the final Workspace record).
    pub fn remove(self) {}
}

impl Drop for Guard {
    fn drop(&mut self) {
        if let Some(file) = self.path.take() {
            let _ = std::fs::remove_file(file);
        }
    }
}

/// Writes `record` under `<directory>/workspace/<id>.mounting` and returns its cleanup guard.
pub fn write_new(directory: &Path, record: &MountingRecord) -> Result<Guard> {
    let folder = directory.join("workspace");
    private_dir(&folder)?;
    let file = path(directory, &record.id);
    write_entity(&file, &record.encode())?;
    Ok(Guard { path: Some(file) })
}

/// Reads decodable `<directory>/workspace/*.mounting` entries.
fn entries(directory: &Path) -> Result<Vec<(PathBuf, MountingRecord)>> {
    let dir = match std::fs::read_dir(directory.join("workspace")) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(failed(error)),
    };
    Ok(dir
        .flatten()
        .map(|entry| entry.path())
        .filter(|p| p.extension().and_then(|s| s.to_str()) == Some(EXTENSION))
        .filter_map(|p| {
            let value = read_record(&p).ok()??;
            Some((p, MountingRecord::decode(&value)?))
        })
        .collect())
}

enum Finalization {
    PreFinal,
    Finalized,
    Corrupted(SdkRefusal),
}

fn safe_id(id: &str) -> bool {
    !id.is_empty() && !matches!(id, "." | "..") && !id.contains(['/', '\\', '\0'])
}

/// Checks one post-mount record file (`workspace/<id>.json` or `.unmount`),
/// failing closed on I/O error, non-regular file, or malformed content.
fn check_final_file(
    file: &Path,
    label: &str,
    check: impl FnOnce(&Path) -> Result<Option<bool>>,
) -> Finalization {
    match std::fs::symlink_metadata(file) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Finalization::PreFinal,
        Err(error) => Finalization::Corrupted(failed(format!(
            "{label} {} could not be read: {error}",
            file.display()
        ))),
        Ok(meta) if !meta.file_type().is_file() => Finalization::Corrupted(refused(
            "Failed",
            format!("{label} {} is not a regular file", file.display()),
        )),
        Ok(_) => match check(file) {
            Ok(Some(true)) => Finalization::Finalized,
            Ok(None) => Finalization::PreFinal,
            Ok(Some(false)) => Finalization::Corrupted(refused(
                "Failed",
                format!("{label} {} is malformed", file.display()),
            )),
            Err(error) => Finalization::Corrupted(error),
        },
    }
}

/// Checks whether `record.id` has crossed mount finalization into a recorded
/// Workspace (`workspace/<id>.json`) or its unmount guard (`workspace/<id>.unmount`).
fn finalization(directory: &Path, record: &MountingRecord) -> Finalization {
    if !safe_id(&record.id) {
        return Finalization::PreFinal;
    }
    let folder = directory.join("workspace");
    let json = check_final_file(
        &folder.join(format!("{}.json", record.id)),
        "workspace record",
        |file| {
            Ok(WorkspaceRecord::read(file)?.map(|ws| {
                ws.id() == Some(record.id.as_str()) && ws.store().is_some() && ws.path().is_some()
            }))
        },
    );
    if !matches!(json, Finalization::PreFinal) {
        return json;
    }
    check_final_file(
        &folder.join(format!("{}.unmount", record.id)),
        "unmount record",
        |file| {
            Ok(read_record(file)?.map(|value| {
                matches!(
                    value.get_text("state"),
                    Some("Unmounting" | "Unmounted" | "Retained")
                )
            }))
        },
    )
}

/// Removes superseded placeholders for finalized Workspaces and dead
/// non-admitted placeholders; returns live, corrupted-boundary, and dead
/// pre-final admitted placeholders without dropping their Workspace id.
pub fn reap_and_list(directory: &Path) -> Result<Vec<MountingRecord>> {
    let mut listed = Vec::new();
    for (entry_path, record) in entries(directory)? {
        match finalization(directory, &record) {
            Finalization::Finalized => {
                let _ = std::fs::remove_file(&entry_path);
            }
            Finalization::PreFinal if !record.owner_alive() && !record.admitted => {
                let _ = std::fs::remove_file(&entry_path);
            }
            Finalization::Corrupted(_) | Finalization::PreFinal => listed.push(record),
        }
    }
    Ok(listed)
}

/// Refuses `Busy` when Sandbox `sandbox` has any active in-flight mount
/// placeholder under `directory`, naming them sorted.
pub fn refuse_if_mounting(directory: &Path, sandbox: &str) -> Result<()> {
    let mountings = reap_and_list(directory)?;
    if mountings.is_empty() {
        return Ok(());
    }
    let mut names: Vec<String> = mountings
        .into_iter()
        .map(|m| m.name.unwrap_or(m.id))
        .collect();
    names.sort();
    Err(refused(
        "Busy",
        format!(
            "Sandbox {sandbox} is mounting Workspace(s) {}; retry once mounted, or pass --force",
            names.join(", ")
        ),
    ))
}

struct Claim {
    path: PathBuf,
    original: MountingRecord,
}

fn rollback_claims(claims: &[Claim]) {
    for previous in claims {
        let _ = write_entity(&previous.path, &previous.original.encode());
    }
}

/// Claims dead pre-final admitted placeholders matching `store` (all when `None`)
/// under the caller's directory guard by giving them this live process as owner.
/// Placeholders superseded by a valid final record are removed without daemon
/// calls; a corrupted final record fails closed for matching Stores.
fn claim_dead(directory: &Path, store: Option<&str>) -> Result<Vec<Claim>> {
    let mut claims: Vec<Claim> = Vec::new();
    for (entry_path, record) in entries(directory)? {
        match finalization(directory, &record) {
            Finalization::Finalized => {
                let _ = std::fs::remove_file(&entry_path);
                continue;
            }
            Finalization::Corrupted(error) => {
                if store.is_some_and(|wanted| wanted != record.store) {
                    continue;
                }
                rollback_claims(&claims);
                return Err(error);
            }
            Finalization::PreFinal => {}
        }
        if record.owner_alive() {
            continue;
        }
        if !record.admitted {
            let _ = std::fs::remove_file(&entry_path);
            continue;
        }
        if store.is_some_and(|wanted| wanted != record.store) {
            continue;
        }
        let mut claimed = record.clone();
        claimed.owner = owner_value();
        if let Err(error) = write_entity(&entry_path, &claimed.encode()) {
            rollback_claims(&claims);
            return Err(error);
        }
        claims.push(Claim {
            path: entry_path,
            original: record,
        });
    }
    Ok(claims)
}

/// Locates the Workspace a dead pre-final admitted placeholder reserved by its
/// id and releases it in the placeholder's Store daemon, without starting one.
/// Only positive proof of absence (unparseable id, confirmed-gone daemon, or
/// correlated Remote Missing) returns `Ok(())`; any unknown exchange or refusal
/// returns `Err` so the caller preserves the placeholder and Workspace id.
fn release_daemon(host: &Host, record: &MountingRecord) -> Result<()> {
    let Some(id) = layerfs_protocol::sdk::unhex(&record.id)
        .and_then(|bytes| WorkspaceId::from_slice(&bytes).ok())
    else {
        return Ok(());
    };
    let target = Host {
        store: record.store.clone(),
        project: record.project.clone(),
        ..host.clone()
    };
    let state = match crate::lifecycle::registry::daemon_live(&target, &record.store) {
        Ok(state) => state,
        Err(refusal)
            if matches!(refusal.code.as_str(), "NotMounted" | "NoSuchSandbox")
                || refusal.detail.get_bool("containerGone") =>
        {
            return Ok(())
        }
        Err(refusal) => return Err(refusal),
    };
    let mut control = state.controls.lend()?;
    let mut api = workspace(&mut control);
    let status = match api.locate(id) {
        Ok(status) => status,
        Err(f)
            if matches!(
                &f.cause,
                OperationCause::Remote(r) if r.code == ControlCode::Missing
            ) =>
        {
            return Ok(())
        }
        Err(f) => return Err(refusal::failure(f)),
    };
    match api.unmount(status.token, false) {
        Ok(_) => Ok(()),
        Err(f)
            if matches!(
                &f.cause,
                OperationCause::Remote(r)
                    if r.code == ControlCode::Missing
                        && (r.phase == "admission" || r.phase.is_empty())
            ) =>
        {
            Ok(())
        }
        Err(f) => Err(refusal::failure(f)),
    }
}

/// Reaps dead placeholders under short directory guards, claiming each dead
/// admitted one for `store` (all Stores when `None`), releasing its daemon
/// Workspace outside the guard, then removing or restoring it.
pub fn reap_dead(host: &Host, directory: &Path, store: Option<&str>) -> Result<()> {
    loop {
        let claims = {
            let _guard = layerfs_store::data::project::record::discovery::guard(directory)?;
            let claims = claim_dead(directory, store)?;
            if claims.is_empty() {
                return Ok(());
            }
            claims
        };
        let results: Vec<_> = (claims.iter())
            .map(|claim| release_daemon(host, &claim.original))
            .collect();
        let _guard = layerfs_store::data::project::record::discovery::guard(directory)?;
        let mut first = None;
        for (claim, result) in claims.into_iter().zip(results) {
            let outcome = result.and_then(|()| match std::fs::remove_file(&claim.path) {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(error) => Err(failed(error)),
            });
            if let Err(refusal) = outcome {
                let restored = write_entity(&claim.path, &claim.original.encode());
                if first.is_none() {
                    first = Some(restored.err().unwrap_or(refusal));
                }
            }
        }
        if let Some(refusal) = first {
            return Err(refusal);
        }
    }
}

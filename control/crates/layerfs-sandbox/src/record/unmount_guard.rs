//! Unmount admission uses the live binding inode under the discovery turn.
//! The daemon owns revocation, detach tickets and retries. Only an unresolved
//! release or Commit needs the binding after the live record goes away.
use crate::lifecycle::registry::SandboxState;
use crate::record::{discovery, WorkspaceRecord};
use layerfs_home::lock::entity::{self, EntityLock};
use layerfs_home::reply::outcome::{failed, refused, Outcome};
use layerfs_protocol::daemon::WorkspaceToken;
use layerfs_protocol::sdk::{hex, SdkRefusal, SdkValue};
use std::path::{Path, PathBuf};

#[path = "receipts.rs"]
mod receipts;
pub(crate) use receipts::retired_by;
pub use receipts::{answer, completed, prune, released, repeat_completed, subject};

fn busy() -> SdkRefusal {
    refused("Busy", "Workspace unmount in progress")
}

// Old builds wrote a versioned attempt and an independently locked sidecar.
// Never manufacture either file or infer permission from an old refusal.
fn legacy(file: &Path) -> Result<Option<SdkValue>, SdkRefusal> {
    if !file.try_exists().map_err(failed)? {
        return Ok(None);
    }
    let value = layerfs_store::data::project::record::discovery::load(file)?;
    if !matches!(value.get("v"), None | Some(SdkValue::Int(0..=1))) {
        return Err(refused("Unknown", "unsupported unmount record version"));
    }
    let lock = file.with_extension("unmount-lock");
    if lock.try_exists().map_err(failed)? && entity::try_existing(&lock, false)?.is_none() {
        return Err(busy());
    }
    Ok(Some(value))
}

pub(crate) fn in_flight(json: &Path) -> Result<(), SdkRefusal> {
    if entity::try_existing(json, false)?.is_none() && json.try_exists().map_err(failed)? {
        return Err(busy());
    }
    if json.extension().is_some_and(|e| e == "json") {
        legacy(&json.with_extension("unmount"))?;
    }
    Ok(())
}

fn files(directory: &Path) -> Result<Vec<PathBuf>, SdkRefusal> {
    match std::fs::read_dir(directory.join("workspace")) {
        Ok(entries) => entries
            .map(|e| e.map(|e| e.path()).map_err(failed))
            .collect(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(failed(e)),
    }
}

pub(crate) fn preflight(directory: &Path) -> Result<(), SdkRefusal> {
    for file in files(directory)? {
        match file.extension().and_then(|e| e.to_str()) {
            Some("json" | "release") => in_flight(&file)?,
            Some("unmount") => {
                in_flight(&file)?;
                legacy(&file)?;
            }
            _ => {}
        }
    }
    Ok(())
}

pub fn check(state: &SandboxState, path: &str) -> Result<(), SdkRefusal> {
    let cached = layerfs_home::lock::mutex::lock(&state.mounts)?
        .get(path)
        .map(|mount| mount.workspace.bound.token);
    let token = match cached {
        Some(token) if discovery::workspace_file(state, token).exists() => token,
        _ => match discovery::workspace_token(state, path)? {
            Some(token) => token,
            None => return Ok(()),
        },
    };
    let json = discovery::workspace_file(state, token);
    in_flight(&json)?;
    if json
        .with_extension("release")
        .try_exists()
        .map_err(failed)?
    {
        return Err(refused("NotMounted", "Workspace already detached"));
    }
    if json
        .with_extension("unmount")
        .try_exists()
        .map_err(failed)?
    {
        return Err(refused("Unknown", "inspect the previous unmount first"));
    }
    Ok(())
}

/// Pin just this binding. The sibling guard can be released while the daemon
/// waits for the kernel. A crash releases the descriptor without a disk write.
pub fn begin(state: &SandboxState, token: WorkspaceToken) -> Result<EntityLock, SdkRefusal> {
    let file = discovery::workspace_file(state, token);
    entity::try_existing(&file, true)?.ok_or_else(busy)
}

pub fn pending(
    state: &SandboxState,
    token: WorkspaceToken,
) -> Result<Option<SdkValue>, SdkRefusal> {
    let json = discovery::workspace_file(state, token);
    let live = layerfs_home::disk::read_record(&json)?
        .ok_or_else(|| refused("NotMounted", "Workspace gone"))?;
    let instance = hex(&state.controls.dial().instance);
    if live.get("instance").is_some() && live.get_text("instance") != Some(&instance) {
        return Err(refused(
            "StaleSandbox",
            "Workspace belongs to another daemon",
        ));
    }
    if let Some(value) = receipts::load(&json)? {
        if value.get("binding").is_some_and(|binding| binding != &live)
            || value.get_text("instance").is_some_and(|id| id != instance)
        {
            return Err(refused("StaleSandbox", "unmount belongs to another daemon"));
        }
        return Ok(Some(value));
    }
    Ok(None)
}

pub fn uncertain() -> SdkValue {
    SdkValue::map([
        ("kind", SdkValue::text("Unmounted")),
        ("commit", SdkValue::text("unknown")),
    ])
}

/// Only unresolved evidence survives. No request, refusal, retry flag, ticket,
/// elapsed time or terminal response is persisted.
pub fn retain(
    state: &SandboxState,
    token: WorkspaceToken,
    answer: &SdkValue,
) -> Result<(), SdkRefusal> {
    let json = discovery::workspace_file(state, token);
    let binding = layerfs_home::disk::read_record(&json)?
        .ok_or_else(|| refused("NotMounted", "Workspace gone"))?;
    let proof = SdkValue::map([
        ("v", SdkValue::Int(1)),
        ("binding", binding),
        (
            "instance",
            SdkValue::text(hex(&state.controls.dial().instance)),
        ),
        ("commit", answer.get("commit").cloned().unwrap_or_default()),
        (
            "cleanup",
            answer.get("cleanup").cloned().unwrap_or_default(),
        ),
    ]);
    layerfs_home::disk::write_record(&json.with_extension("release"), &proof)
}

fn forget_legacy(json: &Path) -> Result<(), SdkRefusal> {
    for ext in ["unmount", "unmount-lock"] {
        match std::fs::remove_file(json.with_extension(ext)) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(failed(e)),
            _ => {}
        }
    }
    Ok(())
}

pub fn cleanup(
    state: &SandboxState,
    token: WorkspaceToken,
    deadline: std::time::Instant,
) -> Result<(), SdkRefusal> {
    let json = &discovery::workspace_file(state, token);
    let wsid = layerfs_protocol::sdk::hex(&token.workspace.to_bytes());
    let wsid = wsid.as_str();
    discovery::cleanup_commands(state.runtime().ok(), wsid)?;
    let _sandbox = crate::record::lock_within(
        &state.directory,
        &state.id,
        deadline.saturating_duration_since(std::time::Instant::now()),
    )?;
    let folder = crate::record::exec::workspace_dir(&state.directory, wsid);
    match std::fs::remove_dir_all(folder) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(failed(error)),
        _ => {}
    }
    layerfs_home::lock::mutex::lock(&state.mounts)?.retain(|_, mount| {
        layerfs_protocol::sdk::hex(&mount.workspace.bound.token.workspace.to_bytes()) != wsid
    });
    forget_legacy(json)?;
    discovery::unlink_workspace(json)
}

pub fn cleanup_failure(mut outcome: Outcome, error: SdkRefusal) -> Outcome {
    // Do not replace a known daemon success with a cleanup Busy/Failed.
    match &mut outcome {
        Ok(SdkValue::Map(fields)) => {
            fields.push(("cleanupError".into(), SdkValue::text(error.message)));
        }
        Err(original) => {
            original.detail = SdkValue::map([
                ("original", original.detail.clone()),
                ("cleanupError", SdkValue::text(error.message)),
            ]);
        }
        _ => {}
    }
    outcome
}

//! Terminal receipts are readable only by exact Workspace id. Retired
//! generations do not participate in live name or path resolution.
use super::{
    discovery, failed, lease, observed, refused, unmounts, SandboxState, WorkspaceRecord, VERSION,
};
use layerfs_home::disk::{read_record, with_field};
use layerfs_home::reply::outcome::Outcome;
use layerfs_protocol::daemon::WorkspaceToken;
use layerfs_protocol::sdk::{hex, SdkRefusal, SdkValue};
use std::path::Path;
use std::time::{Duration, Instant};

type Result<T> = std::result::Result<T, SdkRefusal>;

pub(super) fn complete(state: &SandboxState, json: &Path, id: &str) -> Result<()> {
    let Some(binding) = read_record(json)? else {
        return Ok(());
    };
    if binding.get_text("id") != Some(id) || binding.get_text("store") != Some(state.store.as_str())
    {
        return Err(refused("StaleSandbox", "cleanup identity changed"));
    }
    let file = json.with_extension("unmount");
    let value = observed(&file)?.ok_or_else(|| refused("Unknown", "missing unmount receipt"))?;
    let instance = hex(&state.controls.dial().instance);
    let value = with_field(value, "instance", SdkValue::Text(instance));
    let value = with_field(value, "controlCleanup", SdkValue::Bool(false));
    layerfs_store::data::project::record::discovery::save(
        &file,
        with_field(value, "binding", binding),
    )
}

pub(super) fn resume(state: &SandboxState, token: WorkspaceToken, wait: Duration) -> Result<()> {
    state
        .controls
        .dial()
        .recovery(wait, |control| {
            crate::internal::workspace(control).resume_release(token)
        })?
        .map_err(crate::route::daemon::refusal::failure)?;
    Ok(())
}

fn held(value: &SdkValue) -> bool {
    value
        .get("answer")
        .and_then(|answer| answer.get_text("cleanup"))
        == Some("Held")
}

fn owns(state: &SandboxState, value: &SdkValue) -> bool {
    let instance = state.controls.dial().instance;
    value.get_text("instance") == Some(hex(&instance).as_str())
        && discovery::recorded_instance(&state.directory, &state.store) == Some(instance)
}

/// A new explicit call by id can resume a refused Store release. Never
/// select a generation by path, or replay an unknown operation.
pub fn repeat_completed(
    host: &crate::route::machine::Host,
    binding: &WorkspaceRecord,
    receipt: &SdkValue,
) -> Outcome {
    let answer = super::repeat(receipt)?;
    if !held(receipt) {
        return Ok(answer);
    }
    let Ok(state) = crate::lifecycle::registry::recovery(host) else {
        return Ok(answer);
    };
    if !owns(&state, receipt) {
        return Ok(answer);
    }
    let token = discovery::token_of(binding)?;
    let file = super::record(&state, token);
    let Some(_lease) = lease(&file.with_extension("unmount-lock"), true)? else {
        return Ok(answer);
    };
    let wait = Duration::from_secs(2);
    if matches!(discovery::recovery_status(&state, token, wait), Ok(Some(status))
        if status.broken.as_deref() == Some(layerfs_protocol::daemon::RELEASE_PENDING))
        && observed(&file)?.as_ref() == Some(receipt)
        && owns(&state, receipt)
    {
        resume(&state, token, wait)?;
    }
    Ok(answer)
}

fn authority(value: &SdkValue, id: &str) -> Option<WorkspaceRecord> {
    let record = WorkspaceRecord::from_value(value.get("binding")?);
    (value.get_text("state") == Some("Unmounted")
        && record.id() == Some(id)
        && record.path() == value.get_text("path")
        && record.qualified().is_some()
        && record.namespace().is_some())
    .then_some(record)
}

/// Use the same identity for local and worker-side folder scope checks.
pub fn subject(directory: &Path, handle: &str) -> Result<Option<WorkspaceRecord>> {
    if !layerfs_home::names::is_workspace_id(handle) {
        return discovery::workspace_at(directory, handle);
    }
    let json = directory.join("workspace").join(format!("{handle}.json"));
    if let Some(record) = WorkspaceRecord::read(&json)? {
        return Ok((record.id() == Some(handle)).then_some(record));
    }
    Ok(completed(directory, handle)?.map(|(record, _)| record))
}

/// The private id is validated before constructing any path. A receipt
/// with unfinished Control cleanup still has live JSON and must resume it.
pub fn completed(directory: &Path, id: &str) -> Result<Option<(WorkspaceRecord, SdkValue)>> {
    if !layerfs_home::names::is_workspace_id(id) {
        return Ok(None);
    }
    let json = directory.join("workspace").join(format!("{id}.json"));
    if json.try_exists().map_err(failed)? {
        return Ok(None);
    }
    let Some(value) = observed(&json.with_extension("unmount"))? else {
        return Ok(None);
    };
    Ok(authority(&value, id).map(|record| (record, value)))
}

/// Join the owner without holding a discovery turn. A timeout, lost
/// owner or restored record cannot authorize a second dispatch.
pub fn join(state: &SandboxState, token: WorkspaceToken, deadline: Instant) -> Outcome {
    loop {
        match super::find_token(state, token) {
            Ok(Some(value)) => return super::repeat(&value),
            Err(error) if error.code == "Busy" => {}
            Err(error) => return Err(error),
            Ok(None) => {
                // A receipt removed after its cleanup finished names a
                // departed Workspace; only an owner cancelled before its
                // cleanup finishes leaves live JSON behind with no answer.
                if !discovery::workspace_file(state, token)
                    .try_exists()
                    .unwrap_or(true)
                {
                    return Err(refused("NotMounted", "Workspace already unmounted"));
                }
                return Err(refused(
                    "Unknown",
                    "unmount ended without a terminal receipt",
                ));
            }
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(refused("Unknown", "unmount still in progress"));
        }
        std::thread::sleep(left.min(Duration::from_millis(10)));
    }
}

/// Recycle only completed receipts. A separate bounded probe budget
/// covers the whole pass, even when several workers have not yet exited.
/// Unproved custody stays charged against the Store's retirement limit.
pub fn prune(state: &SandboxState) -> Result<()> {
    let deadline = Instant::now() + Duration::from_millis(150);
    let mut outstanding = 0;
    for file in unmounts(&state.directory)? {
        if file.with_extension("json").try_exists().map_err(failed)? {
            continue;
        }
        let Some(id) = file.file_stem().and_then(|name| name.to_str()) else {
            continue;
        };
        let lock = file.with_extension("unmount-lock");
        // A repeat can own the lease during Status. Still charge this Store's
        // receipt, but never probe or unlink it without exclusive ownership.
        let owner = lease(&lock, true)?;
        let Some(value) = observed(&file)? else {
            continue;
        };
        if value.get_int("v") != Some(VERSION) {
            continue;
        }
        let Some(binding) = authority(&value, id) else {
            continue;
        };
        if binding.store() != Some(state.store.as_str()) {
            continue;
        }
        let safe = || {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() || !owns(state, &value) {
                return false;
            }
            discovery::token_of(&binding)
                .is_ok_and(|token| discovery::missing_for_recovery(state, token, left) == Ok(true))
        };
        if owner.is_none()
            || value.get("controlCleanup") != Some(&SdkValue::Bool(false))
            || (held(&value) && !safe())
        {
            outstanding += 1;
            continue;
        }
        std::fs::remove_file(&file).map_err(failed)?;
        std::fs::remove_file(lock).map_err(failed)?;
    }
    if outstanding >= state.workspaces {
        return Err(refused("Capacity", "Workspace cleanup is still pending"));
    }
    Ok(())
}

/// Detached Workspaces never contribute a mount point to a dead daemon's
/// kernel cleanup. Their only remaining claim is an exact Store intent.
/// The lease covers the proof of death and the handoff of that intent.
pub(crate) struct Retired {
    file: std::path::PathBuf,
    _lease: super::Lease,
    pub(crate) intent: crate::lifecycle::mount_intents::Bound,
}

impl Retired {
    /// Only after the recorded daemon has stopped and its owner was deleted.
    pub(crate) fn collect(self) -> Result<()> {
        std::fs::remove_file(&self.file).map_err(failed)?;
        std::fs::remove_file(self.file.with_extension("unmount-lock")).map_err(failed)
    }
}

/// The caller holds the discovery turn. An idle host daemon and a crashed
/// daemon have the same proof requirement. A missing key or another
/// incarnation is never evidence that this particular owner has exited.
pub(crate) fn retired_by(directory: &Path, store: &str) -> Result<Vec<Retired>> {
    use crate::lifecycle::mount_intents::{recorded_bound, Bound};
    let Some(instance) = discovery::recorded_instance(directory, store) else {
        return Ok(Vec::new());
    };
    let instance = hex(&instance);
    let mut retired = Vec::new();
    for file in unmounts(directory)? {
        let Some(id) = file.file_stem().and_then(|name| name.to_str()) else {
            continue;
        };
        let Some((binding, value)) = completed(directory, id)? else {
            continue;
        };
        if binding.store() != Some(store)
            || value.get_text("instance") != Some(instance.as_str())
            || value.get("controlCleanup") != Some(&SdkValue::Bool(false))
            || !held(&value)
        {
            continue;
        }
        let guard = lease(&file.with_extension("unmount-lock"), true)?
            .ok_or_else(|| refused("Busy", "Workspace cleanup still running"))?;
        if observed(&file)?.as_ref() != Some(&value) {
            return Err(refused("Busy", "Workspace receipt changed during cleanup"));
        }
        let Some(bound) = recorded_bound(&binding) else {
            continue;
        };
        let Some(path) = binding.path() else { continue };
        retired.push(Retired {
            file,
            _lease: guard,
            intent: Bound {
                path: path.to_owned(),
                bound: Some(bound),
            },
        });
    }
    Ok(retired)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retirement_selection_requires_completed_cleanup_and_exact_owner() {
        use layerfs_home::{disk::private_dir, secret::keys};
        let root = std::env::temp_dir().join(format!(
            "layerfs-retirement-{}",
            hex(&layerfs_home::record::token::random().unwrap()[..8])
        ));
        let workspace = root.join("workspace");
        let daemon = discovery::daemon_dir(&root, "shop");
        for directory in [
            root.as_path(),
            workspace.as_path(),
            daemon.parent().unwrap(),
            daemon.as_path(),
        ] {
            private_dir(directory).unwrap();
        }
        let instance = [1; 32];
        let write = |n: u8, owner: [u8; 32], pending: bool| {
            let id = hex(&[n; 32]);
            let path = workspace.join(format!("{id}.unmount"));
            let json = path.with_extension("json");
            WorkspaceRecord::mounted(id, None, ("app", "shop"), ("b1", "/shared"), 8)
                .write(&json)
                .unwrap();
            let binding = read_record(&json).unwrap().unwrap();
            layerfs_store::data::project::record::discovery::save(
                &path,
                SdkValue::map([
                    ("v", SdkValue::Int(VERSION)),
                    ("state", SdkValue::text("Unmounted")),
                    ("path", SdkValue::text("/shared")),
                    ("binding", binding),
                    ("instance", SdkValue::text(hex(&owner))),
                    ("controlCleanup", SdkValue::Bool(pending)),
                    (
                        "answer",
                        SdkValue::map([("cleanup", SdkValue::text("Held"))]),
                    ),
                ]),
            )
            .unwrap();
            std::fs::remove_file(json).unwrap();
            path
        };
        let own = write(3, instance, false);
        let pending = write(4, instance, true);
        let other = write(5, [2; 32], false);
        assert!(retired_by(&root, "shop").unwrap().is_empty());
        keys::save_daemon_keys(
            &daemon,
            &SdkValue::map([("instance", SdkValue::Bytes(instance.to_vec()))]),
        )
        .unwrap();
        let mut selected = retired_by(&root, "shop").unwrap();
        assert_eq!(selected.len(), 1);
        let selected = selected.pop().unwrap();
        assert_eq!(selected.intent.bound.as_ref().unwrap().0, [3; 32]);
        assert!(own.exists(), "selection alone is not proof of daemon death");
        selected.collect().unwrap();
        assert!(!own.exists() && pending.exists() && other.exists());
        std::fs::remove_dir_all(root).unwrap();
    }
}

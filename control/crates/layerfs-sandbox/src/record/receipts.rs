//! Unresolved Store release and Commit evidence. Only an exact id can
//! address a retired binding. It never participates in name resolution.
use super::{
    busy, discovery, entity, failed, files, hex, legacy, refused, EntityLock, SandboxState,
    WorkspaceRecord,
};
use layerfs_home::disk::read_record;
use layerfs_home::reply::outcome::Outcome;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

type Result<T> = std::result::Result<T, SdkRefusal>;

fn proof_path(json: &Path) -> Result<PathBuf> {
    let path = json.with_extension("release");
    Ok(if path.try_exists().map_err(failed)? {
        path
    } else {
        json.with_extension("unmount")
    })
}

pub(super) fn load(json: &Path) -> Result<Option<SdkValue>> {
    let path = proof_path(json)?;
    if path.extension().is_some_and(|e| e == "release") {
        let proof = read_record(&path)?
            .ok_or_else(|| refused("Unknown", "release evidence disappeared"))?;
        if proof.get_int("v") != Some(1)
            || proof.get("binding").is_none()
            || proof.get_text("instance").is_none()
            || proof.get("commit").is_none()
            || !matches!(
                proof.get("cleanup"),
                Some(SdkValue::Null) | Some(SdkValue::Text(_))
            )
            || proof.get("state").is_some()
            || proof.get("answer").is_some()
        {
            return Err(refused("Unknown", "incomplete release evidence"));
        }
        return Ok(Some(proof));
    }
    legacy(&path)
}

pub fn released(value: &SdkValue) -> bool {
    value.get("state").is_none() && value.get("binding").is_some()
        || value.get_text("state") == Some("Unmounted")
}

fn held(value: &SdkValue) -> bool {
    !matches!(
        value.get("answer").unwrap_or(value).get_text("cleanup"),
        None | Some("Gone")
    )
}

pub fn answer(value: &SdkValue) -> SdkValue {
    if let Some(answer @ SdkValue::Map(_)) = value.get("answer") {
        return answer.clone();
    }
    let commit = value
        .get("commit")
        .cloned()
        .unwrap_or_else(|| SdkValue::text("unknown"));
    match value.get_text("cleanup") {
        Some(status) => SdkValue::map([
            ("kind", SdkValue::text("Unmounted")),
            ("cleanup", SdkValue::text(status)),
            ("commit", commit),
        ]),
        None => SdkValue::map([("kind", SdkValue::text("Unmounted")), ("commit", commit)]),
    }
}

fn owns(state: &SandboxState, value: &SdkValue) -> bool {
    let instance = state.controls.dial().instance;
    value.get_text("instance") == Some(hex(&instance).as_str())
        && discovery::recorded_instance(&state.directory, &state.store) == Some(instance)
}

pub fn repeat_completed(
    host: &crate::route::machine::Host,
    binding: &WorkspaceRecord,
    proof: &SdkValue,
) -> Outcome {
    let result = answer(proof);
    if !held(proof) {
        return Ok(result);
    }
    let Ok(state) = crate::lifecycle::registry::recovery(host) else {
        return Ok(result);
    };
    let token = discovery::token_of(binding)?;
    let Some(turn) = discovery::guard_soon(&state.directory, Duration::from_secs(1))? else {
        return Ok(result);
    };
    let json = discovery::workspace_file(&state, token);
    let file = proof_path(&json)?;
    let Some(owner) = entity::try_existing(&file, true)? else {
        return Ok(result);
    };
    drop(turn);
    let wait = Duration::from_secs(2);
    if owns(&state, proof)
        && load(&json)?.as_ref() == Some(proof)
        && matches!(discovery::recovery_status(&state, token, wait), Ok(Some(status))
            if status.broken.as_deref() == Some(layerfs_protocol::daemon::RELEASE_PENDING))
        && owner.is_current(&file)?
        && owns(&state, proof)
        && load(&json)?.as_ref() == Some(proof)
    {
        state
            .controls
            .dial()
            .recovery(wait, |control| {
                crate::internal::workspace(control).resume_release(token)
            })?
            .map_err(crate::route::daemon::refusal::failure)?;
    }
    Ok(result)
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

pub fn completed(directory: &Path, id: &str) -> Result<Option<(WorkspaceRecord, SdkValue)>> {
    // Older callers could die between unlinking the binding and collecting
    // a fully settled receipt. It belongs to pruning, never to replay.
    Ok(retired_binding(directory, id)?.filter(|(_, proof)| !settled(proof) || unresolved(proof)))
}

fn unresolved(proof: &SdkValue) -> bool {
    held(proof) || answer(proof).get_text("commit") == Some("unknown")
}

fn retired_binding(directory: &Path, id: &str) -> Result<Option<(WorkspaceRecord, SdkValue)>> {
    if !layerfs_home::names::is_workspace_id(id) {
        return Ok(None);
    }
    let json = directory.join("workspace").join(format!("{id}.json"));
    if json.try_exists().map_err(failed)? {
        return Ok(None);
    }
    let Some(proof) = load(&json)? else {
        return Ok(None);
    };
    let Some(value) = proof.get("binding") else {
        return Ok(None);
    };
    let binding = WorkspaceRecord::from_value(value);
    Ok((released(&proof)
        && binding.id() == Some(id)
        && binding.qualified().is_some()
        && binding.namespace().is_some()
        && binding.path().is_some()
        && proof
            .get_text("path")
            .is_none_or(|p| Some(p) == binding.path()))
    .then_some((binding, proof)))
}

fn retired(directory: &Path, store: &str) -> Result<Vec<(PathBuf, WorkspaceRecord, SdkValue)>> {
    let mut found = Vec::new();
    for file in files(directory)? {
        if !matches!(
            file.extension().and_then(|e| e.to_str()),
            Some("release" | "unmount")
        ) {
            continue;
        }
        let Some(id) = file.file_stem().and_then(|name| name.to_str()) else {
            continue;
        };
        if let Some((binding, proof)) = retired_binding(directory, id)? {
            if binding.store() == Some(store) && proof_path(&file)? == file {
                found.push((file, binding, proof));
            }
        }
    }
    Ok(found)
}

pub fn prune(state: &SandboxState) -> Result<()> {
    let deadline = Instant::now() + Duration::from_millis(150);
    let mut outstanding = 0;
    for (file, binding, proof) in retired(&state.directory, &state.store)? {
        let owner = entity::try_existing(&file, true)?;
        let safe = || {
            let left = deadline.saturating_duration_since(Instant::now());
            !left.is_zero()
                && owns(state, &proof)
                && discovery::token_of(&binding).is_ok_and(|token| {
                    discovery::missing_for_recovery(state, token, left) == Ok(true)
                })
        };
        if owner.is_none() || !settled(&proof) || (unresolved(&proof) && !safe()) {
            outstanding += 1;
            continue;
        }
        remove(&file)?;
    }
    if outstanding >= state.workspaces {
        return Err(refused("Capacity", "Workspace cleanup is still pending"));
    }
    Ok(())
}

fn settled(value: &SdkValue) -> bool {
    value.get("state").is_none() || value.get("controlCleanup") == Some(&SdkValue::Bool(false))
}

fn remove(file: &Path) -> Result<()> {
    std::fs::remove_file(file).map_err(failed)?;
    if file.extension().is_some_and(|e| e == "unmount") {
        super::forget_legacy(file)?;
    }
    Ok(())
}

pub(crate) struct Retired {
    file: PathBuf,
    _owner: EntityLock,
    pub(crate) intent: Option<crate::lifecycle::mount_intents::Bound>,
}

impl Retired {
    pub(crate) fn collect(self) -> Result<()> {
        remove(&self.file)
    }
}

pub(crate) fn retired_by(directory: &Path, store: &str) -> Result<Vec<Retired>> {
    use crate::lifecycle::mount_intents::{recorded_bound, Bound};
    let Some(instance) = discovery::recorded_instance(directory, store) else {
        return Ok(Vec::new());
    };
    let instance = hex(&instance);
    let mut selected = Vec::new();
    for (file, binding, proof) in retired(directory, store)? {
        if proof.get_text("instance") != Some(&instance) || !settled(&proof) {
            continue;
        }
        let owner = entity::try_existing(&file, true)?.ok_or_else(busy)?;
        let Some(bound) = recorded_bound(&binding) else {
            continue;
        };
        selected.push(Retired {
            file,
            _owner: owner,
            // A stopped daemon can no longer publish an unknown Commit.
            // Only pending Store cleanup warrants dispatching an intent.
            intent: held(&proof).then(|| Bound {
                path: binding.path().unwrap().to_owned(),
                bound: Some(bound),
            }),
        });
    }
    Ok(selected)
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
                    ("v", SdkValue::Int(1)),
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
        assert_eq!(
            selected.intent.as_ref().unwrap().bound.as_ref().unwrap().0,
            [3; 32]
        );
        assert!(own.exists(), "selection alone is not proof of daemon death");
        selected.collect().unwrap();
        assert!(!own.exists() && pending.exists() && other.exists());
        let unknown = write(6, [1; 32], false);
        let binding = layerfs_store::data::project::record::discovery::load(&unknown)
            .unwrap()
            .get("binding")
            .unwrap()
            .clone();
        std::fs::remove_file(&unknown).unwrap();
        let file = unknown.with_extension("release");
        let proof = SdkValue::map([
            ("v", SdkValue::Int(1)),
            ("binding", binding),
            ("instance", SdkValue::text(hex(&[1; 32]))),
            ("commit", SdkValue::text("unknown")),
            ("cleanup", SdkValue::Null),
        ]);
        layerfs_home::disk::write_record(&file, &proof).unwrap();
        let mut retired = retired_by(&root, "shop").unwrap();
        assert_eq!(retired.len(), 1);
        let item = retired.pop().unwrap();
        assert!(item.intent.is_none());
        assert!(file.exists());
        item.collect().unwrap();
        assert!(!file.exists() && pending.exists() && other.exists());
        std::fs::remove_dir_all(root).unwrap();
    }
}

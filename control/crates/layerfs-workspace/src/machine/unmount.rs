use super::values;
use layerfs_home::names::WorkspaceName;
use layerfs_home::reply::outcome::Outcome;
use layerfs_protocol::sdk::SdkRefusal;
use layerfs_sandbox::record::WorkspaceRecord;
use layerfs_sandbox::route::machine::Host;
use layerfs_sandbox::Unmounted;
use std::path::{Path, PathBuf};

/// One-root §3.4a: when the recorded daemon of the Store of the Workspace
/// record `matches` picks is definitively gone (its endpoint refuses, or
/// another daemon answers there), its Workspaces are closed now, as
/// placement closes them (`serve::reclaim_daemon`), returning that matched
/// record so unmount can persist its terminal receipt.
pub(super) fn reclaim_if_gone(
    host: &Host,
    directory: &Path,
    matches: impl Fn(&WorkspaceRecord) -> bool,
) -> Result<Option<(PathBuf, WorkspaceRecord)>, SdkRefusal> {
    use layerfs_sandbox::route::daemon::channel::pool::{Heard, ANSWER_WAIT};
    let records = layerfs_sandbox::record::discovery::workspaces(directory)?;
    let Some((ws_file, record)) = records.into_iter().find(|(_, record)| matches(record)) else {
        return Ok(None);
    };
    let Some(store) = record.store().map(str::to_owned) else {
        return Ok(None);
    };
    match layerfs_sandbox::record::discovery::answer(directory, &store, ANSWER_WAIT)? {
        Some(Heard::Gone(_)) => {
            layerfs_sandbox::lifecycle::serve::reclaim_daemon(host, &store)?;
            Ok(Some((ws_file, record)))
        }
        _ => Ok(None),
    }
}

/// Resolves a terminal `.unmount` record's `path` for `name` when `by_name`
/// found no active Workspace record.
pub(super) fn terminal_path(
    host: &Host,
    path: Option<&str>,
    refusal: SdkRefusal,
) -> Result<Option<String>, SdkRefusal> {
    let Some(name) = path.filter(|p| !p.starts_with('/')) else {
        return Err(refusal);
    };
    let id = layerfs_home::names::is_workspace_id(name);
    let parsed = match id {
        true => WorkspaceName::listed(name.to_owned()),
        false => WorkspaceName::parse(name)?,
    };
    let directory = layerfs_sandbox::record::discovery::sandbox_dir(host)?;
    if let Some(found) =
        layerfs_sandbox::record::unmount_guard::find_terminal_path(&directory, parsed.as_str(), id)?
    {
        return Ok(Some(found));
    }
    Err(refusal)
}

/// Whether `refusal`, the daemon lookup's for the call's Store, says no
/// daemon of it runs in a Sandbox whose environment does: none is recorded
/// (`NotMounted`), or the recorded one is gone (`containerGone`) while the
/// environment itself still runs.
pub(super) fn orphaned(host: &Host, refusal: &SdkRefusal) -> bool {
    match refusal.code.as_str() {
        "NotMounted" => true,
        _ if refusal.detail.get_bool("containerGone") => {
            layerfs_sandbox::lifecycle::registry::environment(host).is_ok()
        }
        _ => false,
    }
}

/// Completes `workspace.unmount` when no daemon of its Store answers: forgets
/// the orphan record (saving a terminal `.unmount` on `force`) or replays an
/// already-recorded terminal outcome.
pub(super) fn forget_or_replay(
    host: &Host,
    directory: Option<&Path>,
    path: &str,
    force: bool,
    refusal: SdkRefusal,
) -> Outcome {
    let orphan_record = if force {
        directory
            .and_then(|dir| layerfs_sandbox::record::discovery::workspaces(dir).ok())
            .and_then(|records| {
                records
                    .into_iter()
                    .find(|(_, r)| r.store() == Some(host.store.as_str()) && r.path() == Some(path))
            })
    } else {
        None
    };
    match layerfs_sandbox::record::discovery::forget_orphan(host, path, force)? {
        true => {
            if let Some((ws_file, record)) = orphan_record {
                layerfs_sandbox::record::unmount_guard::record_unmounted(
                    &ws_file,
                    path,
                    record.name(),
                    force,
                )?;
            }
            values::unmounted(&Unmounted::Closed)
        }
        false => {
            if let Some(dir) = directory {
                if let Some(value) = layerfs_sandbox::record::unmount_guard::find_in(dir, path)? {
                    if !layerfs_sandbox::record::unmount_guard::admits(&value, force) {
                        return layerfs_sandbox::record::unmount_guard::repeat(&value);
                    }
                }
            }
            Err(refusal)
        }
    }
}

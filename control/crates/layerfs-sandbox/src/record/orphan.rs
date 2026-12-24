//! Reclaim and removal of orphaned Workspace records, overlays and mount
//! points when their Sandbox daemon no longer runs.
use super::discovery::{answer, daemon_record, sandbox_dir, started, workspaces};
use crate::record::WorkspaceRecord;
use crate::route::machine::Host;
use layerfs_home::reply::outcome::{failed, refused};
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use std::fs;
use std::path::{Path, PathBuf};

type Result<T> = std::result::Result<T, SdkRefusal>;

/// Forgets Workspace `path` (its path or its name) of Store `host.store`
/// in the Sandbox `host` names, when that Sandbox runs no daemon of the
/// Store: none is recorded (it ended), or the recorded one is gone by one
/// look at its endpoint (one-root §3.4a; a busy one runs), and
/// every mount it served ended with it. No daemon can unmount such a
/// Workspace, and its records and overlay are all that is left: it is
/// closed (Workspaces are ephemeral: a leftover is never resumed), as an
/// unmount does it, under the Sandbox folder's guard.
pub fn forget_orphan(host: &Host, path: &str, force: bool) -> Result<bool> {
    let id = host.sandbox()?;
    let directory = sandbox_dir(host)?;
    let turn = layerfs_store::data::project::record::discovery::guard(&directory)?;
    if daemon_runs(&directory, &host.store)? {
        return Ok(false);
    }
    let found = workspaces(&directory)?.into_iter().find(|(_, record)| {
        record.store() == Some(host.store.as_str())
            && (record.path() == Some(path) || record.name() == Some(path))
    });
    let Some((json, record)) = found else {
        return Ok(false);
    };
    let daemon = daemon_record(&directory, &host.store)?;
    let confirmed_dead = match daemon {
        Some(value) => {
            let pid = value.pid();
            let recorded = crate::record::reopen::recorded_daemon(host, id, &value)?;
            match recorded.for_close() {
                Ok(None) => true,
                Ok(Some(_)) => {
                    return Err(refused(
                        "Busy",
                        format!(
                            "Sandbox {id}'s daemon of Store {} still runs; nothing was removed",
                            host.store
                        ),
                    ));
                }
                Err(refusal) => {
                    return Err(crate::lifecycle::serve::unreadable_daemon(
                        id,
                        &host.store,
                        pid,
                        &refusal,
                    ));
                }
            }
        }
        None => {
            if crate::lifecycle::dead_daemon::has_active_mount_intent(host, &host.store, &record)? {
                return Err(refused(
                    "Unavailable",
                    format!(
                        "Sandbox {id}'s Workspace still holds a Store mount holder in Store {}, and \
                         no daemon record confirms its daemon has stopped; nothing was removed",
                        host.store
                    ),
                ));
            }
            false
        }
    };
    forget_settled((id, &directory), (&json, &record), force)?;
    let overlay = overlay_file(&directory, &host.store, &record)?;
    if let Some(point) = record.path() {
        let name = record.name().or(record.id()).unwrap_or(point);
        clear_point(host, (id, &directory), (name, Path::new(point)), force)?;
    }
    if confirmed_dead {
        let bound = crate::lifecycle::mount_intents::Bound {
            path: record
                .path()
                .map(str::to_owned)
                .unwrap_or_else(|| json.display().to_string()),
            bound: crate::lifecycle::dead_daemon::recorded_bound(&record),
        };
        crate::lifecycle::dead_daemon::end_dead_intents(host, &host.store, &[bound])?;
    }
    // its commands' output files, beside the environment's log
    let runtime = crate::lifecycle::registry::environment(host).ok();
    {
        let _sandbox = crate::record::lock_in(&directory, id)?;
        if let (Some(wsid), Some(runtime)) = (record.id(), &runtime) {
            crate::exec::output::remove(&crate::backend::select::scratch(runtime), wsid)?;
        }
        if let Some(overlay) = &overlay {
            remove_overlay(overlay)?;
        }
        forget_records(&json)?;
    }
    drop(turn);
    // its commands' group is removed after the Sandbox folder's guard and its
    // record lock are dropped: removing a cgroup waits on the kernel's one
    // cgroup lock, and held under them every mount, unmount and Exec of the
    // Sandbox would wait for it (N1)
    if let (Some(wsid), Some(runtime)) = (record.id(), &runtime) {
        runtime.forget_workspace(wsid);
    }
    Ok(true)
}

/// The overlay file of Workspace `record` in the run folder of Sandbox
/// folder `directory`'s daemon of Store `store`, when it is there.
fn overlay_file(
    directory: &Path,
    store: &str,
    record: &WorkspaceRecord,
) -> Result<Option<PathBuf>> {
    let Some(namespace) = record.namespace() else {
        return Ok(None);
    };
    let run = match daemon_record(directory, store)? {
        Some(value) => value.directory().map(PathBuf::from),
        None => (started(directory)?)
            .and_then(|environment| environment.directory().map(PathBuf::from))
            .map(|run| run.join("daemon").join(store)),
    };
    let Some(run) = run else {
        return Ok(None);
    };
    let overlay = run.join("overlay").join(format!("{namespace}.sqlite"));
    match fs::symlink_metadata(&overlay) {
        Ok(_) => Ok(Some(overlay)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(failed(error)),
    }
}

/// Removes overlay file `overlay` and its SQLite journal files beside it.
fn remove_overlay(overlay: &Path) -> Result<()> {
    for suffix in ["", "-wal", "-shm"] {
        let mut file = overlay.as_os_str().to_owned();
        file.push(suffix);
        match fs::remove_file(PathBuf::from(file)) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                return Err(failed(error))
            }
            _ => {}
        }
    }
    Ok(())
}

/// Whether the daemon of Store `store` recorded in Sandbox folder
/// `directory` runs (`answer`, one look; one-root §3.4a).
fn daemon_runs(directory: &Path, store: &str) -> Result<bool> {
    use crate::route::daemon::channel::pool::{Heard, ANSWER_WAIT};
    Ok(match answer(directory, store, ANSWER_WAIT)? {
        None | Some(Heard::Gone(_)) => false,
        Some(Heard::Answered(_) | Heard::Unreadable | Heard::Busy(_)) => true,
    })
}

/// What must hold before Workspace record `json` (`record`) of a daemon
/// that no longer runs is forgotten in Sandbox `sandbox`'s folder
/// `directory`.
pub(crate) fn forget_settled(
    (sandbox, directory): (&str, &Path),
    (json, record): (&Path, &WorkspaceRecord),
    force: bool,
) -> Result<()> {
    crate::record::unmount_guard::in_flight(&json.with_extension("unmount"))?;
    let Some(wsid) = record.id() else {
        return Ok(());
    };
    let unreached = &mut crate::exec::settle::unreached;
    crate::exec::settle::settle(directory, sandbox, Some(wsid), force, unreached)
}

/// Clears mount point `point` of Workspace `name` of a daemon that no
/// longer runs in Sandbox `sandbox`'s folder `directory`.
fn clear_point(
    host: &Host,
    (sandbox, directory): (&str, &Path),
    (name, point): (&str, &Path),
    force: bool,
) -> Result<()> {
    let points = [point.to_path_buf()];
    let process = cfg!(target_os = "macos") || crate::record::built_ins::is_host(sandbox);
    if !process {
        return crate::lifecycle::serve::clear_inside(host, (sandbox, directory), &points);
    }
    let left = crate::Daemon::mounted(&points).map_err(failed)?;
    if left.is_empty() {
        return Ok(());
    }
    if !force {
        let shown = point.display();
        let refusal = refused(
            "Busy",
            format!(
                "Workspace {sandbox}:{name} is still mounted at {shown}, though no daemon serves \
                 it: a process may still use it; nothing was removed"
            ),
        );
        let refusal = layerfs_home::reply::outcome::with_next(
            refusal,
            "mounted",
            SdkValue::text(shown.to_string()),
        );
        return Err(layerfs_home::reply::outcome::with_fix(
            refusal,
            format!(
                "layerfs workspace unmount {} --force",
                layerfs_home::reply::outcome::shell_word(&format!("{sandbox}:{name}"))
            ),
        ));
    }
    crate::Daemon::clear_mounts(&points, Some(&directory.join("workspaces"))).map_err(|error| {
        refused(
            "Failed",
            format!("clearing the mount of Workspace {sandbox}:{name}: {error}"),
        )
    })
}

/// Removes the records of forgotten Workspace record `json`
/// (`workspace/<id>.json`), its `.unmount` / `.unmount-lock`, and its
/// `workspace/<id>/` folder.
pub(crate) fn forget_records(json: &Path) -> Result<()> {
    let gone = |result: std::io::Result<()>| match result {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(failed(error)),
        _ => Ok(()),
    };
    gone(fs::remove_file(json.with_extension("unmount")))?;
    gone(fs::remove_file(json.with_extension("unmount-lock")))?;
    gone(fs::remove_dir_all(json.with_extension("")))?;
    match fs::remove_file(json) {
        Ok(()) => layerfs_home::record::generation::moved_above(json),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(failed(error)),
    }
    Ok(())
}

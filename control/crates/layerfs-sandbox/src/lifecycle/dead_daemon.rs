//! Dead-daemon detection and cleanup for Sandboxes whose daemon process ended
//! (crashed or was killed) while Workspace records, kernel mounts or Store
//! mount intents remained.
//!
//! Every destructive step requires kernel proof that the recorded daemon
//! process `(pid, start, boot)` is gone ([`confirmed_dead`]). Missing identity
//! or kernel inspection errors are treated as unknown and never cleaned up.
use crate::lifecycle::mount_intents::{self, Bound, Branch};
use crate::lifecycle::registry;
use crate::record::{discovery, reopen, unmount_guard, SandboxRecord, WorkspaceRecord};
use crate::route::daemon::refusal;
use crate::route::machine::Host;
use layerfs_home::reply::outcome::{failed, refused, shell_word, with_fix, Outcome};
use layerfs_os::process::LocalProcess;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use layerfs_protocol::StoreKind;
use layerfs_store::admin::open::args::OpenArgs;
use layerfs_store::admin::record::store::StoreRecord;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

type Result<T> = std::result::Result<T, SdkRefusal>;

/// True only when the kernel proves `process` has ended, its pid was reused, or
/// this kernel is a different boot. Missing boot identity or inspection errors
/// (such as `EPERM`) answer `false` so nothing is guessed dead.
pub fn confirmed_dead(process: LocalProcess) -> bool {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        let Some(expected_boot) = process.boot else {
            return false;
        };
        if process.pid == 0 || process.pid > i32::MAX as u32 {
            return false;
        }
        match layerfs_os::process::stat(process.pid) {
            Err(error)
                if error.kind() == std::io::ErrorKind::NotFound
                    || error.raw_os_error() == Some(3) =>
            {
                true
            }
            Ok(stat) => match layerfs_os::process::boot() {
                Ok(now_boot) => {
                    stat.ended() || stat.start != process.start || now_boot != expected_boot
                }
                Err(_) => false,
            },
            Err(_) => false,
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = process;
        false
    }
}

/// True when Sandbox folder `directory` records a readable daemon for `store`
/// whose recorded process is confirmed dead ([`confirmed_dead`]).
pub fn daemon_dead(directory: &Path, store: &str) -> bool {
    let Ok(Some(value)) = discovery::daemon_record(directory, store) else {
        return false;
    };
    if reopen::unread(&value).is_some() || value.store() != Some(store) {
        return false;
    }
    reopen::recorded_process(&value).is_ok_and(confirmed_dead)
}

/// The Workspace id and Branch name recorded in `record`, when readable.
pub(crate) fn recorded_bound(record: &WorkspaceRecord) -> Option<([u8; 32], Branch)> {
    let id = layerfs_protocol::sdk::unhex(record.id()?)?;
    let branch = Branch::Named(record.project()?.to_owned(), record.branch()?.to_owned());
    Some((id.try_into().ok()?, branch))
}

/// Recorded Workspaces of `store` in Sandbox folder `directory`, as mount
/// intent entries.
pub(crate) fn recorded_bound_for(directory: &Path, store: &str) -> Result<Vec<Bound>> {
    Ok(discovery::workspaces(directory)?
        .into_iter()
        .filter(|(_, record)| record.store() == Some(store))
        .map(|(file, record)| Bound {
            path: record
                .path()
                .map(str::to_owned)
                .unwrap_or_else(|| file.display().to_string()),
            bound: recorded_bound(&record),
        })
        .collect())
}

/// All recorded Workspaces in Sandbox folder `directory`, grouped by Store.
pub(crate) fn recorded_bound_all(directory: &Path) -> Result<Vec<(String, Vec<Bound>)>> {
    let mut grouped: BTreeMap<String, Vec<Bound>> = BTreeMap::new();
    for (file, record) in discovery::workspaces(directory)? {
        let Some(store) = record.store().filter(|s| !s.is_empty()) else {
            continue;
        };
        grouped.entry(store.to_owned()).or_default().push(Bound {
            path: record
                .path()
                .map(str::to_owned)
                .unwrap_or_else(|| file.display().to_string()),
            bound: recorded_bound(&record),
        });
    }
    Ok(grouped.into_iter().collect())
}

/// Ends mount intents left by a stopped Sandbox across Stores (shared by
/// `serve::close` and `serve::reclaim`), answering `(left, handed)`.
pub(crate) fn end_close_intents(
    host: &Host,
    bound: Vec<(String, Vec<Bound>)>,
) -> (Vec<SdkValue>, Option<SdkValue>) {
    let mut left = Vec::new();
    let mut handed = None;
    for (store, entries) in bound {
        if entries.is_empty() {
            continue;
        }
        let selected = host.select(store.as_str(), "");
        let pg = (selected.as_ref().ok())
            .and_then(|host| host.store_record.as_ref())
            .is_some_and(|r| r.kind().ok() == Some(StoreKind::Postgresql));
        match (selected, pg) {
            (Ok(selected), true) if selected.postgresql.is_none() => {
                if store == host.store {
                    handed = Some(mount_intents::handed(&entries));
                }
                let unbound = (entries.into_iter())
                    .filter(|workspace| {
                        store != host.store || !matches!(workspace.bound, Some((_, Branch::Id(_))))
                    })
                    .collect::<Vec<_>>();
                let why = "no URL of the PostgreSQL Store this machine can dial was resolved";
                left.extend(mount_intents::end(Err(why), &unbound));
            }
            (Ok(selected), _) => {
                left.extend(mount_intents::end(Ok(&selected.open_args()), &entries));
            }
            (Err(refusal), _) => {
                left.extend(mount_intents::end(Err(refusal.message.as_str()), &entries));
            }
        }
    }
    (left, handed)
}

/// Resolves `OpenArgs` for `store` when its Store record exists in `host`;
/// `Ok(None)` only when no Store record exists in `host.home` (e.g. a synthetic
/// fixture without a Store).
fn store_open_args(host: &Host, store: &str) -> Result<Option<OpenArgs>> {
    let from_selected = |selected: &Host| -> Result<OpenArgs> {
        let pg = selected
            .store_record
            .as_ref()
            .is_some_and(|r| r.kind().ok() == Some(StoreKind::Postgresql));
        if pg && selected.postgresql.is_none() {
            return mount_intents::store_of(&host.home, store)
                .map_err(|why| refused("Failed", why));
        }
        Ok(selected.open_args())
    };
    if host.store == store && host.store_record.is_some() {
        return Ok(Some(from_selected(host)?));
    }
    let Some(record) = StoreRecord::read(&host.home, store)? else {
        return Ok(None);
    };
    if host.store != store {
        let selected = host.select(store, "")?;
        return Ok(Some(from_selected(&selected)?));
    }
    OpenArgs::of_record(&host.home, store, &record).map(Some)
}

/// Ends mount intents of `bound` in `store` once their daemon is confirmed
/// dead. Fails on real Store errors without hiding them; a Branch or project
/// already absent in the Store has no mount intent to end.
pub(crate) fn end_dead_intents(host: &Host, store: &str, bound: &[Bound]) -> Result<()> {
    if bound.is_empty() {
        return Ok(());
    }
    let Some(open) = store_open_args(host, store)? else {
        return Ok(());
    };
    for entry in bound {
        let Some((ws_id, branch)) = &entry.bound else {
            return Err(refused(
                "Failed",
                format!(
                    "Workspace {}'s record is missing its id or Branch; its Store mount holder could not be ended",
                    entry.path
                ),
            ));
        };
        let branch_id = match branch {
            Branch::Id(id) => *id,
            Branch::Named(project, name) => {
                match layerfs_store::data::branch::branch_named(&open, project, name) {
                    Ok(id) => id,
                    Err(refusal)
                        if matches!(refusal.code.as_str(), "NoSuchBranch" | "NoSuchProject") =>
                    {
                        continue;
                    }
                    Err(refusal) => return Err(refusal),
                }
            }
        };
        layerfs_store::admin::route::mount_intents::end_mount(&open, branch_id, *ws_id)?;
    }
    Ok(())
}

/// Unmounts one Workspace left behind by a confirmed-dead daemon:
///
/// - Without `force`, refuses `Unavailable`, explicitly stating that the
///   daemon stopped and uncommitted changes were lost, with `--discard --force`
///   as the fix.
/// - With `force`, confirms the daemon process is dead under the Sandbox guard,
///   settles running commands, clears this Workspace's mount point, ends its
///   Store mount intent, removes its records, and—if no other Workspace of that
///   Store remains—deletes the dead daemon's folder and drops its entry from
///   `SandboxRecord.daemons`.
pub fn unmount_dead_workspace(host: &Host, path: &str, force: bool) -> Outcome {
    let id = host.sandbox()?;
    let directory = discovery::sandbox_dir(host)?;
    let _guard = layerfs_store::data::project::record::discovery::guard(&directory)?;
    let found = discovery::workspaces(&directory)?
        .into_iter()
        .find(|(_, record)| {
            record.path() == Some(path)
                && (host.store.is_empty() || record.store() == Some(host.store.as_str()))
        });
    let Some((ws_file, record)) = found else {
        return Err(refused("NotMounted", format!("{path} is not mounted")));
    };
    let store = record
        .store()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| refused("Failed", format!("Workspace {path} records no Store")))?
        .to_owned();
    let Some(daemon_value) = discovery::daemon_record(&directory, &store)? else {
        return Err(refused(
            "Unavailable",
            format!(
                "Sandbox {id}'s daemon of Store {store} has no record to confirm stopped; nothing was cleaned up"
            ),
        ));
    };
    if reopen::unread(&daemon_value).is_some()
        || daemon_value.store() != Some(store.as_str())
        || !reopen::recorded_process(&daemon_value).is_ok_and(confirmed_dead)
    {
        return Err(refused(
            "Unavailable",
            format!(
                "could not confirm Sandbox {id}'s daemon of Store {store} has stopped; nothing was cleaned up"
            ),
        ));
    }
    let recorded_daemon = reopen::recorded_daemon(host, id, &daemon_value)?;
    let handle = format!("{id}:{}", record.name().unwrap_or(path));
    if !force {
        let refusal = refused(
            "Unavailable",
            format!(
                "the daemon of Sandbox {id} (Store {store}) has stopped, and any uncommitted \
                 changes in `{handle}` were lost; unmount it with `--discard --force` to detach \
                 its leftover mount and clean up its records and Store mount holder"
            ),
        );
        let fix = format!(
            "layerfs workspace unmount {} --discard --force",
            shell_word(&handle)
        );
        return Err(with_fix(refusal, fix));
    }
    if unmount_guard::is_leased(&ws_file)? {
        return Err(refused(
            "Busy",
            format!("Workspace {handle} is already being unmounted"),
        ));
    }
    let wsid = record
        .id()
        .ok_or_else(|| refused("Failed", format!("Workspace {handle} records no id")))?
        .to_owned();
    let unreached = &mut crate::exec::settle::unreached;
    crate::exec::settle::settle(&directory, id, Some(&wsid), true, unreached)?;
    let point = PathBuf::from(path);
    let process = cfg!(target_os = "macos") || crate::record::built_ins::is_host(id);
    let home = process.then(|| directory.join("workspaces"));
    crate::Daemon::clear_mounts(std::slice::from_ref(&point), home.as_deref()).map_err(
        |error| {
            refused(
                "Failed",
                format!(
                    "clearing the mount of Workspace {handle} from Sandbox {id}'s stopped daemon \
                     of Store {store}: {error}"
                ),
            )
        },
    )?;
    if !process {
        crate::lifecycle::serve::clear_inside(host, (id, &directory), &[point]).map_err(
            |error| {
                refused(
                    "Failed",
                    format!(
                        "clearing the mount of Workspace {handle} from Sandbox {id}'s stopped \
                         daemon of Store {store}: {}",
                        error.message
                    ),
                )
            },
        )?;
    }
    let bound = Bound {
        path: path.to_owned(),
        bound: recorded_bound(&record),
    };
    end_dead_intents(host, &store, &[bound])?;
    {
        let _sandbox = crate::record::lock_in(&directory, id)?;
        match std::fs::remove_file(&ws_file) {
            Ok(()) => layerfs_home::record::generation::moved_above(&ws_file),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(failed(error)),
        }
        let _ = std::fs::remove_file(ws_file.with_extension("unmount"));
        let _ = std::fs::remove_file(ws_file.with_extension("unmount-lock"));
        let exec_dir = crate::record::exec::workspace_dir(&directory, &wsid);
        match std::fs::remove_dir_all(&exec_dir) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                return Err(failed(error))
            }
            _ => {}
        }
        if let Ok(Some(env_record)) = discovery::started(&directory) {
            if let Ok(Ok(runtime)) =
                reopen::recorded(host, id, &env_record).map(reopen::Recorded::reopen)
            {
                let _ =
                    crate::exec::output::remove(&crate::backend::select::scratch(&runtime), &wsid);
            }
        }
    }
    let remaining = discovery::workspaces(&directory)?
        .into_iter()
        .any(|(_, other)| other.store() == Some(store.as_str()));
    if !remaining {
        recorded_daemon.stopped().delete().map_err(refusal::wire)?;
        registry::forget_daemon(&directory, &store)?;
        discovery::forget_daemon(&directory, &store)?;
        let _sandbox = crate::record::lock_in(&directory, id)?;
        if let Some(sandbox) = SandboxRecord::read_in(&directory, id)? {
            if sandbox.daemon_of(&store).is_some() {
                sandbox.without_daemon(&store).write_in(&directory)?;
            }
        }
    }
    Ok(SdkValue::map([
        ("kind", SdkValue::text("ForceUnmounted")),
        ("abort", SdkValue::text("NotNeeded")),
        ("detach", SdkValue::text("Detached")),
        ("cleanup", SdkValue::text("Done")),
    ]))
}

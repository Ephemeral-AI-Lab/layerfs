//! Dead-daemon detection, upfront run-root validation, and Store mount-intent
//! release for Sandboxes whose daemon process ended (crashed or was killed)
//! while Workspace records or Store mount intents remained.
//!
//! Attached to the one-root §3.4a daemon-close lifecycle (`serve::reclaim_daemon`,
//! `serve::close`, `serve::reclaim`, `force_remove::close`, and the doctor
//! probe): every destructive Store intent release requires kernel proof that
//! the recorded daemon process `(pid, start, boot)` is gone ([`confirmed_dead`])
//! or has just been stopped. Missing identity or kernel inspection errors are
//! treated as unknown and never guessed dead.
use crate::lifecycle::mount_intents::{self, Bound, Branch};
use crate::record::{discovery, reopen, WorkspaceRecord};
use crate::route::machine::Host;
use layerfs_home::reply::outcome::refused;
use layerfs_os::process::LocalProcess;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use layerfs_protocol::StoreKind;
use layerfs_store::admin::open::args::OpenArgs;
use layerfs_store::admin::record::store::StoreRecord;
use std::collections::BTreeMap;
use std::path::Path;

type Result<T> = std::result::Result<T, SdkRefusal>;

/// Validates every recorded daemon in `directory` against this deployment's
/// run root before any stop, detach, deletion, or Store holder release runs.
pub(crate) fn validated_daemons(
    host: &Host,
    id: &str,
    directory: &Path,
) -> Result<Vec<reopen::RecordedDaemon>> {
    let mut validated = Vec::new();
    for store in discovery::daemon_stores(directory)? {
        let Some(value) = discovery::daemon_record(directory, &store)? else {
            continue;
        };
        validated.push(reopen::recorded_daemon(host, id, &value)?);
    }
    Ok(validated)
}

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
/// dead or stopped. Fails on real Store errors without hiding them; a Branch
/// or project already absent in the Store has no mount intent to end.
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

/// Whether `record` still holds an active Mount intent in SQLite Store
/// `store` (when a Store record exists in `host.home`).
pub(crate) fn has_active_mount_intent(
    host: &Host,
    store: &str,
    record: &WorkspaceRecord,
) -> Result<bool> {
    let Some(store_record) = StoreRecord::read(&host.home, store)? else {
        return Ok(false);
    };
    if store_record.kind()? == StoreKind::Postgresql {
        return Ok(false);
    }
    let Some((ws_id, branch)) = recorded_bound(record) else {
        return Err(refused(
            "Failed",
            format!(
                "Workspace {}'s record is missing its id or Branch; its Store mount holder could not be checked",
                record.path().unwrap_or("")
            ),
        ));
    };
    let open = OpenArgs::of_record(&host.home, store, &store_record)?;
    let branch_id = match branch {
        Branch::Id(id) => id,
        Branch::Named(project, name) => {
            match layerfs_store::data::branch::branch_named(&open, &project, &name) {
                Ok(id) => id,
                Err(refusal)
                    if matches!(refusal.code.as_str(), "NoSuchBranch" | "NoSuchProject") =>
                {
                    return Ok(false);
                }
                Err(refusal) => return Err(refusal),
            }
        }
    };
    layerfs_store::admin::route::mount_intents::has_mount(&open, branch_id, ws_id)
}

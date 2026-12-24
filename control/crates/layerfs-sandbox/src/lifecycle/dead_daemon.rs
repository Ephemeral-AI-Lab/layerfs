//! Dead-daemon detection, upfront run-root validation, and Store mount-intent
//! release for Sandboxes whose daemon process ended while Workspace records or
//! Store mount intents remained.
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

pub(crate) fn validated_daemons(
    host: &Host,
    id: &str,
    directory: &Path,
) -> Result<Vec<reopen::RecordedDaemon>> {
    let mut validated = Vec::new();
    for store in discovery::daemon_stores(directory)? {
        if let Some(value) = discovery::daemon_record(directory, &store)? {
            validated.push(reopen::recorded_daemon(host, id, &value)?);
        }
    }
    Ok(validated)
}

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
            Err(e) if e.kind() == std::io::ErrorKind::NotFound || e.raw_os_error() == Some(3) => {
                true
            }
            Ok(stat) => layerfs_os::process::boot().is_ok_and(|now_boot| {
                stat.ended() || stat.start != process.start || now_boot != expected_boot
            }),
            Err(_) => false,
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = process;
        false
    }
}

pub fn daemon_dead(directory: &Path, store: &str) -> bool {
    let Ok(Some(value)) = discovery::daemon_record(directory, store) else {
        return false;
    };
    reopen::unread(&value).is_none()
        && value.store() == Some(store)
        && reopen::recorded_process(&value).is_ok_and(confirmed_dead)
}

pub(crate) fn recorded_bound(record: &WorkspaceRecord) -> Option<([u8; 32], Branch)> {
    let id = layerfs_protocol::sdk::unhex(record.id()?)?;
    let branch = Branch::Named(record.project()?.to_owned(), record.branch()?.to_owned());
    Some((id.try_into().ok()?, branch))
}

fn bound_entry(file: &Path, record: &WorkspaceRecord) -> Bound {
    Bound {
        path: record
            .path()
            .map(str::to_owned)
            .unwrap_or_else(|| file.display().to_string()),
        bound: recorded_bound(record),
    }
}

pub(crate) fn recorded_bound_for(directory: &Path, store: &str) -> Result<Vec<Bound>> {
    Ok(discovery::workspaces(directory)?
        .into_iter()
        .filter(|(_, r)| r.store() == Some(store))
        .map(|(f, r)| bound_entry(&f, &r))
        .collect())
}

pub(crate) fn recorded_bound_all(directory: &Path) -> Result<Vec<(String, Vec<Bound>)>> {
    let mut grouped: BTreeMap<String, Vec<Bound>> = BTreeMap::new();
    for (file, record) in discovery::workspaces(directory)? {
        if let Some(store) = record.store().filter(|s| !s.is_empty()) {
            grouped
                .entry(store.to_owned())
                .or_default()
                .push(bound_entry(&file, &record));
        }
    }
    Ok(grouped.into_iter().collect())
}

pub(crate) fn end_close_intents(
    host: &Host,
    bound: Vec<(String, Vec<Bound>)>,
) -> (Vec<SdkValue>, Option<SdkValue>) {
    let (mut left, mut handed) = (Vec::new(), None);
    for (store, entries) in bound {
        if entries.is_empty() {
            continue;
        }
        let selected = host.select(store.as_str(), "");
        let pg = selected
            .as_ref()
            .ok()
            .and_then(|h| h.store_record.as_ref())
            .is_some_and(|r| r.kind().ok() == Some(StoreKind::Postgresql));
        match (selected, pg) {
            (Ok(selected), true) if selected.postgresql.is_none() => {
                if store == host.store {
                    handed = Some(mount_intents::handed(&entries));
                }
                let unbound: Vec<_> = entries
                    .into_iter()
                    .filter(|w| store != host.store || !matches!(w.bound, Some((_, Branch::Id(_)))))
                    .collect();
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
        return from_selected(&host.select(store, "")?).map(Some);
    }
    OpenArgs::of_record(&host.home, store, &record).map(Some)
}

fn resolve_branch_id(
    open: &OpenArgs,
    branch: &Branch,
) -> Result<Option<layerfs_history::BranchId>> {
    match branch {
        Branch::Id(id) => Ok(Some(*id)),
        Branch::Named(project, name) => {
            match layerfs_store::data::branch::branch_named(open, project, name) {
                Ok(id) => Ok(Some(id)),
                Err(r) if matches!(r.code.as_str(), "NoSuchBranch" | "NoSuchProject") => Ok(None),
                Err(r) => Err(r),
            }
        }
    }
}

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
        if let Some(branch_id) = resolve_branch_id(&open, branch)? {
            layerfs_store::admin::route::mount_intents::end_mount(&open, branch_id, *ws_id)?;
        }
    }
    Ok(())
}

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
    match resolve_branch_id(&open, &branch)? {
        Some(id) => layerfs_store::admin::route::mount_intents::has_mount(&open, id, ws_id),
        None => Ok(false),
    }
}

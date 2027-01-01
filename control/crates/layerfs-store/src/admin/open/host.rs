//! The host worker's entries in the open-Store cache ([`super::cache`]):
//! admission from the real home under the record lock, its own slot cap
//! ([`HOST_STORES`]) and its fenced close.
use super::cache::*;
use super::close::{finish_close, finish_idle, in_use, start_close, CloseReport};
use crate::admin::open::args::OpenArgs;
use crate::admin::open::lease::{self};
use crate::admin::open::service::{Route, Slot};
use crate::admin::record::store::{self, StoreRecord, StoreRef};
use crate::Result;
use layerfs_home::disk::paths;
use layerfs_home::reply::outcome::{
    invalid_input, refused, unavailable, unsupported, with_next, Outcome,
};
use layerfs_protocol::sdk::SdkValue;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

pub(super) const HOST_STORES: usize = 16;

static IN_HOST_WORKER: AtomicBool = AtomicBool::new(false);

/// Marks this process as the host worker so Store and Workspace calls share
/// the single `Route::Host` open-Store owner.
pub fn mark_host_worker() {
    IN_HOST_WORKER.store(true, Ordering::Release);
}

/// Whether this process is the host worker.
pub fn is_host_worker() -> bool {
    IN_HOST_WORKER.load(Ordering::Acquire)
}

/// Admits a host-worker Workspace call on the same `Route::Host` cache slot
/// and `HOST_WORKER` lease that Store calls use, eliminating sqlite lock-out.
pub fn hold_host_running(home: &Path, store: &str) -> Result<(OpenArgs, Running)> {
    enter_host(home, store, "")
}

/// A cached host slot keeps its home and the two identity fields a hit must recheck.
pub(super) struct Host {
    home: PathBuf,
    binding: Option<SdkValue>,
    cursor: Option<SdkValue>,
}

/// Runs one host worker method from the real home. The worker takes its own
/// lease and validates the Store under the same lock as maintenance on
/// every admission, including a hit. Routing and the method allowlist are
/// checked by the caller before it invokes this.
pub fn run_host(
    home: &Path,
    store: &str,
    project: &str,
    method: &str,
    fields: SdkValue,
) -> Outcome {
    run(home, store, project, method, fields, None)
}

/// [`run_host`] for a write whose content or changes `source` streams.
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub fn run_host_streamed(
    home: &Path,
    store: &str,
    project: &str,
    method: &str,
    fields: SdkValue,
    source: &mut dyn layerfs_store_service::methods::Source,
) -> Outcome {
    run(home, store, project, method, fields, Some(source))
}

fn run(
    home: &Path,
    store: &str,
    project: &str,
    method: &str,
    fields: SdkValue,
    source: Option<&mut dyn layerfs_store_service::methods::Source>,
) -> Outcome {
    let SdkValue::Map(mut fields) = fields else {
        return Err(invalid_input("a Store call needs an argument map"));
    };
    let (open, running) = enter_host(home, store, project)?;
    fields.retain(|(name, _)| name != "project");
    if source.is_some() || !project.is_empty() {
        fields.push(("project".to_owned(), SdkValue::text(project)));
    }
    call(method, &open, SdkValue::Map(fields), running, source)
}

/// Number of host cache slots in use, including opens and closes in progress.
pub fn host_store_count(home: &Path) -> usize {
    count_host(&cache(), home)
}

pub(super) fn count_host(open: &Cache, home: &Path) -> usize {
    open.values()
        .filter(|slot| slot.host.as_ref().is_some_and(|host| host.home == home))
        .count()
}

pub(super) fn enter_host(home: &Path, store: &str, project: &str) -> Result<(OpenArgs, Running)> {
    let path = paths::store_file(home, store);
    crate::admin::record::identity::store_dir(home, store)?;
    let args_for = |record| {
        let mut args = OpenArgs::in_root(home, store, record);
        if !project.is_empty() {
            args = args.with_project(project);
        }
        args
    };
    let args = loop {
        let record_lock = store::lock(home, store)?;
        let record = StoreRecord::read(home, store)?
            .ok_or_else(|| refused("NotFound", format!("no Store named {store}")))?;
        record.unblocked()?;
        if record.op().is_some_and(|op| op.name() == "store.compact") {
            record.unheld()?;
        }
        let StoreRef::Sqlite { machine, .. } = record.store_ref()? else {
            return Err(unsupported("host worker Store calls require local SQLite"));
        };
        layerfs_machine::record::machine::MachineRecord::admit_host(home, machine)?;
        if layerfs_machine::in_process() != Some(machine) {
            return Err(unavailable(format!("Store {store} is placed on {machine}")));
        }
        let mut open = cache();
        if let Some(cached) = open.get_mut(&path) {
            match &mut cached.state {
                Slot::Ready(entry) => {
                    if let Some(host) = &cached.host {
                        check_identity(host, &record)?;
                        entry.admit(1);
                        break args_for(None);
                    }
                    // A direct owner cannot be displaced while it holds this
                    // path. A dedicated host worker acquires its own lease.
                    return Err(unavailable(format!(
                        "Store {store} is already open on the direct route"
                    )));
                }
                Slot::Opening(pending) => pending.clone().wait_after((open, record_lock))?,
                Slot::Closing(pending) => {
                    pending.clone().wait_after((open, record_lock))?;
                }
            }
        } else if count_host(&open, home) < HOST_STORES {
            let host = Host {
                home: home.to_path_buf(),
                binding: record.field("binding").cloned(),
                cursor: record.field("cursor").cloned(),
            };
            let pending = reserve(&mut open, path.clone(), Some(host));
            drop(open);
            let args = args_for(Some(record.into_record()));
            opened(&path, &args, 1, Route::Host, pending, || {
                lease::holders(home, store)?;
                let lease = lease::hold_host_locked(home, store)?;
                drop(record_lock);
                Ok(Some(lease))
            })?;
            break args;
        } else {
            let victim = open
                .iter()
                .filter_map(|(path, slot)| match &slot.state {
                    Slot::Ready(entry)
                        if slot.host.as_ref().is_some_and(|host| host.home == home)
                            && entry.calls == 0
                            && entry.checkpoint.is_some() =>
                    {
                        Some((path, entry.last))
                    }
                    _ => None,
                })
                .min_by_key(|&(_, last)| last)
                .map(|(path, _)| path.clone());
            drop(record_lock);
            if let Some(victim) = victim {
                let closing = start_close(&mut open, &victim);
                drop(open);
                let _ = finish_idle(&victim, closing);
            } else {
                wait_changed(open);
            }
        }
    };
    Ok((
        args,
        Running {
            path,
            owner: Route::Host,
        },
    ))
}

fn check_identity(host: &Host, record: &StoreRecord) -> Result<()> {
    if host.binding.as_ref() == record.field("binding")
        && host.cursor.as_ref() == record.field("cursor")
    {
        Ok(())
    } else {
        Err(unavailable(format!(
            "Store {} changed identity while open",
            record.name()
        )))
    }
}

/// Validates a host close against the authoritative record under the same
/// lock as admission, then fences this cache entry before unlocking.
pub fn close_host(
    home: &Path,
    store: &str,
    check: impl FnOnce(&StoreRecord) -> Result<()>,
) -> Result<CloseReport> {
    crate::admin::record::identity::store_dir(home, store)?;
    let path = paths::store_file(home, store);
    let guard = store::lock_for_host_close(home, store)?;
    check(&StoreRecord::of(home, store)?)?;
    let mut open = cache();
    let Some(cached) = open.get(&path) else {
        return Ok(CloseReport::absent());
    };
    let state = match &cached.state {
        Slot::Opening(_) => "opening",
        Slot::Closing(_) => "closing",
        Slot::Ready(entry) if entry.calls > 0 => "active",
        Slot::Ready(entry) if entry.checkpoint.is_none() => "checkpointing",
        Slot::Ready(_) if cached.host.is_none() => "direct",
        Slot::Ready(_) => {
            let closing = start_close(&mut open, &path);
            drop(open);
            drop(guard);
            return finish_close(&path, closing);
        }
    };
    Err(with_next(
        in_use(&path, state),
        "store",
        SdkValue::text(store),
    ))
}

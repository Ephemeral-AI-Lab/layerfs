//! The reaper and every close of the open-Store cache ([`super::cache`]):
//! the idle close, an explicit close and the close report.
use super::cache::*;
use super::checkpoint::wal_remaining;
use crate::admin::open::args::OpenArgs;
use crate::admin::open::lease::{self, Lease};
use crate::admin::open::service::{self as direct, Completion, Route, Slot};
use layerfs_home::disk::paths;
use layerfs_home::reply::outcome::{refused, with_next};
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

static REAPER_STARTED: OnceLock<()> = OnceLock::new();
static START_REAPER: Mutex<()> = Mutex::new(());

fn panic_message(panic: &(dyn std::any::Any + Send)) -> String {
    panic
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| panic.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("reaper panicked")
        .to_owned()
}

fn record_reaper_failure(what: &str, panic: &(dyn std::any::Any + Send)) {
    let message = format!("{what}: {}", panic_message(panic));
    let _ = writeln!(io::stderr(), "layerfs store reaper: panic in {message}");
    #[cfg(feature = "store-fault")]
    crate::admin::fault::record_reaper_failure(message);
}

fn run_reap_step(what: &str, step: impl FnOnce()) {
    if let Err(panic) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(step)) {
        OPEN.clear_poison();
        record_reaper_failure(what, &*panic);
    }
}

fn reaper_idle() -> Duration {
    #[cfg(feature = "store-fault")]
    if let Some(idle) = crate::admin::fault::reaper_idle_override() {
        return idle;
    }
    IDLE
}

fn reap_tick() {
    let idle = reaper_idle();
    run_reap_step("store cache", || {
        close_idle(idle);
    });
    run_reap_step("postgresql reader", || {
        crate::backend::postgresql::reader::close_idle(idle);
    });
    run_reap_step("postgresql pool", || {
        crate::backend::postgresql::pool::close_idle(idle);
    });
}

fn wait_reaper_tick() {
    #[cfg(feature = "store-fault")]
    crate::admin::fault::reaper_sleep(Duration::from_secs(5));
    #[cfg(not(feature = "store-fault"))]
    std::thread::sleep(Duration::from_secs(5));
}

/// Starts the reaper thread once per process: every 5 s it closes the open
/// Stores, the PostgreSQL host sessions ([`crate::backend::postgresql::reader`]) and
/// a host worker's held PostgreSQL read sessions
/// ([`crate::backend::postgresql::pool`]) unused for [`IDLE`].
pub(crate) fn reaper() -> Result<(), SdkRefusal> {
    if REAPER_STARTED.get().is_some() {
        return Ok(());
    }
    let _start = START_REAPER
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    if REAPER_STARTED.get().is_some() {
        return Ok(());
    }
    std::thread::Builder::new()
        .name("layerfs-store-reaper".to_owned())
        .spawn(|| loop {
            wait_reaper_tick();
            reap_tick();
        })
        .map_err(|error| {
            refused(
                "Unavailable",
                format!("could not start the Store reaper ({error})"),
            )
        })?;
    let _ = REAPER_STARTED.set(());
    Ok(())
}

/// The close acknowledgment and its last idle-checkpoint result. WAL
/// presence is an observation after release: another opener can keep it.
#[derive(Clone)]
pub struct CloseReport {
    pub closed: bool,
    pub checkpoint: Result<Option<bool>, SdkRefusal>,
    pub wal_remaining: Option<bool>,
}

impl CloseReport {
    pub(super) fn absent() -> Self {
        Self {
            closed: false,
            checkpoint: Ok(None),
            wal_remaining: None,
        }
    }
}

pub(super) struct Closing {
    pub(super) entry: Entry,
    pub(super) owner: Route,
    pub(super) pending: Arc<Completion<CloseReport>>,
}

pub(super) fn start_close(open: &mut Cache, path: &Path) -> Closing {
    let cached = open.get_mut(path).expect("ready while locked");
    let pending = Arc::new(Completion::new());
    let Slot::Ready(entry) = std::mem::replace(&mut cached.state, Slot::Closing(pending.clone()))
    else {
        unreachable!("ready while locked");
    };
    Closing {
        entry,
        owner: if cached.host.is_some() {
            Route::Host
        } else {
            Route::Direct
        },
        pending,
    }
}

pub(super) fn finish_close(
    path: &Path,
    Closing {
        entry,
        owner,
        pending,
    }: Closing,
) -> Result<CloseReport, SdkRefusal> {
    direct::transition(
        || {
            let closed = direct::release(&entry.args, owner);
            let released = release_lease(entry.lease, owner, &entry.args);
            closed.and(released)?;
            Ok(CloseReport {
                closed: true,
                checkpoint: entry.checkpoint,
                wal_remaining: if entry.args.postgresql.is_none() {
                    wal_remaining(path)
                } else {
                    None
                },
            })
        },
        |result| {
            cache().remove(path);
            CHANGED.notify_all();
            pending.finish(result)
        },
    )
}

pub(super) fn release_lease(
    lease: Option<Lease>,
    owner: Route,
    args: &OpenArgs,
) -> Result<(), SdkRefusal> {
    match owner {
        Route::Direct => {
            drop(lease);
            Ok(())
        }
        Route::Host => {
            lease
                .ok_or_else(|| refused("Failed", "the host Store entry lost its lease"))?
                .release()?;
            let home = args.home.as_deref().expect("host lease home");
            let store = args.store.as_deref().expect("host lease Store");
            if lease::held_here(home, store) {
                return Err(in_use(&paths::store_file(home, store), "leased"));
            }
            Ok(())
        }
    }
}

pub(super) fn finish_idle(path: &Path, closing: Closing) -> Result<CloseReport, SdkRefusal> {
    let host = closing.owner == Route::Host;
    let outcome = finish_close(path, closing);
    if host {
        let mut log = io::stderr().lock();
        let _ = match &outcome {
            Ok(report) => writeln!(
                log,
                "layerfs host worker: Store {} closed: checkpoint={:?}, wal_remaining={:?}",
                path.display(),
                report.checkpoint,
                report.wal_remaining
            ),
            Err(refusal) => writeln!(
                log,
                "layerfs host worker: Store {} close failed: {}: {}",
                path.display(),
                refusal.code,
                refusal.message
            ),
        };
    }
    outcome
}

/// Closes every Store unused for at least `idle` with no call running.
/// An idle checkpoint running on one ends first.
pub fn close_idle(idle: Duration) -> usize {
    close_idle_report(idle).len()
}

/// As in [`close_idle`], with one outcome per settled Store. A final drain
/// also awaits entries whose physical close is already underway, and
/// closes every idle held PostgreSQL session, read or write.
pub fn close_idle_report(idle: Duration) -> Vec<(PathBuf, Result<CloseReport, SdkRefusal>)> {
    if idle.is_zero() {
        crate::backend::postgresql::pool::close_idle(Duration::ZERO);
    }
    let names: Vec<_> = {
        let open = cache();
        #[cfg(feature = "store-fault")]
        crate::admin::fault::hit(crate::admin::fault::FaultPoint::ReaperTick);
        open.iter()
            .filter_map(|(path, cached)| match &cached.state {
                Slot::Ready(entry) if is_idle(entry, idle) => Some(path.clone()),
                Slot::Opening(_) | Slot::Closing(_) if idle.is_zero() => Some(path.clone()),
                _ => None,
            })
            .collect()
    };
    let closed: Vec<_> = names
        .into_iter()
        .filter_map(|path| {
            let result = close_if_idle(&path, idle)?;
            Some((path, result))
        })
        .collect();
    // the reaper closes a Store, and frees its caches, long after its last
    // call was noted; a pass that closed nothing leaves an idle worker asleep
    if !closed.is_empty() {
        crate::admin::heap::FREED.note();
    }
    closed
}

pub(super) fn is_idle(entry: &Entry, idle: Duration) -> bool {
    entry.calls == 0 && entry.last.elapsed() >= idle
}

pub(super) fn close_if_idle(
    path: &Path,
    idle: Duration,
) -> Option<Result<CloseReport, SdkRefusal>> {
    loop {
        let mut open = cache();
        match &open.get(path)?.state {
            Slot::Ready(entry) if is_idle(entry, idle) => {
                if entry.settling > 0 {
                    wait_changed(open);
                } else {
                    let closing = start_close(&mut open, path);
                    drop(open);
                    return Some(finish_idle(path, closing));
                }
            }
            Slot::Opening(pending) if idle.is_zero() => {
                let pending = pending.clone();
                drop(open);
                if pending.wait().is_err() {
                    return None;
                }
            }
            Slot::Closing(pending) if idle.is_zero() => {
                let pending = pending.clone();
                drop(open);
                return Some(pending.wait());
            }
            _ => return None,
        }
    }
}

/// Releases the cached Store at `path`, if present, and reports whether an
/// entry closed. Move and remove need its file closed.
pub fn close(path: &Path) -> Result<bool, SdkRefusal> {
    close_report(path).map(|report| report.closed)
}

/// Releases the cached Store at `path` and reports its checkpoint and close.
pub fn close_report(path: &Path) -> Result<CloseReport, SdkRefusal> {
    crate::backend::postgresql::reader::forget(path);
    loop {
        let mut open = cache();
        match open.get(path).map(|cached| &cached.state) {
            None => return Ok(CloseReport::absent()),
            Some(Slot::Opening(_)) => return Err(in_use(path, "opening")),
            Some(Slot::Ready(entry)) if entry.calls > 0 => return Err(in_use(path, "active")),
            Some(Slot::Ready(entry)) if entry.settling > 0 => wait_changed(open),
            Some(Slot::Closing(pending)) => {
                let pending = pending.clone();
                drop(open);
                return pending.wait();
            }
            Some(Slot::Ready(_)) => {
                let closing = start_close(&mut open, path);
                drop(open);
                return finish_close(path, closing);
            }
        }
    }
}

pub(super) fn in_use(path: &Path, state: &str) -> SdkRefusal {
    let refusal = refused(
        "InUse",
        format!("Store {} is {state} in this process", path.display()),
    );
    with_next(refusal, "state", SdkValue::text(state))
}

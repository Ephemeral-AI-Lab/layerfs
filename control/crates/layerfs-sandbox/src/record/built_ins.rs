//! The built-in host environment (host mode, H-2): its record
//! `sandbox/host/` is a Sandbox record made on first use by
//! `workspace mount --host` and never removed. Its daemons run as this
//! user on this host and end themselves after an idle period (H-5).
//! Whether one is gone comes only from its exact recorded process
//! ([`gone`]), whether it ended itself idle, crashed or was killed. A live
//! process holds its daemon even when an operation cannot connect. A gone daemon holds
//! its Store and machine no longer: its Workspaces are closed (records
//! removed, overlays discarded) at its Store's next mount
//! (`serve::reclaim_daemon`) or by a Store call that finds the Store free
//! ([`forget_gone`]), never kept because an overlay holds changes.
use super::SandboxRecord;
use layerfs_home::names::HOST_ENVIRONMENT;
use std::path::Path;

/// Whether `name` is the built-in host environment's.
pub fn is_host(name: &str) -> bool {
    name == HOST_ENVIRONMENT
}

/// Whether Sandbox `record` (in `home`) holds Store `store`: it [`runs`] a
/// daemon of it, or it is the host environment while a host mount is on its
/// way ([`mounting`]), whether or not its record still names that Store (a
/// concurrent mount refused before placement drops the entry it shares).
/// The Store checks read this one.
pub fn holds(home: &Path, record: &SandboxRecord, store: &str) -> bool {
    runs(home, record, store) || (is_host(record.name()) && mounting(home))
}

/// Whether Sandbox `record` (in `home`) runs a daemon of Store `store`: it
/// records one, which is not a host daemon that is [`gone`].
fn runs(home: &Path, record: &SandboxRecord, store: &str) -> bool {
    let host = is_host(record.name());
    record.daemon_of(store).is_some() && !(host && gone(&record.dir(home), store))
}

/// Whether a host mount of any process is on its way
/// (`lifecycle::host_mount`): it holds `machine/<host>/mount.lock` from its
/// admission, under the home lock where it also writes its daemon entry,
/// until it returns, its daemon recorded or its entry dropped; the system
/// drops the lock of a process that ends. So a check under the home lock
/// sees the Store held while any host mount runs (layerfs-project#542:
/// `store connect` and `store disconnect` alike), with or without its
/// entry. The lock names no Store: a mount of another Store holds this one
/// too until it returns. A lock that cannot be read holds.
fn mounting(home: &Path) -> bool {
    crate::lifecycle::host_mount::on_its_way(home).unwrap_or(true)
}

/// Whether Sandbox `record` (in `home`) is the host environment with no
/// daemon that [`runs`]: it holds its machine no longer (a host mount on its
/// way holds the machine itself, `lifecycle::host_mount`). The record itself
/// stays (it is never removed).
pub fn idle(home: &Path, record: &SandboxRecord) -> bool {
    is_host(record.name()) && (record.stores().iter()).all(|store| !runs(home, record, store))
}

/// Whether the host daemon of Store `store` that host folder `directory`
/// records is gone: its exact process is proven gone ([`ended`]), or it has
/// no record and no start is running (no placement
/// or mount holds the folder's discovery turn, `sandbox/.host.lock`, which a start
/// holds from its `starting` entry to its record; one non-blocking try,
/// released at once). A daemon record this build cannot read is not gone:
/// it is left as it is.
pub fn gone(directory: &Path, store: &str) -> bool {
    match super::discovery::daemon_record(directory, store) {
        Ok(Some(_)) => ended(directory, store),
        Ok(None) => unturned(directory),
        Err(_) => false,
    }
}

/// Whether the host daemon of Store `store` recorded in host folder
/// `directory` has an exact recorded process proven gone. A live, stopped or
/// unreadable process is not ended; none recorded has not ended.
pub fn ended(directory: &Path, store: &str) -> bool {
    super::discovery::daemon_record(directory, store)
        .ok()
        .flatten()
        .is_some_and(|value| super::discovery::process_gone(&value))
}

/// Whether no call holds host folder `directory`'s discovery turn
/// (`sandbox/.host.lock`, which a start holds from its `starting` entry to its
/// record, and a mount or removal while it runs): one non-blocking try,
/// released at once.
fn unturned(directory: &Path) -> bool {
    matches!(
        super::discovery::guard_soon(directory, std::time::Duration::ZERO),
        Ok(Some(_))
    )
}

/// Forgets the host environment's daemon of Store `store` once it is
/// [`gone`], with its Workspaces (one-root §3.4a: records removed,
/// overlays discarded, whatever they hold). One with a record is closed as
/// `reclaim_daemon` closes a gone daemon: the mounts its Workspace records
/// name are cleared, its exact process is ended if it still runs, its run
/// folder goes (every overlay in it) and its records and its Workspaces'
/// go. One with none leaves its Workspace records of that Store and its
/// run folder `daemon/<store>/` (a mount left under it refuses, naming
/// it). Its entry leaves the host record, so no later call of the host
/// environment reads or lists that Store (`store remove` runs this once the
/// Store is free: a removed Store's daemon entry would otherwise refuse
/// every host mount and read `NoSuchStore`). Nothing is done while a
/// start, mount or removal holds the folder's discovery turn (one
/// non-blocking try): that call settles the daemon itself. Taken after the
/// home and Store locks. Records this build cannot read are left.
pub fn forget_gone(home: &Path, store: &str) -> Result<(), layerfs_protocol::sdk::SdkRefusal> {
    // no host environment, or no daemon of that Store in it: nothing to do
    let recorded = SandboxRecord::read(home, HOST_ENVIRONMENT)?;
    if recorded.is_none_or(|record| record.daemon_of(store).is_none()) {
        return Ok(());
    }
    let directory = layerfs_home::disk::paths::sandbox_dir(home, HOST_ENVIRONMENT);
    let Some(_turn) = super::discovery::guard_soon(directory.as_path(), std::time::Duration::ZERO)?
    else {
        return Ok(());
    };
    // read with the turn held (so without [`unturned`]'s try, which this
    // process's own lock would fail)
    let forgot = (|| {
        let daemon = super::discovery::daemon_record(&directory, store)?;
        if daemon.is_some() && !ended(&directory, store) {
            return Ok(());
        }
        let host = crate::lifecycle::force_remove::local_host(home, HOST_ENVIRONMENT)?;
        let host = crate::route::machine::Host {
            store: store.to_owned(),
            ..host
        };
        // a recorded one is closed as a placement closes a gone daemon
        if daemon.is_some() {
            crate::lifecycle::serve::reclaim_daemon(&host, store)?;
        }
        // its run folder `daemon/<store>/` in the environment's: a mount
        // left under it refuses the whole forgetting, before any effect
        let environment = super::discovery::started(&directory)?;
        let run = (environment.as_ref())
            .and_then(|environment| environment.directory())
            .map(|run| Path::new(run).join("daemon").join(store));
        if let Some(run) = &run {
            crate::lifecycle::create::unmounted(run)?;
        }
        // the Workspace records a daemon that never recorded left
        for (json, workspace) in super::discovery::workspaces(&directory)? {
            if workspace.store() == Some(store) {
                super::discovery::close(&host, &directory, &json)?;
            }
        }
        // each close above took this lock
        let _lock = super::lock(home, HOST_ENVIRONMENT)?;
        let record = SandboxRecord::read(home, HOST_ENVIRONMENT)?;
        let Some(record) = record.filter(|record| record.daemon_of(store).is_some()) else {
            return Ok(());
        };
        record.without_daemon(store).write(home)?;
        let folders = [Some(super::discovery::daemon_dir(&directory, store)), run];
        for folder in folders.into_iter().flatten() {
            match std::fs::remove_dir_all(folder) {
                Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                    return Err(layerfs_home::reply::outcome::failed(error))
                }
                _ => {}
            }
        }
        Ok(())
    })();
    forgot
}

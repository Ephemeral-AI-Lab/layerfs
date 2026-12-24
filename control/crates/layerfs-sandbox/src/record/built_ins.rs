//! The built-in host environment (host mode, H-2): its record
//! `sandbox/host/` is a Sandbox record made on first use by
//! `workspace mount --host` and never removed. Its daemons run as this
//! user on this host and end themselves after an idle period (H-5).
//! Whether one is gone is one look at its recorded endpoint (one-root
//! §3.4a, `discovery::answer`): a definitive answer that it is not there
//! (nothing listens, another daemon answers, or no answer and its recorded
//! process is proven gone) is [`gone`], whether it ended itself idle,
//! crashed or was killed; no answer in time is busy, and it holds. A gone daemon holds
//! its Store and machine no longer: its Workspaces are closed (records
//! removed, overlays discarded) at its Store's next mount
//! (`serve::reclaim_daemon`) or by a Store call that finds the Store free
//! ([`forget_gone`]), never kept because an overlay holds changes.
use super::SandboxRecord;
use crate::route::daemon::channel::pool::{Heard, ANSWER_WAIT};
use layerfs_home::names::HOST_ENVIRONMENT;
use std::path::Path;

/// Whether `name` is the built-in host environment's.
pub fn is_host(name: &str) -> bool {
    name == HOST_ENVIRONMENT
}

/// Whether Sandbox `record` (in `home`) holds Store `store`: it records a
/// daemon of it, which is not a host daemon that is [`gone`].
pub fn holds(home: &Path, record: &SandboxRecord, store: &str) -> bool {
    let host = is_host(record.name());
    record.daemon_of(store).is_some() && !(host && gone(&record.dir(home), store))
}

/// Whether Sandbox `record` (in `home`) is the host environment with no
/// daemon that [`holds`] its Store: it runs nothing, so it holds its
/// machine no longer. The record itself stays (it is never removed).
pub fn idle(home: &Path, record: &SandboxRecord) -> bool {
    is_host(record.name()) && (record.stores().iter()).all(|store| !holds(home, record, store))
}

/// Whether the host daemon of Store `store` that host folder `directory`
/// records is gone: one look at its recorded endpoint says so
/// ([`ended`]), or it has no record and no start is running (no placement
/// start/reclaim or mount metadata turn holds the folder's discovery turn,
/// `serve.lock`, which a start holds from its `starting` entry to its
/// record; one non-blocking try, released at once). A daemon record this
/// build cannot read is not gone: it is left as it is.
pub fn gone(directory: &Path, store: &str) -> bool {
    match super::discovery::daemon_record(directory, store) {
        Ok(Some(_)) => ended(directory, store),
        Ok(None) => unturned(directory),
        Err(_) => false,
    }
}

/// Whether the host daemon of Store `store` recorded in host folder
/// `directory` is gone by one look at its recorded endpoint
/// ([`ANSWER_WAIT`], [`Heard::Gone`]): it ended itself idle, crashed, or
/// was killed. One that gave no answer in time is busy and has not ended,
/// nor has one that answers in a form this build cannot read (another
/// build); none recorded has not ended.
pub fn ended(directory: &Path, store: &str) -> bool {
    matches!(
        super::discovery::answer(directory, store, ANSWER_WAIT),
        Ok(Some(Heard::Gone(_)))
    )
}

/// Whether no call holds host folder `directory`'s discovery turn
/// (`serve.lock`, which a start holds from its `starting` entry to its
/// record, and a mount's short reservation/admission/finalization turn or
/// removal while it runs): one non-blocking try, released at once.
fn unturned(directory: &Path) -> bool {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        let turn = directory.join(layerfs_store::data::project::record::discovery::TURN);
        match std::fs::File::open(turn) {
            Err(error) => error.kind() == std::io::ErrorKind::NotFound,
            Ok(file) => {
                let free = layerfs_home::lock::flock::try_lock(&file, true).unwrap_or(false);
                if free {
                    layerfs_home::lock::flock::unlock(&file);
                }
                free
            }
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = directory;
        false
    }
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
    let turn = directory.join(layerfs_store::data::project::record::discovery::TURN);
    let file = match std::fs::File::open(&turn) {
        Ok(file) => Some(file),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(layerfs_home::reply::outcome::failed(error)),
    };
    let free = (file.as_ref()).map_or(Ok(true), |file| {
        layerfs_home::lock::flock::try_lock(file, true)
    });
    if !free.map_err(layerfs_home::reply::outcome::failed)? {
        return Ok(());
    }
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
        let _lock = super::lock(home, HOST_ENVIRONMENT)?;
        let Some(record) = SandboxRecord::read(home, HOST_ENVIRONMENT)? else {
            return Ok(());
        };
        if record.daemon_of(store).is_none() {
            return Ok(());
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
                super::discovery::forget_records(&json)?;
            }
        }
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
    if let Some(file) = &file {
        layerfs_home::lock::flock::unlock(file);
    }
    forgot
}

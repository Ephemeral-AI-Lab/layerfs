//! The built-in host environment (host mode, H-2): its record
//! `sandbox/host/` is a Sandbox record made on first use by
//! `workspace mount --host` and never removed. Its daemons run as this
//! user on this host and end themselves after an idle period (H-5): one
//! whose process is gone and whose log ends with the daemon's idle marker
//! has ended, not been lost. One whose recorded process is proven gone
//! without that marker was [`lost`]. A daemon gone either way (or one that
//! never recorded) holds its Store and machine no longer once no Workspace
//! record of its Store is left; until then [`left_behind`] names those
//! Workspaces, whose unmount forgets them.
use super::SandboxRecord;
use layerfs_home::names::HOST_ENVIRONMENT;
use std::path::Path;

/// Whether `name` is the built-in host environment's.
pub fn is_host(name: &str) -> bool {
    name == HOST_ENVIRONMENT
}

/// Whether Sandbox `record` (in `home`) holds Store `store`: it records a
/// daemon of it, which is not a host daemon that is gone ([`ended`],
/// [`never_recorded`] or [`lost`]) with no Workspace record of that Store
/// left ([`left_behind`]).
pub fn holds(home: &Path, record: &SandboxRecord, store: &str) -> bool {
    let host = is_host(record.name());
    record.daemon_of(store).is_some()
        && !(host && left_behind(&record.dir(home), store).is_some_and(|kept| kept.is_empty()))
}

/// Whether Sandbox `record` (in `home`) is the host environment with no
/// daemon that [`holds`] its Store: it runs nothing, so it holds its
/// machine no longer. The record itself stays (it is never removed).
pub fn idle(home: &Path, record: &SandboxRecord) -> bool {
    is_host(record.name()) && (record.stores().iter()).all(|store| !holds(home, record, store))
}

/// Whether the host daemon of Store `store` that host folder `directory`'s
/// record names has no record of its own and no start running: no daemon
/// record, no live process its run folder notes (a start killed between its
/// spawn and its record writes `daemon.process` first), and no placement or
/// mount holding the folder's discovery turn (`serve.lock`, which a start
/// holds from its `starting` entry to its record; looked at with one
/// non-blocking try, released at once). Such an entry holds nothing; the
/// next start of that Store reclaims its folder.
pub fn never_recorded(directory: &Path, store: &str) -> bool {
    dead(directory, store) && unturned(directory)
}

/// Whether the host daemon of Store `store` that host folder `directory`
/// records was lost: its record names a process that is proven gone
/// (`LocalProcess::gone`: no process under its id, or one whose start time
/// or boot, read without error, differs; any read that fails proves
/// nothing), its log has no idle marker (it did not [`ended`] itself), the
/// process its run folder notes (`daemon.process`) is proven gone or none
/// is noted, and no placement or mount holds the folder's discovery turn
/// (one non-blocking try, as [`never_recorded`]).
pub fn lost(directory: &Path, store: &str) -> bool {
    proven_lost(directory, store) && unturned(directory)
}

/// [`lost`] without the look at the discovery turn (for a caller that
/// holds it).
fn proven_lost(directory: &Path, store: &str) -> bool {
    crashed(directory, store) && !ended(directory, store) && noted_gone(directory, store)
}

/// The Workspace records of Store `store` in host folder `directory` when
/// the host daemon of that Store it records is gone: it [`ended`] itself,
/// it [`never_recorded`], or it was [`lost`]. `None` while it runs, or
/// nothing proves it gone. Each record left is a Workspace whose daemon is
/// gone, with uncommitted changes possibly left in its overlay: it holds
/// the Store (every in-use check that asks [`holds`] or [`idle`]: `store
/// upgrade`, `move`, `disconnect`, `remove`, `detach`, `backup restore`,
/// `project delete`, `machine update`, `stop`, `remove` and a home move
/// refuse, naming it) until its `workspace unmount` forgets it
/// (`discovery::forget_orphan`, which refuses `Dirty` while its overlay
/// holds changes, unless `--discard`); its Store's next placement refuses
/// too while its overlay holds changes, and forgets it otherwise
/// (`reclaim_daemon`). With none left the daemon holds
/// nothing, and once its Store is free [`forget_held_by_none`] forgets it.
pub fn left_behind(directory: &Path, store: &str) -> Option<Vec<super::WorkspaceRecord>> {
    let gone =
        ended(directory, store) || never_recorded(directory, store) || lost(directory, store);
    if !gone {
        return None;
    }
    of_store(directory, store)
}

/// The Workspace records of Store `store` in Sandbox folder `directory`;
/// `None` when they cannot be read.
fn of_store(directory: &Path, store: &str) -> Option<Vec<super::WorkspaceRecord>> {
    let records = super::discovery::workspaces(directory).ok()?;
    Some(
        (records.into_iter())
            .filter(|(_, workspace)| workspace.store() == Some(store))
            .map(|(_, workspace)| workspace)
            .collect(),
    )
}

/// Whether no call holds host folder `directory`'s discovery turn
/// (`serve.lock`, which a start holds from its `starting` entry to its
/// record, and a mount or removal while it runs): one non-blocking try,
/// released at once.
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

/// Forgets the host environment's daemon of Store `store` once it holds
/// nothing: it ended itself idle, it never recorded and its process is
/// gone, or it was [`lost`], and no Workspace record of its Store is left
/// ([`left_behind`]; a Store call never forgets a Workspace). A lost one is
/// deleted as `reclaim_daemon` deletes a dead daemon: its process group is
/// ended, the mounts under its run folder are detached, and that folder
/// goes. Its entry leaves the record, and its folder `daemon/<store>/`
/// goes from the record folder and from the environment's run folder (its
/// log, setup and overlays; a mount left under it refuses, naming it), so
/// no later call of the host environment reads or lists that Store
/// (`store remove` runs this once the Store is free: a removed Store's
/// daemon entry would otherwise refuse every host mount and read
/// `NoSuchStore`, and its run folder kept it in `sandbox log`). Nothing
/// is done while a start, mount or removal holds the folder's discovery
/// turn (one non-blocking try): that call settles the daemon itself.
/// Taken after the home and Store locks, under the Sandbox lock.
pub fn forget_held_by_none(
    home: &Path,
    store: &str,
) -> Result<(), layerfs_protocol::sdk::SdkRefusal> {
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
    // process's own lock would fail): gone, with no Workspace record left
    let unkept = |directory: &Path| {
        of_store(directory, store).is_some_and(|kept| kept.is_empty())
            && (ended(directory, store) || dead(directory, store) || proven_lost(directory, store))
    };
    let forgot = (|| {
        if !unkept(&directory) {
            return Ok(());
        }
        let lost = proven_lost(&directory, store);
        // a lost daemon is deleted as `reclaim_daemon` deletes one, before
        // the Sandbox lock (its group's end can wait)
        if lost {
            if let Some(value) = super::discovery::daemon_record(&directory, store)? {
                let host = crate::lifecycle::force_remove::local_host(home, HOST_ENVIRONMENT)?;
                super::reopen::recorded_daemon(&host, HOST_ENVIRONMENT, &value)?
                    .stopped()
                    .delete()
                    .map_err(crate::route::daemon::refusal::wire)?;
            }
        }
        let _lock = super::lock(home, HOST_ENVIRONMENT)?;
        let Some(record) = SandboxRecord::read(home, HOST_ENVIRONMENT)? else {
            return Ok(());
        };
        if record.daemon_of(store).is_none() || !unkept(&directory) {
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

/// Whether host folder `directory` has no record of its daemon of Store
/// `store` and no live process its run folder notes for it.
fn dead(directory: &Path, store: &str) -> bool {
    matches!(super::discovery::daemon_record(directory, store), Ok(None))
        && !noted_alive(directory, store)
}

/// Whether host folder `directory`'s record of its daemon of Store `store`
/// names a process that is proven gone (`LocalProcess::gone`). A record
/// that cannot be read, or names no complete identity, is not.
fn crashed(directory: &Path, store: &str) -> bool {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        let Ok(Some(value)) = super::discovery::daemon_record(directory, store) else {
            return false;
        };
        super::reopen::recorded_process(&value).is_ok_and(|process| process.gone())
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = (directory, store);
        false
    }
}

/// Whether the process host folder `directory`'s run folder notes for its
/// daemon of Store `store` (`daemon.process`, written at its spawn) runs;
/// no such note is no process. One that cannot be read counts as none, as
/// [`never_recorded`] always took it ([`noted_gone`] is the strict reading).
fn noted_alive(directory: &Path, store: &str) -> bool {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        let run = super::discovery::started(directory).ok().flatten();
        let run = run.as_ref().and_then(|environment| environment.directory());
        let noted = run.and_then(|run| {
            let folder = Path::new(run).join("daemon").join(store);
            crate::backend::process::instance::orphan::noted(&folder)
        });
        noted.is_some_and(|process| process.alive())
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = (directory, store);
        true
    }
}

/// Whether the process host folder `directory`'s run folder notes for its
/// daemon of Store `store` is proven gone (`LocalProcess::gone`), or no
/// note is there (the environment records no run folder, or the file does
/// not exist). A record or note that cannot be read or parsed proves
/// nothing: false.
fn noted_gone(directory: &Path, store: &str) -> bool {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        let environment = match super::discovery::started(directory) {
            Ok(environment) => environment,
            Err(_) => return false,
        };
        let Some(run) = environment.as_ref().and_then(|e| e.directory()) else {
            return true;
        };
        let folder = Path::new(run).join("daemon").join(store);
        let note = folder.join(crate::backend::process::instance::orphan::PROCESS);
        match std::fs::symlink_metadata(&note) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return true,
            Err(_) => return false,
            Ok(_) => {}
        }
        crate::backend::process::instance::orphan::noted(&folder).is_some_and(|p| p.gone())
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = (directory, store);
        false
    }
}

/// Whether the daemon of Store `store` recorded in host folder `directory`
/// ended itself: its recorded process is gone and its log holds the idle
/// marker ([`IDLE_EXIT_MARKER`]), which a crash never writes. A record
/// that cannot be read, or a process still there, has not.
///
/// [`IDLE_EXIT_MARKER`]: layerfs_protocol::provision::daemon_setup::IDLE_EXIT_MARKER
pub fn ended(directory: &Path, store: &str) -> bool {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        let Ok(Some(value)) = super::discovery::daemon_record(directory, store) else {
            return false;
        };
        let Ok(process) = super::reopen::recorded_process(&value) else {
            return false;
        };
        let log = value
            .directory()
            .map(|dir| Path::new(dir).join(crate::spawn::LOG));
        !process.alive() && log.is_some_and(|log| marked(&log))
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = (directory, store);
        false
    }
}

/// Whether the last 64 KiB of daemon log `log` hold the idle marker on a
/// line of its own.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn marked(log: &Path) -> bool {
    use std::io::{Read, Seek, SeekFrom};
    const WINDOW: u64 = 64 * 1024;
    let read = || -> std::io::Result<Vec<u8>> {
        let mut file = std::fs::File::open(log)?;
        let length = file.metadata()?.len();
        file.seek(SeekFrom::Start(length.saturating_sub(WINDOW)))?;
        let mut bytes = Vec::new();
        file.take(WINDOW).read_to_end(&mut bytes)?;
        Ok(bytes)
    };
    let marker = layerfs_protocol::provision::daemon_setup::IDLE_EXIT_MARKER.as_bytes();
    read().is_ok_and(|bytes| (bytes.split(|b| *b == b'\n')).any(|line| line.trim_ascii() == marker))
}

//! The built-in host environment (host mode, H-2): its record
//! `sandbox/host/` is a Sandbox record made on first use by
//! `workspace mount --host` and never removed. Its daemons run as this
//! user on this host and end themselves after an idle period (H-5): one
//! whose process is gone and whose log ends with the daemon's idle marker
//! has ended, not been lost, and holds its Store no longer.
use super::SandboxRecord;
use layerfs_home::names::HOST_ENVIRONMENT;
use std::path::Path;

/// Whether `name` is the built-in host environment's.
pub fn is_host(name: &str) -> bool {
    name == HOST_ENVIRONMENT
}

/// Whether Sandbox `record` (in `home`) holds Store `store`: it records a
/// daemon of it, which is not a host daemon that [`ended`] itself or that
/// was [`never_recorded`].
pub fn holds(home: &Path, record: &SandboxRecord, store: &str) -> bool {
    let host = is_host(record.name());
    let directory = record.dir(home);
    record.daemon_of(store).is_some()
        && !(host && (ended(&directory, store) || never_recorded(&directory, store)))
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
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        if !dead(directory, store) {
            return false;
        }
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
        let _ = (directory, store);
        false
    }
}

/// Forgets the host environment's daemon of Store `store` once it holds
/// nothing: it ended itself idle, or it never recorded and its process is
/// gone. Its entry leaves the record, and its folder `daemon/<store>/`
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
    let forgot = (|| {
        let _lock = super::lock(home, HOST_ENVIRONMENT)?;
        let Some(record) = SandboxRecord::read(home, HOST_ENVIRONMENT)? else {
            return Ok(());
        };
        if record.daemon_of(store).is_none()
            || !(ended(&directory, store) || dead(&directory, store))
        {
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
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        if !matches!(super::discovery::daemon_record(directory, store), Ok(None)) {
            return false;
        }
        let run = super::discovery::started(directory).ok().flatten();
        let run = run.as_ref().and_then(|environment| environment.directory());
        let noted = run.and_then(|run| {
            let folder = Path::new(run).join("daemon").join(store);
            crate::backend::process::instance::orphan::noted(&folder)
        });
        !noted.is_some_and(|process| process.alive())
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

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
/// daemon of it, which is not a host daemon that [`ended`] itself.
pub fn holds(home: &Path, record: &SandboxRecord, store: &str) -> bool {
    record.daemon_of(store).is_some()
        && !(is_host(record.name()) && ended(&record.dir(home), store))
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

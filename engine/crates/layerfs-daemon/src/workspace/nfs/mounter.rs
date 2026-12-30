//! NFS export names, mount configuration and helper outcomes.

#[cfg(unix)]
pub(super) use super::helper::{mounted_under, Address, Helpers};
#[cfg(not(unix))]
use std::sync::Arc;
use std::{
    io,
    path::{Path, PathBuf},
    time::Duration,
};

/// How long one helper run may take before it is killed and reported.
pub const HELPER_WAIT: Duration = Duration::from_secs(60);
pub const REAP_WAIT: Duration = Duration::from_secs(5);

/// A fresh path for one export: `/` and 128 bits of the operating system's
/// randomness in hexadecimal. This path is what admits a client. The daemon
/// gives it to the helpers and writes it to no log, record, receipt or error.
pub(super) fn export_path() -> io::Result<String> {
    let mut bytes = [0; 16];
    layerfs_os::random::fill(&mut bytes)?;
    Ok(format!("/{:032x}", u128::from_ne_bytes(bytes)))
}

/// One helper command; `{port}`, `{export}` (the export's path, with its
/// leading `/`) and `{dir}` in its words are replaced. A mount helper must
/// mount `127.0.0.1:{export}`: the export refuses every other path.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Helper(pub Vec<String>);
impl Helper {
    /// Splits a configured command line on whitespace.
    pub fn words(line: &str) -> Option<Self> {
        let words: Vec<String> = line.split_whitespace().map(str::to_owned).collect();
        (!words.is_empty()).then_some(Self(words))
    }
    /// Whether this helper can detach lazily: `-l`/`--lazy` (also inside a
    /// combined word such as `-fl`) asks the kernel to drop the mount from the
    /// host's table before its superblock goes. The table then cannot witness
    /// that the client's mount ended, so a vanished entry proves nothing.
    pub fn lazy(&self) -> bool {
        self.0.iter().any(|word| {
            word == "--lazy"
                || (word.starts_with('-') && !word.starts_with("--") && word.contains('l'))
        })
    }
}

pub(super) enum Ran {
    Done,
    /// The helper exited with its own failure status and said `busy`.
    #[cfg(unix)]
    Busy(String),
    /// The helper exited with its own failure status, or never started.
    Failed(String),
    /// The helper ended on a signal it did not exit with: another process's
    /// kill (an OOM kill, an external `kill`) or a crash. Its effects are
    /// failed as for `Failed`, but a child it started (Linux `umount.nfs`)
    /// may outlive it.
    #[cfg(unix)]
    Signaled(String),
    /// Timeout or observation failure after spawn: effects are not known.
    /// The flag says whether the killed helper's exit was then observed: a
    /// helper still running may still be inside the kernel's unmount.
    Interrupted(String, bool),
}
impl Ran {
    /// Whether the helper is known to have ended, so no unmount of its own
    /// is still in progress. On Linux a plain `umount` takes the mount out of
    /// the table before the superblock shuts down (that shutdown flushes
    /// through the export), so only an ended helper lets the table witness
    /// the mount's end.
    pub fn ended(&self) -> bool {
        !matches!(self, Ran::Interrupted(_, false))
    }
    /// Whether the helper answered with its own exit status (busy or failed),
    /// or never started, so nothing it began can still be in the kernel's
    /// unmount and asking for it again cannot overlap it (#1230). A helper
    /// that ended on a signal never counts, nor one killed at its deadline,
    /// reaped or not ([`ended`](Self::ended) may still be true for both).
    pub fn answered(&self) -> bool {
        match self {
            #[cfg(unix)]
            Ran::Busy(_) => true,
            Ran::Failed(_) => true,
            _ => false,
        }
    }

    /// Project the helper diagnostic only after the caller has handled any
    /// distinction it needs between interruption and an observed failure.
    pub fn into_result(self) -> Result<(), String> {
        match self {
            Ran::Done => Ok(()),
            #[cfg(unix)]
            Ran::Busy(detail) | Ran::Signaled(detail) => Err(detail),
            Ran::Failed(detail) | Ran::Interrupted(detail, _) => Err(detail),
        }
    }
}

/// Whether the host's table still lists `directory`: the path as configured,
/// or the same name below the canonical mount home (`/var` and `/tmp` are
/// `/private/var` and `/private/tmp` on macOS, which is what the table
/// prints). Only the home is resolved. Resolving the mount directory itself
/// would look the path up through the mount: against a wedged NFS client that
/// lookup can block with no bound, and it fails (EIO, ETIMEDOUT) exactly while
/// the mount is in trouble, which would read as "not mounted".
pub(super) fn listed(points: &[PathBuf], home: &Path, directory: &Path) -> bool {
    if points.iter().any(|point| point == directory) {
        return true;
    }
    let (Some(name), Ok(real)) = (directory.file_name(), home.canonicalize()) else {
        return false;
    };
    points.iter().any(|point| point == &real.join(name))
}

// The native Windows route never launches these commands. A request on
// the shared host-helper path must fail without starting a child.
#[cfg(not(unix))]
pub(super) struct Address;

#[cfg(not(unix))]
impl Address {
    pub fn of(_server: &layerfs_nfs::Server) -> Self {
        Self
    }
}

#[cfg(not(unix))]
#[derive(Debug)]
pub(super) struct Helpers;

#[cfg(not(unix))]
impl Helpers {
    pub fn new(_helper_wait: Duration, _reap_wait: Duration) -> Arc<Self> {
        Arc::new(Self)
    }

    pub fn reaped(&self) -> Vec<(u32, String)> {
        Vec::new()
    }

    pub fn run(self: &Arc<Self>, _helper: &Helper, _address: &Address, _directory: &str) -> Ran {
        Ran::Failed("Unix mount helpers are unavailable".into())
    }
}

#[cfg(not(unix))]
pub(super) fn mounted_under(_home: &Path, _table: Option<&Path>) -> io::Result<Vec<PathBuf>> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "Unix mount table",
    ))
}

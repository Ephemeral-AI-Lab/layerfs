//! Physical Store, Project and Branch `flock` custody on side files beside a
//! SQLite Store database: zero-payload side names, one nonblocking lock
//! attempt per description, a post-grant `fstat`/`stat` identity fence, and
//! close-only guard drop (`File` close releases the description's lock; this
//! module never calls an unlock operation and never converts S to X in place).
//!
//! Engine owns this primitive rather than reusing the home lock guard because
//! engine cannot depend on control and its guard contract here is close-only
//! with side-file identity custody.

use crate::backend::error::BackendError;
use layerfs_content::object::hex::hex;
use layerfs_history::{BranchId, LayerStackId};
use std::{
    fmt,
    path::{Path, PathBuf},
    sync::Arc,
};

#[cfg(any(target_os = "linux", target_os = "macos"))]
use {
    nix::{
        errno::Errno,
        fcntl::{open, OFlag},
        sys::stat::Mode,
    },
    std::os::unix::{fs::MetadataExt, io::AsRawFd},
};

/// The exact failure of one physical lock acquisition or identity check.
#[derive(Debug)]
pub enum LifetimeError {
    /// Another open file description holds a conflicting lock now.
    Busy,
    /// A lock side name or path failed its identity/type check before SQL.
    Conflict(&'static str),
    /// A physical precondition (single-link regular file, writable lock sidecar) is absent.
    Unsupported(&'static str),
    /// The filesystem refused a lock sidecar syscall.
    Io(std::io::Error),
}

impl fmt::Display for LifetimeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Busy => f.write_str("the Store or scope lock is held"),
            Self::Conflict(w) => write!(f, "store lock conflict: {w}"),
            Self::Unsupported(w) => write!(f, "store lock unsupported: {w}"),
            Self::Io(e) => write!(f, "store lock I/O: {e}"),
        }
    }
}

impl std::error::Error for LifetimeError {}

impl From<LifetimeError> for BackendError {
    fn from(error: LifetimeError) -> Self {
        match error {
            LifetimeError::Busy => Self::Busy,
            LifetimeError::Conflict(why) => Self::Conflict(why),
            LifetimeError::Unsupported(why) => Self::Unsupported(why),
            LifetimeError::Io(_) => Self::Integrity,
        }
    }
}

impl From<LifetimeError> for layerfs_storage::port::PersistenceError {
    fn from(error: LifetimeError) -> Self {
        BackendError::from(error).into()
    }
}

impl From<LifetimeError> for layerfs_history::error::HistoryError {
    fn from(error: LifetimeError) -> Self {
        BackendError::from(error).into()
    }
}

/// One held lock side file. Dropping it closes only its owned `File`
/// description: no unlock syscall, SQL, unlink, or callback runs in drop.
/// Cloning an `Arc<Lifetime>` shares one description inside one logical
/// owner; independent acquisitions always open independent descriptions.
#[derive(Debug)]
pub struct Lifetime {
    lock_path: PathBuf,
    file: std::fs::File,
}

impl Lifetime {
    /// Acquires Store shared custody (`LOCK_SH`) nonblockingly on `<db>.lock`.
    /// A database that exists must be a single-link regular file (`nlink == 1`).
    pub fn store_shared(db: &Path) -> Result<Arc<Self>, LifetimeError> {
        Self::store(db, false)
    }

    /// Acquires Store exclusive custody (`LOCK_EX`) nonblockingly on `<db>.lock`.
    /// Never converts an S lock in place: always a fresh description.
    pub fn store_exclusive(db: &Path) -> Result<Arc<Self>, LifetimeError> {
        Self::store(db, true)
    }

    /// Acquires Store X for final directory removal/drain on `db`'s canonical
    /// side file (`base_path`): a live symlink `db` resolves to its target's side
    /// file (the one `Session` S/X and `side_shared` lock), while an absent `db`
    /// or dangling symlink keeps canonical parent + file name. Never runs
    /// `check_database`, so a hard-linked (`nlink > 1`) leftover drains cleanly.
    pub fn removal_exclusive(db: &Path) -> Result<Arc<Self>, LifetimeError> {
        open_lock(append(&base_path(db)?, ".lock"), true).map(Arc::new)
    }

    /// Store S on the canonical side file of `db` for raw read-only side queries
    /// (`read_heads`) on linked copies: does not apply `check_database` link-count
    /// refusal, while Session openers and `store_shared` keep `check_database`.
    /// Refuses an unresolvable `db` (absent or dangling symlink `metadata` NotFound)
    /// before `open_lock` so no stray `.lock` file is created.
    #[doc(hidden)]
    pub fn side_shared(db: &Path) -> Result<Arc<Self>, LifetimeError> {
        std::fs::metadata(db).map_err(LifetimeError::Io)?;
        open_lock(append(&base_path(db)?, ".lock"), false).map(Arc::new)
    }

    /// Store S with `check_database` for read/diagnostic probes of an existing
    /// Store; refuses an absent `db` before `open_lock` (no stray `.lock` file).
    pub(crate) fn existing_store_shared(db: &Path) -> Result<Arc<Self>, LifetimeError> {
        std::fs::symlink_metadata(db).map_err(LifetimeError::Io)?;
        Self::store_shared(db)
    }

    fn store(db: &Path, exclusive: bool) -> Result<Arc<Self>, LifetimeError> {
        if std::fs::symlink_metadata(db).is_ok() {
            Self::check_database(db)?;
        }
        open_lock(append(&base_path(db)?, ".lock"), exclusive).map(Arc::new)
    }

    /// Requires `db` to be a regular file with exactly one hard link. Checked
    /// once per acquisition/open; `FileIdentity` stays `(dev, ino)` only.
    pub fn check_database(db: &Path) -> Result<(), LifetimeError> {
        let meta = std::fs::metadata(db).map_err(LifetimeError::Io)?;
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let ok = meta.is_file() && meta.nlink() == 1;
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        let ok = meta.is_file();
        if !ok {
            let err = LifetimeError::Unsupported("Store path is not a single-link regular file");
            return Err(err);
        }
        Ok(())
    }

    /// Acquires a Project side-file lock (`<db>.project-<hex>.lock`) under this
    /// Store's canonical namespace. `id` must be a 17-byte LayerStack id with
    /// tag `0x31`; a wrong tag or width is refused before a name is built.
    pub fn project(&self, id: &[u8], shared: bool) -> Result<Lifetime, LifetimeError> {
        LayerStackId::from_slice(id).map_err(|_| LifetimeError::Conflict("project lock id"))?;
        self.child("project", id, shared)
    }

    /// Acquires a Branch side-file lock (`<db>.branch-<hex>.lock`) under this
    /// Store's canonical namespace. `id` must be a 17-byte Branch id with tag
    /// `0x11`; a wrong tag or width is refused before a name is built.
    pub fn branch(&self, id: &[u8], shared: bool) -> Result<Lifetime, LifetimeError> {
        BranchId::from_slice(id).map_err(|_| LifetimeError::Conflict("branch lock id"))?;
        self.child("branch", id, shared)
    }

    fn child(&self, label: &str, id: &[u8], shared: bool) -> Result<Lifetime, LifetimeError> {
        let lp = &self.lock_path;
        let err = LifetimeError::Conflict("lock side file name is not canonical");
        let name = lp
            .file_name()
            .and_then(|n| n.to_str()?.strip_suffix(".lock"))
            .ok_or(err)?;
        let lock_path = lp.with_file_name(format!("{name}.{label}-{}.lock", hex(id)));
        open_lock(lock_path, !shared)
    }

    /// Verifies this held lock's description still names its side-file path
    /// (`fstat` equals a fresh no-follow `stat`), before borrowed use.
    pub fn check_current(&self) -> Result<(), LifetimeError> {
        same_inode(&self.file, &self.lock_path)
    }

    /// Verifies this lock belongs to `db`'s canonical lock side file and still
    /// holds that side file's inode.
    pub fn check_for(&self, db: &Path) -> Result<(), LifetimeError> {
        if self.lock_path != append(&base_path(db)?, ".lock") {
            let err = LifetimeError::Conflict("borrowed Store lock names another database");
            return Err(err);
        }
        self.check_current()
    }

    /// Under covering Store X, unlinks only exact `<db>.project-<34 hex>.lock`
    /// (`31` tag) and `<db>.branch-<34 hex>.lock` (`11` tag) regular-file
    /// entries; every other name, type, or symlink is left untouched.
    /// Returns how many child lock entries were unlinked.
    pub fn reclaim_scoped(db: &Path) -> Result<u64, LifetimeError> {
        let base = base_path(db)?;
        let conflict = LifetimeError::Conflict;
        let dir = base.parent().ok_or(conflict("Store path has no parent"))?;
        let name = base
            .file_name()
            .ok_or(conflict("Store path has no file name"))?
            .to_str()
            .ok_or(conflict("Store file name is not UTF-8"))?;
        let p_prefix = format!("{name}.project-");
        let b_prefix = format!("{name}.branch-");
        let mut removed = 0u64;
        for entry in std::fs::read_dir(dir).map_err(LifetimeError::Io)? {
            let entry = entry.map_err(LifetimeError::Io)?;
            let file_name = entry.file_name();
            let Some(text) = file_name.to_str() else {
                continue;
            };
            let exact = [(p_prefix.as_str(), "31"), (b_prefix.as_str(), "11")]
                .into_iter()
                .any(|(prefix, tag)| {
                    text.strip_prefix(prefix)
                        .and_then(|rest| rest.strip_suffix(".lock"))
                        .is_some_and(|body| valid_tag_hex(body, tag))
                });
            if exact && entry.file_type().map_err(LifetimeError::Io)?.is_file() {
                std::fs::remove_file(entry.path()).map_err(LifetimeError::Io)?;
                removed += 1;
            }
        }
        Ok(removed)
    }
}

fn valid_tag_hex(body: &str, tag: &str) -> bool {
    let hex_body = body.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    body.len() == 34 && body.starts_with(tag) && hex_body
}

fn append(base: &Path, suffix: &str) -> PathBuf {
    let mut name = base.as_os_str().to_os_string();
    name.push(suffix);
    PathBuf::from(name)
}

fn base_path(db: &Path) -> Result<PathBuf, LifetimeError> {
    match std::fs::canonicalize(db) {
        Ok(real) => return Ok(real),
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(LifetimeError::Io(e)),
        Err(_) => {}
    }
    let parent = db
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let real_parent = std::fs::canonicalize(parent).map_err(LifetimeError::Io)?;
    let err = LifetimeError::Conflict("Store path has no file name");
    let name = db.file_name().ok_or(err)?;
    Ok(real_parent.join(name))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn same_inode(file: &std::fs::File, path: &Path) -> Result<(), LifetimeError> {
    let held = file
        .metadata()
        .map_err(|_| LifetimeError::Conflict("lock side file fstat failed"))?;
    let named = std::fs::symlink_metadata(path)
        .map_err(|_| LifetimeError::Conflict("lock side file missing after lock attempt"))?;
    if !held.is_file() || !named.is_file() || held.dev() != named.dev() || held.ino() != named.ino()
    {
        let err = LifetimeError::Conflict("lock side file identity changed after the lock attempt");
        return Err(err);
    }
    Ok(())
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn same_inode(_file: &std::fs::File, _path: &Path) -> Result<(), LifetimeError> {
    Err(LifetimeError::Unsupported("platform file locks"))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[allow(deprecated)] // nix's `Flock` unlocks and panics in Drop; close-only needs the free call.
fn try_flock(fd: std::os::fd::RawFd, exclusive: bool) -> nix::Result<()> {
    use nix::fcntl::flock as lock_side_fd;
    let arg = if exclusive {
        nix::fcntl::FlockArg::LockExclusiveNonblock
    } else {
        nix::fcntl::FlockArg::LockSharedNonblock
    };
    lock_side_fd(fd, arg)
}

fn open_lock(lock_path: PathBuf, exclusive: bool) -> Result<Lifetime, LifetimeError> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        let flags = OFlag::O_RDONLY
            | OFlag::O_CLOEXEC
            | OFlag::O_NOFOLLOW
            | OFlag::O_NONBLOCK
            | OFlag::O_CREAT;
        let open_err = |errno| match errno {
            Errno::EROFS => {
                LifetimeError::Unsupported("the Store lock sidecar is absent on read-only media")
            }
            Errno::ELOOP => LifetimeError::Conflict("lock side file is a symbolic link"),
            other => LifetimeError::Io(std::io::Error::from(other)),
        };
        let fd = open(&lock_path, flags, Mode::from_bits_truncate(0o600)).map_err(open_err)?;
        let file = std::fs::File::from(fd);
        try_flock(file.as_raw_fd(), exclusive).map_err(|errno| {
            if errno == Errno::EWOULDBLOCK {
                LifetimeError::Busy
            } else {
                LifetimeError::Io(std::io::Error::from(errno))
            }
        })?;
        same_inode(&file, &lock_path)?;
        Ok(Lifetime { lock_path, file })
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = (lock_path, exclusive);
        Err(LifetimeError::Unsupported("platform file locks"))
    }
}

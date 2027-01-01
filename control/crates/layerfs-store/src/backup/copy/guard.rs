//! File identity and SQLite sidecar checks shared by download and publication.
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// WAL mode uses the first two names. A leftover rollback journal can
/// also change a database on first open. Never adopt any of the three.
pub(crate) const SIDECARS: [&str; 3] = ["-wal", "-shm", "-journal"];

#[derive(PartialEq)]
pub(crate) struct Verified {
    pub(crate) identity: (u64, u64),
    bytes: u64,
    changed: (i64, i64),
}

impl Verified {
    pub(crate) fn new(meta: fs::Metadata) -> Result<Self, layerfs_protocol::sdk::SdkRefusal> {
        use std::os::unix::fs::MetadataExt;
        if !meta.is_file() {
            return Err(layerfs_home::reply::outcome::refused(
                "Conflict",
                "the staged Store is not a regular file",
            ));
        }
        Ok(Self {
            bytes: meta.len(),
            changed: (meta.ctime(), meta.ctime_nsec()),
            identity: (meta.dev(), meta.ino()),
        })
    }
}

pub(crate) fn sidecar(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

pub(crate) fn exists(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

/// Refuses when the local Store `target` is open. Every opener (a daemon,
/// so every mounted Workspace, and an SDK process or worker) holds SQLite's
/// sidecars while it has the Store open.
pub(crate) fn refuse_open(target: &Path) -> Result<(), String> {
    for suffix in SIDECARS {
        if exists(&sidecar(target, suffix)).map_err(|e| e.to_string())? {
            return Err(format!(
                "the local Store {} is open (its {suffix} exists): a daemon, a mounted \
                 Workspace or an SDK or worker process holds it; stop them first (the macOS \
                 worker closes a Store after a quiet minute) and pull again",
                target.display()
            ));
        }
    }
    Ok(())
}

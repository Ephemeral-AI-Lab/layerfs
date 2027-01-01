//! Kind-neutral final Store directory drain and lock refusals shared by the
//! sqlite and PostgreSQL local removal paths without importing one another.

use layerfs_home::reply::outcome::{failed, refused};
use layerfs_persistence::{Lifetime, LifetimeError};
use layerfs_protocol::sdk::SdkRefusal;
use std::{ffi::OsStr, path::Path};

pub(crate) fn lock_refusal(error: LifetimeError) -> SdkRefusal {
    match &error {
        LifetimeError::Busy => refused("Busy", error.to_string()),
        LifetimeError::Unsupported(why) => refused("Unsupported", *why),
        LifetimeError::Conflict(why) => refused("Conflict", *why),
        LifetimeError::Io(_) => failed(error.to_string()),
    }
}

fn is_lock_name(name: &OsStr) -> bool {
    name.as_encoded_bytes().ends_with(b".lock")
}

/// Ordered final drain under caller-held Store X of a real Store directory:
/// database, sidecars and ordinary members (including `.lock`-named
/// subdirectories) first, then `record`, then non-directory lock side files,
/// then `<db>.lock`, then immediate `rmdir`. Requires a real directory:
/// `dir` must pass no-follow `symlink_metadata` `is_dir` (as on `main`), so a
/// symlink or other non-directory returns `expected Store directory` without
/// unlinking or following it. Nothing at `dir` is deleted after `rmdir`.
pub(crate) fn empty_record_last(dir: &Path, record: &Path) -> std::io::Result<()> {
    if !std::fs::symlink_metadata(dir)?.is_dir() {
        return Err(std::io::Error::other("expected Store directory"));
    }
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        if entry.path() == record {
            continue;
        }
        match entry.file_type()?.is_dir() {
            true => std::fs::remove_dir_all(entry.path())?,
            false if is_lock_name(&entry.file_name()) => continue,
            false => std::fs::remove_file(entry.path())?,
        }
    }
    remove_one(record)?;
    remove_locks_and_rmdir(dir)
}

/// Removes remaining non-directory `.lock` side files except
/// `store.sqlite.lock` under covering Store X, then `store.sqlite.lock`,
/// then immediate `rmdir`. `.lock`-named subdirectories and non-lock entries
/// make `rmdir` fail `ENOTEMPTY` with nothing further deleted.
pub(crate) fn remove_locks_and_rmdir(dir: &Path) -> std::io::Result<()> {
    let store_lock = dir.join("store.sqlite.lock");
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let is_dir = entry.file_type()?.is_dir();
        if is_lock_name(&entry.file_name()) && !is_dir && entry.path() != store_lock {
            remove_one(&entry.path())?;
        }
    }
    remove_one(&store_lock)?;
    std::fs::remove_dir(dir)
}

pub(crate) fn remove_one(path: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(path) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

/// Unlinks `<file>.lock` before installing `file` at a fresh name, under X.
pub(crate) fn remove_lock_sidecar(file: &Path) -> std::io::Result<()> {
    let mut name = file.as_os_str().to_owned();
    name.push(".lock");
    remove_one(Path::new(&name))
}

/// Store X for deleting `db`'s directory; never checks `db`'s link count or type.
pub(crate) fn removal_x_guard(db: &Path) -> Result<std::sync::Arc<Lifetime>, SdkRefusal> {
    Lifetime::removal_exclusive(db).map_err(lock_refusal)
}

pub(crate) fn store_x_guard(db: &Path) -> Result<std::sync::Arc<Lifetime>, SdkRefusal> {
    Lifetime::store_exclusive(db).map_err(lock_refusal)
}

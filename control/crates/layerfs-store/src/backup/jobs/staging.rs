//! A restore's own download folder under the home's `store/`, and the
//! sweep that removes the ones whose restore ended.
use crate::backup::copy as remote;
use layerfs_home::disk;
use layerfs_home::lock::flock::{try_lock, unlock};
use layerfs_home::reply::outcome::{failed, refused};
use layerfs_protocol::sdk::hex;
use layerfs_protocol::sdk::SdkRefusal;
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::atomic::AtomicBool;

type Result<T> = std::result::Result<T, SdkRefusal>;

/// A restore's own download folder, `store/.restore-<random>/` (hidden from
/// the Store names, and on the home's filesystem so the install is one
/// rename); removed with whatever it still holds when the restore ends.
/// The restore holds an `flock` on the folder's `lock` file throughout, so
/// the lock says whether a restore runs ([`downloading`]), and a folder
/// whose lock can be taken belongs to a restore that ended without removing
/// it (killed): the next restore removes it. Its [`STORE_NAME`] file,
/// written once the lock is held, names the Store it restores.
pub(super) struct Staging {
    pub(super) dir: std::path::PathBuf,
    lock: File,
    pub(super) preserve: bool,
}

/// The file of a restore folder that names the Store it restores, so
/// `store.remove` counts only its own Store's folders ([`sweep_of`]). A
/// folder is emptied before its name and lock go ([`remove_folder`]), so
/// what is left of one still names its Store.
const STORE_NAME: &str = "store-name";

impl Staging {
    pub(super) fn make(home: &Path, store: &str, stop: Option<&AtomicBool>) -> Result<Self> {
        let random = layerfs_home::record::token::random()?;
        let parent = home.join("store");
        let dir = parent.join(format!(".restore-{}", hex(&random[..12])));
        // a home moved since this call began (`home.move` saw no restore
        // yet) is refused here, before and again under the home lock, rather
        // than remade at the old path with a download in it
        let moved = || {
            refused(
                "Failed",
                format!("{} is no longer a LayerFS home; it moved", home.display()),
            )
        };
        if !home.join("layerfs.json").is_file() {
            return Err(moved());
        }
        // under the home lock no folder is between its creation and its lock
        let _lock = layerfs_home::lock::home::take_stoppable(home, stop)?;
        if !home.join("layerfs.json").is_file() {
            return Err(moved());
        }
        sweep(&parent);
        disk::private_dir(&dir)?;
        let lock = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(dir.join("lock"))
            .map_err(failed)?;
        if !try_lock(&lock, true).map_err(failed)? {
            return Err(failed("a new restore folder's lock is held"));
        }
        // a failure drops the lock: the next sweep removes the folder
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(dir.join(STORE_NAME))
            .and_then(|mut file| file.write_all(store.as_bytes()))
            .map_err(failed)?;
        Ok(Self {
            dir,
            lock,
            preserve: false,
        })
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        if !self.preserve {
            let _ = remove_folder(&self.dir);
        }
        unlock(&self.lock);
    }
}

/// The folder a restore is downloading into, when one is. A restore into a
/// new Store holds no lease and writes no record before its install: its
/// folder's lock, held from the folder's making to the restore's end, is
/// what says it runs. `home.move` asks under the home lock, which a restore
/// takes to make its folder and again to install, so a move that finds
/// none meets no folder appearing under it.
pub fn downloading(home: &Path) -> Result<Option<std::path::PathBuf>> {
    for dir in folders(&home.join("store")) {
        if let Ok(lock) = lock_of(&dir) {
            if !free(&dir, &lock)? {
                return Ok(Some(dir));
            }
        }
    }
    Ok(None)
}

/// Removes the restore folders under `parent` (a home's `store/`) whose
/// restore has ended: their lock can be taken. Also removes any orphan hard
/// link left when a new-Store restore was killed between `hard_link` and
/// `record.write`. A folder without a lock file is left alone. The lock is
/// held from the probe until the folder and its orphan links are gone, so a
/// restore that starts meanwhile cannot have its folder swept out from under
/// it; [`free`] only probes, for [`downloading`], where nothing is removed.
/// Each folder removed or not is a line of the home's `sweep.jsonl` (S4);
/// answers how many ended folders are still there (F6).
pub(crate) fn sweep(parent: &Path) -> usize {
    sweep_counting(parent, None)
}

/// Sweep only folders naming this Store. An interrupted restore writes the
/// name under the home lock before downloading and removes it after the
/// bytes. Legacy lock-only folders can be swept without claiming any bytes.
/// A missing name with payload is never evidence that this Store owns it.
pub(crate) fn sweep_of(parent: &Path, store: &str) -> usize {
    sweep_counting(parent, Some(store))
}

/// The Store restore folder `dir` names, when its [`STORE_NAME`] reads.
fn named(dir: &Path) -> std::io::Result<String> {
    let mut name = String::new();
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(dir.join(STORE_NAME))
        .and_then(|mut file| file.read_to_string(&mut name))?;
    Ok(name)
}

/// Remove ended folders selected under the home lock, counting failures.
fn sweep_counting(parent: &Path, store: Option<&str>) -> usize {
    let home = parent.parent().unwrap_or(parent);
    let mut left = 0;
    for dir in folders(parent) {
        let counted = match store {
            None => true,
            Some(store) => match named(&dir) {
                Ok(name) if name == store => true,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
                _ => continue,
            },
        };
        let lock = match lock_of(&dir) {
            Ok(lock) => lock,
            Err(error) => {
                // Drop removes the name before unlinking the lock. A folder
                // still naming its Store may contain bytes we cannot sweep.
                if counted && named(&dir).is_ok() {
                    left += 1;
                    disk::log_swept(home, "restore_staging", &dir, &Err(error.to_string()));
                }
                continue;
            }
        };
        let removed = match try_lock(&lock, true) {
            Ok(false) => continue,
            Ok(true) => {
                // A nameless folder cannot block any Store. Only remove
                // a lock-only shell, and check that under its lock.
                if !counted
                    && !std::fs::read_dir(&dir).is_ok_and(|mut entries| {
                        entries.all(|entry| entry.is_ok_and(|e| e.file_name() == "lock"))
                    })
                {
                    unlock(&lock);
                    continue;
                }
                let removed =
                    sweep_orphan_link(home, parent, &dir).and_then(|()| remove_folder(&dir));
                unlock(&lock);
                removed
            }
            Err(error) => Err(error.to_string()),
        };
        left += usize::from(counted && removed.is_err());
        disk::log_swept(home, "restore_staging", &dir, &removed.map(|()| None));
    }
    left
}

/// Removes restore folder `dir`: what it holds first, then its
/// [`STORE_NAME`] and its lock, then the folder, so one that cannot be
/// emptied still names its Store and keeps the lock a sweep takes. A
/// path already gone (the restore's own end removed it meanwhile) counts
/// as removed.
fn remove_folder(dir: &Path) -> std::result::Result<(), String> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) => return gone(dir, Err(error)),
    };
    for entry in entries {
        let entry = entry.map_err(|error| format!("{}: {error}", dir.display()))?;
        let name = entry.file_name();
        if name == STORE_NAME || name == "lock" {
            continue;
        }
        let path = entry.path();
        let removed = match entry.file_type() {
            Ok(kind) if kind.is_dir() => std::fs::remove_dir_all(&path),
            _ => std::fs::remove_file(&path),
        };
        gone(&path, removed)?;
    }
    for last in [STORE_NAME, "lock"] {
        let path = dir.join(last);
        gone(&path, std::fs::remove_file(&path))?;
    }
    gone(dir, std::fs::remove_dir(dir))
}

/// The removal of `path`: done, or already done (not found).
fn gone(path: &Path, removed: std::io::Result<()>) -> std::result::Result<(), String> {
    match removed {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            Err(format!("{}: {error}", path.display()))
        }
        _ => Ok(()),
    }
}

/// The restore folders under `store/`, by their `.restore-` name.
fn folders(parent: &Path) -> Vec<std::path::PathBuf> {
    let Ok(entries) = std::fs::read_dir(parent) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter(|entry| {
            entry.file_name().to_string_lossy().starts_with(".restore-")
                && entry.file_type().is_ok_and(|kind| kind.is_dir())
        })
        .map(|entry| entry.path())
        .collect()
}

/// Open the restore folder's lock without following a substituted link.
fn lock_of(dir: &Path) -> std::io::Result<File> {
    OpenOptions::new()
        .write(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(dir.join("lock"))
}

/// Whether the lock of restore folder `dir` can be taken, so no restore
/// holds it; a lock that can be taken is released again. Only for callers
/// that remove nothing, such as [`downloading`]; [`sweep`] takes the lock
/// itself and holds it until the folder is gone.
fn free(dir: &Path, lock: &File) -> Result<bool> {
    match try_lock(lock, true) {
        Ok(taken) => {
            if taken {
                unlock(lock);
            }
            Ok(taken)
        }
        Err(error) => Err(failed(format!("{}: {error}", dir.join("lock").display()))),
    }
}

/// The Store file a killed new-Store restore linked from `dir` into a
/// Store folder that never got its record: once the link proves the folder
/// that restore's, the project records it wrote before the Store record
/// (B10) go first, then the link, then the folder, so a sweep that stops
/// between them proves the folder again next time and no later
/// `store.create` takes the records over. A project folder or link that
/// cannot be removed is the answer; a folder that stays (not empty) is a
/// line of `sweep.jsonl`.
fn sweep_orphan_link(home: &Path, parent: &Path, dir: &Path) -> std::result::Result<(), String> {
    use std::os::unix::fs::MetadataExt;
    let staged = dir.join(remote::STORE_FILE);
    let staged_meta = match std::fs::symlink_metadata(&staged) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.to_string()),
    };
    if !staged_meta.is_file() || staged_meta.nlink() <= 1 {
        return Ok(());
    }
    // Keep the inode witness until the destination can be checked.
    let name = named(dir).map_err(|error| format!("{STORE_NAME}: {error}"))?;
    layerfs_home::names::StoreName::parse(&name).map_err(|error| error.message)?;
    let store_dir = parent.join(&name);
    match std::fs::symlink_metadata(&store_dir) {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => return Err(format!("{} is not a Store directory", store_dir.display())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(format!("{}: {error}", store_dir.display())),
    }
    match std::fs::symlink_metadata(store_dir.join("record.json")) {
        // A blocked or unreadable record proves neither publication nor
        // abandonment. Preserve both links until a later sweep can tell.
        Ok(meta) if meta.is_file() => {
            return crate::admin::record::store::StoreRecord::of(home, &name)
                .and_then(|record| record.kind())
                .map(drop)
                .map_err(|error| error.message);
        }
        Ok(_) => return Err(format!("{name} has an invalid Store record")),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.to_string()),
    }
    let dest = store_dir.join(remote::STORE_FILE);
    let dest_meta = match std::fs::symlink_metadata(&dest) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.to_string()),
    };
    if dest_meta.dev() != staged_meta.dev() || dest_meta.ino() != staged_meta.ino() {
        return Ok(());
    }
    let projects = store_dir.join("project");
    match std::fs::remove_dir_all(&projects) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(format!("{}: {error}", projects.display())),
    }
    let _store_x = crate::backend::drain::removal_x_guard(&dest).map_err(|e| e.message)?;
    std::fs::remove_file(&dest).map_err(|e| format!("{}: {e}", dest.display()))?;
    if let Err(error) = crate::backend::drain::remove_locks_and_rmdir(&store_dir) {
        disk::log_swept(home, "restore_staging", &store_dir, &Err(error.to_string()));
    }
    Ok(())
}

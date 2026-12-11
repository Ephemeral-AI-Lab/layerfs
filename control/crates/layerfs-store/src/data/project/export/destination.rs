//! The destination on the caller's host: checked before any effect, and
//! the hidden sibling staging folder that becomes it by one rename.
use crate::admin::record::store::StoreRecord;
use crate::data::project::init::staged;
use layerfs_home::disk::{self, paths};
use layerfs_home::json;
use layerfs_home::lock::flock;
use layerfs_home::record::process;
use layerfs_home::reply::outcome::{failed, refused};
use layerfs_protocol::sdk::{hex, SdkRefusal, SdkValue};
use std::ffi::OsStr;
use std::fs::{self, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};

type Result<T> = std::result::Result<T, SdkRefusal>;

/// Checks `destination` on the caller's host before reaching the Store or
/// creating any staging directory.
pub(super) fn check_destination(home: &Path, text: &str) -> Result<PathBuf> {
    let dest = PathBuf::from(text);
    if !dest.is_absolute() {
        return Err(refused(
            "InvalidInput",
            "the destination must be an absolute path",
        ));
    }
    if dest
        .components()
        .any(|c| matches!(c, Component::ParentDir | Component::CurDir))
    {
        return Err(refused(
            "InvalidInput",
            format!(
                "destination {} must not contain `.` or `..` components",
                dest.display()
            ),
        ));
    }
    let Some(parent) = dest.parent() else {
        return Err(refused(
            "InvalidInput",
            format!(
                "destination {} must name a directory path with a parent",
                dest.display()
            ),
        ));
    };
    if dest.file_name().is_none() {
        return Err(refused(
            "InvalidInput",
            format!(
                "destination {} must name a directory, not the filesystem root",
                dest.display()
            ),
        ));
    }
    if overlaps_home(home, &dest, parent) {
        return Err(refused(
            "InvalidInput",
            format!(
                "destination {} is inside the Store home ({})",
                dest.display(),
                home.display()
            ),
        ));
    }
    check_destination_state(&dest, parent)?;
    Ok(dest)
}

fn overlaps_home(home: &Path, dest: &Path, parent: &Path) -> bool {
    if dest.starts_with(home) || home.starts_with(dest) {
        return true;
    }
    let Ok(canon_home) = fs::canonicalize(home) else {
        return false;
    };
    if let Ok(canon_parent) = fs::canonicalize(parent) {
        if let Some(name) = dest.file_name() {
            let resolved = canon_parent.join(name);
            if resolved.starts_with(&canon_home) || canon_home.starts_with(&resolved) {
                return true;
            }
        }
    }
    false
}

/// A file or symlink export places one entry as `dest`: it must be absent
/// (an empty folder is refused, as a rename would not put a file there).
pub(super) fn check_entry_destination(dest: &Path) -> Result<()> {
    match fs::symlink_metadata(dest) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(failed(e)),
        Ok(_) => Err(refused(
            "Exists",
            format!(
                "destination {} exists: exporting a file or symlink needs an absent destination",
                dest.display()
            ),
        )),
    }
}

/// Verifies that `dest` is either absent (with an existing real parent
/// directory) or an existing empty real directory (not a symlink or file).
pub(super) fn check_destination_state(dest: &Path, parent: &Path) -> Result<()> {
    match fs::symlink_metadata(dest) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(refused(
                    "Exists",
                    format!(
                        "destination {} already exists and is not a directory",
                        dest.display()
                    ),
                ));
            }
            let mut entries = fs::read_dir(dest)
                .map_err(|e| refused("Failed", format!("{}: {e}", dest.display())))?;
            if entries.next().transpose().map_err(failed)?.is_some() {
                return Err(refused(
                    "NotEmpty",
                    format!("destination {} is not empty", dest.display()),
                ));
            }
            check_parent_is_real_dir(parent)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => check_parent_is_real_dir(parent),
        Err(e) => Err(refused("Failed", format!("{}: {e}", dest.display()))),
    }
}

fn check_parent_is_real_dir(parent: &Path) -> Result<()> {
    let meta = match fs::metadata(parent) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(refused(
                "NotFound",
                format!(
                    "destination parent directory {} does not exist",
                    parent.display()
                ),
            ))
        }
        Err(e) => return Err(refused("Failed", format!("{}: {e}", parent.display()))),
    };
    if !meta.is_dir() {
        return Err(refused(
            "NotDirectory",
            format!("destination parent {} is not a directory", parent.display()),
        ));
    }
    // refuse intermediate symlinks when all ancestor components are under a
    // non-system path or if the immediate parent itself is a symlink when
    // destination already exists; note `/var` -> `/private/var` on macOS is a
    // system root symlink, so we only check `metadata(parent).is_dir()` above.
    Ok(())
}

const EXPORT_STAGING_DIR: &str = "export-staging";
const STAGING_PREFIX: &str = ".layerfs-export-";

/// Store identity that owns an export's staging directory.
#[derive(Clone, Copy)]
pub(super) struct StagingOwner<'a> {
    pub(super) home: &'a Path,
    pub(super) store: &'a str,
    pub(super) binding: Option<&'a [u8]>,
}

/// Hidden sibling staging directory `<parent>/.layerfs-export-<id>` that
/// cleans itself up (including `0o555` subdirectories) unless committed, and
/// tracks ownership under `store/<store>/export-staging/<id>.json` so a killed
/// export can be swept safely without touching concurrent or unrelated folders.
/// The tracking file is created and locked under the exports folder's lock,
/// which a sweep takes before it touches a `.tmp-<id>`; the folder is never
/// removed, so a concurrent export never loses it (A5).
pub(super) struct StagingGuard {
    staging: PathBuf,
    record_path: Option<PathBuf>,
    lock_file: Option<fs::File>,
    committed: bool,
}

impl StagingGuard {
    pub(super) fn create(owner: StagingOwner<'_>, dest: &Path) -> Result<Self> {
        let parent = dest
            .parent()
            .ok_or_else(|| refused("InvalidInput", "destination has no parent"))?;
        let random = layerfs_home::record::token::random()?;
        let id = hex(&random[..8]);
        let staging = parent.join(format!("{STAGING_PREFIX}{id}"));

        let exports_dir = paths::store_dir(owner.home, owner.store).join(EXPORT_STAGING_DIR);
        disk::private_dir(&exports_dir)?;
        #[cfg(feature = "store-fault")]
        crate::admin::fault::export_race(crate::admin::fault::ExportRace::FolderReady);
        // the folder's lock keeps a sweep off the new tracking file from its
        // creation until it is locked: no window where a sweep can take it
        let folder = open_folder(&exports_dir).map_err(failed)?;
        flock::lock(&folder).map_err(failed)?;
        let tmp_path = exports_dir.join(format!(".tmp-{id}"));
        let record_path = exports_dir.join(format!("{id}.json"));

        let created = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&tmp_path);
        #[cfg(feature = "store-fault")]
        crate::admin::fault::export_race(crate::admin::fault::ExportRace::TmpCreated);
        let locked = match &created {
            Ok(file) => flock::try_lock(file, true),
            Err(_) => Ok(false),
        };
        flock::unlock(&folder);
        let lock_file = created.map_err(failed)?;
        let locked = match locked {
            Ok(locked) => locked,
            Err(e) => {
                let _ = fs::remove_file(&tmp_path);
                return Err(failed(e));
            }
        };
        if !locked {
            let _ = fs::remove_file(&tmp_path);
            return Err(failed("new export staging lock is held"));
        }

        let staging_text = staging
            .to_str()
            .ok_or_else(|| {
                let _ = fs::remove_file(&tmp_path);
                flock::unlock(&lock_file);
                refused("InvalidInput", "staging path is not valid UTF-8")
            })?
            .to_owned();
        let mut entry = staging_record(owner.store, owner.binding, &staging_text, None);
        if let Err(e) = write_tracking(&lock_file, &entry)
            .and_then(|()| fs::rename(&tmp_path, &record_path).map_err(failed))
        {
            let _ = fs::remove_file(&tmp_path);
            let _ = fs::remove_file(&record_path);
            flock::unlock(&lock_file);
            return Err(e);
        }

        if let Err(e) = fs::DirBuilder::new().mode(0o700).create(&staging) {
            let _ = fs::remove_file(&record_path);
            flock::unlock(&lock_file);
            let code = if e.raw_os_error() == Some(libc::ENOSPC) {
                "Capacity"
            } else {
                "Failed"
            };
            return Err(refused(code, format!("{}: {e}", staging.display())));
        }

        let guard = Self {
            staging,
            record_path: Some(record_path),
            lock_file: Some(lock_file),
            committed: false,
        };
        let meta = fs::symlink_metadata(&guard.staging).map_err(failed)?;
        entry = staging_record(
            owner.store,
            owner.binding,
            &staging_text,
            Some((meta.dev(), meta.ino())),
        );
        // Safe: `guard` holds `lock_file` exclusively and `Drop` cleans up on error.
        if let Some(file) = guard.lock_file.as_ref() {
            write_tracking(file, &entry)?;
        }
        Ok(guard)
    }

    pub(super) fn path(&self) -> &Path {
        &self.staging
    }

    pub(super) fn publish(mut self, dest: &Path) -> Result<()> {
        let parent = dest
            .parent()
            .ok_or_else(|| refused("InvalidInput", "destination has no parent"))?;
        check_destination_state(dest, parent)?;
        // macOS refuses (EACCES) to rename a folder its owner cannot write
        // onto an existing empty folder, as a read-only root (an exported
        // read-only project root or `path` folder) has by now: lend the
        // owner write for the rename, then give the recorded mode back.
        let mode = fs::symlink_metadata(&self.staging)
            .map_err(failed)?
            .permissions()
            .mode()
            & 0o7777;
        let lend = mode & 0o200 == 0;
        if lend {
            fs::set_permissions(&self.staging, fs::Permissions::from_mode(mode | 0o200))
                .map_err(failed)?;
        }
        fs::rename(&self.staging, dest).map_err(|e| {
            let code = match e.raw_os_error() {
                Some(libc::ENOTEMPTY | libc::EEXIST) => "NotEmpty",
                Some(libc::ENOSPC) => "Capacity",
                _ => "Failed",
            };
            refused(code, format!("{}: {e}", dest.display()))
        })?;
        self.committed = true;
        self.release_tracking();
        if lend {
            fs::set_permissions(dest, fs::Permissions::from_mode(mode)).map_err(|e| {
                refused(
                    "Failed",
                    format!(
                        "{} is in place but its mode was not restored: {e}",
                        dest.display()
                    ),
                )
            })?;
        }
        Ok(())
    }

    /// Places the one entry staged as `name` (a file or symlink) as `dest`,
    /// which must still be absent, then removes the emptied staging folder.
    pub(super) fn publish_entry(mut self, name: &[u8], dest: &Path) -> Result<()> {
        use std::os::unix::ffi::OsStrExt;
        check_entry_destination(dest)?;
        let entry = self.staging.join(OsStr::from_bytes(name));
        fs::rename(&entry, dest).map_err(|e| {
            let code = match e.raw_os_error() {
                Some(libc::ENOTEMPTY | libc::EEXIST | libc::EISDIR) => "Exists",
                Some(libc::ENOSPC) => "Capacity",
                _ => "Failed",
            };
            refused(code, format!("{}: {e}", dest.display()))
        })?;
        self.committed = true;
        let _ = staged::remove(&self.staging);
        self.release_tracking();
        Ok(())
    }

    fn release_tracking(&mut self) {
        if let Some(path) = self.record_path.take() {
            let _ = fs::remove_file(&path);
        }
        if let Some(lock) = self.lock_file.take() {
            flock::unlock(&lock);
        }
    }
}

impl Drop for StagingGuard {
    fn drop(&mut self) {
        if !self.committed {
            let _ = staged::remove(&self.staging);
        }
        self.release_tracking();
    }
}

/// Removes dead export staging directories owned by `store` whose lock is
/// free, owner process is gone, and `(dev, ino)` still matches the directory on disk.
/// Unremovable directories keep their tracking record for a later attempt and
/// never fail the current call. The exports folder itself stays: another
/// export may be about to create its tracking file in it.
pub(crate) fn sweep_dead_staging(home: &Path, store: &str, binding: Option<&[u8]>) {
    let exports_dir = paths::store_dir(home, store).join(EXPORT_STAGING_DIR);
    let Ok(entries) = fs::read_dir(&exports_dir) else {
        return;
    };
    let folder = open_folder(&exports_dir).ok();
    let expected_binding = match binding {
        Some(b) => Some(b.to_vec()),
        None => StoreRecord::read(home, store)
            .ok()
            .flatten()
            .and_then(|r| r.binding().map(|b| b.to_vec())),
    };
    for entry in entries.flatten() {
        sweep_entry(
            &entry.path(),
            folder.as_ref(),
            store,
            expected_binding.as_deref(),
        );
    }
}

fn sweep_entry(
    path: &Path,
    folder: Option<&fs::File>,
    store: &str,
    expected_binding: Option<&[u8]>,
) {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return;
    };
    if name.starts_with(".tmp-") {
        // only while no export is between creating and locking its own
        let Some(folder) = folder else { return };
        if !matches!(flock::try_lock(folder, true), Ok(true)) {
            return;
        }
        if let Ok(file) = open_for_sweep(path) {
            if matches!(flock::try_lock(&file, true), Ok(true)) {
                let _ = fs::remove_file(path);
                flock::unlock(&file);
            }
        }
        flock::unlock(folder);
        return;
    }
    let Some(id) = name.strip_suffix(".json") else {
        return;
    };
    if id.len() != 16 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return;
    }
    let Ok(mut file) = open_for_sweep(path) else {
        return;
    };
    if !matches!(flock::try_lock(&file, true), Ok(true)) {
        return;
    }
    if sweep_locked(&mut file, id, store, expected_binding) {
        let _ = fs::remove_file(path);
    }
    flock::unlock(&file);
}

/// The shared exports folder, opened for its lock.
fn open_folder(dir: &Path) -> std::io::Result<fs::File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(dir)
}

fn open_for_sweep(path: &Path) -> std::io::Result<fs::File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
}

/// Returns `true` when `path` may be removed (staging removed, already absent,
/// or tracking record stale/invalid), and `false` when the tracking record
/// must be preserved (live owner, foreign store, or removal failed).
fn sweep_locked(
    file: &mut fs::File,
    id: &str,
    store: &str,
    expected_binding: Option<&[u8]>,
) -> bool {
    let mut text = String::new();
    if file.read_to_string(&mut text).is_err() {
        return false;
    }
    let Ok(record) = json::parse(text.trim()) else {
        return true;
    };
    if record.get_text("store") != Some(store) {
        return false;
    }
    if let (Some(expected), Some(recorded)) = (expected_binding, record.get_text("binding")) {
        if hex(expected) != recorded {
            return true;
        }
    }
    if record.get("owner").is_some_and(process::recorded_alive) {
        return false;
    }
    let Some(staging_text) = record.get_text("staging") else {
        return true;
    };
    let staging = Path::new(staging_text);
    let expected_name = format!("{STAGING_PREFIX}{id}");
    if staging.file_name() != Some(OsStr::new(&expected_name)) {
        return true;
    }
    let meta = match fs::symlink_metadata(staging) {
        Ok(meta) => meta,
        Err(e)
            if e.kind() == std::io::ErrorKind::NotFound
                || e.raw_os_error() == Some(libc::ENOTDIR) =>
        {
            return true;
        }
        Err(_) => return false,
    };
    if meta.file_type().is_symlink() || !meta.is_dir() || meta.uid() != flock::euid() {
        return true;
    }
    let recorded_dev = record.get_text("dev").and_then(|s| s.parse::<u64>().ok());
    let recorded_ino = record.get_text("ino").and_then(|s| s.parse::<u64>().ok());
    match (recorded_dev, recorded_ino) {
        (Some(dev), Some(ino)) if meta.dev() == dev && meta.ino() == ino => {
            staged::remove(staging).is_ok()
        }
        (None, None) if meta.permissions().mode() & 0o777 == 0o700 => {
            // Only possible if killed between `DirBuilder::create` and recording `(dev, ino)`.
            let Ok(mut entries) = fs::read_dir(staging) else {
                return false;
            };
            match entries.next() {
                None => staged::remove(staging).is_ok(),
                Some(_) => true,
            }
        }
        _ => true,
    }
}

fn staging_record(
    store: &str,
    binding: Option<&[u8]>,
    staging: &str,
    identity: Option<(u64, u64)>,
) -> SdkValue {
    let owner_fields: Vec<(String, SdkValue)> = process::identity()
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v))
        .collect();
    let mut fields = vec![
        ("v", SdkValue::Int(1)),
        ("store", SdkValue::text(store)),
        ("staging", SdkValue::text(staging)),
        ("owner", SdkValue::Map(owner_fields)),
    ];
    if let Some(b) = binding {
        fields.push(("binding", SdkValue::Text(hex(b))));
    }
    if let Some((dev, ino)) = identity {
        fields.push(("dev", SdkValue::Text(dev.to_string())));
        fields.push(("ino", SdkValue::Text(ino.to_string())));
    }
    layerfs_home::reply::values::map_of(fields)
}

fn write_tracking(mut file: &fs::File, value: &SdkValue) -> Result<()> {
    file.set_len(0).map_err(failed)?;
    file.seek(SeekFrom::Start(0)).map_err(failed)?;
    let text = json::print(value);
    file.write_all(text.as_bytes()).map_err(failed)?;
    file.write_all(b"\n").map_err(failed)?;
    file.flush().map_err(failed)
}

//! The worker's side of a folder copy for `project.init` (#536 H11a): the
//! records a caller sends ([`super::tree`]) written into a staging folder
//! `<root>/incoming/init-<id>`, which the worker's Init then reads as its
//! source, and removed on every outcome the worker knows. Paths come from
//! the root and the copy's id only; an entry's path stays inside its
//! staging folder and goes through no link.
//!
//! The caller sends several parts at once, each on its own connection and
//! thread here, so their data records apply in any order: a record makes
//! the folders on its way that are not there yet (a concurrent maker is
//! fine), a directory already made is kept, and a file piece is written at
//! its offset whatever the file's length. Pieces of one file never
//! overlap. `M` records come in parts of their own, sent only after every
//! part before them was answered ([`super::send`]). No lease is taken: the
//! staging folder is the copy's alone, and the Store is not opened.
//!
//! `project.export` writes the same records strictly ([`write_exported`]):
//! its one writer applies them in order, so a folder or file that is
//! already there is a collision (`Conflict`, a case-insensitive host's
//! `A` and `a` included), never merged or overwritten, and every folder on
//! a record's way must already be a real directory.
use super::super::frame::{CopyCounts, StageFrame, StageStep};
use super::tree::{Reader, Record};
use crate::Result;
use layerfs_home::reply::outcome::{failed, refused, Outcome};
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use nix::sys::stat::{utimensat, UtimensatFlags};
use nix::sys::time::TimeSpec;
use std::ffi::OsStr;
use std::fs::{self, OpenOptions};
use std::io::{Seek, SeekFrom, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, FileExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

/// Where copy `id` is staged under the worker's `root`.
pub fn folder(root: &Path, id: &str) -> PathBuf {
    root.join("incoming").join(format!("init-{id}"))
}

/// What staging folder `dir` holds, as [`CopyCounts`] counts a copy:
/// entries (the folder itself included), regular files and their bytes. A
/// symlink is one entry and no file; a socket, FIFO or device file is
/// refused (a copy never holds one).
pub fn counts(dir: &Path) -> Result<CopyCounts> {
    fn walk(dir: &Path, counts: &mut CopyCounts) -> Result<()> {
        let entries =
            fs::read_dir(dir).map_err(|e| failed(format_args!("{}: {e}", dir.display())))?;
        for entry in entries {
            let entry = entry.map_err(|e| failed(format_args!("{}: {e}", dir.display())))?;
            let at = entry.path();
            let meta = fs::symlink_metadata(&at)
                .map_err(|e| failed(format_args!("{}: {e}", at.display())))?;
            counts.entries = counts.entries.saturating_add(1);
            let kind = meta.file_type();
            if kind.is_symlink() {
                continue;
            }
            if kind.is_dir() {
                walk(&at, counts)?;
            } else if kind.is_file() {
                counts.files = counts.files.saturating_add(1);
                counts.bytes = counts.bytes.saturating_add(meta.len());
            } else {
                return Err(failed(format_args!(
                    "{}: a socket, FIFO or device file is not part of a copy",
                    at.display()
                )));
            }
        }
        Ok(())
    }
    let mut counts = CopyCounts {
        entries: 1,
        ..CopyCounts::default()
    };
    walk(dir, &mut counts)?;
    Ok(counts)
}

/// `project.stage`: `write` applies one part of the copy, `discard`
/// removes the staging folder.
pub fn run(root: &Path, frame: &StageFrame) -> Outcome {
    let dir = folder(root, &frame.id);
    match &frame.step {
        StageStep::Write(part) => {
            layerfs_home::disk::private_dir(&dir)?;
            let records = apply(&dir, part)?;
            Ok(SdkValue::map([("records", SdkValue::Int(records as i64))]))
        }
        StageStep::Discard => {
            // a copy an Init reads is held by it: that Init removes it
            let Some(_held) = hold(&dir)? else {
                return Ok(SdkValue::map([
                    ("discarded", SdkValue::Bool(false)),
                    ("held", SdkValue::Bool(true)),
                ]));
            };
            let existed = dir.exists();
            remove(&dir)?;
            Ok(SdkValue::map([("discarded", SdkValue::Bool(existed))]))
        }
    }
}

/// Holds staging folder `dir`: an exclusive `flock` on the folder itself,
/// taken without waiting and released when the answer is dropped (no file
/// is made). An Init holds its copy while it reads it, and a discard holds
/// it while it removes it (spec v20); `None` while another holds it. An
/// absent folder is held by no one: `Some` with nothing locked.
pub fn hold(dir: &Path) -> Result<Option<Option<fs::File>>> {
    let folder = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(dir)
    {
        Ok(folder) => folder,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Some(None)),
        Err(error) => return Err(failed(error)),
    };
    match layerfs_home::lock::flock::try_lock(&folder, true).map_err(failed)? {
        true => Ok(Some(Some(folder))),
        false => Ok(None),
    }
}

/// Writes every record of `part` under `dir`; answers how many.
fn apply(dir: &Path, part: &[u8]) -> Result<u64> {
    let mut reader = Reader::new(part);
    let mut count = 0;
    while let Some(record) = reader.next_record()? {
        one(dir, record, false).map_err(|r| failed(format_args!("folder copy: {}", r.message)))?;
        count += 1;
    }
    Ok(count)
}

/// Active regular file handle kept across consecutive `Record::Write` pieces
/// targeting the same path during a single ordered export (#405).
pub struct OpenExportFile {
    path: Vec<u8>,
    file: fs::File,
    offset: u64,
}

/// Writes one `record` of an export under `dir`, strictly: an entry that is
/// already there is `Conflict`, a full disk `Capacity`.
pub fn write_exported(dir: &Path, record: Record<'_>) -> Result<()> {
    one(dir, record, true)
}

/// [`write_exported`], reusing `open` across consecutive in-order pieces of
/// the same file so multi-piece files avoid repeated `place`/`open`/`fstat`/`close`.
pub fn write_exported_cached(
    dir: &Path,
    record: Record<'_>,
    open: &mut Option<OpenExportFile>,
) -> Result<()> {
    if let Record::Write {
        path,
        offset,
        bytes,
    } = record
    {
        // Only continue an already-created file for positive offsets; offset 0
        // must always go through create_new(true) so a duplicate create returns Conflict.
        if offset > 0
            && open
                .as_ref()
                .is_some_and(|active| active.path.as_slice() == path && active.offset == offset)
        {
            let mut active = open.take().expect("checked open file");
            active
                .file
                .write_all(bytes)
                .map_err(|e| io_refusal(&dir.join(OsStr::from_bytes(path)), e))?;
            active.offset = active
                .offset
                .checked_add(bytes.len() as u64)
                .ok_or_else(|| failed("exported file length overflow"))?;
            *open = Some(active);
            return Ok(());
        }
        *open = None;
        if offset == 0 {
            let at = place(dir, path, false, true).map_err(|e| refused("Failed", e))?;
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW)
                .open(&at)
                .map_err(|e| io_refusal(&at, e))?;
            file.write_all(bytes).map_err(|e| io_refusal(&at, e))?;
            *open = Some(OpenExportFile {
                path: path.to_vec(),
                file,
                offset: bytes.len() as u64,
            });
            return Ok(());
        }
        return one(dir, record, true);
    }
    *open = None;
    one(dir, record, true)
}

fn one(dir: &Path, record: Record<'_>, strict: bool) -> Result<()> {
    let plain = |e: String| refused("Failed", e);
    match record {
        Record::Directory { path } => {
            let at = place(dir, path, false, strict).map_err(plain)?;
            match strict {
                true => fs::DirBuilder::new()
                    .mode(0o700)
                    .create(&at)
                    .map_err(|e| io_refusal(&at, e)),
                false => folder_at(&at).map_err(plain),
            }
        }
        Record::Write {
            path,
            offset,
            bytes,
        } => {
            let at = place(dir, path, false, strict).map_err(plain)?;
            match strict {
                true => write_in_order(&at, offset, bytes),
                false => {
                    let file = OpenOptions::new()
                        .write(true)
                        .create(true)
                        .mode(0o600)
                        .custom_flags(libc::O_NOFOLLOW)
                        .open(&at)
                        .map_err(|e| io_refusal(&at, e))?;
                    file.write_all_at(bytes, offset)
                        .map_err(|e| io_refusal(&at, e))
                }
            }
        }
        Record::Link { path, target } => {
            let at = place(dir, path, false, strict).map_err(plain)?;
            std::os::unix::fs::symlink(OsStr::from_bytes(target), &at)
                .map_err(|e| io_refusal(&at, e))
        }
        Record::Meta {
            path,
            mode,
            seconds,
            nanoseconds,
            evidence,
        } => {
            let at = place(dir, path, true, strict).map_err(plain)?;
            let shown = |e: &dyn std::fmt::Display| failed(format_args!("{}: {e}", at.display()));
            let meta = fs::symlink_metadata(&at).map_err(|e| io_refusal(&at, e))?;
            if !meta.file_type().is_symlink() {
                fs::set_permissions(&at, fs::Permissions::from_mode(mode & 0o7777))
                    .map_err(|e| io_refusal(&at, e))?;
            }
            let atime = match evidence {
                None => TimeSpec::UTIME_OMIT,
                Some(evidence) => {
                    let (seconds, nanoseconds) = layerfs_project::evidence_time(evidence);
                    TimeSpec::new(seconds, nanoseconds as _)
                }
            };
            let mtime = TimeSpec::new(seconds, i64::from(nanoseconds) as _);
            utimensat(
                nix::fcntl::AT_FDCWD,
                &at,
                &atime,
                &mtime,
                UtimensatFlags::NoFollowSymlink,
            )
            .map_err(|e| shown(&e))
        }
    }
}

/// An export's file piece at `offset` of the file at `at`: the first piece
/// makes the file (one already there is `Conflict`), each later one follows
/// the file's length.
fn write_in_order(at: &Path, offset: u64, bytes: &[u8]) -> Result<()> {
    let mut options = OpenOptions::new();
    options.write(true).custom_flags(libc::O_NOFOLLOW);
    if offset == 0 {
        options.create_new(true).mode(0o600);
    }
    let mut file = options.open(at).map_err(|e| io_refusal(at, e))?;
    if file.metadata().map_err(|e| io_refusal(at, e))?.len() != offset {
        return Err(failed(format_args!(
            "{}: a piece at {offset} does not follow the file's length",
            at.display()
        )));
    }
    file.seek(SeekFrom::Start(offset))
        .map_err(|e| io_refusal(at, e))?;
    file.write_all(bytes).map_err(|e| io_refusal(at, e))
}

/// An I/O failure at `at`: an entry already there is `Conflict`, a full
/// disk `Capacity`, anything else `Failed`.
fn io_refusal(at: &Path, error: std::io::Error) -> SdkRefusal {
    let code = if error.kind() == std::io::ErrorKind::AlreadyExists {
        "Conflict"
    } else if error.raw_os_error() == Some(libc::ENOSPC) {
        "Capacity"
    } else {
        "Failed"
    };
    refused(code, format!("{}: {error}", at.display()))
}

/// A directory at `at` (mode 0700), made unless it is there: another
/// part's record may make it first. Anything else there, a link to a
/// directory included, is refused.
fn folder_at(at: &Path) -> std::result::Result<(), String> {
    let made = fs::DirBuilder::new().mode(0o700).create(at);
    if let Err(e) = made {
        if e.kind() != std::io::ErrorKind::AlreadyExists {
            return Err(format!("{}: {e}", at.display()));
        }
    }
    let meta = fs::symlink_metadata(at).map_err(|e| format!("{}: {e}", at.display()))?;
    if !meta.is_dir() || meta.file_type().is_symlink() {
        return Err(format!("{} is not a directory", at.display()));
    }
    Ok(())
}

/// `path` under `dir`: plain names only (no `.`, `..` or empty one), each
/// folder on the way a real directory, not a link, made when it is not
/// there yet ([`folder_at`]); a `strict` (export) path's folders must be
/// there already. The empty path is `dir` itself, only where `root` allows
/// it.
fn place(
    dir: &Path,
    path: &[u8],
    root: bool,
    strict: bool,
) -> std::result::Result<PathBuf, String> {
    if path.is_empty() {
        return match root {
            true => Ok(dir.to_owned()),
            false => Err("an entry with no name".to_owned()),
        };
    }
    let mut at = dir.to_owned();
    let mut names = path.split(|&b| b == b'/').peekable();
    while let Some(name) = names.next() {
        if name.is_empty() || name == b"." || name == b".." || name.contains(&0) {
            return Err(format!(
                "an entry path {} is not plain",
                String::from_utf8_lossy(path)
            ));
        }
        at.push(OsStr::from_bytes(name));
        if names.peek().is_some() {
            match strict {
                true => real_dir(&at)?,
                false => folder_at(&at)?,
            }
        }
    }
    Ok(at)
}

/// Whether `at` is already a real directory, not a link.
fn real_dir(at: &Path) -> std::result::Result<(), String> {
    let meta = fs::symlink_metadata(at).map_err(|e| format!("{}: {e}", at.display()))?;
    if !meta.is_dir() || meta.file_type().is_symlink() {
        return Err(format!("{} is not a directory", at.display()));
    }
    Ok(())
}

/// Removes staging folder `dir` and all it holds, first letting this
/// process into each directory a copied mode closed. Absent is done.
pub fn remove(dir: &Path) -> Result<()> {
    let mut pending = vec![dir.to_owned()];
    while let Some(at) = pending.pop() {
        let meta = match fs::symlink_metadata(&at) {
            Ok(meta) => meta,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(failed(format_args!("{}: {e}", at.display()))),
        };
        if !meta.is_dir() || meta.file_type().is_symlink() {
            continue;
        }
        if meta.permissions().mode() & 0o700 != 0o700 {
            fs::set_permissions(&at, fs::Permissions::from_mode(0o700))
                .map_err(|e| failed(format_args!("{}: {e}", at.display())))?;
        }
        for entry in fs::read_dir(&at).map_err(|e| failed(format_args!("{}: {e}", at.display())))? {
            let entry = entry.map_err(failed)?;
            if entry.file_type().map_err(failed)?.is_dir() {
                pending.push(entry.path());
            }
        }
    }
    match fs::remove_dir_all(dir) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            Err(failed(format_args!("{}: {e}", dir.display())))
        }
        _ => Ok(()),
    }
}

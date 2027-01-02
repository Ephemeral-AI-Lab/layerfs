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
//! `project.export` writes the same records strictly ([`Writer::open`]):
//! its one writer applies them in order, so a folder or file that is
//! already there is a collision (`Conflict`, a case-insensitive host's
//! `A` and `a` included), never merged or overwritten, and every folder on
//! a record's way must already be a real directory.
use super::super::frame::{CopyCounts, StageFrame, StageStep};
use super::tree::{Reader, Record};
use crate::Result;
use layerfs_home::reply::outcome::{failed, refused, Outcome};
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use nix::errno::Errno;
use nix::fcntl::{openat, AtFlags, OFlag};
use nix::sys::stat::{fchmodat, fstatat, mkdirat, utimensat, FchmodatFlags, Mode, UtimensatFlags};
use nix::sys::time::TimeSpec;
use nix::unistd::{symlinkat, unlinkat, UnlinkatFlags};
use std::ffi::{OsStr, OsString};
use std::fs::{self, OpenOptions};
use std::io;
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

/// Where copy `id` is staged under the worker's `root`.
pub fn folder(root: &Path, id: &str) -> PathBuf {
    root.join("incoming").join(format!("init-{id}"))
}

/// What staging folder `dir` holds, as [`CopyCounts`] counts a copy:
/// entries (the folder itself included), regular files and their bytes. A
/// symlink is one entry and no file; a socket, FIFO or device file is
/// refused (a copy never holds one). One folder is open at a time, and only
/// the names of the folders still to read are held, however deep they are.
pub fn counts(dir: &Path) -> Result<CopyCounts> {
    /// Counts what `dir` holds; answers the names of its folders.
    fn read(dir: &Path, counts: &mut CopyCounts) -> Result<Vec<OsString>> {
        let mut folders = Vec::new();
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
                folders.push(entry.file_name());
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
        Ok(folders)
    }
    let mut counts = CopyCounts {
        entries: 1,
        ..CopyCounts::default()
    };
    // for the folder read last and each one above it, those left in it
    let mut left = vec![read(dir, &mut counts)?];
    let mut at = dir.to_owned();
    while let Some(folders) = left.last_mut() {
        if let Some(name) = folders.pop() {
            at.push(name);
            left.push(read(&at, &mut counts)?);
        } else {
            left.pop();
            at.pop();
        }
    }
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
    let mut writer = Writer::open(dir, false)?;
    let mut reader = Reader::new(part);
    let mut count = 0;
    while let Some(record) = reader.next_record()? {
        writer
            .write(record)
            .map_err(|r| failed(format_args!("folder copy: {}", r.message)))?;
        count += 1;
    }
    Ok(count)
}

/// The folders a [`Writer`] holds open below its staging folder, at most.
const HELD: usize = 8;

/// Whether `name` is one entry's name in a folder: not empty, `.` or `..`,
/// and no path.
pub fn plain(name: &[u8]) -> bool {
    !(matches!(name, b"" | b"." | b"..") || name.contains(&b'/') || name.contains(&0))
}

/// Writes records under a staging folder. It holds that folder open and the
/// last ones on the way to its last record: a folder is opened from the one
/// above it and through no link, and not checked again for every entry.
/// Several may write one folder copy on Linux; on macOS two that make the
/// same file at once can get `ENOENT`.
pub struct Writer {
    dir: PathBuf,
    /// `dir`, or the name it gets later when that is longer: no path below
    /// it may be too long.
    longest: PathBuf,
    strict: bool,
    root: OwnedFd,
    /// The path of the last record's folder below `root`, and the folders
    /// held on the way there, each with the length of its own path.
    at: Vec<u8>,
    held: Vec<(usize, OwnedFd)>,
}

impl Writer {
    /// A `strict` one (an export's) answers `Conflict` for an entry that is
    /// already there and wants each folder on the way there already; any
    /// other makes those folders and keeps what is there.
    pub fn open(dir: &Path, strict: bool) -> Result<Self> {
        let flags = libc::O_DIRECTORY | libc::O_NOFOLLOW;
        let root = OpenOptions::new()
            .read(true)
            .custom_flags(flags)
            .open(dir)
            .map_err(|e| io_refusal(dir, e))?;
        Ok(Self {
            dir: dir.to_owned(),
            longest: dir.to_owned(),
            strict,
            root: root.into(),
            at: Vec::new(),
            held: Vec::new(),
        })
    }

    /// The staging folder is renamed to `dest`, beside it, in the end.
    pub fn renamed_to(mut self, dest: &Path) -> Self {
        // its name alone: slashes around it make no path longer
        let name = dest.file_name().unwrap_or_default();
        let dest = self.dir.with_file_name(name);
        if dest.as_os_str().len() > self.longest.as_os_str().len() {
            self.longest = dest;
        }
        self
    }

    /// Writes one `record`: a full disk is `Capacity`.
    pub fn write(&mut self, record: Record<'_>) -> Result<()> {
        match record {
            Record::Directory { path } => {
                let (at, name) = self.place(path)?;
                match self.strict {
                    true => mkdirat(self.folder(), name, Mode::S_IRWXU)
                        .map_err(|e| io_refusal(&at, e.into())),
                    false => self.enter(path),
                }
            }
            Record::Write {
                path,
                offset,
                bytes,
            } => {
                let (at, name) = self.place(path)?;
                let make = match (self.strict, offset) {
                    (false, _) => OFlag::O_CREAT,
                    (true, 0) => OFlag::O_CREAT | OFlag::O_EXCL,
                    (true, _) => OFlag::empty(),
                };
                let flags = make | OFlag::O_WRONLY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
                let mode = Mode::S_IRUSR | Mode::S_IWUSR;
                let file = openat(self.folder(), name, flags, mode)
                    .map_err(|e| io_refusal(&at, e.into()))?;
                let file = fs::File::from(file);
                // an export's pieces of a file come in order
                if self.strict && file.metadata().map_err(|e| io_refusal(&at, e))?.len() != offset {
                    return Err(failed(format_args!(
                        "{}: a piece at {offset} does not follow the file's length",
                        at.display()
                    )));
                }
                file.write_all_at(bytes, offset)
                    .map_err(|e| io_refusal(&at, e))
            }
            Record::Link { path, target } => {
                let (at, name) = self.place(path)?;
                symlinkat(target, self.folder(), name).map_err(|e| io_refusal(&at, e.into()))
            }
            Record::Meta {
                path,
                mode,
                seconds,
                nanoseconds,
                evidence,
            } => {
                let (at, name) = match path.is_empty() {
                    true => {
                        self.enter(path)?;
                        (self.dir.clone(), &b"."[..])
                    }
                    false => self.place(path)?,
                };
                let refusal = |e: Errno| io_refusal(&at, e.into());
                let kind = fstatat(self.folder(), name, AtFlags::AT_SYMLINK_NOFOLLOW)
                    .map_err(refusal)?
                    .st_mode;
                if kind & libc::S_IFMT != libc::S_IFLNK {
                    let mode = Mode::from_bits_truncate((mode & 0o7777) as libc::mode_t);
                    fchmodat(self.folder(), name, mode, FchmodatFlags::FollowSymlink)
                        .map_err(refusal)?;
                }
                let atime = match evidence {
                    None => TimeSpec::UTIME_OMIT,
                    Some(evidence) => {
                        let (seconds, nanoseconds) = layerfs_project::evidence_time(evidence);
                        TimeSpec::new(seconds, nanoseconds as _)
                    }
                };
                let mtime = TimeSpec::new(seconds, i64::from(nanoseconds) as _);
                let flags = UtimensatFlags::NoFollowSymlink;
                utimensat(self.folder(), name, &atime, &mtime, flags)
                    .map_err(|e| failed(format_args!("{}: {e}", at.display())))
            }
        }
    }

    /// Enters the folder `path` is in; answers the whole path, for a
    /// message, and the entry's name there. Only plain names are taken: no
    /// `.`, `..` or empty one.
    fn place<'a>(&mut self, path: &'a [u8]) -> Result<(PathBuf, &'a [u8])> {
        if !path.split(|&b| b == b'/').all(plain) {
            let path = String::from_utf8_lossy(path);
            return Err(failed(format_args!("an entry path {path:?} is not plain")));
        }
        // no call here takes the whole path, but those that read or remove
        // the folder later do; macOS also counts where a link on the way
        // goes, so it is asked
        let longest = self.longest.join(OsStr::from_bytes(path));
        let too_long = match cfg!(target_os = "macos") {
            true => matches!(fs::symlink_metadata(&longest), Err(e)
                if e.raw_os_error() == Some(libc::ENAMETOOLONG)),
            false => longest.as_os_str().len() >= libc::PATH_MAX as usize,
        };
        if too_long {
            return Err(io_refusal(&longest, Errno::ENAMETOOLONG.into()));
        }
        let (folder, name) = split(path);
        self.enter(folder)?;
        Ok((self.dir.join(OsStr::from_bytes(path)), name))
    }

    /// Goes to the folder at `path`, from the last one held that `path` is or
    /// is below, or else from the staging folder. Each on the way must be a
    /// real directory, not a link.
    fn enter(&mut self, path: &[u8]) -> Result<()> {
        let on_the_way = |at: &[u8]| {
            path.strip_prefix(at)
                .is_some_and(|rest| matches!(rest, [] | [b'/', ..]))
        };
        while matches!(self.held.last(), Some((end, _)) if !on_the_way(&self.at[..*end])) {
            self.held.pop();
        }
        let from = self.held.last().map_or(0, |(end, _)| *end);
        self.at.truncate(from);
        for name in path[from..].split(|&b| b == b'/').filter(|n| !n.is_empty()) {
            let here = self.at.len();
            if here > 0 {
                self.at.push(b'/');
            }
            self.at.extend(name);
            match self.step(name) {
                Ok(folder) => {
                    if self.held.len() == HELD {
                        self.held.remove(0);
                    }
                    self.held.push((self.at.len(), folder));
                }
                Err(e) => {
                    let at = self.dir.join(OsStr::from_bytes(&self.at));
                    self.at.truncate(here);
                    return Err(match e {
                        Errno::ENOTDIR | Errno::ELOOP => {
                            failed(format_args!("{} is not a directory", at.display()))
                        }
                        e => failed(format_args!("{}: {}", at.display(), io::Error::from(e))),
                    });
                }
            }
        }
        Ok(())
    }

    /// The folder it is in.
    fn folder(&self) -> &OwnedFd {
        self.held.last().map_or(&self.root, |(_, folder)| folder)
    }

    /// Opens the folder `name` of the one it is in.
    fn step(&self, name: &[u8]) -> nix::Result<OwnedFd> {
        if !self.strict {
            match mkdirat(self.folder(), name, Mode::S_IRWXU) {
                Ok(()) | Err(Errno::EEXIST) => {}
                Err(e) => return Err(e),
            }
        }
        let flags = OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
        openat(self.folder(), name, flags, Mode::empty())
    }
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

/// Removes staging folder `dir` and all it holds, letting this process into
/// each folder a copied mode closed. Absent is done. However deep it is, a
/// few folders are open at once, and each entry is removed from its own
/// folder as a [`Writer`] opens it, so never through a link.
pub fn remove(dir: &Path) -> Result<()> {
    let root = match fs::symlink_metadata(dir) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        root => root.map_err(|e| io_refusal(dir, e))?,
    };
    if root.is_dir() && root.mode() & 0o700 != 0o700 {
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
            .map_err(|e| io_refusal(dir, e))?;
    }
    let mut tree = Writer::open(dir, true)?;
    // each folder's path below `dir`, and whether it was emptied
    let mut pending = vec![(Vec::new(), false)];
    while let Some((path, emptied)) = pending.pop() {
        // Joining an empty path adds a slash, which can put the staging
        // folder itself over the system path limit.
        let at = if path.is_empty() {
            dir.to_path_buf()
        } else {
            dir.join(OsStr::from_bytes(&path))
        };
        let refusal = |e: Errno| io_refusal(&at, e.into());
        let (folder, name) = split(&path);
        if !path.is_empty() {
            tree.enter(folder)?;
            if emptied {
                unlinkat(tree.folder(), name, UnlinkatFlags::RemoveDir).map_err(refusal)?;
                continue;
            }
            let mode = fstatat(tree.folder(), name, AtFlags::AT_SYMLINK_NOFOLLOW)
                .map_err(refusal)?
                .st_mode;
            if mode & libc::S_IFMT == libc::S_IFDIR && mode & 0o700 != 0o700 {
                fchmodat(
                    tree.folder(),
                    name,
                    Mode::S_IRWXU,
                    FchmodatFlags::NoFollowSymlink,
                )
                .map_err(refusal)?;
            }
        } else if emptied {
            break;
        }
        tree.enter(&path)?;
        pending.push((path.clone(), true));
        for entry in fs::read_dir(&at).map_err(|e| io_refusal(&at, e))? {
            let entry = entry.map_err(|e| io_refusal(&at, e))?;
            let name = entry.file_name();
            if entry.file_type().map_err(|e| io_refusal(&at, e))?.is_dir() {
                let slash: &[u8] = if path.is_empty() { b"" } else { b"/" };
                pending.push(([&path, slash, name.as_bytes()].concat(), false));
            } else {
                unlinkat(tree.folder(), name.as_os_str(), UnlinkatFlags::NoRemoveDir)
                    .map_err(|e| io_refusal(&entry.path(), e.into()))?;
            }
        }
    }
    fs::remove_dir(dir).map_err(|e| io_refusal(dir, e))
}

/// The folder an entry's path is in, and its name there.
fn split(path: &[u8]) -> (&[u8], &[u8]) {
    match path.iter().rposition(|&b| b == b'/') {
        Some(slash) => (&path[..slash], &path[slash + 1..]),
        None => (&[], path),
    }
}

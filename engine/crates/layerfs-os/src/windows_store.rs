//! Native SQLite Store admission. This module never opens a Workspace
//! overlay, changes an ACL, follows a reparse point or deletes a file.
mod native;
mod security;

use std::fs::{File, OpenOptions};
use std::io;
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        "expected a private local NTFS Store with unaliased files",
    )
}

/// Stable identity within a mounted NTFS volume.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileId {
    /// Volume serial from the file handle.
    pub volume: u32,
    /// NTFS file index on that volume.
    pub index: u64,
}

fn valid_leaf(leaf: &str) -> bool {
    let stem = leaf
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end_matches(' ')
        .to_ascii_uppercase();
    !leaf.is_empty()
        && !leaf.ends_with(['.', ' '])
        && !leaf.contains(|c: char| c < ' ' || "<>:\"|?*".contains(c))
        && !matches!(
            stem.as_str(),
            "CON" | "NUL" | "AUX" | "PRN" | "CONIN$" | "CONOUT$"
        )
        && !(["LPT", "COM"].iter().any(|p| {
            stem.strip_prefix(p).is_some_and(|tail| {
                tail.chars().count() == 1
                    && tail.contains(|c: char| c.is_ascii_digit() || "¹²³".contains(c))
            })
        }))
}

fn disk_path(path: &Path) -> io::Result<String> {
    let name = path.to_str().ok_or_else(invalid)?.replace('/', "\\");
    let b = name.as_bytes();
    if b.len() <= 3
        || !b[0].is_ascii_alphabetic()
        || &b[1..3] != b":\\"
        || !name[3..].split('\\').all(valid_leaf)
    {
        return Err(invalid());
    }
    Ok(name)
}

fn local(path: &Path) -> io::Result<String> {
    let name = disk_path(path)?;
    if !native::fixed(name.as_bytes()[0]) {
        return Err(invalid());
    }
    Ok(name)
}

fn open_handle(path: &Path, dir: bool, private: bool, read: bool) -> io::Result<File> {
    // A metadata-only open does not participate in Windows share checks.
    // Read data (list for directories) so deny-delete protects these names.
    const READ_DATA_OR_LIST: u32 = 1;
    const ATTRIBUTES: u32 = 0x80;
    const READ_CONTROL: u32 = 0x20000;
    const GENERIC_READ: u32 = 0x80000000;
    const BACKUP_SEMANTICS: u32 = 0x02000000;
    const OPEN_REPARSE_POINT: u32 = 0x00200000;
    OpenOptions::new()
        .access_mode(
            READ_DATA_OR_LIST
                | ATTRIBUTES
                | if private { READ_CONTROL } else { 0 }
                | if read { GENERIC_READ } else { 0 },
        )
        .share_mode(3) // Read and write, no delete sharing.
        .custom_flags(OPEN_REPARSE_POINT | if dir { BACKUP_SEMANTICS } else { 0 })
        .open(path)
}

fn exact(file: &File, name: &str) -> io::Result<()> {
    // Reject a network or redirected target even if its server reports
    // NTFS. A local volume GUID must precede the entire original suffix.
    let actual = native::volume_path(file, name.encode_utf16().count() + 64)?;
    let (guid, rest) = actual
        .strip_prefix(r"\\?\Volume{")
        .and_then(|s| s.split_once("}\\"))
        .ok_or_else(invalid)?;
    if guid.len() != 36 || !rest.eq_ignore_ascii_case(&name[3..]) {
        return Err(invalid());
    }
    Ok(())
}

/// Live parent handles pin the chain against rename or replacement. A
/// Store must have its own private directory beneath a local drive root.
pub struct Directory {
    _handles: Vec<File>,
    user: Vec<u8>,
    volume: u32,
}

impl Directory {
    /// Pin the existing private directory holding a local Store or its records.
    pub fn check(path: &Path) -> io::Result<Self> {
        let name = local(path)?;
        let user = native::user()?;
        let mut handles = Vec::new();
        let mut volume = None;
        let mut current = PathBuf::from(&name[..3]);
        for part in name[3..].split('\\') {
            current.push(part);
            let last = current == Path::new(&name);
            let file = open_handle(&current, true, last, false)?;
            let id = native::identity(&file, true)?;
            if volume
                .replace(id.volume)
                .is_some_and(|old| old != id.volume)
            {
                return Err(invalid());
            }
            if last {
                native::ntfs(&file)?;
                exact(&file, &name)?;
                security::check(&file, true, &user)?;
            }
            handles.push(file);
        }
        Ok(Self {
            _handles: handles,
            user,
            volume: volume.ok_or_else(invalid)?,
        })
    }

    fn parent(store: &Path) -> io::Result<Self> {
        local(store)?;
        Self::check(store.parent().ok_or_else(invalid)?)
    }

    /// Make one Store-owned directory. Never claim or remove an existing one.
    pub fn create(path: &Path) -> io::Result<Self> {
        let _parent = Self::parent(path)?;
        std::fs::create_dir(path)?;
        Self::check(path)
    }

    /// Check a fresh slot before create_new. Keep this guard through
    /// creation and admission. No existing sidecar can be adopted.
    pub fn fresh(store: &Path) -> io::Result<Self> {
        let directory = Self::parent(store)?;
        for suffix in ["", "-wal", "-shm", "-journal"] {
            if optional(&sibling(store, suffix))?.is_some() {
                return Err(invalid());
            }
        }
        Ok(directory)
    }

    fn verify(&self, file: &File, path: &Path) -> io::Result<FileId> {
        let id = native::identity(file, false)?;
        if id.volume != self.volume || file.metadata()?.permissions().readonly() {
            return Err(invalid());
        }
        exact(file, &local(path)?)?;
        security::check(file, false, &self.user)?;
        Ok(id)
    }
}

fn sibling(store: &Path, suffix: &str) -> PathBuf {
    let mut name = store.as_os_str().to_os_string();
    name.push(suffix);
    PathBuf::from(name)
}

fn optional(path: &Path) -> io::Result<Option<File>> {
    match open_handle(path, false, true, false) {
        Ok(file) => Ok(Some(file)),
        Err(e) if e.raw_os_error() == Some(2) => Ok(None), // ERROR_FILE_NOT_FOUND only
        Err(e) => Err(e),
    }
}

/// One existing database with a pinned directory chain and a single
/// main-file link. Keep it until SQLite and the checkpoint owner close.
pub struct Store {
    parent: Directory,
    file: File,
    path: PathBuf,
    id: FileId,
}

impl Store {
    /// Pin a simple directory on the same disk as this Store during Init.
    /// This is a read-only directory walk. Only the Store undergoes the
    /// native volume, owner and database handle checks.
    pub fn pin_init_source(&self, path: &Path) -> io::Result<Vec<File>> {
        use std::os::windows::fs::MetadataExt;
        let name = disk_path(path)?;
        let store = disk_path(&self.path)?;
        if !name[..3].eq_ignore_ascii_case(&store[..3]) {
            return Err(invalid());
        }
        let mut handles = Vec::new();
        let mut current = PathBuf::from(&name[..3]);
        for part in name[3..].split('\\') {
            current.push(part);
            let file = open_handle(&current, true, false, false)?;
            let attrs = file.metadata()?;
            if !attrs.is_dir() || attrs.file_attributes() & 0x400 != 0 {
                return Err(invalid());
            }
            handles.push(file);
        }
        Ok(handles)
    }

    /// Check the directory before opening the main file without delete sharing.
    pub fn open(path: &Path) -> io::Result<Self> {
        let parent = Directory::parent(path)?;
        let file = open_handle(path, false, true, true)?;
        let id = parent.verify(&file, path)?;
        Ok(Self {
            parent,
            file,
            path: path.to_owned(),
            id,
        })
    }

    /// Verify the current main file and existing WAL/index before opening
    /// SQLite under its writer lane. A rollback journal requires separate
    /// examination; it cannot be silently removed or adopted here.
    pub fn sidecars(&self) -> io::Result<Sidecars> {
        if native::identity(&self.file, false)? != self.id
            || optional(&sibling(&self.path, "-journal"))?.is_some()
        {
            return Err(invalid());
        }
        let mut ids = [None; 2];
        let mut handles = Vec::new();
        for (i, suffix) in ["-wal", "-shm"].iter().enumerate() {
            let path = sibling(&self.path, suffix);
            if let Some(file) = optional(&path)? {
                ids[i] = Some(self.parent.verify(&file, &path)?);
                handles.push(file);
            }
        }
        Ok(Sidecars {
            ids,
            _handles: handles,
        })
    }

    /// One synchronous writer admission. A nonblocking collision alone
    /// returns None. Each contender owns an independent handle.
    pub fn writer(self, wait: bool) -> io::Result<Option<Writer>> {
        match native::lane(&self.file, native::Action::Acquire { wait }) {
            Ok(()) => Ok(Some(Writer {
                _parent: self.parent,
                file: self.file,
                held: true,
            })),
            Err(e) if !wait && e.raw_os_error() == Some(33) => Ok(None), // ERROR_LOCK_VIOLATION
            Err(e) => Err(e),
        }
    }
}

/// A short pin for WAL and SHM through first access. Release before
/// SQLite's last close so that SQLite can retire its own sidecars.
pub struct Sidecars {
    ids: [Option<FileId>; 2],
    _handles: Vec<File>,
}

impl Sidecars {
    /// Allow SQLite to have created missing files. Refuse replacement,
    /// disappearance or redirection of anything that was already there.
    pub fn verify(&self, store: &Store) -> io::Result<()> {
        let now = store.sidecars()?;
        for (before, after) in self.ids.iter().zip(now.ids) {
            if before.is_some() && *before != after {
                return Err(invalid());
            }
        }
        Ok(())
    }
}

/// A local Store or project record remains stable while its authority is read.
pub struct Record {
    _directory: Directory,
    file: File,
}
impl Record {
    /// Open one unaliased record, refusing writers and delete sharing.
    pub fn pin(path: &Path) -> io::Result<Self> {
        Self::open(path, 1).map(|(record, _)| record)
    }

    /// Require sole access to an existing empty session guard. Verify the
    /// identity on the same handle and keep it until settlement completes.
    pub fn exclusive_guard(path: &Path) -> io::Result<(Self, FileId)> {
        let (record, id) = Self::open(path, 0)?;
        if record.file.metadata()?.len() != 0 {
            return Err(invalid());
        }
        Ok((record, id))
    }

    fn open(path: &Path, share: u32) -> io::Result<(Self, FileId)> {
        let directory = Directory::parent(path)?;
        let file = OpenOptions::new()
            .read(true)
            .share_mode(share)
            .custom_flags(0x00200000)
            .open(path)?;
        let id = directory.verify(&file, path)?;
        Ok((
            Self {
                _directory: directory,
                file,
            },
            id,
        ))
    }
}

/// Capture the current physical file for the SQLite transaction fence.
/// The session already owns a checked and pinned parent chain.
pub fn identity(path: &Path) -> io::Result<FileId> {
    local(path)?;
    native::identity(&open_handle(path, false, false, false)?, false)
}

/// An exclusive cooperative byte lock, unrelated to SQLite's own locks.
pub struct Writer {
    // Pin the same directory chain and locked file through release. The
    // admission path and identity have already been checked.
    _parent: Directory,
    file: File,
    held: bool,
}

impl Writer {
    /// Return the same handle on failure so its owner can quarantine it.
    pub fn release(mut self) -> Result<(), Self> {
        self.held = false;
        if native::lane(&self.file, native::Action::Release).is_err() {
            Err(self)
        } else {
            Ok(())
        }
    }
}
impl Drop for Writer {
    fn drop(&mut self) {
        if self.held {
            let _ = native::lane(&self.file, native::Action::Release);
        }
    }
}

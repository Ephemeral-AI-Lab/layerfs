//! Stable NTFS inputs for a live SQLite Store. Each scan window, constructor
//! and final directory check pins its path against replacement. A caller
//! must keep the source unchanged for the whole import.
use super::{
    backing::{Backing, Stamp},
    namespace::ImportProgress,
};
use crate::{store::AddRequest, ProjectError as Error, ProjectResult as Result, SourceRefusal};
use layerfs_content::inode_leaf::InodeKind;
use layerfs_os::windows_store::Store;
use layerfs_persistence::StoreSelection;
use layerfs_storage::port::acquisition::{HostIdentity, EVIDENCE_BYTES};
use std::{
    fs::{self, File},
    io,
    os::windows::fs::MetadataExt,
    path::{Path, PathBuf},
    time::{Instant, UNIX_EPOCH},
};

pub(crate) struct Source {
    store: Store,
    root: PathBuf,
    _parents: Vec<File>,
    observed: Stamp,
}

fn admission(error: io::Error) -> Error {
    if error.kind() == io::ErrorKind::InvalidInput {
        Error::Unsupported
    } else {
        Error::Io(error)
    }
}

fn changed(path: &Path) -> Error {
    Error::refused(SourceRefusal::Changed, path)
}

fn checked(store: &Store, file: &File, path: &Path, dir: bool) -> Result<Stamp> {
    let id = store.init_identity(file, path, dir).map_err(admission)?;
    let info = file.metadata().map_err(Error::unreadable(path))?;
    if info.file_attributes() & 0x400 != 0 || info.is_dir() != dir || (!dir && !info.is_file()) {
        return Err(Error::Unsupported);
    }
    let invalid_time = || Error::refused(SourceRefusal::Mtime, path);
    let time = info
        .modified()?
        .duration_since(UNIX_EPOCH)
        .map_err(|_| invalid_time())?;
    // The evidence fields carry the creation time and attribute bits on
    // Windows. Only the mode and last write time enter portable metadata.
    Ok(Stamp {
        dev: id.volume.into(),
        ino: id.index,
        len: info.len(),
        mode: if dir {
            0o755
        } else if info.permissions().readonly() {
            0o444
        } else {
            0o644
        },
        mtime: time.as_secs().try_into().map_err(|_| invalid_time())?,
        mtime_nsec: time.subsec_nanos().into(),
        ctime: info.creation_time() as i64,
        ctime_nsec: info.file_attributes().into(),
    })
}

fn input(store: &Store, path: &Path, directory: bool) -> Result<File> {
    store.open_init_input(path, directory).map_err(|error| {
        if error.kind() == io::ErrorKind::InvalidInput {
            Error::Unsupported
        } else {
            Error::unreadable(path)(error)
        }
    })
}

// Only directory paths use this private backing format. Keep the scanned
// identity and evidence next to the path so a wide tree needs no handle
// table or unbounded map while directories await their turn.
pub(super) fn directory_row(mut path: Vec<u8>, stamp: Stamp) -> Vec<u8> {
    let id = stamp.identity();
    path.extend_from_slice(&id.device.to_be_bytes());
    path.extend_from_slice(&id.inode.to_be_bytes());
    path.extend_from_slice(&id.evidence);
    path
}

fn directory_parts(mut row: Vec<u8>) -> Result<(PathBuf, Stamp)> {
    let invalid = crate::error::malformed;
    let cut = row
        .len()
        .checked_sub(16 + EVIDENCE_BYTES)
        .ok_or_else(invalid)?;
    let bytes = &row[cut..];
    let id = HostIdentity {
        device: u64::from_be_bytes(bytes[..8].try_into().map_err(|_| invalid())?),
        inode: u64::from_be_bytes(bytes[8..16].try_into().map_err(|_| invalid())?),
        evidence: bytes[16..].try_into().map_err(|_| invalid())?,
    };
    row.truncate(cut);
    Ok((super::host_path(row)?, Stamp::from_identity(&id)))
}

impl Source {
    pub(crate) fn open(request: &AddRequest) -> Result<Self> {
        if Instant::now() >= request.deadline {
            return Err(Error::Deadline);
        }
        let StoreSelection::Sqlite(config) = &request.store else {
            return Err(Error::Unsupported);
        };
        let store = Store::open(&config.path)?;
        let root = request.source.clone();
        let parents = store.pin_init_source(&root).map_err(admission)?;
        let source = fs::canonicalize(&root)?;
        let parent = fs::canonicalize(config.path.parent().ok_or(Error::Unsupported)?)?;
        if parent.starts_with(&source) || source.starts_with(&parent) {
            return Err(Error::BackingInsideSource);
        }
        let folder = parents.last().ok_or(Error::Unsupported)?;
        let observed = checked(&store, folder, &root, true)?;
        Ok(Self {
            store,
            root,
            _parents: parents,
            observed,
        })
    }

    pub(super) fn root(&self) -> Stamp {
        self.observed
    }

    pub(super) fn path(&self) -> &Path {
        &self.root
    }

    fn pin(&self, path: &Path) -> Result<Vec<File>> {
        if !path.starts_with(&self.root) {
            return Err(crate::error::malformed());
        }
        self.store.pin_init_source(path).map_err(admission)
    }

    pub(super) fn directory(&self, row: Vec<u8>) -> Result<Directory<'_>> {
        let (path, observed) = directory_parts(row)?;
        let handles = self.pin(&path)?;
        let dir = Directory {
            store: &self.store,
            path,
            handles,
            observed,
        };
        dir.check()?;
        Ok(dir)
    }

    pub(super) fn check_directories(
        &self,
        backing: &Backing<'_>,
        progress: &mut ImportProgress,
    ) -> Result<()> {
        let mut rows = backing.directories();
        while let Some(dir) = rows.next()? {
            progress.tick()?;
            self.directory(dir.host_path)?;
        }
        Ok(())
    }

    pub(super) fn file(&self, path: &Path, expected: Stamp) -> Result<(File, Vec<File>)> {
        let parent = path.parent().ok_or_else(crate::error::malformed)?;
        let pinned = self.pin(parent)?;
        let file = input(&self.store, path, false)?;
        if !self.unchanged(&file, path, expected)? {
            return Err(changed(path));
        }
        Ok((file, pinned))
    }

    pub(super) fn unchanged(&self, file: &File, path: &Path, expected: Stamp) -> Result<bool> {
        Ok(checked(&self.store, file, path, false)? == expected
            && expected.dev == self.observed.dev)
    }
}

pub(super) struct Directory<'a> {
    store: &'a Store,
    path: PathBuf,
    handles: Vec<File>,
    observed: Stamp,
}

impl Directory<'_> {
    pub(super) fn path(&self) -> &Path {
        &self.path
    }

    pub(super) fn check(&self) -> Result<()> {
        let file = self.handles.last().ok_or(Error::Unsupported)?;
        if checked(self.store, file, &self.path, true)? != self.observed {
            return Err(changed(&self.path));
        }
        Ok(())
    }

    pub(super) fn observe(&self, entry: &fs::DirEntry) -> Result<(InodeKind, Stamp)> {
        let path = entry.path();
        let found = entry.metadata().map_err(Error::unreadable(&path))?;
        if found.file_attributes() & 0x400 != 0 || !(found.is_file() || found.is_dir()) {
            return Err(Error::Unsupported);
        }
        let dir = found.is_dir();
        let file = input(self.store, &path, dir)?;
        let observed = checked(self.store, &file, &path, dir)?;
        if observed.dev != self.observed.dev
            || observed.ctime != found.creation_time() as i64
            || (!dir && observed.len != found.len())
        {
            return Err(changed(&path));
        }
        Ok((
            if dir {
                InodeKind::Directory
            } else {
                InodeKind::RegularFile
            },
            observed,
        ))
    }
}

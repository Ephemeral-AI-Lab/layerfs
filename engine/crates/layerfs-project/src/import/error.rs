//! Typed construction, storage, history and host I/O failures.
use layerfs_content::filesystem::limits::MAXIMUM_NAME_BYTES;
use layerfs_content::{ContentError, PathName};
use layerfs_history::HistoryError;
use layerfs_storage::StorageError;
use std::{fmt, io, path::PathBuf};
/// Result of a namespace initialization operation.
pub type ProjectResult<T> = Result<T, ProjectError>;
/// A refused or failed initialization. Previously registered objects remain valid.
#[derive(Debug)]
pub enum ProjectError {
    /// A source entry was refused: `reason` names the check it failed and
    /// `path` the host entry.
    InvalidInput {
        /// The check the entry failed.
        reason: SourceRefusal,
        /// Host path of the refused entry.
        path: PathBuf,
    },
    /// The host could not read a source entry; every other host I/O failure,
    /// such as one of a working file, is `Io`.
    Unreadable {
        /// Host path of the entry.
        path: PathBuf,
        /// What the host answered.
        error: io::Error,
    },
    /// The source contains a kind the host importer cannot construct.
    Unsupported,
    /// The Store's folder is the source or lies inside it; nothing was begun.
    StoreInsideSource,
    /// A named construction/allocation bound was exceeded.
    Capacity,
    /// The rows of the source's entries would take more memory than an
    /// import may; nothing was published.
    TooManyEntries {
        /// Entries read until then.
        entries: u64,
    },
    /// The import's own record of its work contradicts itself.
    Inconsistent(&'static str),
    /// The host-provided operation deadline expired.
    Deadline,
    /// A constructor worker could not complete its handoff.
    WorkerUnavailable,
    /// Canonical construction failed.
    Content(ContentError),
    /// Storage failed, retaining uncertainty in its original typed carrier.
    Storage(StorageError),
    /// Catalog publication/allocation failed with its exact typed context.
    History(HistoryError),
    /// Host I/O failed.
    Io(io::Error),
}
/// Why Init refused a source entry.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SourceRefusal {
    /// The source is a symbolic link or not a directory.
    NotDirectory,
    /// The entry is a socket, FIFO or device file.
    Special,
    /// The entry's name is longer than a stored name may be; its bytes.
    NameLength(usize),
    /// The entry's name has a backslash or is not UTF-8 text.
    Name,
    /// Permission bits portable metadata cannot hold (set-user-ID or
    /// set-group-ID on any entry, the sticky bit on a regular file); the
    /// entry's `0o7777` bits.
    Mode(u32),
    /// Modification-time nanoseconds outside `0..1_000_000_000`.
    Mtime,
    /// The entry changed while Init read it, or a later path of one file
    /// no longer matches the first.
    Changed,
}
impl SourceRefusal {
    /// Refuses a host entry's name that LayerFS cannot store.
    pub fn check_name(name: &[u8]) -> Result<(), Self> {
        match PathName::from_bytes(name) {
            Ok(_) => Ok(()),
            Err(ContentError::PathLimitExceeded) => Err(Self::NameLength(name.len())),
            Err(_) => Err(Self::Name),
        }
    }
}
impl fmt::Display for SourceRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotDirectory => f.write_str("the source is not a directory"),
            Self::Special => f.write_str("a socket, FIFO or device file; Init takes regular files, directories and symbolic links"),
            Self::NameLength(bytes) => write!(
                f,
                "the name takes {bytes} bytes; LayerFS stores names of at most {MAXIMUM_NAME_BYTES} bytes of UTF-8"
            ),
            Self::Name => f.write_str(
                "LayerFS cannot store a name with a backslash or one that is not UTF-8 text",
            ),
            Self::Mode(mode) => write!(
                f,
                "mode {mode:04o} has bits LayerFS cannot store (set-user-ID, set-group-ID, or sticky on a file)"
            ),
            Self::Mtime => f.write_str("the modification time is out of range"),
            Self::Changed => f.write_str("the entry changed while Init read it"),
        }
    }
}
impl ProjectError {
    /// A refusal of the source entry at `path`.
    pub(crate) fn refused(reason: SourceRefusal, path: impl Into<PathBuf>) -> Self {
        Self::InvalidInput {
            reason,
            path: path.into(),
        }
    }
    /// The failure to read the source entry at `path`.
    #[cfg(unix)]
    pub(crate) fn unreadable(path: &std::path::Path) -> impl FnOnce(io::Error) -> Self + '_ {
        move |error| Self::Unreadable {
            path: path.to_owned(),
            error,
        }
    }
}
impl fmt::Display for ProjectError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "namespace Init: {self:?}")
    }
}
impl std::error::Error for ProjectError {}
impl From<io::Error> for ProjectError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}
#[cfg(unix)]
pub(crate) fn content(error: ContentError) -> ProjectError {
    ProjectError::Content(error)
}
#[cfg(unix)]
pub(crate) fn storage(error: StorageError) -> ProjectError {
    ProjectError::Storage(error)
}

use crate::process::invalid;
use std::{fs, io, os::windows::fs::MetadataExt};

/// An item in the controller's directory snapshot.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Entry {
    /// Exact, case-preserving ASCII leaf. No parent, drive or share.
    pub name: String,
    /// True only for an ordinary directory. Exclude links and special files.
    pub directory: bool,
}

impl TryFrom<fs::DirEntry> for Entry {
    type Error = io::Error;
    fn try_from(item: fs::DirEntry) -> io::Result<Self> {
        let meta = item.metadata().map_err(listing_error)?;
        if meta.file_attributes() & 0x400 != 0 || !(meta.is_file() || meta.is_dir()) {
            return Err(invalid());
        }
        let name = item.file_name().into_string().map_err(|_| invalid())?;
        if !name.is_ascii() {
            return Err(invalid());
        }
        Ok(Self {
            name,
            directory: meta.is_dir(),
        })
    }
}

pub(crate) fn listing_error(error: io::Error) -> io::Error {
    io::Error::new(error.kind(), "cannot read the controller directory")
}

/// The controller's answer to one rename. An unconfirmed answer is terminal.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Decision {
    /// Publication of this precise rename is confirmed.
    Renamed,
    /// The name is occupied and the request did not publish.
    Occupied,
    /// No conclusive reply. Do not repeat the operation.
    Unconfirmed,
}

/// Result of servicing at most one request.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Event {
    /// The wait expired before a request arrived.
    Idle,
    /// One controller decision. This cannot prove delivery to the view.
    Answered(Decision),
    /// The view closed and the broker acknowledged normal shutdown.
    Closed,
}

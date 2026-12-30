//! Responsibility-scoped implementation modules and reexports.
#[cfg(any(unix, windows))]
pub(crate) mod backing;
#[cfg(any(unix, windows))]
pub(crate) mod batch;
mod command_user;
pub(crate) mod error;
#[cfg(any(unix, windows))]
pub(crate) mod files;
#[cfg(unix)]
pub(crate) mod git_index;
pub(crate) mod hints;
#[cfg(any(unix, windows))]
pub(crate) mod namespace;
pub(crate) mod observe;
pub(crate) mod run;
#[cfg(any(unix, windows))]
pub(crate) mod scan;
#[cfg(unix)]
pub(crate) mod sha1;
#[cfg(unix)]
pub(crate) mod source;
#[cfg(windows)]
pub(crate) mod windows;

pub use command_user::CommandUser;

// The scanner and constructors keep one host-specific source for the import.
#[cfg(unix)]
pub(crate) use git_index::GitIndexes as Host;
#[cfg(windows)]
pub(crate) use windows::Source as Host;

/// Backing rows carry raw Unix paths or validated Windows UTF-8 paths.
#[cfg(any(unix, windows))]
fn host_path(bytes: Vec<u8>) -> Result<std::path::PathBuf, crate::ProjectError> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        Ok(std::ffi::OsString::from_vec(bytes).into())
    }
    #[cfg(windows)]
    {
        String::from_utf8(bytes)
            .map(Into::into)
            .map_err(|_| error::malformed())
    }
}

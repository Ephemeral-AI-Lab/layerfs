//! Responsibility-scoped implementation modules and reexports.
#[cfg(any(unix, windows))]
pub(crate) mod backing;
#[cfg(any(unix, windows))]
pub(crate) mod batch;
pub(crate) mod error;
#[cfg(any(unix, windows))]
pub(crate) mod files;
#[cfg(unix)]
pub(crate) mod git_index;
#[cfg(windows)]
#[path = "windows_index.rs"]
pub(crate) mod git_index;
pub(crate) mod hints;
#[cfg(any(unix, windows))]
mod host;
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
mod windows;

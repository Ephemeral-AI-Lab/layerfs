//! Responsibility-scoped implementation modules and reexports.
#[cfg(unix)]
pub(crate) mod backing;
#[cfg(unix)]
pub(crate) mod batch;
mod command_user;
pub(crate) mod error;
#[cfg(unix)]
pub(crate) mod files;
#[cfg(unix)]
pub(crate) mod git_index;
pub(crate) mod hints;
#[cfg(unix)]
pub(crate) mod namespace;
pub(crate) mod observe;
pub(crate) mod run;
#[cfg(unix)]
pub(crate) mod scan;
#[cfg(unix)]
pub(crate) mod sha1;
#[cfg(unix)]
pub(crate) mod source;
#[cfg(windows)]
pub(crate) mod windows;

pub use command_user::CommandUser;

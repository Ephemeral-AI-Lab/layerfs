//! Responsibility-scoped implementation modules and reexports.
#[cfg(unix)]
pub(crate) mod batch;
pub(crate) mod error;
#[cfg(unix)]
pub(crate) mod files;
#[cfg(unix)]
pub(crate) mod git_index;
pub(crate) mod observe;
#[cfg(unix)]
pub(crate) mod publish;
#[cfg(unix)]
pub(crate) mod rows;
pub(crate) mod run;
#[cfg(unix)]
pub(crate) mod scan;
#[cfg(unix)]
pub(crate) mod sha1;
#[cfg(unix)]
pub(crate) mod source;
#[cfg(unix)]
pub(crate) mod stamp;
#[cfg(unix)]
pub(crate) mod tree;

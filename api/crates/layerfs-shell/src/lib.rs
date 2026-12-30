//! One local Windows Shell view for an existing writable attachment.
//!
//! The controller owns the directory, credentials, lifetime and mutation.
//! Supply only the leaf names in one directory. Check the active binding and
//! submit each edit exactly once using the existing sibling rename operation.
//! Observe shutdown and drain the client before an independent Commit.
//!
//! The C++ companion and folder are built separately on Windows. There is
//! no loader or dependency in the Unix build of this crate.
#![forbid(unsafe_code)]
#![deny(missing_docs)]
#![cfg(windows)]

mod directory;
mod event;
mod process;

pub use directory::Directory;
pub use event::{Decision, Entry, Event};

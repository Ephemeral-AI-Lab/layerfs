//! What exists in the home and how it relates: the inventory reads by name
//! and the relationships no record stores (`inventory`).
#[doc(hidden)]
#[cfg(unix)]
pub mod capacity;
#[cfg(unix)]
pub(crate) mod get;
#[doc(hidden)]
#[cfg(unix)]
pub mod inventory;
#[doc(hidden)]
#[cfg(unix)]
pub mod list;
#[cfg(unix)]
pub mod overlay;
#[doc(hidden)]
#[cfg(unix)]
pub mod run_folder;
/// A Sandbox's state and a Workspace's, from records and daemon words.
pub mod state;
#[cfg(unix)]
pub mod stats;

//! The one node model `tree` and `doctor` share (layerfs-project#227 §1):
//! the ten kinds and their ids ([`kind`]), a node as the home's records
//! (and, for a worker machine's Workspaces, its worker) describe it
//! ([`Node`]), and the one children enumerator ([`children`]). `tree` and
//! `doctor` both walk with it, so the two cannot drift (D2); `tree` never
//! imports `doctor`.
#[cfg(unix)]
pub mod children;
pub mod kind;

#[cfg(unix)]
mod model;

#[cfg(unix)]
pub use children::locate;
#[cfg(unix)]
pub use model::{Children, Node};

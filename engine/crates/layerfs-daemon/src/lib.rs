//! The daemon: Workspaces (FUSE, kernel Attach/Ready, Commit, unmount) over
//! the Store service crate's Store and overlay. Store calls are not served
//! here; they run in the SDK's process (#352 F-020).
//!
//! Each Workspace owns one overlay connection behind one lock; a caller runs
//! its own short typed call under it and keeps exact failure custody and reply tickets.
//! Direct Store ports provide immutable data and conditional history transitions.
//! Control composes kernel Attach/Ready/unmount over the Fuse session owner;
//! command launch and supervision stay with the Sandbox or external executor.
#![forbid(unsafe_code)]

#[cfg(unix)]
mod operator;
mod ports;
pub use ports::{request as mount_request, Mounted};
#[cfg(unix)]
pub mod telemetry;
#[cfg(unix)]
pub use layerfs_store_service::store::install as shared_install;
pub use layerfs_store_service::store::{self, open as bootstrap};

pub use layerfs_store_service::{
    JobWork, OriginalInput, Owner, OwnerClient, OwnerConfig, OwnerError, OwnerStart, OwnerWork,
    ServiceClass, WorkspacePanic,
};

#[cfg(unix)]
pub mod workspace;

#[cfg(unix)]
pub mod application;
#[cfg(windows)]
pub mod windows;
#[cfg(windows)]
pub use windows as application;
#[cfg(unix)]
pub mod install;

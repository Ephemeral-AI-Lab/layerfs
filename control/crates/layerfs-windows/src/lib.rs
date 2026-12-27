//! Experimental Windows control with independent native and WSL SMB routes.
#![cfg(windows)]
#![forbid(unsafe_code)]
mod channel;
mod checkpoint;
pub use checkpoint::restore;
mod local;
pub use layerfs_winfsp::Drive;

pub use layerfs_daemon::windows::MountOptions;
mod recovery;
pub use recovery::recover;
mod postgres;
pub mod smb;
pub use layerfs_win32::child::daemon_path;
pub use postgres::connect;
mod store;
pub use channel::{doctor as daemon_doctor, mount, request};
pub use local::{Home, Result};
pub use store::{create, doctor, fork, initialize};

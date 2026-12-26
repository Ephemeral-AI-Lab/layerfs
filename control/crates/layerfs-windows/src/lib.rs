//! Experimental Windows control with independent native and WSL SMB routes.
#![cfg(windows)]
#![forbid(unsafe_code)]
mod automatic;
mod channel;
mod checkpoint;
pub use checkpoint::restore;
mod local;
pub use layerfs_winfsp::Drive;

mod options;
pub use options::MountOptions;
mod recovery;
pub use recovery::recover;
mod session;
pub mod smb;
mod store;
pub use channel::{mount, request};
pub use local::{Home, Result};
pub use session::serve;
pub use store::{create, doctor, fork, initialize};

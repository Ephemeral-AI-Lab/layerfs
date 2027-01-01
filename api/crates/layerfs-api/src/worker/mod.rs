//! The worker protocol (`layerfs-machine`), the guest worker's server
//! (`serve`) and the host worker's (`layerfs-store`), for the front ends
//! and their tests.
pub(crate) mod connection;
#[cfg(feature = "worker-fault")]
pub mod fault;
#[cfg(all(feature = "machine", any(target_os = "macos", target_os = "linux")))]
pub mod host;
pub(crate) mod ops;
pub mod serve;

#[cfg(all(feature = "machine", any(target_os = "macos", target_os = "linux")))]
pub use host::serve_host;
pub use layerfs_machine::route::*;
pub use serve::{prepare_network, serve, serve_with_incarnation};

//! Process runtime: each environment is a private directory on this
//! kernel and each Store's daemon one process in it, with no container,
//! image or Engine. It runs every Sandbox on macOS (loopback NFS) and, on
//! Linux, only the built-in host environment (host mode: FUSE through
//! the setuid `fusermount3`, the daemon's `fuse-user` route); every other
//! Linux Sandbox runs in namespaces.
//!
//! It is for a machine that is itself the isolation boundary (a microVM, a
//! CI job, a developer's own computer). It isolates nothing: the daemon and
//! its commands share this kernel's processes, network, users and
//! filesystem with everything else on it, and run as the calling user.
//! What commands leave running ends with the environment. One attempt per
//! operation; nothing is retried.
//!
//! Its adapter (stored name `"process"`, capabilities) builds on every Unix
//! host; the backend itself on macOS and Linux.
mod adapter;
pub(crate) mod instance;
#[cfg(target_os = "linux")]
pub(crate) mod linux;
#[cfg(target_os = "macos")]
pub(crate) mod macos;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod provider;
pub(crate) use adapter::ADAPTER;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub use instance::handle::Sandbox;
/// This OS's mount facts for a process daemon's mounts.
#[cfg(target_os = "linux")]
pub(crate) use linux as host_os;
#[cfg(target_os = "macos")]
pub(crate) use macos as host_os;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub use provider::ProcessProvider;

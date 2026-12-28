//! `docker`: the built-in machine whose kernel is Docker's (Docker Desktop's
//! VM, or the Linux host). On macOS and Linux its worker is one detached,
//! privileged container behind a secret on a loopback-published port, which
//! opens its sqlite Stores in a Docker volume (DECISIONS, H §7.7 row) and
//! runs `namespaces` Sandboxes inside itself as a VM's worker does (D-8).
//! Docker through WSL2 (Windows) is not designed and answers `Unsupported`.
#[cfg(unix)]
mod adapter;
#[cfg(unix)]
mod cli;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) mod image_cache;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) mod lifecycle;
mod profile;
#[cfg(unix)]
pub(crate) mod socket;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) mod status;
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
#[cfg(unix)]
pub(crate) mod unsupported;
#[cfg(unix)]
pub(crate) use adapter::ADAPTER;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) use image_cache::cached_image;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) use lifecycle::{load_image, start, stop};
pub(crate) use profile::PROFILE;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) use status::{guest, provider_state, status, volumes};
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
#[cfg(unix)]
pub(crate) use unsupported::{
    cached_image, guest, load_image, provider_state, start, status, stop,
};

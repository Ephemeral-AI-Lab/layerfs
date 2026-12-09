//! Launching a Sandbox: its local process and the provider facade that
//! starts its daemon and connects to it.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[doc(hidden)]
pub mod boot;
/// The Sandbox side of `machine start` over a worker of another build.
#[cfg(feature = "machine")]
#[doc(hidden)]
pub mod carry;
#[cfg(unix)]
mod connection;
pub(crate) mod create;
pub use create::{ensure_host, store_allowed, workspaces_bound, workspaces_k};
pub use remove::settle_dead as settle_remove;
/// The forced close of a `native` Sandbox, from its own records alone.
pub mod force_remove;
#[cfg(unix)]
pub(crate) mod launch;
/// The Sandbox side of `machine stop --force`.
#[cfg(feature = "machine")]
pub(crate) mod machine_stop;
#[doc(hidden)]
pub mod mount_intents;
pub mod network;
/// What a placement checks before it reclaims or starts a daemon.
pub(crate) mod reclaim_checks;
#[doc(hidden)]
pub mod registry;
pub(crate) mod remove;
/// `sandbox.create` with `revive`, on the side that runs the Sandbox.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) mod revive;
#[doc(hidden)]
pub mod serve;
#[cfg(unix)]
#[doc(hidden)]
pub mod startup;
#[cfg(unix)]
pub use launch::{ProviderCreate, ProviderFailure, ProviderSandbox};
#[cfg(unix)]
pub use startup::SandboxApi;
#[cfg(unix)]
pub use startup::{SandboxCause, SandboxPhase};

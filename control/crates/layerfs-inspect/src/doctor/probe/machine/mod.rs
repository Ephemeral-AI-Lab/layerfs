//! The machine probe (layerfs-project#227 §2.3; from `machine/doctor.rs`),
//! in the order of its checks:
//!
//! - `machine.provider` ([`provider`]): its record, operation and
//!   provider, 5 s; an error stops the probe, a stopped machine's notice
//!   is outranked by any later error or warning;
//! - `machine.daemon` on the host machine ([`install::host_daemon`]);
//! - `machine.allow_other` on the host machine of WSL2 ([`share`]): a
//!   notice that Windows programs cannot open its host mounts until
//!   `/etc/fuse.conf` allows `--allow-other` (#1207);
//! - `machine.bundle` on a worker machine ([`install::bundle`]);
//! - `machine.disk` on a running worker machine ([`disk`]): free space on
//!   its data disk, from its provider or, when the provider does not say,
//!   one read-only ping of its worker.
//!
//! Its worker's hello is the worker probe's. Nothing is started, stopped
//! or written. Leftover network links and Docker volume labels are no
//! doctor check: `machine get --with live` shows them.
pub mod disk;
#[cfg(feature = "machine")]
pub mod install;
#[cfg(feature = "machine")]
pub mod provider;
mod run;
pub mod share;

pub use run::{probe, DISK};

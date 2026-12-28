//! The `machine` family (H §7.1, §7.2): records in `machine/<name>/`, the
//! built-in `native` and `docker`, VMs created by name, and the worker
//! client (cut from `layerfs-control` by
//! layerfs-project#104). The adapters that make and start machines are
//! `platform/` (the support table is `table/`; #828 joined the
//! `layerfs-platform` driver in); this crate also writes the records and keeps
//! `Exists`, `InUse` and each record's `op` (`Busy`, `Unresolved`). What a
//! machine holds (its Stores and Sandboxes) comes from the caller
//! ([`MachineUsers`], [`Related`]). Without the `machine` feature (the guest worker's build)
//! the machine calls are not built.
#![forbid(unsafe_code)]
#![deny(missing_docs)]

pub(crate) mod lifecycle;
/// The platform driver: one adapter per machine kind, for the Sandbox and
/// Store code that reaches a machine's adapters through its machine
/// (layerfs-project#106).
#[cfg(feature = "machine")]
pub mod platform;
#[doc(hidden)]
pub mod record;
pub mod route;
pub mod setup;
pub mod status;
#[doc(hidden)]
pub mod table;
mod test_wait;
#[cfg(all(feature = "machine", unix))]
mod update;
pub(crate) mod users;
#[cfg(all(feature = "machine", unix))]
pub mod with_users;

#[cfg(all(feature = "machine", unix))]
pub use lifecycle::boot::{recorded as worker_endpoint, running};
#[cfg(all(feature = "machine", unix))]
pub use lifecycle::create::{create, MachineCreate, STOCK};
#[cfg(feature = "machine")]
pub use lifecycle::progress::Phases;
#[cfg(all(feature = "machine", unix))]
pub use lifecycle::remove::remove;
#[cfg(all(feature = "machine", unix))]
pub use lifecycle::settle::touch as settle_dead;
#[cfg(all(feature = "machine", unix))]
pub use lifecycle::start::{done, start, with_closed};
#[cfg(all(feature = "machine", unix))]
pub use lifecycle::stop::{stop, with_stopped, STOP_PHASES};
#[cfg(all(feature = "machine", unix))]
pub use platform::available::platforms;
#[cfg(all(feature = "machine", unix))]
pub use record::adapter_spec::{
    docker_socket, machine_of, provider_spec as machine_provider_spec, refusal as machine_refusal,
    spec as machine_spec, tools as machine_tools, vm_name,
};
#[cfg(feature = "machine")]
pub use record::built_ins::ensure_built_ins;
pub use route::runs_here::{in_process, none_in_process, provided, runs_here};
#[cfg(all(feature = "machine", unix))]
pub use setup::bundle::bundle;
pub use setup::bundle::{
    bundle_beside, bundle_dir, bundle_place, daemon_beside, host_daemon, host_daemon_place,
    IMAGE_ARCHIVE,
};

#[cfg(all(feature = "machine", unix))]
pub use setup::default_image::docker_default;
#[cfg(all(feature = "machine", unix))]
pub use status::get::get;
#[cfg(all(feature = "machine", unix))]
pub use status::list::list;
#[doc(hidden)]
pub use test_wait::{shorter, test_wait};
#[cfg(all(feature = "machine", unix))]
pub use update::{update, MachineUpdate};
pub use users::{Closed, MachineUsers, Reach, Related};

/// The machine lifecycle lock, shared by the spanning forced-stop call.
#[cfg(all(feature = "machine", unix))]
pub use lifecycle::boot::start_lock as force_stop_lock;
#[cfg(all(feature = "machine", unix))]
pub use lifecycle::force_stop::force_record;

//! The Sandbox side's records (typed by layerfs-project#108; layout 4): a
//! Sandbox's `record.json` (`sandbox`), its daemons as its home keeps them
//! (`entry`, the record's `daemons`), what reopens its environment and each
//! daemon (`daemon`: the record's `environment` field and each
//! `daemon/<store>/record.json`), each Workspace's `workspace/<id>.json`
//! (`workspace`)
//! and the machine-level retired tombstone
//! `machine/<machine>/sandbox-retired/<name>.json` (`tombstone`), written
//! before a close or remove deletes the Sandbox record. Each is typed field
//! by field; its codec, on `layerfs_home::record::fields`, is the only place it
//! meets a value, and keeps the JSON as read.
/// The built-in host environment (host mode).
pub mod built_ins;
mod daemon;
#[doc(hidden)]
pub mod discovery;
mod entry;
pub mod exec;
mod lookup;
#[doc(hidden)]
pub mod reopen;
mod sandbox;
/// What interrupted Sandbox starts and removals left in a run root, removed
/// where nothing can own it (spec v20).
pub mod sweep;
mod tombstone;
mod turn;
#[doc(hidden)]
pub mod unmount_guard;
mod workspace;

pub use daemon::{DaemonRecord, Local, MOUNT_PROTOCOL};
pub use entry::DaemonEntry;
pub(crate) use sandbox::lock_within;
pub use sandbox::{
    incomplete_create_refusal, lock, lock_in, mount_place, sandbox, sandboxes, SandboxRecord,
    LAYOUT,
};
pub use tombstone::{
    drop_retired, retire, retire_in, retire_reported, unretired, SandboxTombstone,
};
pub use workspace::{WorkspaceRecord, WorkspaceScope};

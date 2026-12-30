// Exercises the Unix worker server and its Store operations.
#![cfg(unix)]
mod doctor_sandbox;
mod get_live;
mod local_root_modes;
mod project_delete;
mod project_unrecorded;
#[path = "../support/root.rs"]
mod root;
#[path = "../../../../../control/crates/layerfs-machine/tests/support/shortened.rs"]
mod shortened;
mod store_compact;
mod store_doctor;
mod store_repair;
mod store_repair_live;
mod store_transfer_recovery;
mod sweep_run_root;
#[path = "../support/worker_store.rs"]
mod worker_store;
mod workspaces;

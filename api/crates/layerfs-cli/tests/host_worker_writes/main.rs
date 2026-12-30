// The CLI worker and its Unix socket transport are built on Unix.
#![cfg(unix)]
mod bounds;
mod empty_guards;
#[path = "../support/host_worker.rs"]
mod fixture;
mod postgresql;
#[path = "../support/host_worker_proof.rs"]
mod proof;
mod queue;
#[path = "../../../layerfs-api/tests/support/root.rs"]
mod root;
mod streamed;
#[path = "../support/host_writes.rs"]
mod writes;

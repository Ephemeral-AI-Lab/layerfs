// The CLI worker and its Unix socket transport are built on Unix.
#![cfg(unix)]
mod calls;
#[path = "../support/host_worker.rs"]
mod fixture;
mod mixed;
#[path = "../support/host_worker_proof.rs"]
mod proof;
#[path = "../../../layerfs-api/tests/support/root.rs"]
mod root;
mod writes;

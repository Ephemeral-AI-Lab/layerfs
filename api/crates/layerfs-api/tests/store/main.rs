// These tests exercise Unix Store administration and worker lifetimes.
#![cfg(unix)]
mod doctor_busy;
mod doctor_read_only;
mod family;
#[path = "../support/invariants.rs"]
mod invariants;
mod kind;
mod lifecycle;
mod list_servers;
#[path = "../support/postgres_url.rs"]
mod postgres_url;
mod projects;
#[path = "../support/root.rs"]
mod root;
mod routes;
mod stats;
#[path = "../../../../../control/crates/layerfs-machine/tests/support/thread_limit.rs"]
mod thread_limit;
mod threads;
mod transfer_crash;
mod upgrade;
mod upgrade_fresh;
#[path = "../support/upgrade.rs"]
mod upgrade_support;
mod worker_mismatch;

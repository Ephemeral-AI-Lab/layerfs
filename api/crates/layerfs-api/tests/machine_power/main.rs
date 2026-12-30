// Machine power calls and their executable fixtures require Unix.
#![cfg(unix)]
mod docker_default_image;
mod force;
mod no_start;
#[path = "../support/root.rs"]
mod root;
mod settle;
mod settle_start_stop;
#[path = "../../../../../control/crates/layerfs-machine/tests/support/shortened.rs"]
mod shortened;
mod start_stop;
mod take_down;
mod worker_dial;

#[cfg(feature = "machine")]
#[path = "../support/env.rs"]
mod env;
#[cfg(feature = "machine")]
use env::env_lock;

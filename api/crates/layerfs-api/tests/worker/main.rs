// Exercises the Unix worker server and its Store operations.
#![cfg(unix)]
mod fd_limit;
mod frames;
mod layout;
mod lifecycle;
mod project_record;
mod root;
#[path = "../../../../../control/crates/layerfs-machine/tests/support/shortened.rs"]
mod shortened;
mod stage_parts;

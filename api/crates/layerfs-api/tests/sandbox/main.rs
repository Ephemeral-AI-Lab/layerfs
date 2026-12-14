mod dead_daemon;
mod environments;
mod exec_background;
mod family;
mod get_no_lease;
mod host_mode;
mod lost;
mod machines;
mod records;
mod retired_docker;
#[path = "../support/root.rs"]
mod root;
mod run_root_live;
mod settle;
mod sweep_points;
mod workspace_names;

#[cfg(feature = "machine")]
#[path = "../support/env.rs"]
mod env;
#[cfg(feature = "machine")]
use env::env_lock;

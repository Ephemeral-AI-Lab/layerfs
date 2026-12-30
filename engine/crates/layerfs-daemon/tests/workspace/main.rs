mod control_root;
#[cfg(unix)]
mod databases;
mod doctor_registry;
#[cfg(unix)]
#[allow(dead_code)]
#[path = "../support/install/control_fixture.rs"]
mod fixture;
#[cfg(unix)]
mod idle_ending;
#[cfg(unix)]
mod mount_holders;
#[cfg(unix)]
mod named_mount;
#[cfg(unix)]
mod operator_list_workspaces;
#[cfg(unix)]
mod operator_pending_merge;
#[cfg(unix)]
#[allow(dead_code)]
#[path = "../support/install/host.rs"]
mod support;
#[cfg(unix)]
mod writeback_refusal;

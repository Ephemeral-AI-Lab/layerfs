mod answer;
mod check_codes;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod doctor_748;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod doctor_749;
mod doctor_broken_workspace;
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[path = "../standalone/doctor_remedy_proofs.rs"]
mod doctor_remedy_proofs;
mod home_folder;
mod home_layout;
mod home_move;
#[path = "../../../layerfs-store/tests/support/doctor_s3.rs"]
mod peer;
mod probe_bucket;
mod probe_daemon;
mod probe_home;
mod probe_machine;
mod probe_machine_share;
mod probe_project;
mod probe_sandbox;
mod probe_store;
mod probe_store_reach;
mod probe_worker;
mod probe_workspace;
mod remedy_table;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use probe_store::store_holders;
#[path = "../../../layerfs-machine/tests/support/thread_limit.rs"]
mod thread_limit;
mod tree;
mod walk;

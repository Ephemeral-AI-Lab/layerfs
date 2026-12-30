#[allow(dead_code)]
#[path = "../support/verify/adversary.rs"]
mod adversary;
mod bind_named_fault;
#[cfg(unix)]
mod copied_folder;
mod counts;
mod edit_large;
#[allow(dead_code)]
#[path = "../support/fault/proxy.rs"]
mod fault_proxy;
mod kept_markers;
mod lost_merges;
mod lost_slots;
mod merge_stamp;
mod named_refusals;
mod planned_files;
mod planned_paths;
#[cfg(unix)]
mod recursive_kinds;
#[path = "../support/verify/round_trips.rs"]
mod rt;
mod streamed;

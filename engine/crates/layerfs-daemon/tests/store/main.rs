#[cfg(unix)]
#[allow(dead_code)]
#[path = "../support/installed_store.rs"]
mod installed;
#[cfg(unix)]
#[allow(dead_code)]
#[path = "../support/rigs/namespace_model.rs"]
mod model;
#[cfg(target_os = "linux")]
#[allow(dead_code)]
#[path = "../support/mounted.rs"]
mod mounted;
#[cfg(target_os = "linux")]
#[allow(dead_code)]
#[path = "../support/mounted_commit.rs"]
mod rig;
#[cfg(target_os = "linux")]
#[allow(dead_code)]
#[path = "../support/install/host.rs"]
mod support;
#[cfg(unix)]
/// The Store service's in-process SDK fixture over its own installed Store;
/// `sdk.rs` reaches its sibling `installed`, so the pair keeps one parent.
#[path = "../../../layerfs-store-service/tests/support"]
mod sdk {
    #[allow(dead_code)]
    #[path = "installed_store.rs"]
    pub mod installed;
    #[allow(dead_code)]
    #[path = "sdk.rs"]
    pub mod support;
}
#[cfg(unix)]
mod commit;
#[cfg(unix)]
mod concurrent_commits;
mod dirty_mapping;
#[cfg(unix)]
mod file_digests;
#[cfg(unix)]
mod lane_merge;
#[cfg(unix)]
mod merge_report;
mod port_call;
mod postgres_unreachable;
mod producer_profile;
#[cfg(unix)]
mod read_pause;
#[cfg(unix)]
mod reader_lifecycle;
#[cfg(unix)]
mod reader_slot;
/// Prepare the request tests through the native Windows Store API.
#[cfg(windows)]
#[path = "windows.rs"]
mod sdk;
#[cfg(unix)]
mod shared_cache_pressure;

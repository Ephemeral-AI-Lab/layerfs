//! Linux FUSE mount tests of the daemon's `mounted_commit` area, one module per topic.
#![cfg(target_os = "linux")]
mod agent_search;
#[cfg(target_os = "linux")]
#[allow(dead_code)]
#[path = "../support/complete/bytes.rs"]
mod bytes;
mod changed_activity;
mod changed_again;
mod changed_names;
mod changed_partial;
mod changed_random;
mod commit;
mod conflict_markers;
mod failures;
mod first_scan;
#[cfg(target_os = "linux")]
#[allow(dead_code)]
#[path = "../support/complete/fixture.rs"]
mod fixture;
#[cfg(target_os = "linux")]
#[allow(dead_code)]
#[path = "../support/gate/history.rs"]
mod history_gate;
mod install;
#[cfg(target_os = "linux")]
#[allow(dead_code)]
#[path = "../support/installed_store.rs"]
mod installed;
mod late_lookup;
mod merge_mtime;
#[cfg(target_os = "linux")]
#[allow(dead_code)]
#[path = "../support/rigs/namespace_model.rs"]
mod model;
#[cfg(target_os = "linux")]
#[allow(dead_code)]
#[path = "../support/mounted.rs"]
mod mounted;
#[cfg(target_os = "linux")]
#[allow(dead_code)]
#[path = "../support/mutating.rs"]
mod mutating;
mod no_open;
mod orphan;
mod parallel;
mod random_merge;
#[cfg(target_os = "linux")]
#[path = "../../../layerfs-store-service/tests/support/reclaim_pin.rs"]
mod reclaim_pin;
mod recognizer;
mod replaced_open;
mod rewind;
#[cfg(target_os = "linux")]
#[allow(dead_code)]
#[path = "../support/mounted_commit.rs"]
mod rig;
#[cfg(target_os = "linux")]
#[allow(dead_code)]
#[path = "../support/gate/store.rs"]
mod store_gate;
#[cfg(target_os = "linux")]
#[allow(dead_code)]
#[path = "../support/install/host.rs"]
mod support;

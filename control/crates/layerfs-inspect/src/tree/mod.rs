//! `tree` (layerfs-project#227 §2.1, §3.1): nested nodes from the home's
//! records plus, for a worker machine, one read of that worker's Workspace
//! records. It walks with `node` and never imports `doctor`.
pub mod build;
pub mod workspaces;

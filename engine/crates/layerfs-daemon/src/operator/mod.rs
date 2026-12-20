//! Backend calls about this daemon's Workspaces; backend Store calls run
//! in the SDK's process (layerfs-store-service).
mod dispatch;
pub(crate) use dispatch::{admits, dispatch};
pub(crate) use layerfs_store_service::families::operator::list_workspaces::{
    snapshot, workspaces_for_stack, WorkspaceView,
};

mod get_storage;
mod list_changed;
pub(crate) mod list_changes;

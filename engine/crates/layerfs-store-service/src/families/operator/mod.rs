//! Operator reads: the Store's statistics and a daemon's Workspace list.
pub mod list_workspaces;
pub mod storage;
pub use list_workspaces::{workspaces_for_stack, WorkspaceView};

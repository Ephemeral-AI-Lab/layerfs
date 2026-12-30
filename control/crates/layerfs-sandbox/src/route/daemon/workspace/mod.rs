//! A Sandbox's Workspaces over its daemon channel: mount, commit, status
//! and unmount, with exact logical and kernel readiness.
mod commit;
mod mount;
mod recovery;
mod status;
mod unmount;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
mod windows_drive;
pub use commit::CommitReply;
pub use mount::BoundWorkspace;
pub use mount::WorkspaceApi;
pub use mount::{MountFailure, MountedWorkspace};
pub use status::Observed;
pub use unmount::Unmounted;
#[cfg(windows)]
pub use windows_drive::{WindowsDriveError, WindowsNfsDrive};

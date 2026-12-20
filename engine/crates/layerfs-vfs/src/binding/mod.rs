//! Responsibility-scoped implementation modules and reexports.
pub(crate) mod install;
pub(crate) mod pins;
pub(crate) mod serials;
pub(crate) mod state;
pub(crate) mod view;
pub use pins::{KernelPins, Pin, PinFence};
pub use state::{Workspace, WorkspaceError, WorkspaceResult};
mod route;
pub use route::Route;

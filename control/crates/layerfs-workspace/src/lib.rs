//! A Sandbox's Workspaces: the `workspace` calls, the executing side of
//! them and the unmount guard.
#![forbid(unsafe_code)]
pub mod answers;
#[cfg(unix)]
pub mod exec;
#[cfg(unix)]
pub mod list;
pub mod machine;
pub mod route;

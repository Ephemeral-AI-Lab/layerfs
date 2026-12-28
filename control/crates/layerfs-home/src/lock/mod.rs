//! The home's locks: the home lock (`home`), a per-entity lock (`entity`),
//! the `flock` both take, and the poison-tolerant lock of a process table
//! (`mutex`).
#[cfg_attr(windows, path = "entity_windows.rs")]
pub mod entity;
#[cfg(unix)]
pub mod flock;
#[cfg_attr(windows, path = "home_windows.rs")]
pub mod home;
pub mod mutex;

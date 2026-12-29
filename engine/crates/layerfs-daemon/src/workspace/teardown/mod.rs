//! The daemon side of `workspace.unmount` and force unmount.
pub(crate) mod forced;
#[cfg(target_os = "linux")]
pub(crate) mod kernel_detach;
pub(crate) mod normal;

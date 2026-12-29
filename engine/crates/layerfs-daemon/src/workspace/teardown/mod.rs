//! Destructive unmount and logical retirement.
pub(crate) mod close;
pub(crate) mod forced;
#[cfg(target_os = "linux")]
pub(crate) mod kernel_detach;

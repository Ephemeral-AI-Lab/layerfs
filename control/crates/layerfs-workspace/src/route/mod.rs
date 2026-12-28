#[cfg(unix)]
#[doc(hidden)]
pub mod direct;
#[cfg(unix)]
#[doc(hidden)]
pub mod dispatch;
#[cfg(unix)]
#[doc(hidden)]
pub mod send;

mod request;
#[cfg(windows)]
#[path = "windows.rs"]
pub mod send;

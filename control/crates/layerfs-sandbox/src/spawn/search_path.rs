//! The search path a local daemon and its commands start with: a container's
//! for a namespaces Sandbox, this process's own for a process one (macOS,
//! and the host environment on Linux).
use std::ffi::OsString;

/// A container's search path: what a local daemon and its commands start with
/// on Linux, where the local runtime stands in for a container.
const CONTAINER_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

/// The search path a namespaces daemon and its commands start with,
/// before a command's own environment: [`CONTAINER_PATH`], whatever this
/// process has.
#[cfg(target_os = "linux")]
pub(crate) fn search_path() -> OsString {
    OsString::from(CONTAINER_PATH)
}

/// The search path a process daemon (every macOS one, and the host
/// environment's on Linux) and its commands start with: this process's own
/// `PATH`, then on Linux [`CONTAINER_PATH`] after it, so the daemon finds
/// the setuid `fusermount3` wherever the caller's path leads; without
/// one, or an empty one, [`CONTAINER_PATH`] (and on macOS Homebrew's
/// `/opt/homebrew/bin`).
pub(crate) fn host_search_path() -> OsString {
    let fallback = match cfg!(target_os = "macos") {
        true => format!("{CONTAINER_PATH}:/opt/homebrew/bin"),
        false => CONTAINER_PATH.to_owned(),
    };
    match std::env::var_os("PATH") {
        Some(path) if !path.is_empty() && cfg!(target_os = "macos") => path,
        Some(path) if !path.is_empty() => {
            let mut joined = path;
            joined.push(":");
            joined.push(CONTAINER_PATH);
            joined
        }
        _ => OsString::from(fallback),
    }
}

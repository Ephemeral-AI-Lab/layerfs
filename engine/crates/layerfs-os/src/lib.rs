//! What this kernel reports: the local process identity the home and the
//! drivers share (`process`), the macOS mount table under a deadline and
//! bounded host-name resolution (`network`) and the Sandbox runtime layer
//! the process runs under (`runtime`), and on Linux what lets other
//! identities enter a host mount (`share`).
// unsafe only in process/darwin.rs (macOS process facts come from
// proc_pidinfo, a system call: `ps` is setuid, which Seatbelt refuses),
// process/inherit.rs (a spawned child's descriptors marked close-on-exec
// between fork and exec, #833) and process/exit_on.rs (a signal handler
// that ends the process with a chosen code, layerfs-project#373)
#![deny(unsafe_code)]
#![deny(missing_docs)]
#[cfg(target_os = "macos")]
pub(crate) mod mount_table;
pub mod network;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod process;
pub mod runtime;
#[cfg(target_os = "linux")]
pub mod share;

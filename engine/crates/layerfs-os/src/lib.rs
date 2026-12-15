//! What this kernel reports: the local process identity the home and the
//! drivers share (`process`), the macOS mount table under a deadline and
//! bounded host-name resolution (`network`) and the Sandbox runtime layer
//! the process runs under (`runtime`), and on Linux what lets other
//! identities enter a host mount (`share`).
// unsafe only in process/darwin.rs (macOS process facts come from
// proc_pidinfo, a system call: `ps` is setuid, which Seatbelt refuses),
// process/darwin_di2.rs (DiskImages2.framework dlopen/objc_msgSend guarded
// by class_respondsToSelector, plus IOKit/DiskArbitration queries),
// process/inherit.rs (a spawned child's descriptors marked close-on-exec
// between fork and exec, #833), process/exit_on.rs (a signal handler
// that ends the process with a chosen code, layerfs-project#373) and
// process/trim.rs (glibc's malloc_trim, layerfs-project#352)
#![deny(unsafe_code)]
#![deny(missing_docs)]
pub mod macos_route;
#[cfg(target_os = "macos")]
pub(crate) mod mount_table;
pub mod network;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod process;
pub mod runtime;
pub mod share;

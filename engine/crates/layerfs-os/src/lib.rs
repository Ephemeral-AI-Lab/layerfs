//! What this kernel reports: the local process identity the home and the
//! drivers share (`process`), the macOS mount table under a deadline and
//! bounded host-name resolution (`network`) and the Sandbox runtime layer
//! the process runs under (`runtime`), and on Linux what lets other
//! identities enter a host mount (`share`).
// unsafe only in process/darwin.rs (macOS process facts come from
// proc_pidinfo, a system call: `ps` is setuid, which Seatbelt refuses),
// process/inherit.rs (a spawned child's descriptors marked close-on-exec
// between fork and exec, #833), process/exit_on.rs (a signal handler
// that ends the process with a chosen code, layerfs-project#373) and
// process/trim.rs (glibc's malloc_trim, layerfs-project#352) and
// process/windows_stdio.rs (CLI standard stream inheritance),
// windows_drive.rs (one read-only QueryDosDeviceW for the current logon)
// windows_rename.rs (one synchronous same-directory rename),
// windows_credential.rs (per-user credential protection) and
// windows_store/native.rs (NTFS checks, writer lock and terminal Workspace disposal).
#![deny(unsafe_code)]
#![deny(missing_docs)]
pub mod accept;
pub mod clock;
#[cfg(target_os = "macos")]
pub(crate) mod mount_table;
pub mod network;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub mod process;
pub mod random;
pub mod runtime;
pub mod share;

#[cfg(windows)]
pub mod windows_credential;
#[cfg(windows)]
pub mod windows_drive;
#[cfg(windows)]
pub mod windows_nfs;
#[cfg(windows)]
pub mod windows_rename;
#[cfg(windows)]
pub mod windows_store;

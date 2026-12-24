//! A local process as records and Sandboxes name it (moved from the Sandbox
//! driver, layerfs-project#112): its id, kernel start time and boot, read
//! from `/proc` on Linux (`linux.rs`) and `proc_pidinfo`/`sysctl` on macOS
//! (`darwin.rs`, an audited `unsafe` file), a spawned child kept from
//! inheriting this process's descriptors (`inherit.rs`, another audited
//! `unsafe` file, #833), a signal that ends the process with a chosen code
//! (`exit_on.rs`, the third, layerfs-project#373), and the retained
//! child custody both the daemon's NFS helpers and the macOS driver's
//! `umount -f` use after a KILL (`retained.rs`), and the macOS mount table
//! under a deadline (`mount_table.rs`), and freed heap memory given back to
//! the kernel (`trim.rs`, the fourth audited file, layerfs-project#352). It
//! sits below the
//! control layer so the home and the drivers share it without an edge
//! between them.
#[cfg(target_os = "macos")]
mod darwin;
#[cfg(unix)]
mod exit_on;
mod identity;
#[cfg(unix)]
mod inherit;
#[cfg(target_os = "linux")]
mod linux;
mod retained;
mod trim;
#[cfg(target_os = "macos")]
pub use super::mount_table::mount_table;
#[cfg(target_os = "macos")]
pub use darwin::{boot, processes, stat, sync_volume_wait};
#[cfg(unix)]
pub use exit_on::exit_on;
pub use identity::{pid, LocalProcess, Stat};
#[cfg(unix)]
pub use inherit::close_inherited;
#[cfg(target_os = "linux")]
pub use linux::{boot, processes, stat};
pub use retained::Retained;
pub use trim::{trim, TRIMS};

mod memory;
pub use memory::{
    memory_info, parse_linux_meminfo, pressure_from_darwin_level, pressure_from_ratio, MemoryInfo,
    MemoryPressure, PressureMonitor, PressureWake,
};

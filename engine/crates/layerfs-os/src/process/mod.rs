//! A local process as records and Sandboxes name it (moved from the Sandbox
//! driver, layerfs-project#112): its id, kernel start time and boot, read
//! from `/proc` on Linux (`linux.rs`) and `proc_pidinfo`/`sysctl` on macOS
//! (`darwin.rs`, `darwin_di2.rs`, audited `unsafe` files), a spawned child kept from
//! inheriting this process's descriptors (`inherit.rs`, another audited
//! `unsafe` file, #833), a signal that ends the process with a chosen code
//! (`exit_on.rs`, the third, layerfs-project#373), and the retained
//! child custody both the daemon's NFS helpers and the macOS driver's
//! `umount -f` use after a KILL (`retained.rs`), and the macOS mount table
//! under a deadline (`mount_table.rs`), the one confirmed eject of an
//! attached disk image (`darwin_eject.rs`), and freed heap memory given back
//! to the kernel (`trim.rs`, the fourth audited file, layerfs-project#352). It
//! sits below the
//! control layer so the home and the drivers share it without an edge
//! between them.
#[cfg(target_os = "macos")]
mod darwin;
#[cfg(target_os = "macos")]
mod darwin_di2;
#[cfg(target_os = "macos")]
mod darwin_eject;
#[cfg(target_os = "macos")]
mod darwin_parse;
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
pub(crate) use darwin::product_version;
#[cfg(target_os = "macos")]
pub use darwin::{
    clear_apfs_union_at, clonefile, enable_readahead, mount_apfs_volume, mount_entries,
    mount_with_data, open_dir_at, open_dir_fd, processes, readlink_at, sparse_data_extents, stat,
    sync_volume_wait, unmount_path, utility_qos_this_thread, visit_dir_bulk_fd, volume_mod_stamp,
};
#[cfg(target_os = "macos")]
pub use darwin_di2::{
    di2_attach, di2_support, di2_support_for, Di2Missing, Di2Support, ObjcClassRequirement,
    ObjcMethodKind, DI2_REQUIRED_CLASSES,
};
#[cfg(target_os = "macos")]
pub use darwin_eject::{
    detach_disk, eject_disk, eject_images_under, run_command_bounded, set_da_probe_for_test,
};
#[cfg(target_os = "macos")]
pub use darwin_parse::{
    boot, mount_presence, mount_table_fast, read_dir_bulk, read_dir_bulk_fd, read_dir_bulk_into,
    register_term_cleanup, set_mtime_fd, set_mtime_nofollow, unmount_checked,
    unregister_term_cleanup, BulkEntry, BulkEntryKind, BulkEntryRef, MountEntry, MountPresence,
    VolModStamp,
};
#[cfg(unix)]
pub use exit_on::exit_on;
pub use identity::{pid, LocalProcess, Stat};
#[cfg(unix)]
pub use inherit::close_inherited;
#[cfg(target_os = "linux")]
pub use linux::{boot, processes, stat};
pub use retained::Retained;
pub use trim::{trim, TRIMS};

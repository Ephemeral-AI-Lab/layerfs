//! The macOS mount table via `getfsstat(2)` with `MNT_NOWAIT` (no process
//! spawn, never contacts mounted servers). The daemon's mount tracking and the
//! macOS Sandbox driver's inspection reads share it.
use std::io;

/// Returns the kernel mount table formatted as `/sbin/mount` lines
/// (`<from> on <on> (<fs>)\n`) using `getfsstat(..., MNT_NOWAIT)`.
pub fn mount_table() -> io::Result<String> {
    super::process::mount_table_fast()
}

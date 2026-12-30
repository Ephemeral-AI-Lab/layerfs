//! A Save's spilled packs (#414, `layerfs_storage::port::PackSpill`) in the
//! merge spill's container (`merge_rows.rs`): one private SQLite file per
//! Save in the same folder, created under a fresh name and unlinked at once,
//! with the same settings, the same `record(kind, key, value)` table and
//! the same sweep of names a killed process left. A pack is one record:
//! kind [`PACK_KIND`], key its pack id (8 bytes, big-endian), value its
//! sealed bytes exactly as published. Nothing new is stored and nothing
//! reaches the Store; the file goes with its connection when the Save ends.
//!
//! A Save decides once whether it spills ([`PackSpillFolder::open`]): not
//! when the folder is gone (removed since assembly), or when its disk has
//! less free than what every spill in the process may still write plus a
//! floor; any other failure to examine the folder fails the Save. Every
//! Save's spill in the process draws on one byte budget
//! (`SPILL_PROCESS_BYTES`), taken at each put and given back when the
//! spill drops; an atomic count, not a lock. A put takes [`charge`]: the
//! pack's bytes plus what its pages add on disk, so the files of every
//! spill together stay within the budget.
use crate::storage::spill::merge_rows::Spill;
use layerfs_storage::{
    policy::SPILL_FREE_FLOOR_BYTES,
    port::{PackSpill, PackSpills, PersistenceError},
};
use std::{
    path::Path,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
};

/// The kind of a spilled pack's record. A pack spill file holds no other
/// kind; the value only keeps it apart from merge records' kinds.
pub(crate) const PACK_KIND: u32 = 0x5041_434b;

/// Bytes in every Save's pack spill in this process.
static SPILLED: AtomicUsize = AtomicUsize::new(0);

/// The budget a pack of `len` bytes takes: at least the file bytes its
/// record adds. The container's pages are 4 KiB (`merge_rows.rs` sets and
/// reads back `page_size`). A value past what its leaf cell keeps goes to
/// overflow pages of 4,092 usable bytes (the page less its 4-byte next
/// pointer), so its overflow pages take at most `len / 1023` bytes more
/// than `len`, plus one page rounded up; the row's cell, its rowid and its
/// `(kind, key)` index entry take part of one more page. So this charges
/// 8 KiB plus about 0.1%: about 10% over an 80 KiB pack, under 1% over a
/// 1 MiB one.
fn charge(len: usize) -> usize {
    len + len / 1023 + 8 * 1024
}

/// Saves that spill into `directory`, the merges' spill folder.
pub(crate) struct PackSpillFolder {
    pub(crate) directory: Arc<Path>,
    /// The process budget its spills draw on: `SPILL_PROCESS_BYTES`.
    pub(crate) process_bytes: usize,
}

impl PackSpills for PackSpillFolder {
    // No local disk was admitted on these hosts. Even a direct caller may
    // not create a spill without the capacity check.
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    fn open(&self) -> Result<Option<Box<dyn PackSpill>>, PersistenceError> {
        Err(PersistenceError::Refused {
            status: "Unsupported: pack spill filesystem".to_owned(),
        })
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    fn open(&self) -> Result<Option<Box<dyn PackSpill>>, PersistenceError> {
        // Checked once, before the Save's first spilled pack. A folder removed
        // since assembly, or a disk without room for what every pack spill in
        // the process may still write and the floor, means this Save does not
        // spill: concurrent Saves each count the others' unused budget, so
        // pack spills keep the floor, less at most one pack (about 16 MiB)
        // charged but not yet written per spilling Save. Other users of the
        // folder (overlays, merge spills) are not counted. Any other failure
        // to examine the folder fails the Save.
        let unavailable = |cause: &dyn std::fmt::Display| PersistenceError::Refused {
            status: format!(
                "Unavailable: the pack spill in {}: {cause}",
                self.directory.display()
            ),
        };
        match std::fs::metadata(&*self.directory) {
            Ok(folder) if folder.is_dir() => {}
            Ok(_) => return Err(unavailable(&"not a folder")),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(unavailable(&error)),
        }
        // What the spills hold is read on both sides of the free space, and
        // the smaller read counts: a put between the two is then counted in
        // `free` (the first read), and a spill dropped between them, whose
        // budget is given back before its file's blocks are, is counted as
        // unused budget (the second read).
        let held = spilled_bytes();
        let disk =
            nix::sys::statvfs::statvfs(&*self.directory).map_err(|error| unavailable(&error))?;
        let held = held.min(spilled_bytes());
        let free = u128::from(disk.blocks_available()) * u128::from(disk.fragment_size());
        if free < room(held, self.process_bytes) {
            return Ok(None);
        }
        Ok(Some(Box::new(self.file()?)))
    }
}

impl PackSpillFolder {
    /// A new spill file in the folder, whose refusals name the pack spill.
    pub(crate) fn file(&self) -> Result<PackSpillFile, PersistenceError> {
        Ok(PackSpillFile {
            spill: Spill::open_as(&self.directory, "pack spill")?,
            process_bytes: self.process_bytes,
            taken: 0,
        })
    }
}

/// The free disk a Save needs to spill when `spilled` bytes of a
/// `process_bytes` budget are taken: what every spill may still write, and
/// the floor.
pub fn room(spilled: usize, process_bytes: usize) -> u128 {
    process_bytes.saturating_sub(spilled) as u128 + u128::from(SPILL_FREE_FLOOR_BYTES)
}

/// One Save's spill file, its only connection, and the bytes it took from
/// the process budget.
pub(crate) struct PackSpillFile {
    pub(crate) spill: Spill,
    process_bytes: usize,
    taken: usize,
}

impl PackSpill for PackSpillFile {
    fn put(&mut self, pack_id: i64, body: &[u8]) -> Result<bool, PersistenceError> {
        let cost = charge(body.len());
        let taken = SPILLED.fetch_update(Ordering::AcqRel, Ordering::Acquire, |spilled| {
            spilled
                .checked_add(cost)
                .filter(|total| *total <= self.process_bytes)
        });
        if taken.is_err() {
            return Ok(false);
        }
        self.taken += cost;
        self.spill
            .put_raw(PACK_KIND, &pack_id.to_be_bytes(), body)
            .map(|()| true)
    }
    fn get(&mut self, pack_id: i64) -> Result<Option<Vec<u8>>, PersistenceError> {
        self.spill.get_raw(PACK_KIND, &pack_id.to_be_bytes())
    }
}

impl Drop for PackSpillFile {
    fn drop(&mut self) {
        SPILLED.fetch_sub(self.taken, Ordering::AcqRel);
    }
}

/// Budget bytes every Save's pack spill in this process holds.
pub fn spilled_bytes() -> usize {
    SPILLED.load(Ordering::Acquire)
}

//! The fresh file's size during the §7 bulk load.
//!
//! SQLite writes the load one page per `pwrite`. On APFS a page write that
//! also moves the end of the file costs about four times one that lands inside
//! an already sized, already allocated file (measured: 1 GiB of 4 KiB writes
//! in about 1.05 s extending, 0.58 s into a sized hole, 0.28 s into a sized and
//! preallocated file). The rebuild knows the retained payload before it copies
//! a byte, so it sizes the file once instead of 250,000 times per gigabyte.
//!
//! Ext4 showed no difference between the three shapes, so only macOS sizes the
//! file. Nothing here changes a byte SQLite reads back: the sized region is a
//! hole the load then fills, and [`trim`] cuts whatever the load did not reach.

use super::types::{db_error, io_error};
use layerfs_history::error::HistoryResult;
use rusqlite::{params, Connection};
use std::fs::File;

/// §7 step 2's large window for the attached sealed source. The session default
/// is no mmap (`session/profile.rs:86-87`), so the bulk copy would page the old
/// file through the 2 MiB pager cache; a 256 MiB window maps the ordered pack
/// and location reads instead.
pub const SRC_MMAP_BYTES: i64 = 268_435_456;

/// Apply §7 step 2's source window and return the size SQLite applied (a build
/// may cap it). The caller attaches the sealed file as `src` first.
pub fn source_mmap(connection: &Connection) -> HistoryResult<i64> {
    connection
        .execute_batch(&format!("PRAGMA src.mmap_size={SRC_MMAP_BYTES};"))
        .map_err(db_error)?;
    connection
        .query_row("PRAGMA src.mmap_size", params![], |row| row.get(0))
        .map_err(db_error)
}

/// §11 peak temporary bytes for a rebuild: the fresh Store and the `visited`
/// scratch. The fresh path stages no whole-Store copy, writes no prune
/// journal and opens no rewrite temp database, so it has no other artifact to
/// count.
pub fn peak_temp_bytes(target_bytes: u64, visited_bytes: u64) -> u64 {
    target_bytes.saturating_add(visited_bytes)
}

/// Sizes the fresh file to `bytes` before the bulk load, and on macOS asks
/// APFS for that much space in one allocation.
///
/// `bytes` is rounded down to whole pages and never shrinks the file. The
/// allocation request is advisory: a volume that refuses it leaves a sparse
/// file of the same size, and a load that really is out of space still meets
/// its own `Capacity` refusal at the write.
#[cfg(target_os = "macos")]
pub fn reserve(file: &File, bytes: u64, page_size: u64) -> HistoryResult<()> {
    use nix::fcntl::fcntl;
    use nix::fcntl::FcntlArg;

    let bytes = bytes - bytes % page_size.max(1);
    let present = file.metadata().map_err(io_error)?.len();
    if bytes <= present {
        return Ok(());
    }
    if let Ok(length) = i64::try_from(bytes - present) {
        let mut request = nix::libc::fstore_t {
            fst_flags: nix::libc::F_ALLOCATEALL,
            fst_posmode: nix::libc::F_PEOFPOSMODE,
            fst_offset: 0,
            fst_length: length,
            fst_bytesalloc: 0,
        };
        let _ = fcntl(file, FcntlArg::F_PREALLOCATE(&mut request));
    }
    file.set_len(bytes).map_err(io_error)
}

/// Other platforms leave the file to grow with the load.
#[cfg(not(target_os = "macos"))]
pub fn reserve(_file: &File, _bytes: u64, _page_size: u64) -> HistoryResult<()> {
    Ok(())
}

/// After SQLite closes, trim the reserved inode to the pages in its header.
///
/// A load that wrote less than [`reserve`] sized leaves zero pages past the
/// database's own end; SQLite ignores them, but they would be installed and
/// counted as Store bytes. Returns the file's final size.
pub fn trim(file: &File, pages: u64, page_size: u64) -> HistoryResult<u64> {
    let length = file.metadata().map_err(io_error)?.len();
    let counted = pages.saturating_mul(page_size);
    if counted == 0 || length <= counted {
        return Ok(length);
    }
    file.set_len(counted).map_err(io_error)?;
    Ok(counted)
}

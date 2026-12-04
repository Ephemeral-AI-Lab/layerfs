//! Request custody for an export's implicit file descriptor.
use super::state::{Held, Kernel, Table};
use std::{
    error::Error,
    fmt,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
};

// The remaining bits count requests that can still submit an owner visit.
// Borrowing is serialized with cache removal; returning a live claim needs
// only an atomic decrement.
const RETIRED: usize = 1 << (usize::BITS - 1);

pub(crate) struct FileClaim<'a> {
    kernel: &'a Kernel,
    serial: u64,
    pub handle: u64,
    users: Arc<AtomicUsize>,
}

impl<'a> FileClaim<'a> {
    /// The caller has the table lock and selected a descriptor in the cache.
    pub(super) fn acquire(kernel: &'a Kernel, serial: u64, held: &Held) -> Self {
        held.users.fetch_add(1, Ordering::Relaxed);
        Self {
            kernel,
            serial,
            handle: held.handle,
            users: held.users.clone(),
        }
    }
}

impl Drop for FileClaim<'_> {
    fn drop(&mut self) {
        if self.users.fetch_sub(1, Ordering::AcqRel) == RETIRED + 1 {
            self.kernel.close_retired_file(self.serial, self.handle);
        }
    }
}

/// Reserves a file through the transition from a real name to a silly name.
pub(super) struct PendingSilly<'a> {
    kernel: &'a Kernel,
    serial: u64,
}

impl Drop for PendingSilly<'_> {
    fn drop(&mut self) {
        let mut table = self.kernel.table();
        if let std::collections::hash_map::Entry::Occupied(mut entry) =
            table.pending_silly.entry(self.serial)
        {
            if *entry.get() == 1 {
                entry.remove();
            } else {
                *entry.get_mut() -= 1;
            }
        }
    }
}

/// A close the export cannot certify as complete. The first such close
/// remains available for subsequent drains until the mount is released.
#[derive(Clone, Debug)]
pub struct FileCloseFailure {
    serial: u64,
    handle: u64,
    cause: Arc<dyn Error + Send + Sync>,
}

impl fmt::Display for FileCloseFailure {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            out,
            "could not confirm close of file {} (descriptor {}): {}",
            self.serial, self.handle, self.cause
        )
    }
}

impl Error for FileCloseFailure {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Some(self.cause.as_ref())
    }
}

impl Table {
    /// The cache no longer offers this descriptor. The caller closes it if
    /// unborrowed; otherwise the final claim performs the close.
    pub(super) fn retire_file(&mut self, serial: u64, held: Held) -> Option<(u64, u64)> {
        self.retiring_files.insert(held.handle, serial);
        (held.users.fetch_or(RETIRED, Ordering::AcqRel) == 0).then_some((serial, held.handle))
    }
}

impl Kernel {
    pub(super) fn reserve_silly(&self, serial: u64) -> PendingSilly<'_> {
        *self.table().pending_silly.entry(serial).or_default() += 1;
        PendingSilly {
            kernel: self,
            serial,
        }
    }

    pub(super) fn close_retired_file(&self, serial: u64, handle: u64) {
        // A last-link mutation may already have closed this exact descriptor
        // in its publication. Its own claim held the deferred close off until
        // the mutation completed and removed the pending entry.
        if self.table().retiring_files.contains_key(&handle) {
            let closed = self.close_file(serial, handle);
            let mut table = self.table();
            if let Err(cause) = closed {
                table
                    .file_close_failure
                    .get_or_insert_with(|| FileCloseFailure {
                        serial,
                        handle,
                        cause: Arc::from(cause),
                    });
            }
            table.retiring_files.remove(&handle);
            self.files_drained.notify_all();
        }
    }
}

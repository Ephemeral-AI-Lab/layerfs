//! Open-file reference counts.
use super::OpenState;
use crate::{OpenFile, OverlayError, OverlayResult, ReferenceKind};

impl OpenState {
    /// Changes the writeback index in the same job as the exact descriptor.
    pub fn kernel_writer(&mut self, mount: u64, file: OpenFile, add: bool) -> OverlayResult<()> {
        if !file.writable || self.naming.rows.get(&()) != Some(&mount) {
            return Ok(());
        }
        let key = (mount, file.serial);
        let held = self.kernel_writers.rows.get(&key).copied().unwrap_or(0);
        let count = if add {
            held.checked_add(1)
        } else {
            held.checked_sub(1)
        }
        .ok_or(OverlayError::Stale)?;
        if count == 0 {
            self.kernel_writers.remove(key);
        } else {
            self.kernel_writers.put(key, count);
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Default)]
pub(crate) struct FileReferences {
    pub opens: u64,
    pub lookups: u64,
    pub readers: u64,
}
impl FileReferences {
    pub fn total(self) -> u64 {
        self.opens + self.lookups + self.readers
    }
    pub fn change(&mut self, kind: ReferenceKind, add: bool) -> OverlayResult<()> {
        let value = match kind {
            ReferenceKind::File => &mut self.opens,
            ReferenceKind::Lookup => &mut self.lookups,
            ReferenceKind::Reader => &mut self.readers,
        };
        *value = if add {
            value.checked_add(1)
        } else {
            value.checked_sub(1)
        }
        .ok_or(OverlayError::Stale)?;
        Ok(())
    }
}

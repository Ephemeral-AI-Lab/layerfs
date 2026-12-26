//! Open-file reference counts.
use super::{journal::JournalMap, state::KernelReference, OpenState};
use crate::{KernelMount, OpenFile, OverlayError, OverlayResult, ReferenceKind};

fn adjust_mount_count(
    map: &mut JournalMap<(u64, u64), u64>,
    key: (u64, u64),
    add: bool,
) -> OverlayResult<()> {
    let held = map.rows.get(&key).copied().unwrap_or(0);
    let count = if add {
        held.checked_add(1)
    } else {
        held.checked_sub(1)
    }
    .ok_or(OverlayError::Stale)?;
    if count == 0 {
        map.remove(key);
    } else {
        map.put(key, count);
    }
    Ok(())
}

impl OpenState {
    /// Changes the per-mount open-file count in the same job as the exact descriptor.
    pub fn kernel_file(&mut self, mount: u64, file: OpenFile, add: bool) -> OverlayResult<()> {
        if mount == 0 {
            return Ok(());
        }
        adjust_mount_count(&mut self.kernel_files, (mount, file.serial), add)
    }
    /// Changes the writeback index in the same job as the exact descriptor.
    pub fn kernel_writer(&mut self, mount: u64, file: OpenFile, add: bool) -> OverlayResult<()> {
        if !file.writable || self.naming.rows.get(&()) != Some(&mount) {
            return Ok(());
        }
        adjust_mount_count(&mut self.kernel_writers, (mount, file.serial), add)
    }
    /// The attached or revoked mount, when it is `owner`.
    pub fn held_mount(&self, owner: u64) -> Option<KernelMount> {
        let (held, _) = self.mount?;
        (held.owner == owner).then_some(held)
    }
    /// `serial`'s lookup row under `mount`; another mount's is not found.
    pub fn kernel_reference(&self, mount: u64, serial: u64) -> Option<KernelReference> {
        self.held_mount(mount)?;
        self.kernel.rows.get(&serial).copied()
    }
    /// Every reference on one file: its custody row's and the one its lookup
    /// row of the mount stands for.
    pub fn references(&self, serial: i64) -> FileReferences {
        let mut refs = self.custody.rows.get(&serial).copied().unwrap_or_default();
        refs.lookups += u64::from(self.kernel.rows.contains_key(&(serial as u64)));
        refs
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

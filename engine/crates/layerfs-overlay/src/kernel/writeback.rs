//! What a writeback mount's kernel may hold: cached pages and a cached size
//! exist only for a file the kernel references, and dirty pages only for a
//! file it holds open for writing.
use crate::{db::integer, KernelMount, Overlay, OverlayResult};
use std::collections::BTreeSet;

impl Overlay {
    /// The attached mount, unless it is revoked or there is none.
    fn live_kernel_mount(&self) -> Option<KernelMount> {
        match self.open.borrow().mount {
            Some((mount, false)) => Some(mount),
            _ => None,
        }
    }
    /// Starts a Commit's watch, before its drain lists the writable files:
    /// from here a file open for writing that gains a name refuses capture.
    /// The kernel may still hold its bytes (a rename writes nothing out), so
    /// the capture would show that name over data the file does not have yet.
    /// A name gained before this is drained under it like any other.
    pub fn watch_renames(&self) -> OverlayResult<()> {
        self.atomic(|| {
            self.state()?;
            self.open.borrow_mut().replaced.remove(());
            Ok(())
        })
    }
    /// In the job that binds names: notes for the watch a binding of a file
    /// this writeback mount holds open for writing, other than the one the
    /// job creates.
    pub(crate) fn note_renamed_writable(&self, mut bound: impl Iterator<Item = u64>) {
        let renamed = {
            let open = self.open.borrow();
            let Some((mount, false)) = open.mount else {
                return;
            };
            if open.naming.rows.get(&()) != Some(&mount.owner) || !open.replaced.rows.is_empty() {
                return;
            }
            bound.any(|serial| {
                open.kernel_writers
                    .rows
                    .contains_key(&(mount.owner, serial))
            })
        };
        if renamed {
            self.open.borrow_mut().replaced.put((), ());
        }
    }
    /// The serials the attached mount holds open through a writable kernel
    /// handle that still have a name, in serial order, each once: an
    /// unlinked (orphaned) file is never committed, so it needs no drain.
    /// Empty without a live mount. A writeback mount's index supplies the
    /// candidates without visiting unrelated descriptors or namespace rows.
    pub fn writable_kernel_files(&self) -> OverlayResult<Vec<u64>> {
        let mut serials = self.kernel_write_handles()?;
        let open = self.open.borrow();
        serials.retain(|serial| {
            i64::try_from(*serial).is_ok_and(|key| !open.orphans.owners.rows.contains_key(&key))
        });
        Ok(serials)
    }
    /// Every serial the attached mount holds a writable kernel handle of, an
    /// orphaned file's too, in serial order, each once: only such a file can
    /// have a write-out still running. Empty without a live mount.
    pub fn kernel_write_handles(&self) -> OverlayResult<Vec<u64>> {
        self.available()?;
        let Some(mount) = self.live_kernel_mount() else {
            return Ok(Vec::new());
        };
        let open = self.open.borrow();
        if open.naming.rows.get(&()) == Some(&mount.owner) {
            return Ok(open
                .kernel_writers
                .rows
                .range((mount.owner, 0)..=(mount.owner, u64::MAX))
                .map(|(&(_, serial), _)| serial)
                .collect());
        }
        // Unnamed mounts still support this descriptor observation.
        let serials: BTreeSet<u64> = open
            .files
            .values()
            .filter(|(file, (owner, _))| *owner == mount.owner && file.writable)
            .map(|(file, _)| file.serial)
            .collect();
        Ok(serials.into_iter().collect())
    }
    /// The serials of `serials` the attached mount references, in the order
    /// given: a kernel lookup row with a count or its implicit reference, or
    /// a file the mount holds open. Empty without a live mount.
    pub fn kernel_referenced(&self, serials: &[u64]) -> OverlayResult<Vec<u64>> {
        self.available()?;
        let Some(mount) = self.live_kernel_mount() else {
            return Ok(Vec::new());
        };
        let open = self.open.borrow();
        let opened: BTreeSet<u64> = open
            .files
            .values()
            .filter(|(_, (owner, _))| *owner == mount.owner)
            .map(|(file, _)| file.serial)
            .collect();
        let mut referenced = Vec::new();
        for &serial in serials {
            integer(serial)?;
            let looked_up = open
                .kernel
                .rows
                .get(&(mount.owner, serial))
                .is_some_and(|row| row.count > 0 || row.implicit);
            if looked_up || opened.contains(&serial) {
                referenced.push(serial);
            }
        }
        Ok(referenced)
    }
    /// The serials of `changed` the attached mount references now that are
    /// regular files, not in `allowed`: what a merged install must not
    /// change under a writeback mount. A writeback mount records a name for
    /// every regular file the kernel references, and for nothing else
    /// (`names.rs`), so that record is the kind this job knows without a
    /// read; a directory, symlink or special file is never refused here.
    /// Both lists are sorted. The install's own owner job calls this right
    /// before the root it shows changes, so no LOOKUP lands between the
    /// check and the install. The work follows `changed`.
    pub fn kernel_referenced_since(
        &self,
        changed: &[u64],
        allowed: &[u64],
    ) -> OverlayResult<Vec<u64>> {
        if self.live_kernel_mount().is_none() {
            return Ok(Vec::new());
        }
        let referenced = self.kernel_referenced(changed)?;
        let open = self.open.borrow();
        Ok(referenced
            .into_iter()
            .filter(|serial| allowed.binary_search(serial).is_err())
            .filter(|serial| open.names.rows.contains_key(serial))
            .collect())
    }
}

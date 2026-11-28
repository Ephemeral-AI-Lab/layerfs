//! A merged install over rows written after the capture.
//!
//! Rows of the active generation hold absolute facts (size, inherited
//! cutoff, link and entry counts, inherited bits) computed against the base
//! under them. Install moves only the base, so a merge that changes a serial
//! or a directory's listing under such a row would leave it wrong: bytes cut
//! off or zero-filled, a non-empty directory counted empty. Before a merge is
//! published (or, conflicted, installed) the Commit holds the Workspace's
//! mutations and refuses with `LiveConflict` when an active row overlaps
//! what the merge changed; nothing is published and the capture folds back.
//! Without overlap the hold lasts through the publication and install, so no
//! checked row changes before the new base is in place. The same check runs
//! once before the lane, unheld, so an overlap already present refuses
//! without the lane; it probes the changed serials, never every row written
//! since the capture (#776 R3).
//!
//! A Workspace mounted with the kernel writeback cache adds one condition to
//! both checks: a merge that changes a regular file the kernel references (a
//! lookup with a count, or an open file of the mount) refuses the same way.
//! Such a file may have cached pages and a cached size the install cannot
//! correct, dirty ones included; a file the kernel does not reference has
//! neither, so no second drain is needed. The mutation hold does not stop
//! a first LOOKUP, which could make the kernel cache a changed file's old
//! size between the held check and the install; so the install's own owner
//! job, the one that swaps the root kernel lookups see, checks the kernel's
//! references again first. A reference found there refuses the install
//! `LiveConflict`: after a publication the Commit is published and the
//! Workspace not advanced, and its retained custody installs it at a later
//! Commit once the kernel no longer references the file (`resolve.rs`).
use crate::store::{BoundWorkspace, CommitError};
use crate::{MutationHold, OwnerError};
use layerfs_content::{
    compare::{inode_differences, tree::locate, DifferenceWork, TreeTable},
    filesystem::FilesystemRootId,
    object::inode_leaf::InodeKind,
    AuthenticatedObjects, ObjectId,
};
use layerfs_vfs::WorkspaceError;
use std::{
    collections::BTreeSet,
    sync::Arc,
    time::{Duration, Instant},
};

/// Paths a `LiveConflict` names, at most.
pub const LIVE_CONFLICT_PATHS: usize = 16;
/// Directories one path search lists, at most.
const LOCATE_DIRECTORIES: usize = 4096;
/// Changed serials one owner job probes, at most: the Workspace's lock is
/// held for one short job, never the whole check.
const OVERLAP_WINDOW: usize = 512;
/// How long released kernel references may take to go (FORGET is sent
/// asynchronously), at most; a readiness wait, not a retry.
const RELEASE_WAIT: Duration = Duration::from_millis(100);
/// Between two looks at the released references.
const RELEASE_POLL: Duration = Duration::from_millis(2);

/// For a writeback Workspace, the Store scope and the two roots whose
/// regular files the kernel reference check reads: our own constructed root
/// and the merged one. `None` for every other Workspace.
pub(super) type KernelRoots = Option<(ObjectId, FilesystemRootId, FilesystemRootId)>;
/// A held check: the hold, the overlapping serials and, for a writeback
/// Workspace, the changed serials the kernel may keep referencing.
pub(super) type HeldLive = (MutationHold, Vec<u64>, Option<Arc<[u64]>>);

/// Serials whose stored inode value (content, metadata, link count, a
/// directory's listing) differs between two roots, or that only one holds,
/// in serial order. Work follows the difference, not the tree.
pub(super) fn changed_serials(
    reader: &dyn AuthenticatedObjects,
    from: FilesystemRootId,
    to: FilesystemRootId,
) -> Result<Vec<u64>, CommitError> {
    let mut changed = Vec::new();
    if from == to {
        return Ok(changed);
    }
    let (before, after) = (
        TreeTable::open(reader, from).map_err(CommitError::from)?,
        TreeTable::open(reader, to).map_err(CommitError::from)?,
    );
    inode_differences(
        reader,
        Some(&before),
        &after,
        &mut DifferenceWork::default(),
        |serial, _, _| {
            changed.push(serial);
            Ok(())
        },
    )
    .map_err(CommitError::from)?;
    Ok(changed)
}

/// The sorted union of two sorted serial lists.
pub(super) fn union(first: &[u64], second: &[u64]) -> Vec<u64> {
    let mut all: Vec<u64> = first.iter().chain(second).copied().collect();
    all.sort_unstable();
    all.dedup();
    all
}

impl BoundWorkspace {
    /// Up to `LIVE_CONFLICT_PATHS` serials of `changed` that a row of the
    /// active generation overlaps: an inode row of a changed serial, or a
    /// name binding under a changed directory. A row carried for an
    /// mtime-only capture and not written since holds no data of its own: it
    /// is no overlap, and the install deletes it when its serial changed.
    /// Each changed serial costs two index seeks, in owner jobs of
    /// `OVERLAP_WINDOW` serials: the work follows what the merge changed,
    /// never the rows written since the capture (#776 R3). With `kernel`
    /// (a writeback Workspace) a changed regular file the kernel references
    /// overlaps too ([`Self::kernel_overlap`]). Empty means the install may
    /// proceed.
    pub(super) fn live_overlap(
        &self,
        changed: &[u64],
        kernel: KernelRoots,
    ) -> Result<Vec<u64>, CommitError> {
        self.overlap_allowing(changed, kernel, &mut Vec::new())
    }

    /// [`Self::live_overlap`], adding to `allowed` the changed serials the
    /// kernel references that are no regular file.
    fn overlap_allowing(
        &self,
        changed: &[u64],
        kernel: KernelRoots,
        allowed: &mut Vec<u64>,
    ) -> Result<Vec<u64>, CommitError> {
        let route = self.route();
        let mut found = Vec::new();
        for window in changed.chunks(OVERLAP_WINDOW) {
            if found.len() >= LIVE_CONFLICT_PATHS {
                break;
            }
            found.extend(
                self.owner
                    .active_overlap(route, window.to_vec())
                    .map_err(CommitError::Owner)?,
            );
        }
        found.truncate(LIVE_CONFLICT_PATHS);
        if let (Some(roots), true) = (kernel, found.len() < LIVE_CONFLICT_PATHS) {
            let referenced = self.kernel_overlap(changed, roots, allowed, LIVE_CONFLICT_PATHS)?;
            found = union(&found, &referenced);
        }
        found.truncate(LIVE_CONFLICT_PATHS);
        Ok(found)
    }

    /// The row half of [`Self::live_overlap`] alone.
    pub(super) fn row_overlap(&self, changed: &[u64]) -> Result<Vec<u64>, CommitError> {
        self.live_overlap(changed, None)
    }

    /// Up to `limit` serials of `changed` that the kernel references and
    /// that are regular files in our root or the merged one.
    /// One owner job per `OVERLAP_WINDOW` serials finds the referenced ones;
    /// only those are read from the two roots, so the work follows what the
    /// merge changed and the kernel references, never the tree. The
    /// referenced ones that are no regular file go to `allowed`.
    fn kernel_overlap(
        &self,
        changed: &[u64],
        (scope, ours, merged): (ObjectId, FilesystemRootId, FilesystemRootId),
        allowed: &mut Vec<u64>,
        limit: usize,
    ) -> Result<Vec<u64>, CommitError> {
        let route = self.route();
        let ports = self.store.ports(scope);
        let reader = &*ports;
        let mut trees = None;
        let mut found = Vec::new();
        for window in changed.chunks(OVERLAP_WINDOW) {
            if found.len() >= limit {
                break;
            }
            let referenced = self
                .owner
                .kernel_referenced(route, window.to_vec())
                .map_err(CommitError::Owner)?;
            if referenced.is_empty() {
                continue;
            }
            if trees.is_none() {
                trees = Some([
                    TreeTable::open(reader, ours).map_err(CommitError::from)?,
                    TreeTable::open(reader, merged).map_err(CommitError::from)?,
                ]);
            }
            let mut regular = vec![false; referenced.len()];
            for tree in trees.iter().flatten() {
                let values = tree
                    .values(reader, &referenced)
                    .map_err(CommitError::from)?;
                for (slot, value) in regular.iter_mut().zip(values) {
                    *slot |= value.is_some_and(|value| value.kind == InodeKind::RegularFile);
                }
            }
            for (serial, regular) in referenced.iter().zip(regular) {
                if regular {
                    found.push(*serial);
                } else {
                    allowed.push(*serial);
                }
            }
        }
        found.truncate(limit);
        Ok(found)
    }

    /// The unheld check before the lane ([`Self::live_overlap`]). On a
    /// writeback mount whose only overlap is files the kernel references
    /// but holds no descriptor or mapping of, those references are first
    /// released ([`Self::release_kernel`]), every one of them, however many
    /// (only the refusal names at most `LIVE_CONFLICT_PATHS`); released,
    /// the held check decides. Anything else refuses as found.
    pub(super) fn early_overlap(
        &self,
        changed: &[u64],
        kernel: KernelRoots,
    ) -> Result<Vec<u64>, CommitError> {
        let rows = self.row_overlap(changed)?;
        let Some(roots) = kernel else {
            return Ok(rows);
        };
        if !rows.is_empty() {
            return self.live_overlap(changed, kernel);
        }
        let mut found = self.kernel_overlap(changed, roots, &mut Vec::new(), usize::MAX)?;
        if found.is_empty() || self.release_kernel(&found)? {
            return Ok(Vec::new());
        }
        found.truncate(LIVE_CONFLICT_PATHS);
        Ok(found)
    }

    /// Asks the kernel to drop every name it gave `serials`, when this
    /// call has the mount's entry notifier and none of them is open, then
    /// waits at most `RELEASE_WAIT` for their last references to go.
    /// Notifications are sent outside every owner job and lock. Returns
    /// whether none is referenced after.
    fn release_kernel(&self, serials: &[u64]) -> Result<bool, CommitError> {
        let notifier = self.release.lock().ok().and_then(|slot| slot.clone());
        let Some(notifier) = notifier else {
            return Ok(false);
        };
        let route = self.route();
        let mut entries = Vec::new();
        for window in serials.chunks(OVERLAP_WINDOW) {
            let named = self
                .owner
                .kernel_release_entries(route, window.to_vec())
                .map_err(CommitError::Owner)?;
            let Some(named) = named else {
                return Ok(false);
            };
            entries.extend(named);
        }
        for (parent, name) in &entries {
            notifier(*parent, name);
        }
        let deadline = Instant::now() + RELEASE_WAIT;
        let mut waiting = serials;
        loop {
            // The windows already found released stay released: a new
            // reference would need a LOOKUP, which the held check sees.
            while let Some(window) = waiting.get(..waiting.len().min(OVERLAP_WINDOW)) {
                if window.is_empty() {
                    return Ok(true);
                }
                let held = self
                    .owner
                    .kernel_referenced(route, window.to_vec())
                    .map_err(CommitError::Owner)?;
                if !held.is_empty() {
                    break;
                }
                waiting = &waiting[window.len()..];
            }
            if Instant::now() >= deadline {
                return Ok(false);
            }
            std::thread::sleep(RELEASE_POLL);
        }
    }

    /// Holds this Workspace's mutations, then checks the active rows against
    /// `changed` ([`Self::live_overlap`]). Returns the hold, the
    /// overlapping serials and, for a writeback Workspace, the sorted
    /// changed serials the kernel may keep referencing (none a regular
    /// file): the hold stops mutations, not a first LOOKUP, so the install
    /// checks the kernel's references again in its own owner job
    /// ([`layerfs_vfs::PreparedBase::kernel_checked`]).
    pub(super) fn hold_live(
        &self,
        changed: &[u64],
        kernel: KernelRoots,
    ) -> Result<HeldLive, CommitError> {
        let hold = self
            .owner
            .hold_mutations(self.route())
            .map_err(CommitError::Owner)?;
        let mut allowed = Vec::new();
        let found = self.overlap_allowing(changed, kernel, &mut allowed)?;
        allowed.sort_unstable();
        Ok((hold, found, kernel.map(|_| allowed.into())))
    }

    /// An install refused because the kernel referenced a file the merge
    /// changed (a first LOOKUP after the held check) is a `LiveConflict`
    /// naming it; any other failure is the owner's.
    pub(super) fn install_refused(
        &self,
        error: OwnerError,
        scope: ObjectId,
        ours: FilesystemRootId,
        merged: FilesystemRootId,
    ) -> CommitError {
        match kernel_referenced(&error) {
            Some(serials) => self.live_conflict(scope, ours, merged, serials),
            None => CommitError::Owner(error),
        }
    }

    /// The refusal of a merged install that overlaps `serials`, naming their
    /// paths in `ours` (the Workspace's own constructed root), else in the
    /// merged root. Naming is a bounded search and best effort: a path it
    /// does not find, or a read that fails, is left out, never the refusal.
    pub(super) fn live_conflict(
        &self,
        scope: ObjectId,
        ours: FilesystemRootId,
        merged: FilesystemRootId,
        serials: &[u64],
    ) -> CommitError {
        let ports = self.store.ports(scope);
        let reader = &*ports;
        let mut wanted: BTreeSet<u64> = serials.iter().copied().collect();
        let mut paths = Vec::new();
        for root in [ours, merged] {
            if wanted.is_empty() {
                break;
            }
            let found = TreeTable::open(reader, root)
                .and_then(|tree| locate(reader, &tree, &wanted, LOCATE_DIRECTORIES))
                .unwrap_or_default();
            for (serial, path) in found {
                wanted.remove(&serial);
                paths.push(path);
            }
        }
        paths.sort();
        CommitError::LiveConflict { paths }
    }
}

/// The serials an install refused for, through the owner's wrapping.
pub(super) fn kernel_referenced(error: &OwnerError) -> Option<&[u64]> {
    match error {
        OwnerError::Install { cause, .. } => match cause.as_ref() {
            WorkspaceError::KernelReferenced(serials) => Some(serials),
            _ => None,
        },
        OwnerError::Attempted(failure) => kernel_referenced(&failure.cause),
        OwnerError::Unattempted { cause, .. } => kernel_referenced(cause),
        OwnerError::Retained(cause) => kernel_referenced(cause),
        _ => None,
    }
}

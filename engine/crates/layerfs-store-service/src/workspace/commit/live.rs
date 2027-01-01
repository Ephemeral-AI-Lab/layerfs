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
//! `LiveConflict`: a definite refusal after publication preserves the local
//! root and saves our candidate as the next merge base (see `settle.rs`).
//!
//! Before any merged install the Commit also takes the files it removes out
//! of the kernel's names ([`BoundWorkspace::announce_removed`]): a mount that
//! is asked no OPEN refuses nothing when the kernel opens a file it still
//! knows, so the kernel is made to look the path up instead.
use super::announced::Names;
use crate::store::{BoundWorkspace, CommitError, KernelNotices};
use crate::{MutationHold, OwnerError};
use layerfs_content::{
    compare::{inode_differences, listing_changes, ChangedDirectory, DifferenceWork},
    filesystem::tree::entries::{locate, TreeTable},
    filesystem::FilesystemRootId,
    object::inode_leaf::{InodeKind, InodeValue},
    AuthenticatedObjects, ContentError, ObjectId,
};
use layerfs_history::{BranchSnapshot, PublishLane};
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

/// What a merged root changed against the one the Workspace constructed.
#[derive(Default)]
pub(super) struct MergedChanges {
    /// Serials whose stored inode value (content, metadata, link count, a
    /// directory's listing) differs between two roots, or that only one
    /// holds, in serial order.
    pub serials: Vec<u64>,
    /// Those of them that only the merged root has.
    pub added: Vec<u64>,
    /// Those of them that the merged root no longer has.
    pub removed: Vec<u64>,
    /// The folders among the removed.
    pub folders: Vec<u64>,
    /// The folders that both have with another listing.
    pub listings: Vec<ChangedDirectory>,
}
impl MergedChanges {
    /// These and those of a later merge step. The listings of two steps do not
    /// add up: [`merged_changes`] of the two ends gives them.
    pub fn and(&self, later: &Self) -> Self {
        Self {
            serials: union(&self.serials, &later.serials),
            added: union(&self.added, &later.added),
            removed: union(&self.removed, &later.removed),
            folders: union(&self.folders, &later.folders),
            listings: Vec::new(),
        }
    }
}

/// The changes between two roots. Work follows the difference, not the tree.
pub(super) fn merged_changes(
    reader: &dyn AuthenticatedObjects,
    from: FilesystemRootId,
    to: FilesystemRootId,
) -> Result<MergedChanges, CommitError> {
    let mut changed = MergedChanges::default();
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
        |serial, was, now| {
            let listing = |value: &InodeValue| {
                (value.kind == InodeKind::Directory).then_some(value.content_root)
            };
            if was.is_none() {
                changed.added.push(serial);
            }
            let (was, listed) = (was.and_then(listing), now.and_then(listing));
            changed.serials.push(serial);
            if now.is_none() {
                changed.removed.push(serial);
                changed.folders.extend(was.map(|_| serial));
            } else if let (Some(was), Some(now)) = (was, listed.filter(|now| Some(*now) != was)) {
                changed.listings.push((serial, Some(was), now));
            }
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
    /// name binding under a changed directory.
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
        let Some(notices) = self.kernel_notices() else {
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
            // Not an answer: the references it may release are checked.
            let _ = notices.entry(*parent, name);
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

    fn kernel_notices(&self) -> Option<Arc<dyn KernelNotices>> {
        self.notices.lock().ok().and_then(|slot| slot.clone())
    }

    /// Before a merged install: from here on no LOOKUP answer gives a name of
    /// a file that `merged` removes any lifetime, and the kernel ends the
    /// lifetime of the names it holds of them. A program that opens such a
    /// path makes the kernel look it up, as it would ask with an OPEN, and
    /// once the merge is installed it gets the file that is there now. The
    /// file and its pages stay in the kernel until the notifications after the
    /// install, so until then a program reads on without a request, and what
    /// is open already is left alone.
    ///
    /// A folder that goes keeps its name until then: programs may be in it,
    /// and this Commit may still fail. The kernel drops its attributes
    /// instead and asks for them at every step into it, so nothing is opened
    /// below it once it is gone.
    ///
    /// The kernel may still have to take in a LOOKUP answer from before this
    /// call; each notification waits for those of its folder. A program can
    /// keep such an answer waiting, so no caller holds the publication lane
    /// or the Workspace's mutations.
    ///
    /// Returns the changed names that are left for the notifications after the
    /// install, unless there was nothing to tell or there are too many.
    pub(super) fn announce_removed(
        &self,
        scope: ObjectId,
        merged: &MergedChanges,
    ) -> Result<Option<Names>, CommitError> {
        if !merged.removed.is_empty() {
            self.mark_removed(merged)?;
        }
        if merged.listings.is_empty() {
            return Ok(None);
        }
        self.notify_removed(scope, merged, &merged.listings)
    }
    fn mark_removed(&self, merged: &MergedChanges) -> Result<(), CommitError> {
        self.owner
            .set_outgoing(self.route(), merged.removed.as_slice().into())
            .map_err(CommitError::Owner)
    }
    /// The notifications of [`Self::announce_removed`]. `listings` are the
    /// folders with another listing in the merged root than in our own.
    fn notify_removed(
        &self,
        scope: ObjectId,
        gone: &MergedChanges,
        listings: &[ChangedDirectory],
    ) -> Result<Option<Names>, CommitError> {
        let Some(notices) = self.kernel_notices() else {
            return Ok(None);
        };
        let route = self.route();
        let failed = |_| CommitError::Context("kernel notice before a merged install failed");
        let mut answered = BTreeSet::new();
        // Every name of a removed file is a changed one, but those in a folder
        // that is removed with it. A name that only moved away from its file
        // or folder is told as well: should the notification after the install
        // fail, the kernel still asks before it uses the name. Sending entry
        // expirations first lets each parent's inode_lock synchronize in-flight
        // lookups so `answered(folder)` below is skipped for those parents.
        #[derive(Default)]
        struct PackedNames {
            bytes: Vec<u8>,
            entries: Vec<(u64, usize, usize, u64)>,
        }
        let mut names = PackedNames::default();
        let send = |names: &mut PackedNames, answered: &mut BTreeSet<u64>| {
            if names.entries.is_empty() {
                return Ok(());
            }
            let mut serials: Vec<u64> = names
                .entries
                .iter()
                .map(|(_, _, _, serial)| *serial)
                .collect();
            serials.sort_unstable();
            serials.dedup();
            let known = self
                .owner
                .kernel_lookup_serials(route, serials)
                .map_err(CommitError::Owner)?;
            for (parent, start, len, serial) in names.entries.drain(..) {
                if known.binary_search(&serial).is_ok() {
                    let name = &names.bytes[start..start + len];
                    notices.expire(parent, name).map_err(failed)?;
                    answered.insert(parent);
                }
            }
            names.bytes.clear();
            Ok::<_, CommitError>(())
        };
        let mut sent = Ok(());
        let mut kept = Names::default();
        let ports = self.store.ports(scope);
        listing_changes(&*ports, listings, |parent, name, was, now| {
            // Keep every changed binding (including replaced files) so #1961
            // `rebind_places` stays complete and child `Entry` invalidations
            // precede parent `Inode` invalidations with TTL = 60 s.
            kept.push(parent, name.as_bytes(), was, now);
            let Some(serial) = was else {
                return Ok(());
            };
            let raw = name.as_bytes();
            let start = names.bytes.len();
            names.bytes.extend_from_slice(raw);
            names.entries.push((parent, start, raw.len(), serial));
            if names.entries.len() == OVERLAP_WINDOW {
                sent = send(&mut names, &mut answered);
            }
            match &sent {
                Ok(()) => Ok(()),
                Err(_) => Err(ContentError::OutputRejected),
            }
        })
        .or_else(|error| match &sent {
            Ok(()) => Err(CommitError::from(error)),
            Err(_) => Ok(()),
        })?;
        sent?;
        send(&mut names, &mut answered)?;
        for window in gone.folders.chunks(OVERLAP_WINDOW) {
            let known = self
                .owner
                .kernel_lookups(route, window.to_vec())
                .map_err(CommitError::Owner)?;
            for folder in known.folders {
                if answered.insert(folder) {
                    notices.answered(folder).map_err(failed)?;
                }
            }
            for serial in known.serials {
                notices.attributes(serial).map_err(failed)?;
            }
        }
        Ok(kept.whole())
    }

    /// [`Self::announce_removed`] for the files and folders that the in-lane
    /// step removed (`step`) beyond the merge before it; `changed` are both.
    /// When the kernel references one of them the lane is released while it is
    /// told and taken again at the same head; a head that moved once more
    /// refuses the Commit, naming them.
    pub(super) fn announce_removed_in_lane(
        &self,
        lane: Option<PublishLane>,
        head: &BranchSnapshot,
        (changed, step): (&MergedChanges, &MergedChanges),
        (ours, merged): (FilesystemRootId, FilesystemRootId),
    ) -> Result<Option<PublishLane>, CommitError> {
        if step.removed.is_empty() {
            return Ok(lane);
        }
        // The mark first: a LOOKUP from here on lets the kernel keep nothing.
        self.mark_removed(changed)?;
        let mut known = false;
        if self.kernel_notices().is_some() {
            for window in step.removed.chunks(OVERLAP_WINDOW) {
                let found = self
                    .owner
                    .kernel_lookup_serials(self.route(), window.to_vec())
                    .map_err(CommitError::Owner)?;
                known |= !found.is_empty();
            }
        }
        if !known {
            return Ok(lane);
        }
        let held = lane.is_some();
        drop(lane);
        let ports = self.store.ports(head.scope);
        let names = merged_changes(&*ports, ours, merged)?.listings;
        self.notify_removed(head.scope, step, &names)?;
        if !held {
            return Ok(None);
        }
        let history = &self.store.history;
        let (branch, commit, base) = (
            head.branch.id,
            head.branch.head_commit,
            head.branch.base_layer,
        );
        let (lane, unmoved) = history
            .publish_lane_unmoved(branch, commit, base)
            .map_err(CommitError::History)?;
        // A backend that did not compare leaves it to a read under the lane.
        let held = unmoved
            || history
                .branch_snapshot(branch)
                .map_err(CommitError::History)?
                .is_some_and(|now| super::run::same_head(&now, head));
        if held {
            return Ok(Some(lane));
        }
        drop(lane);
        let named = &step.removed[..step.removed.len().min(LIVE_CONFLICT_PATHS)];
        Err(self.live_conflict(head.scope, ours, merged, named))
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

//! Merge-on-commit: inside the Commit's own Save, the candidate is merged into
//! a Branch head that moved since the Workspace was bound, and a conflicted
//! Workspace is refused while its marker blocks remain.
use crate::store::{BoundWorkspace, CommitError, MergeReport};
use layerfs_content::object::inode_leaf::{InodeKind, InodeValue};
use layerfs_content::{
    compare::{
        inode_changes, listing_changes, root_changes, ChangedDirectory, DifferenceWork,
        DIRECTORY_WINDOW,
    },
    filesystem::tree::entries::TreeTable,
    filesystem::FilesystemRootId,
    merge::{
        merge_roots, stamp_workspace_merge, Conflict, LoadedRules, MarkedFiles, MergeInput,
        RulesFrom, WalkSide, WorkspaceMergeTime,
    },
    ContentError, ContentResult,
};
use layerfs_content::{AuthenticatedObjects, IndexedEditBacking, ObjectId};
use layerfs_history::{BranchSnapshot, CommitVia};
use layerfs_storage::Save;
use layerfs_telemetry::timer::{Active, TimingScope};
use layerfs_vfs::{InodeSerials, WorkspaceError};

/// Serials one reservation takes while a merge needs fresh ones.
const MERGE_SERIALS: u64 = 64;
/// Changed paths a conflict reports as written into the Workspace.
const WRITTEN_PATHS: usize = 4096;
/// Changed serials the in-lane step may decide (#355, by serial since M1):
/// the lane's bound on merging what landed after the merge, so its hold
/// stays short and grows with that change, never with the tree.
pub const LANE_MERGE_PATHS: usize = 1024;

/// What a conflicted merge wrote into the Workspace.
#[derive(Default)]
pub(super) struct Written {
    /// Changed paths, and whether some may be missing.
    pub(super) paths: Vec<String>,
    pub(super) truncated: bool,
    /// The files that got marker blocks.
    pub(super) marked: MarkedFiles,
}

/// Compares what the Workspace showed with the root a conflict will install.
/// `verdicts` are those of the merge that made `installed`.
pub(super) fn written_paths(
    reader: &dyn AuthenticatedObjects,
    shown: FilesystemRootId,
    installed: FilesystemRootId,
    verdicts: &[(ObjectId, bool)],
    conflicts: &[Conflict],
) -> Result<Written, CommitError> {
    let changes = root_changes(reader, shown, installed, WRITTEN_PATHS).map_err(content)?;
    let marked = MarkedFiles::find(reader, shown, installed, verdicts, &changes, conflicts)
        .map_err(content)?;
    let paths = changes.entries.into_iter().map(|change| change.path);
    Ok(Written {
        paths: paths.collect(),
        truncated: changes.truncated,
        marked,
    })
}

/// A Workspace whose local base or next merge base is not its history
/// binding's root. A conflicted Workspace: its local base is the merge with
/// markers, while its history binding is the head it merged with. A
/// writeback Workspace whose published merge folded back (`settle.rs`):
/// its local base stays, and its next merge is made against the candidate
/// root of the capture that publication holds, so only what the Workspace
/// wrote since and what the head gained since are merged.
///
/// Neither root is a history root. Both are saved objects of a Commit of
/// this Workspace, kept from GC as its base is: the Workspace's mount
/// intent holds GC admission off while it is bound, and the record goes at
/// the next installed Commit.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PendingMerge {
    /// Root installed as the Workspace's local base.
    pub local_root: ObjectId,
    /// Paths that conflicted.
    pub conflicted: Vec<String>,
    /// The files the merge wrote marker blocks into, followed through
    /// renames and hard links that `conflicted` does not name; each check
    /// that refuses adds where it found one.
    pub marked: MarkedFiles,
    /// The next merge's base in place of the history binding's root: a
    /// candidate root, above the frontier, so no marker hides anything in
    /// it.
    pub merge_base: Option<ObjectId>,
    /// Whether each conflicted file's content root holds a marker block,
    /// sorted by root (#272). A root's bytes never change, so a check
    /// decides a known one with no payload read: seeded by the merge from
    /// the bytes it wrote, then the verdicts of the last check.
    pub verdicts: Vec<(ObjectId, bool)>,
}

impl BoundWorkspace {
    /// The local base root: the pending merge's, else the history binding's.
    pub(super) fn local_root(&self, snapshot: &BranchSnapshot) -> Result<ObjectId, CommitError> {
        Ok(self
            .pending
            .lock()
            .map_err(|_| CommitError::Workspace(WorkspaceError::BindingPoisoned))?
            .as_ref()
            .map_or(snapshot.effective_root, |pending| pending.local_root))
    }

    /// Paths of an installed conflicted merge that is not yet committed.
    pub fn pending_conflicts(&self) -> Result<Option<Vec<String>>, WorkspaceError> {
        Ok(self
            .pending
            .lock()
            .map_err(|_| WorkspaceError::BindingPoisoned)?
            .as_ref()
            .map(|pending| pending.conflicted.clone()))
    }

    /// Whether a pending merge is installed and not yet committed, read
    /// without copying its paths: `Ok(true)` exactly when
    /// [`Self::pending_conflicts`] answers `Some`, an empty list included.
    pub fn has_pending_merge(&self) -> Result<bool, WorkspaceError> {
        Ok(self
            .pending
            .lock()
            .map_err(|_| WorkspaceError::BindingPoisoned)?
            .is_some())
    }

    /// Refuses a candidate whose previously conflicted files still hold a
    /// complete marker block, wherever they are in it
    /// ([`MarkedFiles::check`]).
    pub(super) fn refuse_markers(
        &self,
        save: &Save<'_>,
        candidate: FilesystemRootId,
    ) -> Result<(), CommitError> {
        let poisoned = || CommitError::Workspace(WorkspaceError::BindingPoisoned);
        // Copied under the lock and scanned after it: no Store read holds it.
        let (merged, conflicted, files, known) =
            match self.pending.lock().map_err(|_| poisoned())?.as_ref() {
                Some(pending) => (
                    FilesystemRootId(pending.local_root),
                    pending.conflicted.clone(),
                    pending.marked.clone(),
                    pending.verdicts.clone(),
                ),
                None => return Ok(()),
            };
        let checked = crate::telemetry::timed("markers", |timing| {
            files.check(save, merged, candidate, &conflicted, &known, timing)
        });
        let checked = checked.map_err(content)?;
        let mut pending = self.pending.lock().map_err(|_| poisoned())?;
        if let Some(pending) = pending.as_mut().filter(|p| p.conflicted == conflicted) {
            pending.verdicts = checked.verdicts;
            pending.marked = checked.files;
        }
        if checked.marked.is_empty() {
            Ok(())
        } else {
            Err(CommitError::Markers(checked.marked))
        }
    }

    /// Merges the candidate (ours) into the current head (theirs) against
    /// the history root this Workspace is bound to, or the pending merge
    /// base a fold-back left ([`PendingMerge::merge_base`]). Merged files
    /// and the merged root go into the same Save. Runs before the
    /// publication lane; its build state goes to merge records in the
    /// Store file. Files whose content the merge changed get the merge's
    /// time ([`Self::stamp_merged`]).
    pub(super) fn merge_candidate(
        &self,
        save: &Save<'_>,
        bound: &BranchSnapshot,
        current: &BranchSnapshot,
        candidate: FilesystemRootId,
        via: CommitVia,
    ) -> Result<(FilesystemRootId, MergeReport, Option<LoadedRules>), CommitError> {
        let over = self
            .pending
            .lock()
            .map_err(|_| CommitError::Workspace(WorkspaceError::BindingPoisoned))?
            .as_ref()
            .and_then(|pending| pending.merge_base)
            .map(FilesystemRootId);
        self.merge_stage(
            save, bound, current, candidate, candidate, None, over, None, via,
        )
    }

    /// The in-lane step (#355): the head moved from `merged_with` to
    /// `current` after the merge, so only the changes between those two heads
    /// are merged into `result`, in memory and without merge records; only
    /// taking hidden paths out of a head from before their hide uses records
    /// (`whiteout::derive_root`). More than [`LANE_MERGE_PATHS`] changed
    /// serials to decide is refused `LaneMerge`; a text file both sides
    /// changed past the lane's text bound but within the merge's is refused
    /// `LaneText` (#1265): the next Commit decides it before the lane.
    /// `rules` are what the merge before the lane loaded: the step reuses
    /// them when every rule file still carries the same identity at the
    /// head, and loads again otherwise (#341).
    #[allow(clippy::too_many_arguments)]
    pub(super) fn merge_in_lane(
        &self,
        save: &Save<'_>,
        merged_with: &BranchSnapshot,
        current: &BranchSnapshot,
        result: FilesystemRootId,
        candidate: FilesystemRootId,
        rules: Option<&LoadedRules>,
        via: CommitVia,
    ) -> Result<(FilesystemRootId, MergeReport), CommitError> {
        let merged = self.merge_stage(
            save,
            merged_with,
            current,
            result,
            candidate,
            Some(LANE_MERGE_PATHS),
            None,
            rules,
            via,
        );
        match &merged {
            Ok((_, report, _)) => self.store.note_lane(report.lane_paths),
            Err(CommitError::LaneMerge { .. } | CommitError::LaneText { .. }) => {
                self.store.note_lane(None)
            }
            Err(_) => {}
        }
        merged.map(|(root, report, _)| (root, report))
    }

    /// One merge of `ours` into `current`'s root against `bound`'s root.
    /// With `lane`, the merge walks the head's side, names its paths there
    /// and builds the result in memory on `ours`; otherwise it walks the side
    /// that changed less ([`WalkSide::Smaller`]), names paths on ours where
    /// ours holds them and builds the result on the other side with merge
    /// records. `shown` is the Workspace's candidate, against which written
    /// paths are listed. `over` replaces `bound`'s root as the base.
    /// `reuse_rules` are a previous merge's loaded rules, reused after their
    /// files' identities are re-checked against `current`.
    #[allow(clippy::too_many_arguments)]
    fn merge_stage(
        &self,
        save: &Save<'_>,
        bound: &BranchSnapshot,
        current: &BranchSnapshot,
        ours: FilesystemRootId,
        shown: FilesystemRootId,
        lane: Option<usize>,
        over: Option<FilesystemRootId>,
        reuse_rules: Option<&LoadedRules>,
        via: CommitVia,
    ) -> Result<(FilesystemRootId, MergeReport, Option<LoadedRules>), CommitError> {
        let ports = self.store.ports(bound.scope);
        let mut range = (0u64, 0u64);
        let mut refused = None;
        let mut fresh = || -> ContentResult<u64> {
            if range.0 == range.1 {
                let (start, count) = ports.reserve(MERGE_SERIALS).map_err(|error| {
                    refused = Some(error);
                    ContentError::ResourceUnavailable {
                        what: "merge inode serials",
                    }
                })?;
                range = (start, start.saturating_add(count));
            }
            range.0 += 1;
            Ok(range.0 - 1)
        };
        let theirs = match current.branch.head_commit {
            Some(head) => format!("{}@{head}", current.branch.name.as_str()),
            None => current.branch.name.as_str().to_owned(),
        };
        let policy = self.store.policy().construction();
        let capacities = policy.capacities();
        let hints = crate::store::CatalogHints::new(&*self.store.history);
        // §4.3: a side at or below the frontier loses the entries its
        // markers hide before the three-way merge, so a hidden side is absent
        // and a post-frontier re-creation on the other side is an addition.
        // A pending merge base is a candidate, above the frontier already.
        let base = match over {
            Some(root) => root,
            None => crate::history::whiteout::derive_root(
                &self.store,
                bound.branch.stack,
                &*ports,
                save,
                crate::history::whiteout::node_of(bound),
                FilesystemRootId(bound.effective_root),
            )
            .map_err(crate::history::whiteout::commit_error)?,
        };
        let other = crate::history::whiteout::derive_root(
            &self.store,
            current.branch.stack,
            &*ports,
            save,
            crate::history::whiteout::node_of(current),
            FilesystemRootId(current.effective_root),
        )
        .map_err(crate::history::whiteout::commit_error)?;
        let input = MergeInput {
            base,
            ours,
            theirs: other,
            labels: ["workspace", &theirs],
            rules_from: RulesFrom::Theirs,
            reuse_rules,
            policy,
            capacities: &capacities,
            hints: Some(&hints),
            // The lane walks theirs within its bound; before it, the side
            // that changed less.
            decide_from: if lane.is_some() {
                WalkSide::Theirs
            } else {
                WalkSide::Smaller
            },
            bound: lane,
        };
        let merged = match lane {
            Some(_) => crate::telemetry::timed("merge.lane", |timing| {
                Ok((
                    merge_roots(save, &mut save.sink(), &input, &mut fresh, None, timing),
                    None,
                ))
            }),
            None => crate::telemetry::timed("merge", |timing| {
                self.store.merge_records(|records| {
                    merge_roots(
                        save,
                        &mut save.sink(),
                        &input,
                        &mut fresh,
                        Some(records),
                        timing,
                    )
                })
            }),
        };
        let (merged, scratch) = merged.map_err(|error| CommitError::Storage(error.into()))?;
        let mut merged = match (merged, refused) {
            (Ok(merged), _) => {
                self.store.note_merge(&merged);
                merged
            }
            // The refused reservation's own cause, as a construction keeps it:
            // a definite refusal changed nothing and is not uncertain.
            (Err(label), Some(error)) => {
                return Err(super::captured::original_cause(label, Some(error), || None))
            }
            (Err(_), None) if scratch.is_some() => {
                let failure = scratch.expect("checked failure");
                return Err(CommitError::Storage(failure.into()));
            }
            (Err(_), None) if hints.failure.borrow().is_some() => {
                let error = hints.failure.take().expect("checked failure");
                return Err(CommitError::History(error));
            }
            (
                Err(ContentError::BoundedCapacityExceeded {
                    what: "merge.bound",
                    limit,
                    actual,
                }),
                None,
            ) => {
                return Err(CommitError::LaneMerge {
                    paths: actual,
                    limit,
                })
            }
            (
                Err(ContentError::BoundedCapacityExceeded {
                    what: "merge.lane.text",
                    limit,
                    actual,
                }),
                None,
            ) => {
                return Err(CommitError::LaneText {
                    bytes: actual,
                    limit,
                })
            }
            // A Save write or read the merge depended on failed: that is
            // the first cause, as for construction.
            (Err(error), None) => {
                return Err(match save.take_failure() {
                    Some(storage) => CommitError::Storage(storage),
                    None => content(error),
                })
            }
        };
        let stamped = self.stamp_merged(
            save,
            &WorkspaceMergeTime {
                base,
                shown: ours,
                merged: merged.root,
                time: merge_clock()?,
                // A `file` call's private Workspace is built in by nobody:
                // what others committed keeps the times they gave it.
                head: (via == CommitVia::Files).then_some(other),
                rules: merged.rules.as_ref().or(reuse_rules),
                hints: Some(&hints),
                lane,
            },
        );
        if let Some(error) = hints.failure.take() {
            return Err(CommitError::History(error));
        }
        let untimed = std::mem::replace(&mut merged.root, stamped?);
        let written = if merged.clean() || lane.is_some() {
            Written::default()
        } else {
            let (verdicts, conflicts) = (&merged.verdicts, &merged.conflicts);
            written_paths(save, shown, merged.root, verdicts, conflicts)?
        };
        Ok((
            merged.root,
            MergeReport {
                from: bound.branch.head_commit,
                head: current.branch.head_commit,
                conflicts: merged.conflicts,
                lww: merged.lww,
                verdicts: merged.verdicts,
                written: written.paths,
                written_truncated: written.truncated,
                marked: written.marked,
                lane_paths: lane.map(|_| merged.decided),
                untimed,
            },
            merged.rules,
        ))
    }

    /// Gives each file whose content a merge changed from what the Workspace
    /// showed the merge's time (#1409): a build made before the merge must
    /// not look newer than a source the merge brought in. Everything else
    /// keeps its merged time, and a merge that changed no content its root.
    fn stamp_merged(
        &self,
        save: &Save<'_>,
        input: &WorkspaceMergeTime<'_>,
    ) -> Result<FilesystemRootId, CommitError> {
        fn stamp(
            save: &Save<'_>,
            input: &WorkspaceMergeTime<'_>,
            records: Option<&mut dyn IndexedEditBacking>,
            timing: &TimingScope<'_, Active>,
        ) -> ContentResult<FilesystemRootId> {
            stamp_workspace_merge(save, &mut save.sink(), input, records, timing)
        }
        let (stamped, scratch) = if input.lane.is_some() {
            let stamped = crate::telemetry::timed("merge.lane.time", |timing| {
                stamp(save, input, None, timing)
            });
            (stamped, None)
        } else {
            crate::telemetry::timed("merge.time", |timing| {
                self.store
                    .merge_records(|records| stamp(save, input, Some(records), timing))
            })
            .map_err(|error| CommitError::Storage(error.into()))?
        };
        stamped.map_err(|error| match (scratch, save.take_failure()) {
            (Some(failure), _) => CommitError::Storage(failure.into()),
            (None, Some(failure)) => CommitError::Storage(failure),
            (None, None) => match error {
                ContentError::BoundedCapacityExceeded {
                    what: "merge.bound",
                    limit,
                    actual,
                } => CommitError::LaneMerge {
                    paths: actual,
                    limit,
                },
                error => content(error),
            },
        })
    }
}

/// The wall clock a merge gives the files it changed.
fn merge_clock() -> Result<(i64, u32), CommitError> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|_| CommitError::Context("merge clock before 1970"))?;
    let seconds =
        i64::try_from(now.as_secs()).map_err(|_| CommitError::Context("merge clock range"))?;
    Ok((seconds, now.subsec_nanos()))
}

/// One kernel cache entry an install made stale.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Stale<'a> {
    /// The inode's attributes, pages or listing.
    Inode(u64),
    /// An inode removed by the install, already expired before publication.
    Removed(u64),
    /// One name's binding in a directory, from one inode to another.
    Entry {
        parent: u64,
        name: &'a str,
        before: Option<u64>,
        after: Option<u64>,
    },
}

/// Why a walk of what an install changed stopped.
#[derive(Debug)]
pub enum StaleError {
    Workspace(WorkspaceError),
    Content(ContentError),
    Visit(std::io::Error),
}

impl BoundWorkspace {
    /// Visits what the kernel may cache from the root the Workspace showed
    /// that the installed root changed: every inode whose value changed or
    /// vanished, and every rebound name of a directory present in both. An
    /// inode only the installed root has is not visited; nothing could have
    /// cached it. Visit every rebound name before its directory inode. Read
    /// and hold at most [`DIRECTORY_WINDOW`] changed listings at a time.
    pub fn stale_after_install(
        &self,
        shown: ObjectId,
        installed: ObjectId,
        mut visit: impl FnMut(Stale<'_>) -> std::io::Result<()>,
    ) -> Result<(), StaleError> {
        let scope = self.snapshot().map_err(StaleError::Workspace)?.scope;
        let ports = self.store.ports(scope);
        let reader = &*ports;
        let open = |root| TreeTable::open(reader, FilesystemRootId(root));
        let (before, after) = (
            open(shown).map_err(StaleError::Content)?,
            open(installed).map_err(StaleError::Content)?,
        );
        let mut visited = None;
        let mut visit = |stale: Stale<'_>| {
            visit(stale).map_err(|error| {
                visited = Some(error);
                ContentError::OutputRejected
            })
        };
        let mut listings: Vec<ChangedDirectory> = Vec::new();
        let mut work = DifferenceWork::default();
        let walked = inode_changes(reader, &before, &after, &mut work, |serial, was, now| {
            let Some(was) = was else { return Ok(()) };
            let Some(now) = now else {
                return visit(Stale::Removed(serial));
            };
            let listing = |value: &InodeValue| {
                (value.kind == InodeKind::Directory).then_some(value.content_root)
            };
            match (listing(was), listing(now)) {
                (Some(was), Some(now)) if was != now => listings.push((serial, Some(was), now)),
                _ => return visit(Stale::Inode(serial)),
            }
            if listings.len() == DIRECTORY_WINDOW {
                stale_names(reader, &mut listings, &mut visit)?;
            }
            Ok(())
        })
        .and_then(|()| stale_names(reader, &mut listings, &mut visit));
        match (walked, visited) {
            (_, Some(error)) => Err(StaleError::Visit(error)),
            (Err(error), None) => Err(StaleError::Content(error)),
            (Ok(()), None) => Ok(()),
        }
    }
}

/// Visits the rebound names of one window of directories and empties it.
fn stale_names(
    reader: &dyn AuthenticatedObjects,
    listings: &mut Vec<ChangedDirectory>,
    visit: &mut impl FnMut(Stale<'_>) -> Result<(), ContentError>,
) -> Result<(), ContentError> {
    listing_changes(reader, listings, |parent, name, before, after| {
        let name = name.as_str();
        visit(Stale::Entry {
            parent,
            name,
            before,
            after,
        })
    })?;
    // On Linux, invalidating a name takes the parent directory lock.
    // Wait for a listing in flight to finish filling the kernel cache
    // before invalidating the pages it may have filled.
    for (serial, _, _) in listings.drain(..) {
        visit(Stale::Inode(serial))?;
    }
    Ok(())
}

fn content(error: ContentError) -> CommitError {
    CommitError::Content {
        error,
        provider: None,
    }
}

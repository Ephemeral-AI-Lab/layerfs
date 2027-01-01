//! One synchronous Content/Save/history producer and exact paired local install.
use super::{announced::Announced, live::MergedChanges};
use crate::telemetry::phase;
use layerfs_content::filesystem::FilesystemRootId;
use layerfs_history::{
    error::MovedState, BranchSnapshot, CommitAttempt, CommitOutcome, CommitVia, HistoryError,
    NodeId,
};
use layerfs_overlay::Capture;
use layerfs_storage::Save;
use layerfs_telemetry::timer::{Active, TimingScope};
use layerfs_vfs::{ConstructedObjects, WorkspaceError};
use std::sync::{atomic::Ordering, Arc};
use {
    super::captured::Candidate,
    crate::store::{
        BoundWorkspace, CommitError, CommitFailure, CommitOptions, CommitPhase, CommitSuccess,
        MergeReport,
    },
};

/// The node a Branch answers as its head: its head Commit, else its base
/// Layer (`branch get`, `--expected`).
pub(super) fn answered(snapshot: &BranchSnapshot) -> NodeId {
    snapshot
        .branch
        .head_commit
        .map_or(NodeId::Layer(snapshot.branch.base_layer), NodeId::Commit)
}

/// A fresh Commit attempt (#776 R1): 16 bytes from the kernel's random
/// source. A failed read fails the Commit before anything is published.
fn fresh_attempt() -> Result<CommitAttempt, CommitError> {
    let mut bytes = [0; 16];
    layerfs_os::random::fill(&mut bytes)
        .map_err(|_| CommitError::Context("Commit attempt: /dev/urandom read failed"))?;
    Ok(CommitAttempt::from_bytes(bytes))
}

/// `HeadMoved` for a Branch whose head is not the `expected` one.
pub(super) fn expected_moved(expected: NodeId, current: &BranchSnapshot) -> CommitError {
    let (expected_head, expected_base) = match expected {
        NodeId::Commit(id) => (Some(id), current.branch.base_layer),
        NodeId::Layer(layer) => (None, layer),
    };
    CommitError::History(HistoryError::HeadMoved(Box::new(MovedState {
        expected_head,
        actual_head: current.branch.head_commit,
        expected_base,
        actual_base: current.branch.base_layer,
    })))
}

pub(super) fn same_head(a: &BranchSnapshot, b: &BranchSnapshot) -> bool {
    a.branch.head_commit == b.branch.head_commit && a.branch.base_layer == b.branch.base_layer
}

fn require_head(expected: Option<NodeId>, current: &BranchSnapshot) -> Result<(), CommitError> {
    match expected {
        Some(node) if node != answered(current) => Err(expected_moved(node, current)),
        _ => Ok(()),
    }
}

/// Admission belongs to exactly one invocation through its captured releases.
/// Unwinding or an unknown result permanently fences further Commits.
pub(super) struct CommitAdmission<'a> {
    workspace: &'a BoundWorkspace,
    pub(super) released: bool,
    pub(super) mounted: bool,
    pub(super) attempt: Option<CommitAttempt>,
}
impl Drop for CommitAdmission<'_> {
    fn drop(&mut self) {
        if !self.released {
            self.workspace.revoke_publication();
            if self.mounted {
                if std::thread::panicking() {
                    self.workspace
                        .lost_publication
                        .store(true, Ordering::Release);
                }
                self.workspace
                    .owner
                    .break_commit(self.workspace.route(), self.attempt);
            }
        }
        // A broken binding stays revoked, but the finalizer can now close it.
        self.workspace.committing.store(false, Ordering::Release);
    }
}

impl BoundWorkspace {
    /// Captures once and drives one caller-owned Content producer over that
    /// exact context. The producer must represent the capture faithfully; live
    /// namespace normalization is a separate constructor, not an implicit Init.
    /// No owner or Workspace mutex spans construction or provider I/O. On definite
    /// nonpublication one local resolution preserves the accepted view; unknown
    /// and known-publication/install failure retain original custody.
    pub fn commit(
        &self,
        construct: impl FnOnce(
            &Save<'_>,
            Capture,
            &BranchSnapshot,
        ) -> Result<FilesystemRootId, CommitError>,
    ) -> Result<CommitSuccess, Box<CommitFailure>> {
        layerfs_persistence::one_call(|| self.commit_once(construct))
    }
    fn commit_once(
        &self,
        construct: impl FnOnce(
            &Save<'_>,
            Capture,
            &BranchSnapshot,
        ) -> Result<FilesystemRootId, CommitError>,
    ) -> Result<CommitSuccess, Box<CommitFailure>> {
        let mut admission = self.admit_commit()?;
        let result = crate::telemetry::timed("commit", |timing| {
            self.commit_admitted(
                |save, capture, snapshot| {
                    construct(save, capture, snapshot).map(|root| Candidate {
                        root,
                        logical: None,
                    })
                },
                || None,
                || (),
                &CommitOptions::default(),
                (CommitVia::Workspace, None),
                timing,
            )
        });
        admission.released = match &result {
            Ok(_) => true,
            Err(failure) => failure.locally_settled,
        };
        if let Err(failure) = &result {
            admission.attempt = failure
                .intent
                .as_ref()
                .and_then(|intent| intent.meta.attempt);
        }
        result
    }
    pub(super) fn admit_commit(&self) -> Result<CommitAdmission<'_>, Box<CommitFailure>> {
        self.committing
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .map_err(|_| {
                Box::new(CommitFailure::new(
                    CommitError::InFlight,
                    self.identity,
                    self.route(),
                ))
            })?;
        if self.owner.retired() {
            self.committing.store(false, Ordering::Release);
            return Err(Box::new(CommitFailure::new(
                CommitError::InFlight,
                self.identity,
                self.route(),
            )));
        }
        Ok(CommitAdmission {
            workspace: self,
            released: false,
            mounted: true,
            attempt: None,
        })
    }
    /// The admitted invocation owns the flag through any wrapper's releases.
    /// `published` runs once, only after History answered this publication
    /// with the saved root; a failed, unknown or conflicted publication, and
    /// every earlier failure, never runs it.
    ///
    /// When the Branch head moved since the Workspace bound, the candidate is
    /// merged into the head in the same Save unless `force`. A clean merge is
    /// published against that head and installed as the new base. A conflict
    /// publishes nothing: the merge, with marker blocks, is installed as the
    /// Workspace's local base and its history binding moves to the head.
    /// Each phase is a child of `timing`; untraced, it records nothing.
    ///
    /// `staged` lends validation what `construct` built, if it kept it
    /// (`captured.rs`); its candidate is then checked from those bytes, not
    /// read back from the Store.
    pub(super) fn commit_admitted(
        &self,
        construct: impl FnOnce(&Save<'_>, Capture, &BranchSnapshot) -> Result<Candidate, CommitError>,
        staged: impl Fn() -> Option<Arc<ConstructedObjects>>,
        published: impl FnOnce(),
        options: &CommitOptions,
        (via, supplied): (CommitVia, Option<CommitAttempt>),
        timing: &TimingScope<'_, Active>,
    ) -> Result<CommitSuccess, Box<CommitFailure>> {
        let force = options.force;
        let mut retained = CommitFailure::new(
            CommitError::Context("incomplete Commit"),
            self.identity,
            self.route(),
        );
        let mut producer = None;
        let mut merge = None;
        // The `.lww` rules the merge in `merge` loaded: the in-lane step
        // reuses them while the head's rule files keep their identities.
        let mut merge_rules = None;
        let (mut replaced, mut announced) = (None, None);
        let mut fold = None;
        let result = (|| {
            let snapshot = self.snapshot().map_err(CommitError::Workspace)?;
            retained.binding = Some(snapshot.clone());
            let local = self.local_root(&snapshot)?;
            let original_base = self.workspace.base().map_err(CommitError::Workspace)?;
            let read_head = || {
                self.store
                    .history
                    .branch_snapshot(snapshot.branch.id)
                    .map_err(CommitError::History)?
                    .ok_or(CommitError::Context("bound Branch is absent"))
            };
            // Nothing above the installed floor and the head where the
            // Workspace bound it: UpToDate with no capture, Save, lane or
            // install (#352 c04 records why the answer stays exact).
            let mut required = options.expected;
            let pending_merge = self.has_pending_merge().map_err(CommitError::Workspace)?;
            let (capture, attempt) = if force {
                let state = phase(timing, "uptodate.state", || {
                    self.job(|job_client: &crate::OwnerClient, job_route| {
                        job_client.state(job_route)
                    })
                    .map_err(CommitError::Owner)
                })?;
                if state.dirty_inodes == 0
                    && state.dirty_directory_entries == 0
                    && state.captured.is_none()
                    && state.consolidating.is_none()
                    && state.base_root == local.to_bytes()
                    && !pending_merge
                {
                    let current = phase(timing, "uptodate.head", read_head)?;
                    required.get_or_insert_with(|| answered(&current));
                    if same_head(&current, &snapshot) {
                        require_head(options.expected, &current)?;
                        retained.published = Some(CommitOutcome::UpToDate {
                            head: current.branch.head_commit,
                            root: current.effective_root,
                        });
                        retained.saved = Some(Default::default());
                        retained.storage = Some(Default::default());
                        return Ok(());
                    }
                }
                let attempt = supplied.map_or_else(fresh_attempt, Ok)?;
                retained.phase = CommitPhase::Capture;
                let capture = phase(timing, "capture", || {
                    self.job(|job_client: &crate::OwnerClient, job_route| {
                        job_client.capture(job_route)
                    })
                    .map_err(CommitError::Owner)
                })?;
                (capture, attempt)
            } else {
                let expected_base = (!pending_merge).then(|| local.to_bytes());
                let before_capture = retained.phase;
                retained.phase = CommitPhase::Capture;
                let checked = phase(timing, "capture", || {
                    self.job(|job_client: &crate::OwnerClient, job_route| {
                        job_client.capture_if_dirty(job_route, expected_base, supplied)
                    })
                    .map_err(CommitError::Owner)
                })?;
                match checked {
                    Ok(captured) => captured,
                    Err(_clean) => {
                        retained.phase = before_capture;
                        let current = phase(timing, "uptodate.head", read_head)?;
                        if same_head(&current, &snapshot) {
                            require_head(options.expected, &current)?;
                            retained.published = Some(CommitOutcome::UpToDate {
                                head: current.branch.head_commit,
                                root: current.effective_root,
                            });
                            retained.saved = Some(Default::default());
                            retained.storage = Some(Default::default());
                            return Ok(());
                        }
                        // The attempt this Commit publishes under, drawn before anything
                        // is captured: a failed draw leaves nothing to fold back.
                        let attempt = supplied.map_or_else(fresh_attempt, Ok)?;
                        retained.phase = CommitPhase::Capture;
                        let capture = phase(timing, "capture", || {
                            self.job(|job_client: &crate::OwnerClient, job_route| {
                                job_client.capture(job_route)
                            })
                            .map_err(CommitError::Owner)
                        })?;
                        (capture, attempt)
                    }
                }
            };
            retained.capture = Some(capture);
            if capture.base_root != local.to_bytes() || original_base.identity().0 != local {
                return Err(CommitError::Context(
                    "capture differs from bound history root",
                ));
            }
            retained.phase = CommitPhase::Begin;
            let (storage, before) = phase(timing, "producer", || {
                self.producer
                    .take(&self.store)
                    .map_err(CommitError::Storage)
            })?;
            let validate = |target: &BranchSnapshot, root, held, name| {
                phase(timing, name, || {
                    self.validate_candidate(target, root, capture, &original_base, staged(), held)
                })
            };
            let built = (|| {
                // The merge, the logical count and the binding hints walk
                // inode pages this Commit's Saves already read.
                let _pages = storage.carrying_pages();
                let save = phase(timing, "begin", || {
                    storage
                        .begin_save()
                        .map(layerfs_storage::Save::joining_metadata_reads)
                        .map_err(CommitError::Storage)
                })?;
                retained.phase = CommitPhase::Construct;
                let Candidate {
                    root: candidate,
                    logical: mut captured_logical,
                } = match phase(timing, "construct", || construct(&save, capture, &snapshot)) {
                    Ok(built) => built,
                    Err(original) => {
                        return Err(match save.take_failure() {
                            Some(storage) => CommitError::Construction {
                                original: Box::new(original),
                                storage,
                            },
                            None => original,
                        })
                    }
                };
                // §4.3: the candidate is a new node above the frontier, so
                // an entry inherited unchanged from the bound base must be
                // removed explicitly; a re-creation keeps its new inode. The
                // bound node's markers are read only when this Workspace
                // does not already know them (`removal.rs`).
                let candidate = phase(timing, "removals", || {
                    let found = self
                        .commit_removals(
                            snapshot.branch.stack,
                            crate::history::whiteout::node_of(&snapshot),
                        )
                        .map_err(crate::history::whiteout::commit_error)?;
                    crate::history::whiteout::materialize_commit(
                        &self.store,
                        &save,
                        FilesystemRootId(local),
                        found,
                        candidate,
                    )
                    .map_err(crate::history::whiteout::commit_error)
                })?;
                // Two-stage merge (#355). The head is read and merged with
                // before the publication lane, so the merge's records and its
                // whole build stay outside it. In the lane the head is read
                // again: if it moved meanwhile, only what landed in between
                // is merged into the result, in memory, then published.
                // A fused Commit reads no head: its transaction asserts the
                // bound one (#768 stage 2, `commit_fused.rs`). Its last
                // publication is held until then, so its validation must
                // read none of this Commit's objects from the Store: only a
                // candidate whose built set covers it is fused.
                let fused = self.fused_eligible(&snapshot, options)
                    && staged().is_some_and(|built| built.covers(candidate.0));
                let mut current = phase(timing, "head", || {
                    self.refuse_markers(&save, candidate)?;
                    if fused {
                        Ok(snapshot.clone())
                    } else {
                        read_head()
                    }
                })?;
                require_head(required, &current)?;
                // What a merge changed against our candidate, for the check of
                // rows written since the capture (`live.rs`).
                let mut changed = MergedChanges::default();
                let mut root = if !force && !same_head(&current, &snapshot) {
                    // The comparison now starts at the moved head. Release the
                    // captured index before allocating the merge's index.
                    drop(captured_logical.take());
                    let (root, report, rules) = phase(timing, "merge", || {
                        self.merge_candidate(&save, &snapshot, &current, candidate, via)
                    })?;
                    merge = Some(report);
                    merge_rules = rules;
                    root
                } else {
                    candidate
                };
                // Everything that grows with the Commit runs before the lane:
                // the Save's finish, the logical count and the binding hints.
                let known = phase(timing, "logical.known", || {
                    self.known_logical(answered(&current))
                        .map_err(CommitError::History)
                })?;
                retained.phase = CommitPhase::Finish;
                // A fused Commit holds the Save's last publication for its
                // own transaction; its reads below still see it.
                let tail = if fused {
                    Some(phase(timing, "finish", || {
                        save.finish_prepared().map_err(CommitError::Storage)
                    })?)
                } else {
                    let saved = phase(timing, "finish", || {
                        save.finish().map_err(CommitError::Storage)
                    })?;
                    self.settle_saved(saved, &mut retained);
                    None
                };
                // Count only after finish has proved the root's references
                // closed, so a missing dependency stays a Storage refusal.
                // One reader continues the Save for both phases, so they
                // share its caches and the bodies and values it published.
                let reader = storage.reader_after_save().map_err(CommitError::Storage)?;
                // Use the canonical construction transitions only if the chosen
                // comparison has exactly those roots. A merge or whiteout
                // rewrite can require the ordinary inode-table difference.
                let counted = merge.as_ref().map_or(root, |report| report.untimed);
                let (mut logical, directories, prepared_bindings) =
                    phase(timing, "logical.count", || {
                        let before = FilesystemRootId(current.effective_root);
                        if let Some(changes) =
                            captured_logical.filter(|changes| changes.matches(before, counted))
                        {
                            return changes.count(&reader, known);
                        }
                        let (logical, directories) =
                            crate::store::changes::between(&reader, before, counted, known)?;
                        Ok((logical, directories, None))
                    })?;
                let collected = phase(timing, "bindings", || match (fused, prepared_bindings) {
                    (true, Some(plan)) => plan.collect().map(Some),
                    (false, Some(plan)) => plan.record(&*self.store.history).map(|_| None),
                    (true, None) => {
                        super::hints::collect_directory_bindings(&reader, &directories).map(Some)
                    }
                    (false, None) => super::hints::record_directory_bindings(
                        &reader,
                        &*self.store.history,
                        &directories,
                    )
                    .map(|_| None),
                })?;
                // Read from the finished Save, as stored: the count stops at
                // the root from before the merge's times, and no page those
                // rewrote is published unread (#1409).
                if merge.is_some() {
                    changed = phase(timing, "merge.changed", || {
                        super::live::merged_changes(&reader, candidate, root)
                    })?;
                }
                reader.leave();
                // New bindings past one transaction's rows: the Save is
                // published and then every binding recorded, as on the
                // separate path, so no hint row is written before the
                // objects it describes; then the Commit alone is attempted
                // fused, as after an overflow.
                let (tail, hints) = match collected {
                    Some(super::hints::CollectedBindings::Overflow(overflow)) => {
                        let tail = tail
                            .ok_or(CommitError::Context("binding overflow without a held Save"))?;
                        let saved = phase(timing, "finish.tail", || {
                            tail.publish_captured_overflow()
                                .map_err(CommitError::Storage)
                        })?;
                        self.settle_saved(saved, &mut retained);
                        let reader = storage.reader_after_save().map_err(CommitError::Storage)?;
                        phase(timing, "bindings", || {
                            overflow.record(&reader, &*self.store.history, &directories)
                        })?;
                        (None, None)
                    }
                    Some(super::hints::CollectedBindings::Fits(rows)) => (tail, Some(rows)),
                    None => (tail, None),
                };
                // The candidate is validated and its install prepared before
                // the lane: they read only immutable published objects. Only
                // an in-lane merge step, which changes the candidate, is
                // validated again inside the lane (layerfs-project #67).
                let prepare = |target: &BranchSnapshot,
                               root,
                               changes: &MergedChanges,
                               retained: &mut CommitFailure| {
                    // Refuse existing overlaps without taking the lane. The held
                    // check before installation also covers later writes (#776).
                    if !changes.serials.is_empty() {
                        let kernel = options
                            .writeback
                            .then_some((snapshot.scope, candidate, root));
                        let overlap = phase(timing, "live.early", || {
                            self.early_overlap(&changes.serials, kernel)
                        })?;
                        if !overlap.is_empty() {
                            return Err(self.live_conflict(
                                snapshot.scope,
                                candidate,
                                root,
                                &overlap,
                            ));
                        }
                    }
                    retained.phase = CommitPhase::Validate;
                    let prepared = validate(target, root, false, "validate")?;
                    // The last step before the lane: until the install every
                    // open of these files is one more request.
                    let names = phase(timing, "live.removed", || {
                        self.announce_removed(snapshot.scope, changes)
                    })?;
                    Ok((Self::target_key(target, root), prepared, names))
                };
                let target = if merge.is_some() { &current } else { &snapshot };
                let mut early = prepare(target, root, &changed, &mut retained)?;
                let mut fused_outcome = None;
                if fused {
                    retained.phase = CommitPhase::Publish;
                    fused_outcome = self.publish_fused(
                        tail,
                        &snapshot,
                        root,
                        logical,
                        hints,
                        options,
                        via,
                        attempt,
                        &mut retained,
                        timing,
                    )?;
                }
                // Each remaining head check runs at most once. A fused success
                // needs neither. A definite non-publication first catches up
                // outside the lane. Only the final check holds the writer.
                enum Check {
                    AfterFused,
                    InLane,
                }
                let mut lane = None;
                let checks: &[Check] = if fused_outcome.is_some() {
                    &[]
                } else if fused {
                    &[Check::AfterFused, Check::InLane]
                } else {
                    &[Check::InLane]
                };
                for check in checks {
                    if merge.as_ref().is_some_and(|m| !m.conflicts.is_empty()) {
                        break;
                    }
                    let now = match check {
                        Check::AfterFused => {
                            retained.phase = CommitPhase::Construct;
                            let now = phase(timing, "head", read_head)?;
                            require_head(options.expected, &now)?;
                            if same_head(&now, &current) {
                                current = now;
                                continue;
                            }
                            now
                        }
                        Check::InLane => {
                            retained.phase = CommitPhase::Finish;
                            let (held, unmoved) = phase(timing, "lane", || match force {
                                true => Ok((self.store.history.publish_lane()?, false)),
                                false => self.store.history.publish_lane_unmoved(
                                    snapshot.branch.id,
                                    current.branch.head_commit,
                                    current.branch.base_layer,
                                ),
                            })
                            .map_err(CommitError::History)?;
                            lane = Some(held);
                            // A forced Commit pins the observed head for the
                            // transaction. Never merge a later head over it.
                            if force || unmoved {
                                break;
                            }
                            let now = phase(timing, "head.lane", read_head)?;
                            if same_head(&now, &current) || options.expected.is_some() {
                                break;
                            }
                            now
                        }
                    };
                    // A moved head changes only the preceding result. Finish
                    // the extra Save before counting its delta and bindings.
                    let save = storage.begin_save().map_err(CommitError::Storage)?;
                    let (stepped, mut step) = match check {
                        Check::AfterFused => {
                            let (merged, report, rules) = phase(timing, "merge", || {
                                self.merge_candidate(&save, &current, &now, root, via)
                            })?;
                            merge_rules = rules;
                            (merged, report)
                        }
                        Check::InLane => phase(timing, "merge.lane", || {
                            self.merge_in_lane(
                                &save,
                                &current,
                                &now,
                                root,
                                candidate,
                                merge_rules.as_ref(),
                                via,
                            )
                        })?,
                    };
                    let (finish, count, bindings, delta) = match check {
                        Check::AfterFused => {
                            ("finish", "logical.count", "bindings", "merge.changed")
                        }
                        Check::InLane => (
                            "finish.lane",
                            "logical.lane",
                            "bindings.lane",
                            "merge.lane.changed",
                        ),
                    };
                    retained.phase = CommitPhase::Finish;
                    self.finish_merge_save(save, &mut retained, timing, finish)?;
                    let reader = storage.reader_after_save().map_err(CommitError::Storage)?;
                    let (size, directories) = phase(timing, count, || {
                        crate::store::changes::between(&reader, root, step.untimed, logical)
                    })?;
                    phase(timing, bindings, || {
                        super::hints::record_directory_bindings(
                            &reader,
                            &*self.store.history,
                            &directories,
                        )
                    })?;
                    let step_changed = phase(timing, delta, || {
                        super::live::merged_changes(&reader, root, stepped)
                    })?;
                    if matches!(check, Check::AfterFused) {
                        reader.leave();
                        changed = step_changed;
                        early = prepare(&now, stepped, &changed, &mut retained)?;
                    } else {
                        if !step.conflicts.is_empty() {
                            // The stepped root is saved and will not be published.
                            // Its reply can name paths after releasing the writer.
                            drop(lane.take());
                            let written = phase(timing, "merge.written", || {
                                super::merge::written_paths(
                                    &reader,
                                    candidate,
                                    stepped,
                                    &step.verdicts,
                                    &step.conflicts,
                                )
                            })?;
                            step.written = written.paths;
                            step.written_truncated = written.truncated;
                            step.marked = written.marked;
                        }
                        changed = changed.and(&step_changed);
                        lane = phase(timing, "live.removed.lane", || {
                            self.announce_removed_in_lane(
                                lane.take(),
                                &now,
                                (&changed, &step_changed),
                                (candidate, stepped),
                            )
                        })?;
                    }
                    merge = Some(match merge.take() {
                        Some(first) => MergeReport {
                            from: first.from,
                            lww: first.lww.into_iter().chain(step.lww).collect(),
                            ..step
                        },
                        None => step,
                    });
                    current = now;
                    root = stepped;
                    logical = size;
                }
                retained.phase = CommitPhase::Finish;
                Ok((
                    root,
                    candidate,
                    current,
                    logical,
                    lane,
                    early,
                    changed,
                    fused_outcome,
                ))
            })();
            // The in-lane step was the `.lww` rules' last reader (#341): a
            // large rule set is not held through validation and install.
            drop(merge_rules.take());
            retained.storage = Some(super::producer::since(storage.diagnostics(), before));
            // Held here from now on, so a failure below still has it.
            producer = Some(storage);
            let (candidate, ours, current, logical, lane, early, changed, mut fused_outcome) =
                built?;
            if candidate != ours {
                replaced = Some((ours.0, candidate.0));
            }
            let conflicted = merge
                .as_ref()
                .is_some_and(|report: &MergeReport| !report.conflicts.is_empty());
            // Only a publication holds the lane: an in-lane step that
            // conflicted releases it before validation and install.
            let lane = lane.filter(|_| !conflicted);
            // A merge is published against the head it merged with; a forced
            // or unmoved Commit against the head the Workspace bound.
            let target = if merge.is_some() { &current } else { &snapshot };
            if !conflicted && fused_outcome.is_none() {
                let saved = retained
                    .saved
                    .as_ref()
                    .ok_or(CommitError::Context("finished Save"))?;
                let mut intent = super::fused::commit_request(
                    &snapshot,
                    target,
                    candidate,
                    logical,
                    saved,
                    merge.as_ref(),
                    options,
                    via,
                    attempt,
                );
                // The bound snapshot stays the parent. Only the head read
                // before taking the lane may be displaced, even without --expected.
                if force {
                    intent.required_head = Some(answered(&current));
                }
                retained.intent = Some(intent);
            }
            retained.phase = CommitPhase::Validate;
            let mut next = target.clone();
            next.effective_root = candidate.0;
            // What was prepared and announced before the lane was for a root
            // that an in-lane step has replaced.
            let (prepared, names) = if early.0 == Self::target_key(target, candidate) {
                (early.1, early.2)
            } else {
                let prepared = validate(target, candidate, lane.is_some(), "validate.lane")?;
                (prepared, None)
            };
            retained.prepared = Some(prepared);
            // A merge installs a root other than our own. Rows written since
            // the capture were computed against the old base: mutations are
            // held from here through the install, and an active row that
            // overlaps what the merge changed refuses it before anything is
            // published or installed (`live.rs`).
            let held = if candidate != ours {
                let kernel = options
                    .writeback
                    .then_some((snapshot.scope, ours, candidate));
                let (hold, overlap, allowed) =
                    phase(timing, "live", || self.hold_live(&changed.serials, kernel))?;
                if !overlap.is_empty() {
                    drop(hold);
                    drop(lane);
                    return Err(self.live_conflict(snapshot.scope, ours, candidate, &overlap));
                }
                let serials: Arc<[u64]> = changed.serials.into();
                announced = names.map(|names| Announced {
                    serials: serials.clone(),
                    added: changed.added,
                    removed: changed.removed,
                    names,
                });
                retained.prepared = retained
                    .prepared
                    .take()
                    .map(|ready| ready.merged(serials).kernel_checked(allowed));
                Some(hold)
            } else {
                None
            };
            let pending = if conflicted {
                // Nothing is published: the history binding follows the head
                // merged with, and the merge stays the local base.
                next = current.clone();
                Some(super::merge::PendingMerge {
                    merge_base: None,
                    local_root: candidate.0,
                    conflicted: merge
                        .as_ref()
                        .map(|report| report.conflicts.iter().map(|c| c.path.clone()).collect())
                        .unwrap_or_default(),
                    marked: merge
                        .as_ref()
                        .map(|report| report.marked.clone())
                        .unwrap_or_default(),
                    verdicts: merge
                        .as_ref()
                        .map(|report| report.verdicts.clone())
                        .unwrap_or_default(),
                })
            } else {
                retained.phase = CommitPhase::Publish;
                let intent = retained.intent.as_ref().expect("checked intent");
                let fused = fused_outcome.is_some();
                let outcome = match fused_outcome.take() {
                    Some(outcome) => Ok(outcome),
                    None => phase(timing, "publish", || {
                        self.authorize_publication()?;
                        let history = &self.store.history;
                        let held = self.gc_op.map(|op| history.held(op)).transpose();
                        held.and_then(|held| {
                            held.as_deref().unwrap_or(&**history).commit_branch(intent)
                        })
                        .map_err(CommitError::History)
                    }),
                };
                drop(lane);
                let outcome = outcome?;
                let (head, root) = match &outcome {
                    CommitOutcome::Committed { record, .. } => (Some(record.id), record.root),
                    CommitOutcome::UpToDate { head, root } => (*head, *root),
                };
                if let CommitOutcome::Committed { record, .. } = &outcome {
                    // Facts of the published Commit, kept for the next one.
                    self.remember_logical(
                        NodeId::Commit(record.id),
                        record.meta.statistics.logical,
                    );
                    self.published_removals(NodeId::Commit(record.id));
                }
                retained.published = Some(outcome);
                // Unreachable after a fused publication: its record's root is
                // the candidate it was sent with. Were it reached there, this
                // Context error in phase Publish with `published` set would
                // keep the Workspace refusing InFlight, as the fused
                // settlement once did (#768 verification finding 8): such a
                // check must move to phase Install first.
                debug_assert!(!fused || root == candidate.0, "fused record root");
                if root != candidate.0 {
                    return Err(CommitError::Context(
                        "publication differs from saved candidate",
                    ));
                }
                published();
                next.branch.head_commit = head;
                next.head_root = head.map(|_| root);
                None
            };
            retained.phase = CommitPhase::Install;
            let prepared = retained.prepared.take().expect("prepared install");
            phase(timing, "install", || {
                // Preserve the publication receipt if revocation won while
                // the Store was answering. The owner rechecks under its lock.
                if self.owner.retired() {
                    return Err(CommitError::Context("mount revoked"));
                }
                self.job(|job_client: &crate::OwnerClient, route| {
                    job_client.install_prepared(route, self.workspace.clone(), prepared)
                })
                .map_err(|error| {
                    if options.writeback && !conflicted && !crate::store::owner_uncertain(&error) {
                        fold = Some((local, ours.0));
                    }
                    self.install_refused(error, snapshot.scope, ours, candidate)
                })
            })?;
            // Mutations resume before the daemon invalidates the kernel's
            // caches: a held FUSE mutation keeps its directory's inode lock
            // or its locked pages in the kernel, which the invalidation waits
            // for, so a hold kept through it would deadlock (#776 R4).
            drop(held);
            *self
                .snapshot
                .lock()
                .map_err(|_| CommitError::Workspace(WorkspaceError::BindingPoisoned))? = next;
            *self
                .pending
                .lock()
                .map_err(|_| CommitError::Workspace(WorkspaceError::BindingPoisoned))? = pending;
            Ok(())
        })();
        // A file call's handle goes to the Store's one idle slot when its
        // Workspace closes, with the packs its Save read. A mounted
        // Workspace keeps its own, one of many, without them.
        if let Some(storage) = producer.as_ref().filter(|_| via != CommitVia::Files) {
            storage.forget_reads();
        }
        if let Err(error) = result {
            // What a merge was about to remove stays announced until the next
            // install or merge: the kernel has names of it without a lifetime,
            // and an answer that gave one back could be taken in after the next
            // Commit ended it.
            retained.error = error;
            if retained.published.is_none() && !retained.unpublished() {
                self.lost_publication.store(true, Ordering::Release);
            }
            // A failed Commit drops its handle: on a definite failure the
            // ordinals it kept (from a finished Save, or the unused rest of
            // one that failed definitely) go back to the Store first, one
            // write on the writer (#768); after an unknown outcome they are
            // left lost. After a lane Busy or lock timeout that write could
            // wait again before the Workspace settles: the handle is kept
            // for the Workspace's next Commit instead, with its block, and
            // returns it at unmount or Store close if unused.
            if let Some(storage) = producer.take() {
                if !retained.uncertain() && !retained.error.uncertain() {
                    if retained.error.is_busy() {
                        self.producer.keep(storage);
                    } else {
                        let _ = storage.release_kept_ordinals();
                    }
                }
            }
            let mut failed = self.settle_failure(retained, fold);
            if failed.locally_settled && failed.published.is_some() {
                failed.folded_merge = merge.map(Box::new);
            }
            return Err(failed);
        }
        let save = producer.as_ref().and_then(|storage| {
            let history = storage.save_work();
            let last = history.completed.checked_sub(1)?;
            Some(history.recent[(last % 4) as usize])
        });
        if let Some(storage) = producer {
            self.producer.keep(storage);
        }
        Ok(CommitSuccess {
            history: retained.published,
            merge,
            saved: retained.saved.expect("known Save"),
            storage: retained.storage.expect("producer observations"),
            save,
            capture: retained.capture,
            namespace: None,
            replaced,
            announced,
        })
    }

    /// What a validation depends on: the target's head, base, root, scope
    /// and profile, and the candidate.
    fn target_key(target: &BranchSnapshot, candidate: FilesystemRootId) -> impl PartialEq + use<> {
        (
            target.branch.head_commit,
            target.branch.base_layer,
            target.effective_root,
            target.scope,
            target.profile,
            candidate,
        )
    }
}

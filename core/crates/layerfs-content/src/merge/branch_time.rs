//! Destination-relative file and folder times for Branch merges and publications.

use std::collections::{HashMap, HashSet};

use layerfs_telemetry::timer::{Active, TimingScope};

use super::plan::{
    build,
    codec::{put_entry, Cursor},
    spill::{Spill, SpillStack},
};
use super::rule::lww::Rules;
use super::workspace_time::{File, Files};
use crate::compare::{
    bytes::same_content,
    changes::{ChangeWalk, Pair},
    pages::{Difference, ReadAhead},
    tree::{binding_changes, inode_differences},
    DifferenceWork,
};
use crate::error::{ContentError, ContentResult};
use crate::filesystem::tree::attribute::{portable_root, read_portable, AttributeReadWork};
use crate::filesystem::tree::entries::{EntryFacts, TreeTable};
use crate::filesystem::tree::pages::format::CompactInodes;
use crate::filesystem::{FilesystemObjects, FilesystemRootId};
use crate::object::inode_leaf::{InodeKind, InodeMetadata, InodeValue};
use crate::object::{AuthenticatedObjects, DiscardingConsumer, FinalizedConsumer};
use crate::IndexedEditBacking;

/// The destination-relative result of stamping the merge.
pub struct BranchMergeTime {
    /// The result with the new times written into its inode table.
    pub root: FilesystemRootId,
    /// True when the destination gained file contents, even if their time already matched.
    pub content_changed: bool,
    /// Effective merge timestamp `(seconds, nanoseconds)` applied to changed source files.
    /// Monotonic: at least the caller's wall clock, and strictly greater than any changed
    /// file's existing mtime when cross-host clock skew produced future timestamps.
    pub stamped_time: (i64, u32),
}

/// Optional three-way merge context for symmetric warm-build stamping.
pub struct MergeTimeContext<'a> {
    /// Common ancestor of a divergent three-way merge.
    pub base: FilesystemRootId,
    /// Incoming branch root (`theirs`), used to avoid restamping files where both sides
    /// converged to identical bytes.
    pub theirs: FilesystemRootId,
    /// Derived-artifact rules from `/.lww`. Changed files matching these rules are not
    /// stamped forward to the merge clock (and are clamped strictly below it when needed).
    pub derived: Option<&'a Rules>,
}

/// Stamps additions and content changes against the destination's visible root.
/// A retained file with the same bytes, and a retained directory with the same
/// listing (the same names bound to the same serials), keep the destination's time.
/// For a divergent three-way merge (`context: Some(...)`), also stamps source files
/// changed on `ours` relative to `base` when `theirs` brought content changes, keeps
/// derived (`/.lww` / unit) artifacts strictly older than changed sources, and advances
/// the merge clock past any future-skewed mtime among changed files.
#[allow(clippy::too_many_arguments)]
pub fn stamp_branch_merge(
    reader: &dyn AuthenticatedObjects,
    consumer: &mut dyn FinalizedConsumer,
    before: FilesystemRootId,
    after: FilesystemRootId,
    time: (i64, u32),
    context: Option<MergeTimeContext<'_>>,
    records: &mut dyn IndexedEditBacking,
    timing: &TimingScope<'_, Active>,
) -> ContentResult<BranchMergeTime> {
    stamp(
        reader,
        consumer,
        before,
        after,
        Clock::Merge(time),
        context,
        records,
        timing,
    )
}

/// Prepares a publication root against main. A single-link file that is
/// replaced with identical bytes, or a directory replaced by one with the
/// same listing, keeps the destination path's time.
pub fn stamp_publication(
    reader: &dyn AuthenticatedObjects,
    consumer: &mut dyn FinalizedConsumer,
    before: FilesystemRootId,
    after: FilesystemRootId,
    time: (i64, u32),
    records: &mut dyn IndexedEditBacking,
    timing: &TimingScope<'_, Active>,
) -> ContentResult<FilesystemRootId> {
    Ok(stamp(
        reader,
        consumer,
        before,
        after,
        Clock::Publication(time),
        None,
        records,
        timing,
    )?
    .root)
}

enum Clock {
    Merge((i64, u32)),
    Publication((i64, u32)),
}

pub(super) fn collect_derived_serials(
    reader: &dyn AuthenticatedObjects,
    base: &TreeTable,
    result: &TreeTable,
    derived: Option<&Rules>,
) -> ContentResult<HashSet<u64>> {
    let has_rules = derived.is_some_and(|r| !r.is_empty());
    let mut matched = HashSet::new();
    let mut non_derived = HashSet::new();
    if !has_rules {
        return Ok(matched);
    }
    // It enters every folder, so each window's listings are located at once.
    let mut walk = ChangeWalk::full(reader, base, result, None)?.prelocating();
    while let Some(pair) = walk.next_pair()? {
        let (path, b, s) = &pair;
        if let Some(entry) = s {
            if entry.value.kind != InodeKind::Directory {
                let is_derived = derived.is_some_and(|r| r.matching(path).is_some());
                if is_derived {
                    matched.insert(entry.serial);
                } else if entry.value.namespace_ref_count > 1 {
                    // Only a file with another name can be in `matched`.
                    non_derived.insert(entry.serial);
                }
            }
        }
        let b_dir = b.is_some_and(|e| e.value.kind == InodeKind::Directory);
        let s_dir = s.is_some_and(|e| e.value.kind == InodeKind::Directory);
        if b_dir || s_dir {
            walk.enter(&pair as &Pair)?;
        }
    }
    for serial in non_derived {
        matched.remove(&serial);
    }
    Ok(matched)
}

/// Pass 2 of a divergent merge: adds to the files to stamp every file `ours`
/// changed from `base` that the result keeps exactly as `ours` holds it and
/// that `theirs` did not change to the same bytes, without a tree lookup:
/// the `base`→`ours` difference drives two more differences read in the same
/// serial order. The result keeps `ours`' value exactly where `ours`→`result`
/// holds no row, because a difference compares stored values, reference
/// counts included. `theirs` holds `base`'s value wherever `base`→`theirs`
/// holds no row, and a file that reaches that check has other bytes than
/// `base`'s, so only a row there can show bytes both sides converged to.
fn restamp_sources(
    edit: &mut Edit<'_, '_, '_, '_>,
    base: &TreeTable,
    ours: &TreeTable,
    result: &TreeTable,
    theirs: &TreeTable,
) -> ContentResult<()> {
    let reader = edit.reader;
    let mut merged = Probe::new(ours, result);
    let mut incoming = Probe::new(base, theirs);
    inode_differences(
        reader,
        Some(base),
        ours,
        &mut DifferenceWork::default(),
        |serial, base_val, ours_val| {
            let Some(ours_val) = ours_val else {
                return Ok(());
            };
            if ours_val.kind == InodeKind::Directory || edit.changed_inodes.contains_key(&serial) {
                return Ok(());
            }
            let changed_from_base = match base_val.filter(|b| b.kind == ours_val.kind) {
                Some(b) => !edit.same_bytes(b, ours_val)?,
                None => true,
            };
            if !changed_from_base || merged.at(reader, serial)?.is_some() {
                return Ok(());
            }
            // Preserve destination time when both sides converged to identical bytes.
            if let Some(t_val) = incoming.at(reader, serial)?.and_then(|&(_, _, t)| t) {
                if t_val.kind == ours_val.kind && edit.same_bytes(ours_val, &t_val)? {
                    return Ok(());
                }
            }
            edit.changed_inodes.insert(serial, *ours_val);
            Ok(())
        },
    )
}

/// One row of an inode difference: the serial, then its left and right values.
type Row = (u64, Option<InodeValue>, Option<InodeValue>);

/// One inode difference, read forward only as far as pass 2 asks. Its
/// questions can be far apart, so it reads no page ahead.
struct Probe {
    walk: Difference<CompactInodes>,
    ahead: ReadAhead,
    next: Option<Row>,
}

impl Probe {
    fn new(left: &TreeTable, right: &TreeTable) -> Self {
        Self {
            walk: Difference::new(Some(left.table.root), Some(right.table.root), None),
            ahead: ReadAhead::new(0),
            next: None,
        }
    }

    /// The row of `serial`, if the two tables differ there. Serials are
    /// asked in ascending order.
    fn at(
        &mut self,
        reader: &dyn AuthenticatedObjects,
        serial: u64,
    ) -> ContentResult<Option<&Row>> {
        if self.next.as_ref().is_none_or(|(key, ..)| *key < serial) {
            self.walk.seek(&serial, &mut self.ahead);
            let work = &mut DifferenceWork::default();
            self.next = self.walk.next(reader, &mut self.ahead, work)?;
        }
        Ok(self.next.as_ref().filter(|(key, ..)| *key == serial))
    }
}

#[allow(clippy::too_many_arguments)]
fn stamp(
    reader: &dyn AuthenticatedObjects,
    consumer: &mut dyn FinalizedConsumer,
    before: FilesystemRootId,
    after: FilesystemRootId,
    clock: Clock,
    context: Option<MergeTimeContext<'_>>,
    records: &mut dyn IndexedEditBacking,
    timing: &TimingScope<'_, Active>,
) -> ContentResult<BranchMergeTime> {
    let (time, keep_replacement_time) = match clock {
        Clock::Merge(time) => (time, false),
        Clock::Publication(time) => (time, true),
    };
    if before == after {
        return Ok(BranchMergeTime {
            root: after,
            content_changed: false,
            stamped_time: time,
        });
    }
    let (before_tree, result) = (
        TreeTable::open(reader, before)?,
        TreeTable::open(reader, after)?,
    );
    if before_tree.root.scope() != result.root.scope() {
        return Err(ContentError::InvalidRecord("merge time scope"));
    }
    let spill = Spill::new(records);
    let mut objects = FilesystemObjects::new_with_accepted(reader, consumer, reader);
    let mut edit = Edit::new(reader, &mut objects, timing, &spill);
    edit.keep_replacement_time = keep_replacement_time;
    inode_differences(
        reader,
        Some(&before_tree),
        &result,
        &mut DifferenceWork::default(),
        |serial, old, new| {
            let Some(new) = new else {
                return Ok(());
            };
            match new.kind {
                InodeKind::Directory => {
                    if let Some(old) = old.filter(|old| old.kind == InodeKind::Directory) {
                        if old.content_root != new.content_root {
                            edit.defer_names(serial, *old, serial, *new)?;
                        } else if old.metadata_root != new.metadata_root {
                            // The same names bound to the same serials: like a
                            // file with the same bytes, it keeps the destination's time.
                            let prior = edit.metadata(old)?;
                            edit.set_time(
                                serial,
                                *new,
                                (prior.mtime_seconds, prior.mtime_nanoseconds),
                            )?;
                        }
                    }
                }
                InodeKind::RegularFile | InodeKind::Symlink => {
                    if let Some(old) = old.filter(|old| old.kind == new.kind) {
                        if edit.same_bytes(old, new)? {
                            // A changed name can have already made this serial newer.
                            if old.metadata_root != new.metadata_root
                                && !edit.changed_inodes.contains_key(&serial)
                                && !edit.plan.valued(serial)?
                            {
                                let prior = edit.metadata(old)?;
                                edit.set_time(
                                    serial,
                                    *new,
                                    (prior.mtime_seconds, prior.mtime_nanoseconds),
                                )?;
                            }
                            return Ok(());
                        }
                    }
                    edit.record_changed(serial, *new);
                }
            }
            Ok(())
        },
    )?;
    edit.replaced(&before_tree, &result)?;

    let mut derived_serials = HashSet::new();
    if let Some(ctx) = context {
        let base_tree = TreeTable::open(reader, ctx.base)?;
        if edit.content_changed && ctx.derived.is_some_and(|r| !r.is_empty()) {
            derived_serials = collect_derived_serials(reader, &base_tree, &result, ctx.derived)?;
        }
        if edit.content_changed && !derived_serials.is_empty() && ctx.base != before {
            let theirs_tree = TreeTable::open(reader, ctx.theirs)?;
            restamp_sources(&mut edit, &base_tree, &before_tree, &result, &theirs_tree)?;
        }
    }

    // Advance effective merge time past any future-skewed mtime among changed files so
    // changed sources are strictly newer than skewed artifacts from other hosts.
    let mut effective_time = time;
    if !edit.changed_inodes.is_empty() && !keep_replacement_time {
        let mut max_mtime: Option<(i64, u32)> = None;
        for value in edit.changed_inodes.values() {
            let meta = edit.metadata(value)?;
            let mt = (meta.mtime_seconds, meta.mtime_nanoseconds);
            max_mtime = Some(max_mtime.map_or(mt, |cur| cur.max(mt)));
        }
        if let Some(mt) = max_mtime {
            if mt >= effective_time {
                effective_time = (mt.0.saturating_add(1), 0);
            }
        }
    }

    let changed = std::mem::take(&mut edit.changed_inodes);
    for (serial, value) in changed {
        if derived_serials.contains(&serial) {
            let meta = edit.metadata(&value)?;
            let mt = (meta.mtime_seconds, meta.mtime_nanoseconds);
            if mt >= effective_time {
                edit.set_time(serial, value, (effective_time.0.saturating_sub(1), 0))?;
            }
        } else {
            edit.set_time(serial, value, effective_time)?;
        }
    }

    let Edit {
        plan,
        content_changed,
        ..
    } = edit;
    let root = build::finish(&mut objects, after, result, plan, timing)?;
    Ok(BranchMergeTime {
        root,
        content_changed,
        stamped_time: effective_time,
    })
}

/// Qualifies a Layer's publication root against the source Commit. Only
/// mtimes may differ (a directory's too, with its listing unchanged); opaque
/// attributes and inode metadata representation must stay intact.
pub fn verify_publication_times(
    reader: &dyn AuthenticatedObjects,
    source: FilesystemRootId,
    published: FilesystemRootId,
) -> ContentResult<()> {
    if source == published {
        return Ok(());
    }
    let source = TreeTable::open(reader, source)?;
    let published = TreeTable::open(reader, published)?;
    let invalid = || ContentError::InvalidRecord("publication changed more than times");
    if source.root.scope() != published.root.scope()
        || source.root_serial() != published.root_serial()
    {
        return Err(invalid());
    }
    let mut sink = DiscardingConsumer::new();
    let mut objects = FilesystemObjects::new(reader, &mut sink);
    inode_differences(
        reader,
        Some(&source),
        &published,
        &mut DifferenceWork::default(),
        |_, old, new| {
            let (Some(old), Some(new)) = (old, new) else {
                return Err(invalid());
            };
            if old.kind != new.kind {
                return Err(invalid());
            }
            let meta = read_portable(
                reader,
                new.metadata_root,
                new.kind,
                &mut AttributeReadWork::default(),
            )?;
            let expected = with_time(
                reader,
                &mut objects,
                *old,
                (meta.mtime_seconds, meta.mtime_nanoseconds),
            )?;
            if expected != *new {
                return Err(invalid());
            }
            Ok(())
        },
    )
}

pub(super) fn with_time(
    reader: &dyn AuthenticatedObjects,
    objects: &mut FilesystemObjects<'_>,
    mut value: InodeValue,
    time: (i64, u32),
) -> ContentResult<InodeValue> {
    let mut metadata = read_portable(
        reader,
        value.metadata_root,
        value.kind,
        &mut AttributeReadWork::default(),
    )?;
    if (metadata.mtime_seconds, metadata.mtime_nanoseconds) != time {
        (metadata.mtime_seconds, metadata.mtime_nanoseconds) = time;
        value.metadata_root = match value.metadata_root {
            InodeMetadata::Inline(_) => InodeMetadata::Inline(metadata),
            InodeMetadata::Root(root) => InodeMetadata::Root(portable_root(
                reader,
                objects,
                value.kind,
                metadata,
                Some(root),
            )?),
        };
    }
    Ok(value)
}

pub(super) struct Edit<'a, 'objects, 'records, 'spill> {
    pub(super) reader: &'a dyn AuthenticatedObjects,
    pub(super) objects: &'objects mut FilesystemObjects<'a>,
    pub(super) timing: &'a TimingScope<'a, Active>,
    pub(super) plan: build::Plan<'spill, 'records>,
    spill: &'spill Spill<'records>,
    directories: SpillStack,
    keep_replacement_time: bool,
    content_changed: bool,
    /// The files to stamp, by serial: one entry per changed file, so this
    /// map, like the two sets of `collect_derived_serials`, is sized by the
    /// change.
    changed_inodes: HashMap<u64, InodeValue>,
    /// Set for a merge a Workspace installs: its files are decided there, a
    /// window at a time, and not held in `changed_inodes`.
    pub(super) files: Option<Files<'a>>,
}

impl<'a, 'objects, 'records, 'spill> Edit<'a, 'objects, 'records, 'spill> {
    pub(super) fn new(
        reader: &'a dyn AuthenticatedObjects,
        objects: &'objects mut FilesystemObjects<'a>,
        timing: &'a TimingScope<'a, Active>,
        spill: &'spill Spill<'records>,
    ) -> Self {
        Self {
            reader,
            objects,
            timing,
            plan: build::Plan::new(spill),
            spill,
            directories: SpillStack::new(spill),
            keep_replacement_time: false,
            content_changed: false,
            changed_inodes: HashMap::new(),
            files: None,
        }
    }
}

impl Edit<'_, '_, '_, '_> {
    fn same_bytes(&self, old: &InodeValue, new: &InodeValue) -> ContentResult<bool> {
        same_content(self.reader, old, new, u64::MAX, self.timing.child("bytes"))
    }

    pub(super) fn metadata(
        &self,
        value: &InodeValue,
    ) -> ContentResult<crate::filesystem::tree::attribute::PortableMetadata> {
        read_portable(
            self.reader,
            value.metadata_root,
            value.kind,
            &mut AttributeReadWork::default(),
        )
    }

    fn record_changed(&mut self, serial: u64, value: InodeValue) {
        self.content_changed = true;
        self.changed_inodes.insert(serial, value);
    }

    pub(super) fn set_time(
        &mut self,
        serial: u64,
        value: InodeValue,
        time: (i64, u32),
    ) -> ContentResult<()> {
        let stamped = with_time(self.reader, self.objects, value, time)?;
        if stamped != value {
            self.plan.value(serial, stamped)?;
        }
        Ok(())
    }

    pub(super) fn defer_names(
        &mut self,
        old_serial: u64,
        old: InodeValue,
        serial: u64,
        new: InodeValue,
    ) -> ContentResult<()> {
        let mut row = Vec::new();
        put_entry(
            &mut row,
            &EntryFacts {
                serial: old_serial,
                value: old,
            },
        );
        put_entry(&mut row, &EntryFacts { serial, value: new });
        self.directories.push(self.spill, row)
    }

    /// Compares the names of every directory deferred, and of those they
    /// defer in turn.
    pub(super) fn replaced(&mut self, before: &TreeTable, after: &TreeTable) -> ContentResult<()> {
        while let Some(bytes) = self.directories.pop(self.spill)? {
            let mut row = Cursor(&bytes);
            let old = row.entry()?.value;
            let new = row.entry()?.value;
            row.end()?;
            self.replaced_names(before, after, old, new)?;
        }
        Ok(())
    }

    // A file can replace another file at a name without its own inode changing
    // (for example, rename over an existing source file). Compare those
    // bindings in windows, in addition to the changed inode records.
    fn replaced_names(
        &mut self,
        before: &TreeTable,
        after: &TreeTable,
        old: InodeValue,
        new: InodeValue,
    ) -> ContentResult<()> {
        const WINDOW: usize = 256;
        let mut left = Vec::new();
        let mut right = Vec::new();
        binding_changes(
            self.reader,
            Some(old.content_root),
            Some(new.content_root),
            &mut DifferenceWork::default(),
            |_, old, new| {
                if let (Some(old), Some(new)) = (old, new) {
                    left.push(old);
                    right.push(new);
                    if left.len() == WINDOW {
                        self.replacements(before, after, &left, &right)?;
                        left.clear();
                        right.clear();
                    }
                }
                Ok(())
            },
        )?;
        self.replacements(before, after, &left, &right)
    }

    fn replacements(
        &mut self,
        before: &TreeTable,
        after: &TreeTable,
        left: &[u64],
        right: &[u64],
    ) -> ContentResult<()> {
        if left.is_empty() {
            return Ok(());
        }
        if let Some(files) = &mut self.files {
            files.count(0, left.len())?;
        }
        let left_values = before.values(self.reader, left)?;
        let values = after.values(self.reader, right)?;
        for ((old, new), (&old_serial, &serial)) in left_values
            .into_iter()
            .zip(values)
            .zip(left.iter().zip(right))
        {
            let (Some(old), Some(new)) = (old, new) else {
                return Err(ContentError::InvalidRecord("merge time binding"));
            };
            if new.kind == InodeKind::Directory {
                if old.kind == InodeKind::Directory {
                    if old.content_root != new.content_root {
                        self.defer_names(old_serial, old, serial, new)?;
                    } else if self.keep_replacement_time {
                        // Another directory with the same listing replaced it:
                        // like a same-bytes file, keep the time seen on main.
                        let prior = self.metadata(&old)?;
                        let time = (prior.mtime_seconds, prior.mtime_nanoseconds);
                        self.set_time(serial, new, time)?;
                    }
                }
            } else if self.files.is_some() {
                self.note(File {
                    serial,
                    was: old_serial,
                    old: Some(old),
                    new,
                    replaced: true,
                })?;
            } else if !self.same_bytes(&old, &new)? {
                self.record_changed(serial, new);
            } else if self.keep_replacement_time && new.namespace_ref_count == 1 {
                // This is the inode's only path. Override its provisional
                // stamp with the time seen at the same path on main.
                self.changed_inodes.remove(&serial);
                let prior = self.metadata(&old)?;
                let time = (prior.mtime_seconds, prior.mtime_nanoseconds);
                let kept = with_time(self.reader, self.objects, new, time)?;
                self.plan.value(serial, kept)?;
            }
        }
        Ok(())
    }
}

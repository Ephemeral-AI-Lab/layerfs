//! Destination-relative file and folder times for Branch merges and publications.

use std::collections::{HashMap, HashSet};

use layerfs_telemetry::timer::{Active, TimingScope};

use super::plan::{
    build,
    spill::{single, Spill, SpillStack, DERIVED_NAMES},
};
use super::rule::lww::Rules;
use super::workspace_time::Files;
use crate::compare::{
    bytes::same_contents,
    changes::{ChangeWalk, Pair},
    pages::{Difference, ReadAhead},
    tree::inode_differences,
    BindingHints, DifferenceWork,
};
use crate::error::{ContentError, ContentResult};
use crate::filesystem::tree::attribute::{portable_root, read_portable, AttributeReadWork};
use crate::filesystem::tree::entries::TreeTable;
use crate::filesystem::tree::pages::format::CompactInodes;
use crate::filesystem::{FilesystemObjects, FilesystemRootId};
use crate::object::inode_leaf::{InodeKind, InodeMetadata, InodeValue};
use crate::object::{AuthenticatedObjects, DiscardingConsumer, FinalizedConsumer};
use crate::IndexedEditBacking;

/// Files whose contents are compared together.
const FILES: usize = 256;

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
    /// Recorded names to check against the result for stamp candidates.
    pub hints: Option<&'a dyn BindingHints>,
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
    wanted: impl Fn(u64) -> bool,
) -> ContentResult<HashSet<u64>> {
    let has_rules = derived.is_some_and(|r| !r.is_empty());
    let mut matched = HashSet::new();
    let mut non_derived = HashSet::new();
    if !has_rules {
        return Ok(matched);
    }
    visit_files(reader, base, result, |path, serial, links| {
        if wanted(serial) {
            if derived.is_some_and(|r| r.matching(path).is_some()) {
                matched.insert(serial);
            } else if links > 1 {
                non_derived.insert(serial);
            }
        }
        Ok(false)
    })?;
    for serial in non_derived {
        matched.remove(&serial);
    }
    Ok(matched)
}

/// Visit result names up to the first true answer. Prelocate one window
/// of folder listings at a time, including on the full fallback walk.
fn visit_files(
    reader: &dyn AuthenticatedObjects,
    base: &TreeTable,
    result: &TreeTable,
    mut stop: impl FnMut(&str, u64, u64) -> ContentResult<bool>,
) -> ContentResult<()> {
    let mut walk = ChangeWalk::full(reader, base, result, None)?.prelocating();
    while let Some(pair) = walk.next_pair()? {
        let (path, _, entry) = &pair;
        if let Some(file) = entry.filter(|file| file.value.kind != InodeKind::Directory) {
            if stop(path, file.serial, file.value.namespace_ref_count)? {
                break;
            }
        }
        walk.enter(&pair as &Pair)?;
    }
    Ok(())
}

/// A single matching name is proof only for a file with one link. Count
/// matching names in the merge's bounded scratch records, so a tree of
/// mixed links needs no resident set of all its serials.
fn last_matching_name(spill: &Spill<'_>, serial: u64, links: u64) -> ContentResult<bool> {
    if links <= 1 {
        return Ok(true);
    }
    let key = single(serial);
    let Some(old) = spill.get(DERIVED_NAMES, key)? else {
        spill.insert(DERIVED_NAMES, key, 1u64.to_be_bytes().to_vec())?;
        return Ok(false);
    };
    let count = u64::from_be_bytes(
        old.as_slice()
            .try_into()
            .map_err(|_| ContentError::InvalidRecord("merge derived name count"))?,
    )
    .checked_add(1)
    .ok_or(ContentError::InvalidRecord("merge derived name count"))?;
    if count == links {
        return Ok(true);
    }
    spill.replace(DERIVED_NAMES, key, old, count.to_be_bytes().to_vec())?;
    Ok(false)
}

/// Check every name of each stamp candidate, including replacements at a
/// name whose new inode did not itself change.
fn candidate_outputs(
    edit: &Edit<'_, '_, '_, '_>,
    result: &TreeTable,
    rules: &Rules,
    hints: &dyn BindingHints,
    sources: &HashSet<u64>,
) -> ContentResult<HashSet<u64>> {
    let changed = &edit.changed_inodes;
    let mut folders = HashMap::new();
    let mut derived = HashSet::new();
    let mut files = changed
        .iter()
        .filter(|(id, _)| !sources.contains(*id))
        .map(|(&id, value)| (id, value.namespace_ref_count))
        .peekable();
    while files.peek().is_some() {
        let (matched, unnamed) = super::workspace_time::named_derived(
            edit.reader,
            hints,
            result,
            files.by_ref().take(FILES),
            &mut folders,
            rules,
        )?;
        if !unnamed.is_empty() {
            return collect_derived_serials(edit.reader, result, result, Some(rules), |id| {
                changed.contains_key(&id) && !sources.contains(&id)
            });
        }
        derived.extend(matched);
    }
    Ok(derived)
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
    let mut files: Vec<ChangedFile> = Vec::new();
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
            files.push((serial, base_val.copied(), *ours_val));
            if files.len() == FILES {
                restamp_files(
                    edit,
                    &std::mem::take(&mut files),
                    &mut merged,
                    &mut incoming,
                )?;
            }
            Ok(())
        },
    )?;
    restamp_files(edit, &files, &mut merged, &mut incoming)
}

/// Pass 2 for some of the files `ours` changed, in serial order.
fn restamp_files(
    edit: &mut Edit<'_, '_, '_, '_>,
    files: &[ChangedFile],
    merged: &mut Probe,
    incoming: &mut Probe,
) -> ContentResult<()> {
    let reader = edit.reader;
    // The files both sides changed: here `ours`' value is the old one.
    let mut both: Vec<ChangedFile> = Vec::new();
    for (&(serial, _, ours), same) in files.iter().zip(edit.kept_bytes(files)?) {
        if same || merged.at(reader, serial)?.is_some() {
            continue;
        }
        match incoming.at(reader, serial)?.and_then(|&(_, _, t)| t) {
            Some(theirs) => both.push((serial, Some(ours), theirs)),
            None => {
                edit.changed_inodes.insert(serial, ours);
            }
        }
    }
    // Preserve destination time when both sides converged to identical bytes.
    for (&(serial, ours, _), same) in both.iter().zip(edit.kept_bytes(&both)?) {
        if let Some(ours) = ours.filter(|_| !same) {
            edit.changed_inodes.insert(serial, ours);
        }
    }
    Ok(())
}

/// A changed file: its serial, what the serial held before and what it holds.
type ChangedFile = (u64, Option<InodeValue>, InodeValue);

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
    let mut files: Vec<ChangedFile> = Vec::new();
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
                    files.push((serial, old.copied(), *new));
                    if files.len() == FILES {
                        edit.stamp_files(&std::mem::take(&mut files))?;
                    }
                }
            }
            Ok(())
        },
    )?;
    edit.stamp_files(&files)?;
    edit.replaced(&before_tree, &result)?;

    let mut derived_serials = HashSet::new();
    if let Some(ctx) = context {
        let base_tree = TreeTable::open(reader, ctx.base)?;
        if let Some(rules) = ctx
            .derived
            .filter(|r| edit.content_changed && !r.is_empty())
        {
            // If the result is theirs, any file kept from ours already has
            // their bytes. Otherwise even one untouched output can require
            // stamping retained sources. The first proven output is enough.
            let may_restamp = before != ctx.base && after != ctx.theirs;
            let mut found = false;
            let mut sources = HashSet::new();
            if may_restamp || ctx.hints.is_none() {
                visit_files(reader, &base_tree, &result, |path, serial, links| {
                    if rules.matching(path).is_none() {
                        // One nonmatching name proves a source, even for a
                        // hard link. Never query these candidates again.
                        if ctx.hints.is_some() && edit.changed_inodes.contains_key(&serial) {
                            sources.insert(serial);
                        }
                        return Ok(false);
                    }
                    if !last_matching_name(&spill, serial, links)? {
                        return Ok(false);
                    }
                    if may_restamp && !found {
                        let theirs_tree = TreeTable::open(reader, ctx.theirs)?;
                        restamp_sources(
                            &mut edit,
                            &base_tree,
                            &before_tree,
                            &result,
                            &theirs_tree,
                        )?;
                        found = true;
                    }
                    if ctx.hints.is_some() {
                        return Ok(true);
                    }
                    // Without hints, finish this walk. All candidates are
                    // now known and no earlier file qualified as output.
                    if edit.changed_inodes.contains_key(&serial) {
                        derived_serials.insert(serial);
                    }
                    Ok(false)
                })?;
            }
            if let Some(hints) = ctx.hints.filter(|_| !may_restamp || found) {
                derived_serials = candidate_outputs(&edit, &result, rules, hints, &sources)?;
            }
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
    pub(super) spill: &'spill Spill<'records>,
    pub(super) directories: SpillStack,
    pub(super) keep_replacement_time: bool,
    content_changed: bool,
    /// One entry per file that may need a new time.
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
    /// Whether each file holds the bytes its serial held before.
    fn kept_bytes(&self, files: &[ChangedFile]) -> ContentResult<Vec<bool>> {
        let pairs: Vec<_> = files
            .iter()
            .filter_map(|(_, old, new)| Some(((*old)?, *new)))
            .collect();
        let mut same = same_contents(self.reader, &pairs, self.timing)?.into_iter();
        let same = |old: &Option<InodeValue>| old.is_some() && same.next() == Some(true);
        Ok(files.iter().map(|(_, old, _)| old).map(same).collect())
    }

    /// Decides some of the files whose inodes differ.
    fn stamp_files(&mut self, files: &[ChangedFile]) -> ContentResult<()> {
        for (&(serial, old, new), same) in files.iter().zip(self.kept_bytes(files)?) {
            let Some(old) = old.filter(|_| same) else {
                self.record_changed(serial, new);
                continue;
            };
            if old.metadata_root != new.metadata_root {
                let prior = self.metadata(&old)?;
                let time = (prior.mtime_seconds, prior.mtime_nanoseconds);
                self.set_time(serial, new, time)?;
            }
        }
        Ok(())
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

    pub(super) fn record_changed(&mut self, serial: u64, value: InodeValue) {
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

    /// Gives `new` the time `old` had, over any stamp it got before.
    pub(super) fn keep_time(
        &mut self,
        serial: u64,
        old: InodeValue,
        new: InodeValue,
    ) -> ContentResult<()> {
        self.changed_inodes.remove(&serial);
        let prior = self.metadata(&old)?;
        let time = (prior.mtime_seconds, prior.mtime_nanoseconds);
        let kept = with_time(self.reader, self.objects, new, time)?;
        self.plan.value(serial, kept)
    }
}

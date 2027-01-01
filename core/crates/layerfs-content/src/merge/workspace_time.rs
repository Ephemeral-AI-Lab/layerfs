//! File times of a merge that a Workspace Commit installs (#1409).
//!
//! A Workspace is built in while others commit, so what a merge brings into
//! it must look newer than any output built before: a file whose content
//! the merge changed gets the merge clock, whichever side the bytes came
//! from. Every other entry keeps the time the merge decided, so a merge that
//! brings no content changes no time and a second Workspace that takes the
//! same head has nothing left to stamp.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use layerfs_telemetry::timer::{Active, TimingScope};

use super::branch_time::{collect_derived_serials, with_time, Edit};
use super::plan::{
    build,
    spill::{Resident, Spill},
};
use super::serial::walk::TIMES_PER_BOUND;
use super::LoadedRules;
use crate::compare::{bytes::same_contents, inode_differences, BindingHints, DifferenceWork};
use crate::error::{ContentError, ContentResult};
use crate::filesystem::construction::statistics::LENGTH_WINDOW;
use crate::filesystem::tree::entries::TreeTable;
use crate::filesystem::{FilesystemObjects, FilesystemRootId, PathName};
use crate::object::inode_leaf::{InodeKind, InodeValue};
use crate::object::{AuthenticatedObjects, FinalizedConsumer};
use crate::IndexedEditBacking;

/// Changed files decided together: two roots each make one length demand of
/// at most [`LENGTH_WINDOW`] roots.
const WINDOW: usize = LENGTH_WINDOW / 2;
/// Folder paths kept from one window to the next.
const FOLDERS: usize = 4096;
/// Folder levels beyond which files are not named from recorded bindings.
const DEPTH: usize = 4096;

/// One merge to stamp.
pub struct WorkspaceMergeTime<'a> {
    /// The root the merge's base side held: a time `shown` holds that this
    /// root does not is one the Workspace gave.
    pub base: FilesystemRootId,
    /// The root the Workspace showed, or an earlier step of the same Commit
    /// stamped for it.
    pub shown: FilesystemRootId,
    /// The merged root to install.
    pub merged: FilesystemRootId,
    /// The merge clock.
    pub time: (i64, u32),
    /// When set, a file this root holds with the same content keeps its
    /// time: only content the merge itself wrote is stamped.
    pub head: Option<FilesystemRootId>,
    /// The rules the merge loaded, else they are read from `merged`. A file
    /// they match at every name is derived output: it is never stamped, and
    /// one from the future is set just before the clock, so it stays older
    /// than the sources the merge changed.
    pub rules: Option<&'a LoadedRules>,
    /// Recorded name bindings that name the changed files for the rules.
    pub hints: Option<&'a dyn BindingHints>,
    /// Set in the publication lane: a merge that brings in more files of new
    /// content, or [`TIMES_PER_BOUND`] times as many to compare, is refused
    /// `BoundedCapacityExceeded { what: "merge.bound" }`, contents are compared by their roots alone, and a file with no
    /// recorded name is taken as a source.
    pub lane: Option<usize>,
}

/// Answers `merged` with the merge clock on every file whose content differs
/// from what the Workspace showed; `merged` itself when there is none. A
/// file with the bytes shown keeps its merged time, but not one earlier than
/// a time the Workspace gave it: that may be the clock of a merge whose
/// content nothing was built from yet.
/// Without `records` the working state stays in memory, for a caller that
/// bounds the merge.
pub fn stamp_workspace_merge(
    reader: &dyn AuthenticatedObjects,
    consumer: &mut dyn FinalizedConsumer,
    input: &WorkspaceMergeTime<'_>,
    records: Option<&mut dyn IndexedEditBacking>,
    timing: &TimingScope<'_, Active>,
) -> ContentResult<FilesystemRootId> {
    let merged = input.merged;
    if input.shown == merged {
        return Ok(merged);
    }
    let before = TreeTable::open(reader, input.shown)?;
    let after = TreeTable::open(reader, merged)?;
    if before.root.scope() != after.root.scope() {
        return Err(ContentError::InvalidRecord("merge time scope"));
    }
    let head = input
        .head
        .map(|root| TreeTable::open(reader, root))
        .transpose()?;
    let mut resident = Resident::default();
    let records: &mut dyn IndexedEditBacking = match records {
        Some(records) => records,
        None => &mut resident,
    };
    let spill = Spill::new(records);
    let mut objects = FilesystemObjects::new_with_accepted(reader, consumer, reader);
    let mut edit = Edit::new(reader, &mut objects, timing, &spill);
    edit.files = Some(Files {
        input,
        head,
        after,
        loaded: None,
        noted: Vec::new(),
        contents: 0,
        compared: 0,
        base: None,
        folders: HashMap::new(),
        walked: None,
    });
    inode_differences(
        reader,
        Some(&before),
        &after,
        &mut DifferenceWork::default(),
        |serial, old, new| match (old, new) {
            (Some(old), Some(new))
                if old.kind == InodeKind::Directory && new.kind == InodeKind::Directory =>
            {
                if old.content_root == new.content_root {
                    return Ok(());
                }
                edit.defer_names(serial, *old, serial, *new)
            }
            (_, Some(new)) if new.kind != InodeKind::Directory => edit.note(File {
                serial,
                was: serial,
                old: old.copied(),
                new: *new,
                replaced: false,
            }),
            _ => Ok(()),
        },
    )?;
    edit.settle()?;
    edit.replaced(&before, &after)?;
    edit.settle()?;
    let plan = edit.plan;
    build::finish(&mut objects, merged, after, plan, timing)
}

/// A file the merge may have changed.
pub(super) struct File {
    pub(super) serial: u64,
    /// The inode the Workspace showed: this one, or the one the name bound.
    pub(super) was: u64,
    pub(super) old: Option<InodeValue>,
    pub(super) new: InodeValue,
    /// True when another inode took the name.
    pub(super) replaced: bool,
}

/// The files of one merge still to decide, and what decides them.
pub(super) struct Files<'a> {
    input: &'a WorkspaceMergeTime<'a>,
    head: Option<TreeTable>,
    after: TreeTable,
    loaded: Option<LoadedRules>,
    noted: Vec<File>,
    /// Inodes noted so far whose content root is new.
    contents: usize,
    /// Inodes and replaced names compared so far.
    compared: usize,
    /// The base side's inodes, once a time went back.
    base: Option<TreeTable>,
    /// Paths of folders already named, at most [`FOLDERS`].
    folders: HashMap<u64, String>,
    /// Every derived file of the tree, once a file had no recorded name.
    walked: Option<HashSet<u64>>,
}

impl Files<'_> {
    /// Counts `contents` inodes of new content among `compared` files against
    /// the lane's bound.
    pub(super) fn count(&mut self, contents: usize, compared: usize) -> ContentResult<()> {
        self.contents += contents;
        self.compared += compared;
        let Some(limit) = self.input.lane else {
            return Ok(());
        };
        let most = limit.saturating_mul(TIMES_PER_BOUND);
        for (actual, limit) in [(self.contents, limit), (self.compared, most)] {
            if actual > limit {
                return Err(ContentError::BoundedCapacityExceeded {
                    what: "merge.bound",
                    limit: limit as u64,
                    actual: actual as u64,
                });
            }
        }
        Ok(())
    }

    /// For each file with the bytes shown, the time shown when the merge
    /// moved it back although the Workspace had given it: the base side's
    /// inode holds another time.
    fn floors(
        &mut self,
        edit: &Edit<'_, '_, '_, '_>,
        same: &[File],
    ) -> ContentResult<HashMap<usize, (i64, u32)>> {
        let time = |value: &InodeValue| -> ContentResult<(i64, u32)> {
            let found = edit.metadata(value)?;
            Ok((found.mtime_seconds, found.mtime_nanoseconds))
        };
        let mut back = Vec::new();
        for (index, file) in same.iter().enumerate() {
            if let Some(old) = &file.old {
                let shown = time(old)?;
                if shown > time(&file.new)? {
                    back.push((index, file.was, shown));
                }
            }
        }
        if back.is_empty() {
            return Ok(HashMap::new());
        }
        let base = match self.base.take() {
            Some(base) => base,
            None => TreeTable::open(edit.reader, self.input.base)?,
        };
        let serials: Vec<u64> = back.iter().map(|(_, was, _)| *was).collect();
        let held = base.values(edit.reader, &serials)?;
        self.base = Some(base);
        let mut floors = HashMap::new();
        for ((index, _, shown), held) in back.into_iter().zip(held) {
            if held.map(|held| time(&held)).transpose()? != Some(shown) {
                floors.insert(index, shown);
            }
        }
        Ok(floors)
    }

    /// The files whose every name `/.lww` matches, by serial. The rules are
    /// read, and the files named, only once a merge changed a file.
    fn derived(
        &mut self,
        reader: &dyn AuthenticatedObjects,
        changed: &[File],
        timing: &TimingScope<'_, Active>,
    ) -> ContentResult<HashSet<u64>> {
        if changed.is_empty() {
            return Ok(HashSet::new());
        }
        if self.input.rules.is_none() && self.loaded.is_none() {
            self.loaded = Some(LoadedRules::read(reader, self.input.merged, timing)?);
        }
        let Some(rules) = self.input.rules.or(self.loaded.as_ref()) else {
            return Ok(HashSet::new());
        };
        let rules = rules.rules();
        if rules.is_empty() {
            return Ok(HashSet::new());
        }
        let after = &self.after;
        let (mut derived, unnamed) = match self.input.hints {
            Some(hints) => named_derived(
                reader,
                hints,
                after,
                changed
                    .iter()
                    .map(|file| (file.serial, file.new.namespace_ref_count)),
                &mut self.folders,
                rules,
            )?,
            None => (
                HashSet::new(),
                changed.iter().map(|file| file.serial).collect(),
            ),
        };
        // Naming the others lists the whole tree. Under the lane they are
        // taken as sources instead, as a file no rule matches is.
        if !unnamed.is_empty() && self.input.lane.is_none() {
            if self.walked.is_none() {
                self.walked = Some(collect_derived_serials(
                    reader,
                    after,
                    after,
                    Some(rules),
                    |_| true,
                )?);
            }
            if let Some(walked) = &self.walked {
                derived.extend(unnamed.iter().filter(|serial| walked.contains(serial)));
            }
        }
        Ok(derived)
    }
}

/// Derived serials and those still unnamed in one window of (serial, link count).
/// Both stamps require every live name of a hard link to match.
pub(super) fn named_derived(
    reader: &dyn AuthenticatedObjects,
    hints: &dyn BindingHints,
    tree: &TreeTable,
    changed: impl Iterator<Item = (u64, u64)>,
    folders: &mut HashMap<u64, String>,
    rules: &super::Rules,
) -> ContentResult<(HashSet<u64>, Vec<u64>)> {
    let files: BTreeMap<_, _> = changed.map(|(id, links)| (id, links.max(1))).collect();
    let files: Vec<_> = files.into_iter().collect();
    let names = name_files(reader, hints, tree, &files, folders)?;
    let mut derived: HashSet<u64> = names.iter().map(|(serial, _)| *serial).collect();
    let unnamed = files
        .into_iter()
        .map(|(id, _)| id)
        .filter(|id| !derived.contains(id))
        .collect();
    for (serial, path) in names {
        if rules.matching(&path).is_none() {
            derived.remove(&serial);
        }
    }
    Ok((derived, unnamed))
}

/// Every path in `tree` of each of the `changed` files that recorded bindings
/// name completely, each binding checked against the tree: one lookup of them
/// for the files and one per folder level not named before.
fn name_files(
    reader: &dyn AuthenticatedObjects,
    hints: &dyn BindingHints,
    tree: &TreeTable,
    changed: &[(u64, u64)],
    folders: &mut HashMap<u64, String>,
) -> ContentResult<Vec<(u64, String)>> {
    if folders.len() >= FOLDERS {
        folders.clear();
    }
    folders.insert(tree.root_serial(), String::new());
    // The checked bindings of each child that has as many as its links.
    let checked = |children: &[(u64, u64)]| -> ContentResult<Vec<(u64, u64, PathName)>> {
        let serials: Vec<u64> = children.iter().map(|(serial, _)| *serial).collect();
        let mut recorded = hints.bindings_of_many(&serials)?;
        let mut pending = serials.into_iter().flat_map(|serial| {
            let mut bindings = recorded.remove(&serial).unwrap_or_default();
            bindings.sort_unstable();
            bindings.dedup();
            bindings.into_iter().map(move |binding| (serial, binding))
        });
        let mut out = Vec::with_capacity(children.len());
        let mut counts = HashMap::new();
        loop {
            let (ids, batch): (Vec<_>, Vec<_>) = pending.by_ref().take(WINDOW).unzip();
            if batch.is_empty() {
                break;
            }
            let found = tree.lookups(reader, &batch)?;
            for ((parent, name), (serial, bound)) in
                batch.into_iter().zip(ids.into_iter().zip(found))
            {
                if bound == Some(serial) {
                    out.push((serial, parent, name));
                    *counts.entry(serial).or_insert(0u64) += 1;
                }
            }
        }
        for (serial, links) in children {
            if counts.get(serial).copied().unwrap_or_default() < *links {
                counts.remove(serial);
            }
        }
        out.retain(|(serial, _, _)| counts.contains_key(serial));
        Ok(out)
    };
    let files = checked(changed)?;
    // Folders above them, a level at a time, until every parent is named.
    let mut levels: Vec<Vec<(u64, u64, PathName)>> = Vec::new();
    let mut above: BTreeSet<u64> = files.iter().map(|(_, parent, _)| *parent).collect();
    while levels.len() < DEPTH {
        above.retain(|folder| !folders.contains_key(folder));
        if above.is_empty() {
            break;
        }
        let asked: Vec<(u64, u64)> = above.iter().map(|folder| (*folder, 1)).collect();
        let level = checked(&asked)?;
        above = level.iter().map(|(_, parent, _)| *parent).collect();
        levels.push(level);
    }
    let path = |folders: &HashMap<u64, String>, parent: u64, name: &PathName| {
        let above = folders.get(&parent)?;
        Some(format!("{above}/{}", name.as_str()))
    };
    for (folder, parent, name) in levels.into_iter().rev().flatten() {
        if let Some(path) = path(folders, parent, &name) {
            folders.insert(folder, path);
        }
    }
    // A file with one name below a folder that has none is not named.
    let mut named = Vec::with_capacity(files.len());
    let mut lost = HashSet::new();
    for (serial, parent, name) in &files {
        match path(folders, *parent, name) {
            Some(path) => named.push((*serial, path)),
            None => {
                lost.insert(*serial);
            }
        }
    }
    named.retain(|(serial, _)| !lost.contains(serial));
    Ok(named)
}

impl Edit<'_, '_, '_, '_> {
    /// Takes one file to decide; a full window is decided at once, so the
    /// files held do not grow with the merge.
    pub(super) fn note(&mut self, file: File) -> ContentResult<()> {
        let Some(files) = &mut self.files else {
            return Err(ContentError::InvalidRecord("merge time files"));
        };
        // A replaced name was counted before its inodes were read.
        if !file.replaced {
            let known = file.old.map(|old| (old.kind, old.content_root));
            let new = known != Some((file.new.kind, file.new.content_root));
            files.count(usize::from(new), 1)?;
        }
        files.noted.push(file);
        if files.noted.len() < WINDOW {
            return Ok(());
        }
        self.settle()
    }

    fn settle(&mut self) -> ContentResult<()> {
        let Some(mut files) = self.files.take() else {
            return Ok(());
        };
        let settled = self.decide(&mut files);
        self.files = Some(files);
        settled
    }

    fn decide(&mut self, files: &mut Files<'_>) -> ContentResult<()> {
        let mut noted = std::mem::take(&mut files.noted);
        if let Some(head) = &files.head {
            let serials: Vec<u64> = noted.iter().map(|file| file.serial).collect();
            let mut held = head.values(self.reader, &serials)?.into_iter();
            noted.retain(|file| {
                !held.next().flatten().is_some_and(|held| {
                    held.kind == file.new.kind && held.content_root == file.new.content_root
                })
            });
        }
        let same = self.shown_bytes(&noted, files.input.lane.is_some())?;
        let (mut changed, mut kept) = (Vec::new(), Vec::new());
        for (file, same) in noted.into_iter().zip(same) {
            if same { &mut kept } else { &mut changed }.push(file);
        }
        let clock = files.input.time;
        let floors = files.floors(self, &kept)?;
        for (index, file) in kept.into_iter().enumerate() {
            let floor = floors.get(&index);
            let alone = file.replaced && file.new.namespace_ref_count == 1;
            if floor.is_none() && !alone {
                continue;
            }
            let time = |value: &InodeValue| -> ContentResult<(i64, u32)> {
                let found = self.metadata(value)?;
                Ok((found.mtime_seconds, found.mtime_nanoseconds))
            };
            let planned = self.plan.planned(file.serial)?;
            let mut value = planned.unwrap_or(file.new);
            // A new inode with the bytes its only name already had, as an
            // editor saves an unchanged file: no content changed, so the
            // stamp it got as a new inode is taken back.
            if alone && time(&value)? >= (clock.0.saturating_sub(1), 0) {
                value = file.new;
            }
            if let Some(floor) = floor {
                if time(&value)? < *floor {
                    value = with_time(self.reader, self.objects, value, *floor)?;
                }
            }
            if value != planned.unwrap_or(file.new) {
                self.plan.value(file.serial, value)?;
            }
        }
        let derived = files.derived(self.reader, &changed, self.timing)?;
        for file in changed {
            let own = self.metadata(&file.new)?;
            let own = (own.mtime_seconds, own.mtime_nanoseconds);
            let time = match (derived.contains(&file.serial), own >= clock) {
                (true, false) => continue,
                (true, true) => (clock.0.saturating_sub(1), 0),
                (false, false) => clock,
                (false, true) => (own.0.saturating_add(1), 0),
            };
            self.set_time(file.serial, file.new, time)?;
        }
        Ok(())
    }

    /// Whether each file holds the bytes shown before. In the lane no payload
    /// is read: another root is another content, which at worst stamps a file
    /// saved in another form.
    fn shown_bytes(&self, files: &[File], lane: bool) -> ContentResult<Vec<bool>> {
        if lane {
            let shown = |file: &File| Some((file.old?.kind, file.old?.content_root));
            let same = |file| shown(file) == Some((file.new.kind, file.new.content_root));
            return Ok(files.iter().map(same).collect());
        }
        let pairs: Vec<_> = files
            .iter()
            .filter_map(|file| Some((file.old?, file.new)))
            .collect();
        let mut same = same_contents(self.reader, &pairs, self.timing)?.into_iter();
        let same = |file: &File| file.old.is_some() && same.next() == Some(true);
        Ok(files.iter().map(same).collect())
    }
}

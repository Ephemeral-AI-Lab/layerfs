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

use super::branch_time::{collect_derived_serials, Edit};
use super::plan::{
    build,
    spill::{Resident, Spill},
};
use super::LoadedRules;
use crate::compare::{
    bytes::same_content, inode_differences, tree::TreeTable, BindingHints, DifferenceWork,
    MAXIMUM_TEXT_BYTES,
};
use crate::error::{ContentError, ContentResult};
use crate::file::mapping::FILE_STATE_CANONICAL_BYTES;
use crate::filesystem::construction::statistics::LENGTH_WINDOW;
use crate::filesystem::{FilesystemObjects, FilesystemRootId, PathName};
use crate::object::inode_leaf::{InodeKind, InodeValue};
use crate::object::{AuthenticatedObjects, FinalizedConsumer};
use crate::IndexedConstructionBacking;

/// Changed files decided together: two roots each make one length demand of
/// at most [`LENGTH_WINDOW`] roots.
const WINDOW: usize = LENGTH_WINDOW / 2;
/// Folder paths kept from one window to the next.
const FOLDERS: usize = 4096;
/// Folder levels beyond which files are not named from recorded bindings.
const DEPTH: usize = 4096;

/// One merge to stamp.
pub struct WorkspaceMergeTime<'a> {
    /// The root the Workspace showed.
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
    /// True in the publication lane: a file larger than the text bound is
    /// then compared by its root alone, and one with no recorded name is
    /// taken as a source.
    pub lane: bool,
}

/// Answers `merged` with the merge clock on every file whose content differs
/// from what the Workspace showed; `merged` itself when there is none.
/// Without `records` the working state stays in memory, for a caller that
/// bounds the merge.
pub fn stamp_workspace_merge(
    reader: &dyn AuthenticatedObjects,
    consumer: &mut dyn FinalizedConsumer,
    input: &WorkspaceMergeTime<'_>,
    records: Option<&mut dyn IndexedConstructionBacking>,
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
    let records: &mut dyn IndexedConstructionBacking = match records {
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
    /// What the Workspace showed: this inode, or the one the name bound.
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
    /// Paths of folders already named, at most [`FOLDERS`].
    folders: HashMap<u64, String>,
    /// Every derived file of the tree, once a file had no recorded name.
    walked: Option<HashSet<u64>>,
}

impl Files<'_> {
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
        let names = match self.input.hints {
            Some(hints) => name_files(reader, hints, after, changed, &mut self.folders)?,
            None => Vec::new(),
        };
        let mut derived: HashSet<u64> = names.iter().map(|(serial, _)| *serial).collect();
        let serials = changed.iter().map(|file| file.serial);
        let unnamed: Vec<u64> = serials.filter(|serial| !derived.contains(serial)).collect();
        for (serial, path) in &names {
            if rules.matching(path).is_none() {
                derived.remove(serial);
            }
        }
        // Naming the others lists the whole tree. Under the lane they are
        // taken as sources instead, as a file no rule matches is.
        if !unnamed.is_empty() && !self.input.lane {
            if self.walked.is_none() {
                self.walked = Some(collect_derived_serials(reader, after, after, Some(rules))?);
            }
            if let Some(walked) = &self.walked {
                derived.extend(unnamed.iter().filter(|serial| walked.contains(serial)));
            }
        }
        Ok(derived)
    }
}

/// Every path in `tree` of each of the `changed` files that recorded bindings
/// name completely, each binding checked against the tree: one lookup of them
/// for the files and one per folder level not named before.
fn name_files(
    reader: &dyn AuthenticatedObjects,
    hints: &dyn BindingHints,
    tree: &TreeTable,
    changed: &[File],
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
        let mut out = Vec::with_capacity(children.len());
        for (serial, links) in children {
            let bindings = recorded.remove(serial).unwrap_or_default();
            let bindings: BTreeSet<_> = bindings.into_iter().collect();
            let first = out.len();
            for (parent, name) in bindings {
                if tree.lookup(reader, parent, &name)? == Some(*serial) {
                    out.push((*serial, parent, name));
                }
            }
            if ((out.len() - first) as u64) < *links {
                out.truncate(first);
            }
        }
        Ok(out)
    };
    let files: BTreeMap<u64, u64> = changed
        .iter()
        .map(|file| (file.serial, file.new.namespace_ref_count.max(1)))
        .collect();
    let files = checked(&files.into_iter().collect::<Vec<_>>())?;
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
        let same = self.same_contents(&noted, files.input.lane)?;
        let mut changed = Vec::new();
        for (file, same) in noted.into_iter().zip(same) {
            if !same {
                changed.push(file);
            } else if file.replaced
                && file.new.namespace_ref_count == 1
                && self.plan.valued(file.serial)?
            {
                // A new inode with the bytes its only name already had, as
                // an editor saves an unchanged file: no content changed.
                self.plan.value(file.serial, file.new)?;
            }
        }
        let clock = files.input.time;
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

    /// Whether each file holds the bytes shown before. Two whole-file
    /// objects differ exactly when their roots do, so the Store's recorded
    /// lengths, asked once a window, leave only chunked files to compare.
    fn same_contents(&self, files: &[File], lane: bool) -> ContentResult<Vec<bool>> {
        let limit = if lane { MAXIMUM_TEXT_BYTES } else { u64::MAX };
        let rewritten = |file: &File| {
            file.old.filter(|old| {
                old.kind == InodeKind::RegularFile
                    && file.new.kind == InodeKind::RegularFile
                    && old.content_root != file.new.content_root
            })
        };
        let roots: Vec<_> = files
            .iter()
            .filter_map(|file| Some([rewritten(file)?.content_root, file.new.content_root]))
            .flatten()
            .collect();
        let lengths = match roots.is_empty() {
            true => None,
            false => self.reader.canonical_lengths(&roots)?,
        };
        let mut lengths = lengths.as_deref().map(|lengths| lengths.chunks(2));
        files
            .iter()
            .map(|file| {
                let Some(old) = file.old else {
                    return Ok(false);
                };
                let whole = rewritten(file).is_some()
                    && lengths
                        .as_mut()
                        .and_then(Iterator::next)
                        .is_some_and(|pair| !pair.contains(&FILE_STATE_CANONICAL_BYTES));
                if whole {
                    return Ok(false);
                }
                same_content(
                    self.reader,
                    &old,
                    &file.new,
                    limit,
                    self.timing.child("bytes"),
                )
            })
            .collect()
    }
}

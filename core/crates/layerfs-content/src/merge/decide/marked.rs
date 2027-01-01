//! The files a conflicted merge wrote marker blocks into, found again in a
//! later root.
//!
//! A conflict is reported at one path, but its file can sit elsewhere in the
//! merged root (the other side renamed a folder above it), have other hard
//! links, or be renamed before the next Commit. Its inode follows all of
//! these, and its name in its folder's inode follows a save over the file
//! after a folder was renamed. So both are kept beside the reported paths.

use std::collections::{BTreeMap, BTreeSet};

use layerfs_telemetry::timer::{Active, TimingScope};

use super::markers::Scan;
use crate::compare::memo::Memo;
use crate::compare::tree::{inode_changes, RootChanges};
use crate::compare::DifferenceWork;
use crate::error::ContentResult;
use crate::filesystem::name::path::PathName;
use crate::filesystem::tree::entries::{locate, TreeTable};
use crate::filesystem::FilesystemRootId;
use crate::merge::outcome::Conflict;
use crate::object::inode_leaf::{InodeKind, InodeValue};
use crate::object::{AuthenticatedObjects, ObjectId};

/// Folders listed to name a marked file that is at none of its known paths.
const LISTED_FOLDERS: usize = 4096;

/// The files of one merged root that hold the marker blocks its merge wrote.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct MarkedFiles {
    /// Their inode serials, ascending.
    pub serials: Vec<u64>,
    /// Names they have in the merged root, in path order: the path and its
    /// folder's serial. A hard link the comparison did not list is absent, and
    /// a file it stopped before can have the path it was shown at.
    pub names: Vec<(String, u64)>,
}

/// What a check found.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct MarkerCheck {
    /// Paths of files that still hold a complete marker block, in path order.
    pub marked: Vec<String>,
    /// The verdict of each file checked, by content root (sorted).
    pub verdicts: Vec<(ObjectId, bool)>,
    /// The files to look for next time: those given, and each marked one
    /// where it was found now, so that a file saved over or renamed since the
    /// merge is followed on from there.
    pub files: MarkedFiles,
}

fn split(path: &str) -> Option<(&str, &str)> {
    path.rsplit_once('/').filter(|(_, name)| !name.is_empty())
}

impl MarkedFiles {
    /// The files of `merged` whose content is one of the marked roots in
    /// `written` ([`super::super::MergeOutcome::verdicts`], sorted by root).
    /// `shown` is the root the merge changed and `changes` its comparison
    /// with `merged`, which names them; one it stopped before is named by its
    /// conflict's path, in the folder that has it or, when the merge renamed
    /// that, the folder it was shown in.
    pub fn find(
        reader: &dyn AuthenticatedObjects,
        shown: FilesystemRootId,
        merged: FilesystemRootId,
        written: &[(ObjectId, bool)],
        changes: &RootChanges,
        conflicts: &[Conflict],
    ) -> ContentResult<Self> {
        let mut found = Self::default();
        if !written.iter().any(|&(_, marked)| marked) {
            return Ok(found);
        }
        let pages = Memo::new(reader);
        let (before, after) = (
            TreeTable::open(&pages, shown)?,
            TreeTable::open(&pages, merged)?,
        );
        let mut work = DifferenceWork::default();
        inode_changes(&pages, &before, &after, &mut work, |serial, _, now| {
            let marked = now.is_some_and(|value| {
                value.kind == InodeKind::RegularFile
                    && written.binary_search(&(value.content_root, true)).is_ok()
            });
            if marked {
                found.serials.push(serial);
            }
            Ok(())
        })?;
        found.serials.sort_unstable();
        let is_marked = |serial: u64| found.serials.binary_search(&serial).is_ok();
        // Each path with whether the comparison already says a marked file is
        // there; a conflict's path it did not list is looked up.
        let mut paths: BTreeMap<&str, bool> = conflicts
            .iter()
            .map(|conflict| (conflict.path.as_str(), false))
            .collect();
        for change in &changes.entries {
            if change.right.is_some_and(|entry| is_marked(entry.serial)) {
                paths.insert(&change.path, true);
            }
        }
        // Names of one folder follow each other: its serial is looked up once.
        let mut folder: Option<(&str, Option<u64>)> = None;
        let mut names = Vec::new();
        for (path, listed) in paths {
            let Some((parent, name)) = split(path) else {
                continue;
            };
            let at = match folder {
                Some((known, at)) if known == parent => at,
                _ => after.at(&pages, parent)?,
            };
            folder = Some((parent, at));
            let name = PathName::new(name)?;
            let holds = |at: &u64| -> ContentResult<bool> {
                Ok(after.lookup(&pages, *at, &name)?.is_some_and(is_marked))
            };
            let mut named = match at {
                Some(at) if listed || holds(&at)? => Some(at),
                _ => None,
            };
            if named.is_none() && changes.truncated {
                named = match before.at(&pages, parent)? {
                    Some(at) if holds(&at)? => Some(at),
                    _ => None,
                };
            }
            names.extend(named.map(|at| (path.to_owned(), at)));
        }
        found.names = names;
        Ok(found)
    }

    /// Adds a marked file, and its name when that is known.
    fn add(&mut self, serial: u64, name: Option<(String, u64)>) {
        if let Err(at) = self.serials.binary_search(&serial) {
            self.serials.insert(at, serial);
        }
        if let Some(name) = name {
            if let Err(at) = self.names.binary_search(&name) {
                self.names.insert(at, name);
            }
        }
    }

    /// True when `serial` is a marked file and `path`, in the folder with
    /// this serial, one of the names.
    fn holds(&self, serial: u64, path: &str, folder: u64) -> bool {
        let named = |(name, at): &(String, u64)| (name.as_str(), *at).cmp(&(path, folder));
        self.serials.binary_search(&serial).is_ok() && self.names.binary_search_by(named).is_ok()
    }

    /// Checks `root` for files that still hold a complete marker block: those
    /// at the `conflicted` paths and at the names the merge gave its marked
    /// files, those files wherever `root` has them, and what was saved over
    /// them in a folder renamed since. Verdicts in `known` (sorted by root)
    /// are not read again. `merged` is the root the merge left: a file it
    /// already held as it is now, without marking it (text that shows a marker
    /// block), is refused at a known path, but not followed from there. Nor is
    /// any file when the merge marked none.
    ///
    /// A marked file at none of the known paths is named by listing folders,
    /// so only a refusal pays for it, and once: the next check knows the name.
    /// When that ends unnamed and no other path is marked, the `conflicted`
    /// paths stand for it: a block found is never answered with an empty list.
    pub fn check(
        self,
        reader: &dyn AuthenticatedObjects,
        merged: FilesystemRootId,
        root: FilesystemRootId,
        conflicted: &[String],
        known: &[(ObjectId, bool)],
        timing: &TimingScope<'_, Active>,
    ) -> ContentResult<MarkerCheck> {
        let scan = Scan::open(reader, root, known, timing)?;
        let mut out = MarkerCheck::default();
        let mut seen = BTreeSet::new();
        let mut found = Vec::new();
        let paths: BTreeSet<&str> = conflicted
            .iter()
            .chain(self.names.iter().map(|(path, _)| path))
            .map(String::as_str)
            .collect();
        for path in paths {
            let Some((parent, name)) = split(path) else {
                continue;
            };
            let Some(folder) = scan.tree.at(&scan.pages, parent)? else {
                continue;
            };
            let name = PathName::new(name)?;
            let Some(serial) = scan.tree.lookup(&scan.pages, folder, &name)? else {
                continue;
            };
            let Some(value) = scan.tree.value(&scan.pages, serial)? else {
                continue;
            };
            if let Some((content, marked)) = scan.file(&value)? {
                seen.insert(serial);
                out.verdicts.push((content, marked));
                if marked {
                    out.marked.push(path.to_owned());
                    if !self.holds(serial, path, folder) {
                        found.push((serial, Some((path.to_owned(), folder))));
                    }
                }
            }
        }

        let mut names = Vec::with_capacity(self.names.len());
        for (path, folder) in &self.names {
            if let Some((_, name)) = split(path) {
                names.push((*folder, PathName::new(name)?));
            }
        }
        let bound = scan.tree.lookups(&scan.pages, &names)?;
        let mut others = self.serials.clone();
        others.extend(bound.into_iter().flatten());
        others.retain(|serial| !seen.contains(serial));
        others.sort_unstable();
        others.dedup();
        let values = scan.tree.values(&scan.pages, &others)?;
        let mut unnamed = BTreeSet::new();
        for (serial, value) in others.into_iter().zip(values) {
            let Some(value) = value else { continue };
            if let Some((content, marked)) = scan.file(&value)? {
                out.verdicts.push((content, marked));
                if marked {
                    unnamed.insert(serial);
                }
            }
        }
        if !unnamed.is_empty() {
            let located = locate(&scan.pages, &scan.tree, &unnamed, LISTED_FOLDERS)?;
            for (serial, path) in located {
                out.marked.push(path.clone());
                let folder = match split(&path) {
                    Some((parent, _)) => scan.tree.at(&scan.pages, parent)?,
                    None => None,
                };
                found.push((serial, folder.map(|folder| (path, folder))));
            }
            found.extend(unnamed.into_iter().map(|serial| (serial, None)));
            if out.marked.is_empty() {
                out.marked.extend_from_slice(conflicted);
            }
            out.marked.sort_unstable();
        }
        out.verdicts.sort_unstable();
        out.verdicts.dedup();
        out.files = self;
        if !found.is_empty() && !out.files.serials.is_empty() {
            let merged = TreeTable::open(&scan.pages, merged)?;
            let serials: Vec<u64> = found.iter().map(|(serial, _)| *serial).collect();
            let before = merged.values(&scan.pages, &serials)?;
            let now = scan.tree.values(&scan.pages, &serials)?;
            let content = |value: Option<InodeValue>| value.map(|value| value.content_root);
            for ((serial, name), (before, now)) in
                found.into_iter().zip(before.into_iter().zip(now))
            {
                let ours = out.files.serials.binary_search(&serial).is_ok();
                if ours || content(before) != content(now) {
                    out.files.add(serial, name);
                }
            }
        }
        Ok(out)
    }
}

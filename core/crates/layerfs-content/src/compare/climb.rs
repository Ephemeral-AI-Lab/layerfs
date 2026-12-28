//! The recorded names of a difference checked together, both trees at once.
//!
//! [`super::Plan::together`] climbs from the changed inodes to the roots by the
//! names recorded for them, and checks every name in the tree it is used
//! for. Checked one at a time, every name goes down from the roots, and a few
//! hundred of them ask for the same few dozen pages thousands of times. Here
//! a level of the climb is one question of the hints, and its names go down
//! the trees together ([`bound_by`]).
use std::collections::{BTreeMap, HashMap, HashSet};

use super::changes::BindingHints;
use crate::error::ContentResult;
use crate::filesystem::limits::MAXIMUM_PAGE_BYTES;
use crate::filesystem::name::path::PathName;
use crate::filesystem::tree::directory::read::{lookup_directories, DirectoryReadWork};
use crate::filesystem::tree::entries::TreeTable;
use crate::filesystem::tree::inode::read::{lookup_tables, InodeReadWork};
use crate::filesystem::tree::pages::DirectoryRoot;
use crate::object::inode_leaf::InodeKind;
use crate::object::AuthenticatedObjects;

/// Per folder, the names marked in it, each with the inode it names.
pub(super) type Dirty = HashMap<u64, BTreeMap<PathName, u64>>;

/// Per tree, changed inodes and the names each must have there.
pub(super) type Frontiers = [Vec<(u64, u64)>; 2];

/// Marks the recorded names of the changed inodes, `frontiers` per tree with
/// the names each must have, and of the folders above them that either tree
/// binds, one level of folders at a time; `None` when an inode has fewer
/// recorded names in a tree than it must have there.
pub(super) fn together(
    reader: &dyn AuthenticatedObjects,
    hints: &dyn BindingHints,
    trees: [&TreeTable; 2],
    frontiers: Frontiers,
) -> ContentResult<Option<[Dirty; 2]>> {
    let mut climbs = frontiers.map(|next| Climb {
        next,
        marked: HashSet::new(),
        dirty: Dirty::new(),
        have: HashMap::new(),
    });
    loop {
        let levels = [0, 1].map(|side| climbs[side].level(trees[side].root_serial()));
        let mut children: Vec<u64> = levels.iter().flatten().map(|(child, _)| *child).collect();
        if children.is_empty() {
            return Ok(Some(climbs.map(|climb| climb.dirty)));
        }
        children.sort_unstable();
        children.dedup();
        let recorded = hints.bindings_of_many(&children)?;
        let mut names = Vec::new();
        for (side, level) in levels.iter().enumerate() {
            for (child, _) in level {
                for (parent, name) in recorded.get(child).into_iter().flatten() {
                    names.push(Recorded {
                        side,
                        parent: *parent,
                        name: name.clone(),
                        child: Some(*child),
                    });
                }
            }
        }
        drop(recorded);
        let found = check(reader, trees, &names)?;
        for (name, bound) in names.into_iter().zip(found) {
            if bound == name.child {
                climbs[name.side].mark(trees[name.side].root_serial(), name);
            }
        }
        if (climbs.iter().zip(&levels)).any(|(climb, level)| !climb.has(level)) {
            return Ok(None);
        }
    }
}

/// One tree's climb from its changed inodes to its root.
struct Climb {
    /// The inodes of the next level and the names each must have.
    next: Vec<(u64, u64)>,
    marked: HashSet<u64>,
    dirty: Dirty,
    /// Names found for each inode of this level.
    have: HashMap<u64, u64>,
}

impl Climb {
    /// The next level: its inodes not marked before, marked now.
    fn level(&mut self, root: u64) -> Vec<(u64, u64)> {
        self.have.clear();
        let mut level = std::mem::take(&mut self.next);
        level.retain(|(child, _)| *child != root && self.marked.insert(*child));
        level
    }

    /// Marks a name its tree binds as recorded, and the folder it is in.
    fn mark(&mut self, root: u64, name: Recorded) {
        let Some(child) = name.child else { return };
        *self.have.entry(child).or_default() += 1;
        let names = self.dirty.entry(name.parent).or_default();
        names.insert(name.name, child);
        if name.parent != root && !self.marked.contains(&name.parent) {
            self.next.push((name.parent, 1));
        }
    }

    /// Whether every inode of `level` has the names it must have.
    fn has(&self, level: &[(u64, u64)]) -> bool {
        let have = |child| self.have.get(child).copied().unwrap_or(0);
        level.iter().all(|(child, need)| have(child) >= *need)
    }
}

/// What each of `names` is bound to, [`CHECKED_NAMES`] at a time.
fn check(
    reader: &dyn AuthenticatedObjects,
    trees: [&TreeTable; 2],
    names: &[Recorded],
) -> ContentResult<Vec<Option<u64>>> {
    // By folder: its listings' pages lie together, and so do the inode pages
    // of neighbouring folders.
    let mut order: Vec<usize> = (0..names.len()).collect();
    order.sort_unstable_by_key(|at| (names[*at].parent, &names[*at].name, names[*at].side));
    let mut found = vec![None; names.len()];
    for wave in order.chunks(CHECKED_NAMES) {
        let asked: Vec<&Recorded> = wave.iter().map(|at| &names[*at]).collect();
        let bound = bound_by(reader, trees, &asked)?;
        for (at, bound) in wave.iter().zip(bound) {
            found[*at] = bound;
        }
    }
    Ok(found)
}

/// Recorded names checked together. Each reads at most one page of each
/// level of the inode table and then of its folder's listing, so a demand
/// names at most this many pages of at most
/// [`MAXIMUM_PAGE_BYTES`]: 8 MiB, let go before the next names.
const CHECKED_NAMES: usize = 1_024;
const _: () = assert!(CHECKED_NAMES * MAXIMUM_PAGE_BYTES <= 8 * 1024 * 1024);

/// One recorded name of the inode `child`, to look up in the tree of `side`.
pub(super) struct Recorded {
    pub(super) side: usize,
    pub(super) parent: u64,
    pub(super) name: PathName,
    pub(super) child: Option<u64>,
}

/// The inode each of `names` is bound to in its tree. The names go down
/// together, both trees at once: the folders' values in one descent of the
/// inode tables, then the names in one descent of the listings, one demand
/// for each level. Checked one at a time, every name goes down from the
/// roots, and a few hundred of them ask for the same few dozen pages
/// thousands of times.
pub(super) fn bound_by(
    reader: &dyn AuthenticatedObjects,
    trees: [&TreeTable; 2],
    names: &[&Recorded],
) -> ContentResult<Vec<Option<u64>>> {
    let mut folders: Vec<(usize, u64)> =
        names.iter().map(|name| (name.side, name.parent)).collect();
    folders.sort_unstable();
    folders.dedup();
    let demands: Vec<_> = (folders.iter())
        .map(|(side, folder)| (trees[*side].table, *folder))
        .collect();
    let values = lookup_tables(
        reader,
        &demands,
        CHECKED_NAMES,
        &mut InodeReadWork::default(),
    )?;
    let listing = |name: &Recorded| {
        let at = folders.binary_search(&(name.side, name.parent)).ok()?;
        let value = values[at].filter(|value| value.kind == InodeKind::Directory)?;
        Some(DirectoryRoot(value.content_root))
    };
    let (places, demands): (Vec<usize>, Vec<_>) = (names.iter().enumerate())
        .filter_map(|(at, name)| Some((at, (listing(name)?, name.name.clone()))))
        .unzip();
    let found = lookup_directories(reader, &demands, &mut DirectoryReadWork::default())?;
    let mut bound = vec![None; names.len()];
    for (at, serial) in places.into_iter().zip(found) {
        bound[at] = serial;
    }
    Ok(bound)
}

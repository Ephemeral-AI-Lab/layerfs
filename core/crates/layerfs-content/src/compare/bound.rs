//! Where one tree binds some of its inodes.
//!
//! A tree is stored by directory and does not say where an inode is bound.
//! [`checked_bindings`] takes bindings recorded elsewhere and keeps those the
//! tree holds. An inode with fewer of them than its reference count is left
//! over, so a stale or missing record never passes for the tree.
//! [`walked_bindings`] finds such bindings by reading the tree's directories,
//! a few or all of them if need be. An inode that either function answers has
//! every binding the tree holds of it in the answer.

use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

use super::memo::Memo;
use super::tree::{Held, DIRECTORY_WINDOW};
use crate::error::{ContentError, ContentResult};
use crate::filesystem::name::path::PathName;
use crate::filesystem::tree::directory::read::{
    lookup_directories, visit_ahead, DirectoryReadWork,
};
use crate::filesystem::tree::entries::{TreeTable, KIND_WINDOW};
use crate::filesystem::tree::pages::DirectoryRoot;
use crate::object::inode_leaf::InodeKind;
use crate::object::{AuthenticatedObjects, ObjectId};

/// Every binding one tree holds of some inodes, as `(parent, name)` in that
/// order; none for its root and for an inode it does not hold.
pub type Bindings = BTreeMap<u64, Vec<(u64, PathName)>>;

/// The inodes of `recorded` whose every binding in `tree` is recorded, each
/// with those bindings, and the inodes left over, each with the bindings that
/// the tree holds among those recorded. `recorded` names a binding once at
/// most. One inode wave and one wave per directory level, whatever the number
/// of inodes.
pub fn checked_bindings(
    reader: &dyn AuthenticatedObjects,
    tree: &TreeTable,
    recorded: Bindings,
) -> ContentResult<(Bindings, Bindings)> {
    let mut serials: Vec<u64> = recorded.keys().copied().collect();
    serials.extend(recorded.values().flatten().map(|(parent, _)| *parent));
    serials.sort_unstable();
    serials.dedup();
    let values = tree.values(reader, &serials)?;
    let value = |serial: u64| {
        serials
            .binary_search(&serial)
            .ok()
            .and_then(|at| values[at])
    };
    let (mut asked, mut demands) = (Vec::new(), Vec::new());
    let mut held = Bindings::new();
    for (child, bindings) in recorded {
        held.insert(child, Vec::new());
        for (parent, name) in bindings {
            if let Some(directory) = value(parent).filter(|v| v.kind == InodeKind::Directory) {
                asked.push((child, parent));
                demands.push((DirectoryRoot(directory.content_root), name));
            }
        }
    }
    let bound = lookup_directories(reader, &demands, &mut DirectoryReadWork::default())?;
    for (((child, parent), (_, name)), found) in asked.into_iter().zip(demands).zip(bound) {
        if found == Some(child) {
            held.entry(child).or_default().push((parent, name));
        }
    }
    let mut left = Bindings::new();
    held.retain(|&child, bindings| {
        bindings.sort_unstable();
        let links = value(child).map_or(0, |value| value.namespace_ref_count);
        let whole = bindings.len() as u64 == links;
        if !whole {
            left.insert(child, std::mem::take(bindings));
        }
        whole
    });
    Ok((held, left))
}

/// One directory the walk reached: its serial, and unless it is the root the
/// name that binds it and the directory that holds the name.
struct Reached {
    serial: u64,
    bound: Option<(PathName, Rc<Reached>)>,
}

/// A directory still to be read, from after a name when its first part was.
struct Waiting {
    directory: Rc<Reached>,
    content: ObjectId,
    after: Option<PathName>,
}

/// Names of one directory that a walk's limit counts as one more directory.
const COUNTED_NAMES: usize = 64;

/// Every binding `tree` holds of those of `wanted` that a walk of about
/// `directories` directories finds whole, and that of each directory above a
/// binding it found; and the rest of `wanted`, which is none without a limit
/// (`usize::MAX`). The directories are read from the root down, at most
/// [`DIRECTORY_WINDOW`] in one demand, until each wanted inode has as many
/// bindings as its reference count. Those reached last are read first, and a
/// large directory in parts, so what waits is a few thousand directories
/// for each level of the tree, however wide it is.
///
/// The limit bounds the pages read too, however large the directories are: the
/// walk goes through at most 64 names (`COUNTED_NAMES`) for each of
/// `directories`. It reads the pages of these names and of their inode records,
/// at most two first pages of directories for each of `directories`, and where
/// it leaves a directory early the rest of one demand, 31 pages. What it did
/// not come to counts as not found.
pub fn walked_bindings(
    reader: &dyn AuthenticatedObjects,
    tree: &TreeTable,
    wanted: &BTreeSet<u64>,
    directories: usize,
) -> ContentResult<(Bindings, BTreeSet<u64>)> {
    let reader = &Memo::new(reader);
    let mut found: Bindings = wanted.iter().map(|&serial| (serial, Vec::new())).collect();
    let serials: Vec<u64> = wanted.iter().copied().collect();
    let values = tree.values(reader, &serials)?;
    let mut links: BTreeMap<u64, u64> = (serials.into_iter().zip(values))
        .filter_map(|(serial, value)| Some((serial, value?.namespace_ref_count)))
        .collect();
    let mut left: u64 = links.values().sum();
    let mut names = directories.saturating_mul(COUNTED_NAMES);
    let root = tree
        .value(reader, tree.root_serial())?
        .ok_or(ContentError::InvalidRecord("root directory record"))?;
    let mut waiting = vec![Waiting {
        directory: Rc::new(Reached {
            serial: tree.root_serial(),
            bound: None,
        }),
        content: root.content_root,
        after: None,
    }];
    while left > 0 && names > 0 {
        let most = DIRECTORY_WINDOW.min(names.div_ceil(COUNTED_NAMES));
        let window = waiting.split_off(waiting.len().saturating_sub(most));
        if window.is_empty() {
            return Err(ContentError::InvalidRecord("inode reference count"));
        }
        let mut ids: Vec<ObjectId> = window.iter().map(|next| next.content).collect();
        ids.sort_unstable();
        ids.dedup();
        let held = Held::read(reader, &ids)?;
        let mut below = Vec::new();
        let mut children = Vec::new();
        for mut next in window {
            // Enough was reached, or the limit: the rest waits below it.
            if below.len() >= KIND_WINDOW || left == 0 || names == 0 {
                waiting.push(next);
                continue;
            }
            let after = next.after.take();
            let directory = &next.directory;
            let mut read = 0;
            visit_ahead(
                &held,
                DirectoryRoot(next.content),
                after.as_ref(),
                |name, child| {
                    if let Some(links) = links.get_mut(&child) {
                        let binding = (directory.serial, name.clone());
                        found.entry(child).or_default().push(binding);
                        name_above(&mut found, directory);
                        *links = links.saturating_sub(1);
                        left = left.saturating_sub(1);
                    }
                    children.push((name.clone(), child, Rc::clone(directory)));
                    read += 1;
                    if children.len() == KIND_WINDOW {
                        reached(reader, tree, &mut children, &mut below)?;
                    }
                    if below.len() >= KIND_WINDOW || read == names {
                        next.after = Some(name.clone());
                    }
                    Ok(next.after.is_none() && left > 0)
                },
            )?;
            names = names.saturating_sub(read.max(COUNTED_NAMES));
            if next.after.is_some() {
                waiting.push(next);
            }
        }
        if left > 0 && names > 0 {
            reached(reader, tree, &mut children, &mut below)?;
        }
        waiting.append(&mut below);
    }
    links.retain(|_, links| *links > 0);
    found.retain(|serial, _| !links.contains_key(serial));
    found
        .values_mut()
        .for_each(|bindings| bindings.sort_unstable());
    Ok((found, links.into_keys().collect()))
}

/// Moves the directories among `children` to `below`, in one inode wave.
fn reached(
    reader: &dyn AuthenticatedObjects,
    tree: &TreeTable,
    children: &mut Vec<(PathName, u64, Rc<Reached>)>,
    below: &mut Vec<Waiting>,
) -> ContentResult<()> {
    let serials: Vec<u64> = children.iter().map(|(_, child, _)| *child).collect();
    let values = tree.values(reader, &serials)?;
    for ((name, serial, parent), value) in children.drain(..).zip(values) {
        if let Some(value) = value.filter(|value| value.kind == InodeKind::Directory) {
            below.push(Waiting {
                directory: Rc::new(Reached {
                    serial,
                    bound: Some((name, parent)),
                }),
                content: value.content_root,
                after: None,
            });
        }
    }
    Ok(())
}

/// Adds the binding of `directory` and of each directory above it. One that
/// has its binding has those above it too.
fn name_above(found: &mut Bindings, directory: &Rc<Reached>) {
    let mut at = directory;
    while let Some((name, parent)) = &at.bound {
        let bindings = found.entry(at.serial).or_default();
        if bindings.is_empty() {
            bindings.push((parent.serial, name.clone()));
        }
        at = parent;
    }
}

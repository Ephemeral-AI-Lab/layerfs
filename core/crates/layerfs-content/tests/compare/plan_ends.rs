//! `Plan::together` answers as a check of one recorded name after another
//! does (layerfs-project#448): the same trees and names give a plan, or a
//! full walk where a name is not recorded. The names are checked together,
//! so a lost page and a missing name of one difference may be met in the
//! other order; a plan is only ever given when every name was checked. This
//! compares each answer with the check spelled out here, over trees with
//! lost pages and lost names.
use crate::support;

use layerfs_content::compare::{BindingHints, Memo, Plan};
use layerfs_content::filesystem::name::path::PathName;
use layerfs_content::filesystem::tree::entries::TreeTable;
use layerfs_content::filesystem::FilesystemResources;
use layerfs_content::{AuthenticatedObjects, ContentError, ContentResult, ObjectId};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use support::filesystem::{synthetic, TreeStore};
use support::topology::{update_resident, Rowset, Shape, ROOT};

struct Lossy {
    store: TreeStore,
    lost: RefCell<HashSet<ObjectId>>,
}
impl AuthenticatedObjects for Lossy {
    fn read_canonical_batch(&self, ids: &[ObjectId]) -> ContentResult<Vec<Vec<u8>>> {
        if ids.iter().any(|id| self.lost.borrow().contains(id)) {
            return Err(ContentError::MissingObject);
        }
        self.store.read_canonical_batch(ids)
    }
}

#[derive(Clone, Default)]
struct Hints(HashMap<u64, Vec<(u64, PathName)>>);
impl BindingHints for Hints {
    fn bindings_of(&self, child: u64) -> ContentResult<Vec<(u64, PathName)>> {
        Ok(self.0.get(&child).cloned().unwrap_or_default())
    }
}

struct Random(u64);
impl Random {
    fn below(&mut self, limit: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % limit as u64) as usize
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
enum Ends {
    Plan,
    FullWalk,
    Refused,
}

/// The check of one name after another: each tree up to its root, level by
/// level.
fn one_by_one(
    reader: &Lossy,
    hints: &Hints,
    trees: [&TreeTable; 2],
    changed: &[Vec<(u64, u64)>; 2],
) -> Ends {
    for (tree, changed) in trees.into_iter().zip(changed) {
        let mut marked = HashSet::new();
        let mut level = changed.clone();
        while !level.is_empty() {
            level.retain(|(child, _)| *child != tree.root_serial() && marked.insert(*child));
            let mut above = Vec::new();
            for (child, need) in level {
                let mut have = 0;
                for (parent, name) in hints.bindings_of(child).unwrap() {
                    match tree.lookup(reader, parent, &name) {
                        Err(_) => return Ends::Refused,
                        Ok(bound) if bound == Some(child) => {
                            have += 1;
                            if !marked.contains(&parent) {
                                above.push((parent, 1));
                            }
                        }
                        Ok(_) => {}
                    }
                }
                if have < need {
                    return Ends::FullWalk;
                }
            }
            level = above;
        }
    }
    Ends::Plan
}

#[test]
fn a_plan_answers_as_a_check_of_one_name_after_another() {
    let mut random = Random(0x4480_0448);
    let mut ends: HashMap<(Ends, bool), usize> = HashMap::new();
    for _ in 0..60 {
        // Folders two deep, every name its own, so every listing is an
        // object of its own; some files have two names.
        let mut shape = Shape::new();
        let mut hints = Hints::default();
        let (mut folders, mut files) = (vec![ROOT], Vec::new());
        for at in 0..60 {
            let parent = folders[random.below(folders.len())];
            let name = format!("n{at}");
            let serial = if random.below(3) == 0 {
                let folder = shape.dir(parent, &name);
                folders.push(folder);
                folder
            } else {
                let file = shape.file(parent, &name);
                files.push(file);
                file
            };
            let mut record = |parent: u64, name: &str| {
                let names = hints.0.entry(serial).or_default();
                names.push((parent, PathName::new(name).unwrap()));
            };
            record(parent, &name);
            if files.last() == Some(&serial) && random.below(4) == 0 {
                let (parent, name) = (folders[random.below(folders.len())], format!("m{at}"));
                shape.link(parent, &name, serial);
                record(parent, &name);
            }
        }
        let next = shape_next(&folders, &files);
        let old = shape.build();
        let mut rows = Rowset::new();
        for file in &files {
            if random.below(3) == 0 {
                let mut value = old.stored(*file);
                value.content_root = synthetic(&format!("changed {file}"));
                rows = rows.value(*file, value);
            }
        }
        // A new file changes its folder's listing on the right side only.
        for at in 0..random.below(4) {
            let parent = folders[random.below(folders.len())];
            let (serial, name) = (next + at as u64, format!("new{at}"));
            rows = rows
                .fresh(
                    serial,
                    layerfs_content::object::inode_leaf::InodeKind::RegularFile,
                )
                .bind(parent, &name, serial);
            let names = hints.0.entry(serial).or_default();
            names.push((parent, PathName::new(&name).unwrap()));
        }
        let (answer, emitted) = update_resident(&old, &rows, FilesystemResources::default());
        let mut store = old.store;
        store.absorb(&emitted);
        let reader = Lossy {
            store,
            lost: RefCell::default(),
        };
        let left = TreeTable::open(&reader, old.root).unwrap();
        let right = TreeTable::open(&reader, answer.unwrap().root).unwrap();
        let trees = [&left, &right];
        let mut changed = [Vec::new(), Vec::new()];
        let mut listings = Vec::new();
        for serial in ROOT..next + 4 {
            let values = trees.map(|tree| tree.value(&reader, serial).unwrap());
            for (side, value) in values.iter().enumerate() {
                let Some(value) = value else { continue };
                if values[0] != values[1] {
                    changed[side].push((serial, value.namespace_ref_count.max(1)));
                }
                if folders.contains(&serial) {
                    listings.push(value.content_root);
                }
            }
        }
        for _ in 0..50 {
            let mut hints = hints.clone();
            for _ in 0..random.below(3) {
                let child = [&files, &folders][random.below(2)];
                let child = child[random.below(child.len())];
                if let Some(names) = hints.0.get_mut(&child) {
                    if !names.is_empty() {
                        names.remove(random.below(names.len()));
                    }
                }
            }
            let mut lost = HashSet::new();
            for _ in 0..random.below(4) {
                lost.insert(listings[random.below(listings.len())]);
            }
            reader.lost.replace(lost.clone());
            let expected = one_by_one(&reader, &hints, trees, &changed);
            let made = match Plan::together(&Memo::new(&reader), &hints, &left, &right) {
                Ok(Some(_)) => Ends::Plan,
                Ok(None) => Ends::FullWalk,
                Err(_) => Ends::Refused,
            };
            if lost.is_empty() {
                assert_eq!(made, expected);
            }
            let planned = |ends: Ends| ends == Ends::Plan;
            assert_eq!(planned(made), planned(expected), "lost {}", lost.len());
            *ends.entry((made, lost.is_empty())).or_default() += 1;
        }
    }
    println!("PLAN_ENDS {ends:?}");
    for end in [Ends::Plan, Ends::FullWalk, Ends::Refused] {
        assert!(ends.get(&(end, false)).is_some_and(|n| *n > 100), "{end:?}");
    }
}

/// The first serial the shape has not used.
fn shape_next(folders: &[u64], files: &[u64]) -> u64 {
    folders.iter().chain(files).max().unwrap() + 1
}

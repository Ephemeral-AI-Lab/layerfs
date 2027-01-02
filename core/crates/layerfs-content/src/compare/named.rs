//! Names a merge's changed inodes from recorded bindings, top down.
//!
//! Each changed inode's recorded `(parent, name)` bindings are checked against
//! the tree and climbed to the root, so every path of every changed inode is
//! found with work that follows the changed inodes times their depth, not the
//! tree. An inode is named by the path a breadth-first walk from the root would
//! reach first: the fewest components, then name order component by component,
//! which is the order [`locate`](crate::filesystem::tree::entries::locate) lists in.
//!
//! The answer is complete only when every inode on the way has as many checked
//! bindings as its reference count. Otherwise, or past the depth and path
//! bounds, there is no answer and the caller names the inodes by the
//! breadth-first walk; a stale or absent hint never changes a name.

use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::rc::Rc;

use crate::compare::BindingHints;
use crate::error::ContentResult;
use crate::filesystem::name::path::PathName;
use crate::filesystem::tree::entries::TreeTable;
use crate::object::{AuthenticatedObjects, ObjectId};
use layerfs_telemetry::timer::TimingScope;

/// Components beyond which a climb gives up.
const DEPTH: usize = 4096;
/// Paths of one inode beyond which a climb gives up.
const PATHS: usize = 1024;

/// The folder and the name of each place that binds one inode.
type Bindings = Rc<[(u64, PathName)]>;

/// What naming from recorded bindings did, summed over its calls (#352).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct NamingWork {
    /// Inodes asked for.
    pub inodes: u64,
    /// Distinct inodes climbed: those asked for and their ancestors.
    pub climbed: u64,
    /// Recorded-binding reads, one per inode climbed.
    pub bindings: u64,
    /// Object read demands the climbs made of the reader.
    pub reads: u64,
}

impl NamingWork {
    /// Adds `other` to these totals.
    pub fn add(&mut self, other: &Self) {
        self.inodes += other.inodes;
        self.climbed += other.climbed;
        self.bindings += other.bindings;
        self.reads += other.reads;
    }
}

/// Counts the object read demands a climb makes; the bytes are the reader's.
struct Counted<'r> {
    inner: &'r dyn AuthenticatedObjects,
    reads: Cell<u64>,
}

impl AuthenticatedObjects for Counted<'_> {
    fn read_canonical_batch(&self, ids: &[ObjectId]) -> ContentResult<Vec<Vec<u8>>> {
        self.reads.set(self.reads.get() + 1);
        self.inner.read_canonical_batch(ids)
    }
    fn read_canonical_batch_scoped(
        &self,
        ids: &[ObjectId],
        scope: TimingScope<'_>,
    ) -> ContentResult<Vec<Vec<u8>>> {
        self.reads.set(self.reads.get() + 1);
        self.inner.read_canonical_batch_scoped(ids, scope)
    }
}

/// Climbs one tree's recorded bindings; each inode's are checked once.
struct Climb<'r> {
    reader: &'r dyn AuthenticatedObjects,
    hints: &'r dyn BindingHints,
    tree: &'r TreeTable,
    /// The checked `(parent, name)` bindings of each inode met.
    known: HashMap<u64, Bindings>,
    climbed: u64,
    bindings: u64,
}

impl Climb<'_> {
    /// The components of the path of `serial` that a breadth-first walk
    /// reaches first, or `None` when its bindings, or a folder's above it, are
    /// not all recorded, or past the bounds.
    fn path(&mut self, serial: u64) -> ContentResult<Option<Vec<PathName>>> {
        if serial == self.tree.root_serial() {
            return Ok(Some(Vec::new()));
        }
        let Some(bindings) = self.bindings_of(serial)? else {
            return Ok(None);
        };
        if bindings.len() > PATHS {
            return Ok(None);
        }
        let mut best: Option<Vec<PathName>> = None;
        for (parent, name) in bindings.iter() {
            let Some(mut path) = self.folder(*parent)? else {
                return Ok(None);
            };
            path.push(name.clone());
            let earlier = best.as_ref().is_none_or(|best| {
                path.len() < best.len() || (path.len() == best.len() && path < *best)
            });
            if earlier {
                best = Some(path);
            }
        }
        Ok(best)
    }

    /// Every path of `serial`, in breadth-first order (fewest components, then
    /// name order component by component), or `None` when its bindings, or a
    /// folder's above it, are not all recorded, or past the bounds.
    fn paths(&mut self, serial: u64) -> ContentResult<Option<Vec<Vec<PathName>>>> {
        if serial == self.tree.root_serial() {
            return Ok(Some(vec![Vec::new()]));
        }
        let Some(bindings) = self.bindings_of(serial)? else {
            return Ok(None);
        };
        if bindings.len() > PATHS {
            return Ok(None);
        }
        let mut paths = Vec::with_capacity(bindings.len());
        for (parent, name) in bindings.iter() {
            let Some(mut path) = self.folder(*parent)? else {
                return Ok(None);
            };
            path.push(name.clone());
            paths.push(path);
        }
        paths.sort_by(|a, b| (a.len(), a).cmp(&(b.len(), b)));
        Ok(Some(paths))
    }

    /// The components of the only path of a folder. Each folder met keeps its
    /// parent and name, not its path, and the way up is a loop: a tree can be
    /// deeper than a thread's stack allows (#1691).
    fn folder(&mut self, folder: u64) -> ContentResult<Option<Vec<PathName>>> {
        let (mut names, mut at) = (Vec::new(), folder);
        while at != self.tree.root_serial() {
            if names.len() + 1 == DEPTH {
                return Ok(None);
            }
            let Some(bindings) = self.bindings_of(at)? else {
                return Ok(None);
            };
            let [(parent, name)] = &bindings[..] else {
                return Ok(None);
            };
            names.push(name.clone());
            at = *parent;
        }
        names.reverse();
        Ok(Some(names))
    }

    /// The recorded bindings of `serial` this tree holds, or `None` when some
    /// of its bindings are not recorded.
    fn bindings_of(&mut self, serial: u64) -> ContentResult<Option<Bindings>> {
        if let Some(known) = self.known.get(&serial) {
            return Ok(Some(known.clone()));
        }
        self.climbed += 1;
        let Some(value) = self.tree.value(self.reader, serial)? else {
            return Ok(None);
        };
        let mut checked = BTreeSet::new();
        self.bindings += 1;
        for (parent, name) in self.hints.bindings_of(serial)? {
            if self.tree.lookup(self.reader, parent, &name)? == Some(serial) {
                checked.insert((parent, name));
            }
        }
        if (checked.len() as u64) < value.namespace_ref_count.max(1) {
            return Ok(None);
        }
        let checked: Bindings = checked.into_iter().collect();
        self.known.insert(serial, checked.clone());
        Ok(Some(checked))
    }
}

/// The path [`locate`](crate::filesystem::tree::entries::locate) would give each wanted
/// inode in `tree`, found from `hints` with work that follows the wanted
/// inodes times their depth; `None` when one of them cannot be named
/// completely from `hints` (the caller then uses `locate`). `work` gains what
/// this call did, whether or not it answers.
pub fn name_from_hints(
    reader: &dyn AuthenticatedObjects,
    hints: &dyn BindingHints,
    tree: &TreeTable,
    wanted: &BTreeSet<u64>,
    work: &mut NamingWork,
) -> ContentResult<Option<BTreeMap<u64, String>>> {
    let counted = Counted {
        inner: reader,
        reads: Cell::new(0),
    };
    let mut climb = Climb {
        reader: &counted,
        hints,
        tree,
        known: HashMap::new(),
        climbed: 0,
        bindings: 0,
    };
    let named = name_all(&mut climb, wanted);
    work.add(&NamingWork {
        inodes: wanted.len() as u64,
        climbed: climb.climbed,
        bindings: climb.bindings,
        reads: counted.reads.get(),
    });
    named
}

/// Every path [`locate_all`](crate::filesystem::tree::entries::locate_all)
/// would give `serial` in `tree`, in breadth-first order, found from `hints`;
/// `None` when the inode cannot be named completely from `hints`.
pub fn paths_from_hints(
    reader: &dyn AuthenticatedObjects,
    hints: &dyn BindingHints,
    tree: &TreeTable,
    serial: u64,
    work: &mut NamingWork,
) -> ContentResult<Option<Vec<String>>> {
    let counted = Counted {
        inner: reader,
        reads: Cell::new(0),
    };
    let mut climb = Climb {
        reader: &counted,
        hints,
        tree,
        known: HashMap::new(),
        climbed: 0,
        bindings: 0,
    };
    let named = climb
        .paths(serial)
        .map(|paths| paths.map(|paths| paths.iter().map(|parts| format_path(parts)).collect()));
    work.add(&NamingWork {
        inodes: 1,
        climbed: climb.climbed,
        bindings: climb.bindings,
        reads: counted.reads.get(),
    });
    named
}

fn format_path(parts: &[PathName]) -> String {
    if parts.is_empty() {
        return "/".to_owned();
    }
    parts.iter().fold(String::new(), |mut path, name| {
        path.push('/');
        path.push_str(name.as_str());
        path
    })
}

fn name_all(
    climb: &mut Climb<'_>,
    wanted: &BTreeSet<u64>,
) -> ContentResult<Option<BTreeMap<u64, String>>> {
    let mut named = BTreeMap::new();
    for serial in wanted {
        let Some(first) = climb.path(*serial)? else {
            return Ok(None);
        };
        named.insert(*serial, format_path(&first));
    }
    Ok(Some(named))
}

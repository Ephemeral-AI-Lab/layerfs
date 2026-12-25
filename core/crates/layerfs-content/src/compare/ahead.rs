//! The pages a planned walk reads next, read together.
//!
//! A planned walk reads folder by folder: for each window of names the pages
//! of the folder's two listings, then the inode pages of what they name. A
//! page of a hundred rows in a hundred folders is a few hundred such demands,
//! each a round trip to a Store on PostgreSQL. The plan already holds the
//! names and inodes the walk comes to, so the walk's next windows are taken
//! from it ([`windows`]), and their pages are read level by level together
//! ([`read`]) into the caller's memo. The walk then reads them there, with
//! every check it makes without this.
//!
//! What the plan does not hold is read where the walk reaches it: a name that
//! moved without a change to its inode, and a folder that is not the same
//! inode on both sides.
use std::collections::VecDeque;

use super::changes::{DirtyNames, Plan};
use super::climb::{bound_by, Recorded};
use super::pages::READ_AHEAD_PAGES;
use super::tree::{join, TreeTable};
use crate::error::ContentResult;
use crate::filesystem::name::path::PathName;
use crate::filesystem::tree::inode::read::{lookup_tables, InodeReadWork};
use crate::object::{AuthenticatedObjects, ObjectId};

/// A reader for demands made ahead of their need: it asks for each object's
/// own result, so an object that fails is not the caller's failure, and is
/// read again where it is needed.
pub(super) struct Apart<'a>(pub(super) &'a dyn AuthenticatedObjects);

impl AuthenticatedObjects for Apart<'_> {
    fn read_canonical_batch(&self, ids: &[ObjectId]) -> ContentResult<Vec<Vec<u8>>> {
        self.0.read_canonical_each(ids)?.into_iter().collect()
    }
}

/// What `inner` adds to `outer` when it is that path or lies below it.
pub fn below<'p>(outer: &str, inner: &'p str) -> Option<&'p str> {
    let rest = inner.strip_prefix(outer.trim_end_matches('/'))?;
    match rest.strip_prefix('/') {
        Some(rest) => Some(rest),
        None => rest.is_empty().then_some(rest),
    }
}

/// The part of a comparison a caller lists: after `resume`, in `scope`.
#[derive(Clone, Copy)]
pub(super) struct Bounds<'a> {
    pub(super) resume: Option<&'a str>,
    pub(super) scope: Option<&'a str>,
}

impl Bounds<'_> {
    /// Whether the folder at `path` is entered.
    fn enters(&self, path: &str) -> bool {
        (self.scope).is_none_or(|scope| below(scope, path).or(below(path, scope)).is_some())
    }

    /// The first name visited in the folder at `path`, on the way to where
    /// the page resumes.
    fn from(&self, path: &str) -> Option<PathName> {
        let name = below(path, self.resume?)?.split('/').next()?;
        PathName::new(name).ok()
    }
}

/// A folder the walk is in, or will be: its marked names not visited yet, and
/// of those visited the folders not entered yet.
pub(super) struct Folder<'a> {
    pub(super) path: String,
    pub(super) serial: u64,
    pub(super) dirty: [Option<DirtyNames<'a>>; 2],
    pub(super) children: VecDeque<(PathName, u64)>,
}

impl Folder<'_> {
    /// The key of the folder's next window: itself and the next name.
    pub(super) fn next(mut self) -> Option<(u64, PathName)> {
        let (name, _) = self.take()?;
        Some((self.serial, name))
    }

    /// The next name and the inode each side's plan has for it.
    fn take(&mut self) -> Option<(PathName, [Option<u64>; 2])> {
        let names = self.dirty.iter_mut().flatten();
        let name = names
            .filter_map(|dirty| Some(dirty.peek()?.0))
            .min()?
            .clone();
        let serials = self.dirty.each_mut().map(|dirty| {
            let (_, serial) = dirty.as_mut()?.next_if(|(next, _)| **next == name)?;
            Some(*serial)
        });
        Some((name, serials))
    }
}

/// Names of one folder that the walk reads together.
pub(super) struct Window {
    folder: u64,
    names: Vec<(PathName, [Option<u64>; 2])>,
}

impl Window {
    /// The folder and the window's first name.
    pub(super) fn key(&self) -> Option<(u64, PathName)> {
        Some((self.folder, self.names.first()?.0.clone()))
    }
}

/// The next windows of the walk that is in `folders`, the deepest last, until
/// they hold `limit` names. A window is of one folder, of at most `limit`
/// names and `bytes` of them, as the walk reads it.
pub(super) fn windows<'a>(
    plan: &'a Plan,
    mut folders: Vec<Folder<'a>>,
    bounds: Bounds<'_>,
    limit: usize,
    bytes: usize,
) -> Vec<Window> {
    let (mut windows, mut taken) = (Vec::new(), 0);
    while taken < limit {
        let Some(folder) = folders.last_mut() else {
            break;
        };
        if let Some((name, serial)) = folder.children.pop_front() {
            let path = join(&folder.path, &name);
            if bounds.enters(&path) {
                let dirty = plan.names(serial, bounds.from(&path).as_ref());
                folders.push(Folder {
                    path,
                    serial,
                    dirty,
                    children: VecDeque::new(),
                });
            }
            continue;
        }
        let (mut names, mut room) = (Vec::new(), bytes);
        while names.len() < limit {
            let Some((name, serials)) = folder.take() else {
                break;
            };
            if let [Some(left), Some(right)] = serials {
                if left == right {
                    folder.children.push_back((name.clone(), left));
                }
            }
            room = room.saturating_sub(name.as_bytes().len() + 2 * std::mem::size_of::<u64>());
            names.push((name, serials));
            if room == 0 {
                break;
            }
        }
        if names.is_empty() {
            folders.pop();
            continue;
        }
        taken += names.len();
        windows.push(Window {
            folder: folder.serial,
            names,
        });
    }
    windows
}

/// Reads the pages the walk needs for `windows`: the inode pages of their
/// folders and of what their names are bound to, both trees in one descent,
/// then the pages of the names in the folders' listings.
pub(super) fn read(
    reader: &dyn AuthenticatedObjects,
    trees: [&TreeTable; 2],
    windows: &[Window],
) -> ContentResult<()> {
    let (mut names, mut demands) = (Vec::new(), Vec::new());
    for window in windows {
        for (side, tree) in trees.iter().enumerate() {
            demands.push((tree.table, window.folder));
            for (name, serials) in &window.names {
                demands.extend(serials[side].map(|serial| (tree.table, serial)));
                names.push(Recorded {
                    side,
                    parent: window.folder,
                    name: name.clone(),
                    child: serials[side],
                });
            }
        }
    }
    lookup_tables(
        reader,
        &demands,
        READ_AHEAD_PAGES,
        &mut InodeReadWork::default(),
    )?;
    bound_by(reader, trees, &names.iter().collect::<Vec<_>>())?;
    Ok(())
}

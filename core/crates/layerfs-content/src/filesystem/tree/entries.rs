//! Read entries and paths from a saved filesystem tree.
use std::collections::{BTreeMap, BTreeSet, VecDeque};

use crate::error::{ContentError, ContentResult};
use crate::filesystem::name::path::PathName;
use crate::filesystem::root::{FilesystemRoot, FilesystemRootId};
use crate::filesystem::tree::directory::read::{lookup_indexed, visit_after, DirectoryReadWork};
use crate::filesystem::tree::inode::read::{lookup_many, visit_many, InodeReadWork, InodeTable};
use crate::filesystem::tree::pages::DirectoryRoot;
use crate::object::inode_leaf::{InodeKind, InodeValue};
use crate::object::{AuthenticatedObjects, ObjectId};

/// Names one listing request returns.
const LISTING_WINDOW: usize = 256;
/// At most sixteen name windows (4,096 names) share one batched child-kind lookup.
pub(crate) const KIND_WINDOW: usize = LISTING_WINDOW * 16;

/// One checked root's inode table, decoded once.
#[derive(Clone, Copy, Debug)]
pub struct TreeTable {
    /// The decoded root.
    pub root: FilesystemRoot,
    /// Its inode table.
    pub table: InodeTable,
}

impl TreeTable {
    /// Decodes one filesystem root.
    pub fn open(reader: &dyn AuthenticatedObjects, root: FilesystemRootId) -> ContentResult<Self> {
        Ok(Self::from_root(FilesystemRoot::decode(
            &reader.read_canonical(root.0)?,
        )?))
    }

    /// The table of a root already decoded.
    pub fn from_root(root: FilesystemRoot) -> Self {
        Self {
            root,
            table: InodeTable {
                root: root.inode_table(),
                root_serial: root.root_inode().serial(),
            },
        }
    }

    /// Serial of the root directory.
    pub fn root_serial(&self) -> u64 {
        self.table.root_serial
    }

    /// Values of many serials in demand order.
    pub fn values(
        &self,
        reader: &dyn AuthenticatedObjects,
        serials: &[u64],
    ) -> ContentResult<Vec<Option<InodeValue>>> {
        lookup_many(reader, self.table, serials, &mut InodeReadWork::default())
    }

    /// One serial's value.
    pub fn value(
        &self,
        reader: &dyn AuthenticatedObjects,
        serial: u64,
    ) -> ContentResult<Option<InodeValue>> {
        let mut found = None;
        visit_many(
            reader,
            self.table,
            &[serial],
            1,
            &mut InodeReadWork::default(),
            |_, value| found = Some(*value),
        )?;
        Ok(found)
    }

    /// The binding of one name in one directory serial of this tree.
    pub fn lookup(
        &self,
        reader: &dyn AuthenticatedObjects,
        directory: u64,
        name: &PathName,
    ) -> ContentResult<Option<u64>> {
        match self.value(reader, directory)? {
            Some(value) if value.kind == InodeKind::Directory => {
                crate::filesystem::tree::directory::read::lookup(
                    reader,
                    DirectoryRoot(value.content_root),
                    name,
                )
            }
            _ => Ok(None),
        }
    }

    /// The serial at `path`, `/` for the root; `None` when it is absent.
    pub fn at(&self, reader: &dyn AuthenticatedObjects, path: &str) -> ContentResult<Option<u64>> {
        let mut serial = self.root_serial();
        for name in path.split('/').filter(|name| !name.is_empty()) {
            match self.lookup(reader, serial, &PathName::new(name)?)? {
                Some(child) => serial = child,
                None => return Ok(None),
            }
        }
        Ok(Some(serial))
    }

    /// The bindings of many names, each in its own directory serial, in
    /// demand order: one inode wave, then one wave per directory level.
    pub fn lookups(
        &self,
        reader: &dyn AuthenticatedObjects,
        names: &[(u64, PathName)],
    ) -> ContentResult<Vec<Option<u64>>> {
        let mut parents: Vec<u64> = names.iter().map(|(parent, _)| *parent).collect();
        parents.sort_unstable();
        parents.dedup();
        let values = self.values(reader, &parents)?;
        let roots = names.iter().map(move |(parent, _)| {
            let value = values[parents.binary_search(parent).ok()?]?;
            (value.kind == InodeKind::Directory).then_some(DirectoryRoot(value.content_root))
        });
        lookup_indexed(
            reader,
            roots,
            |i| &names[i].1,
            &mut DirectoryReadWork::default(),
        )
    }
}

/// Lists one directory's bindings, all windows, in name order.
pub fn list_directory(
    reader: &dyn AuthenticatedObjects,
    directory: ObjectId,
    mut each: impl FnMut(&PathName, u64) -> ContentResult<bool>,
) -> ContentResult<()> {
    list_windows(reader, directory, &mut |rows| {
        let (last, value) = rows.pop().expect("nonempty listing window");
        for (key, serial) in rows.drain(..) {
            if !each(&key, serial)? {
                return Ok(None);
            }
        }
        Ok(each(&last, value)?.then_some(last))
    })
}

// Consume the names as they are visited. Only the continuation survives.
type ListingWindow<'a> =
    dyn FnMut(&mut Vec<(PathName, u64)>) -> ContentResult<Option<PathName>> + 'a;

// Share the traversal across callers. Dispatch once per window, after
// probing the next row, as paged listing does before returning a page.
fn list_windows(
    reader: &dyn AuthenticatedObjects,
    directory: ObjectId,
    send: &mut ListingWindow<'_>,
) -> ContentResult<()> {
    let mut window: Vec<(PathName, u64)> = Vec::new();
    let mut resume: Option<PathName> = None;
    loop {
        let start = resume.take();
        let mut overlap = false;
        let mut after = None;
        visit_after(
            reader,
            DirectoryRoot(directory),
            start.as_ref().map(PathName::as_bytes),
            &mut DirectoryReadWork::default(),
            |name, serial, first| {
                // Leaves are sorted internally. Only a cross-leaf overlap
                // can make a fresh seek differ from continuing the scan.
                if first && window.last().is_some_and(|(key, _)| name <= key) {
                    overlap = true;
                }
                if overlap && after.as_ref().is_some_and(|key| name <= key) {
                    return Ok(true);
                }
                if window.len() == LISTING_WINDOW {
                    after = send(&mut window)?;
                    if after.is_none() {
                        return Ok(false);
                    }
                    if overlap {
                        resume = after.take();
                        return Ok(false);
                    }
                }
                window.push((name.clone(), serial));
                Ok(true)
            },
        )?;
        if resume.is_none() {
            break;
        }
    }
    if !window.is_empty() {
        send(&mut window)?;
    }
    Ok(())
}

/// Joins a parent path and one name; the root is "/".
pub fn join(parent: &str, name: &PathName) -> String {
    if parent == "/" {
        format!("/{}", name.as_str())
    } else {
        format!("{parent}/{}", name.as_str())
    }
}

/// Paths of the wanted serials, breadth first from the root, first path only.
///
/// The walk ends when every wanted serial is named or `limit` directories have
/// been listed; an unnamed serial is then simply absent from the answer.
pub fn locate(
    reader: &dyn AuthenticatedObjects,
    tree: &TreeTable,
    wanted: &BTreeSet<u64>,
    limit: usize,
) -> ContentResult<BTreeMap<u64, String>> {
    let mut found = BTreeMap::new();
    if wanted.contains(&tree.root_serial()) {
        found.insert(tree.root_serial(), "/".to_owned());
    }
    let mut queue = VecDeque::from([(tree.root_serial(), "/".to_owned())]);
    let mut listed = 0usize;
    while let Some((directory, path)) = queue.pop_front() {
        if found.len() == wanted.len() || listed >= limit {
            break;
        }
        listed += 1;
        let Some(value) = tree.value(reader, directory)? else {
            continue;
        };
        let remaining = limit - listed;
        let mut children = Vec::new();
        let classify = |children: &mut Vec<(PathName, u64)>,
                        queue: &mut VecDeque<(u64, String)>|
         -> ContentResult<()> {
            if children.is_empty() || queue.len() == remaining {
                return Ok(());
            }
            let serials: Vec<_> = children.iter().map(|(_, serial)| *serial).collect();
            let values = tree.values(reader, &serials)?;
            for ((name, serial), value) in children.drain(..).zip(values) {
                if value.is_some_and(|value| value.kind == InodeKind::Directory) {
                    queue.push_back((serial, join(&path, &name)));
                    if queue.len() == remaining {
                        break;
                    }
                }
            }
            Ok(())
        };

        visit_after(
            reader,
            DirectoryRoot(value.content_root),
            None,
            &mut DirectoryReadWork::default(),
            |name, serial, _| {
                if wanted.contains(&serial) {
                    found.entry(serial).or_insert_with(|| join(&path, name));
                    if found.len() == wanted.len() {
                        return Ok(false);
                    }
                }
                // Name matches stop on their own name. Classify remaining
                // children in bounded groups so a late hit or miss on a remote
                // Store does not demand the inode table anew for every name
                // window. A full group waits for the next name, so a hit there
                // that completes the request pays no lookup.
                if children.len() == KIND_WINDOW {
                    classify(&mut children, &mut queue)?;
                }
                if queue.len() < remaining {
                    children.push((name.clone(), serial));
                }
                Ok(true)
            },
        )?;
        if found.len() < wanted.len() {
            classify(&mut children, &mut queue)?;
        }
    }
    Ok(found)
}

/// Every path of `serial`, breadth first from the root.
///
/// The walk ends when `expected` paths have been found (when non-zero) or
/// `limit` directories have been listed.
pub fn locate_all(
    reader: &dyn AuthenticatedObjects,
    tree: &TreeTable,
    serial: u64,
    expected: u64,
    limit: usize,
) -> ContentResult<Vec<String>> {
    if serial == tree.root_serial() {
        return Ok(vec!["/".to_owned()]);
    }
    let done = |found: &[String]| expected > 0 && found.len() as u64 >= expected;
    let mut found = Vec::new();
    let mut queue = VecDeque::from([(tree.root_serial(), "/".to_owned())]);
    let mut listed = 0usize;
    while let Some((directory, path)) = queue.pop_front() {
        if done(&found) || listed >= limit {
            break;
        }
        listed += 1;
        let Some(value) = tree.value(reader, directory)? else {
            continue;
        };
        let remaining = limit - listed;
        let mut children = Vec::new();
        let classify = |children: &mut Vec<(PathName, u64)>,
                        queue: &mut VecDeque<(u64, String)>|
         -> ContentResult<()> {
            if children.is_empty() || queue.len() == remaining {
                return Ok(());
            }
            let serials: Vec<_> = children.iter().map(|(_, child)| *child).collect();
            let values = tree.values(reader, &serials)?;
            for ((name, child), value) in children.drain(..).zip(values) {
                if value.is_some_and(|value| value.kind == InodeKind::Directory) {
                    queue.push_back((child, join(&path, &name)));
                    if queue.len() == remaining {
                        break;
                    }
                }
            }
            Ok(())
        };

        visit_after(
            reader,
            DirectoryRoot(value.content_root),
            None,
            &mut DirectoryReadWork::default(),
            |name, child, _| {
                if child == serial {
                    found.push(join(&path, name));
                    if done(&found) {
                        return Ok(false);
                    }
                }
                if children.len() == KIND_WINDOW {
                    classify(&mut children, &mut queue)?;
                }
                if queue.len() < remaining {
                    children.push((name.clone(), child));
                }
                Ok(true)
            },
        )?;
        if !done(&found) {
            classify(&mut children, &mut queue)?;
        }
    }
    Ok(found)
}

/// Every entry below one directory, depth first, paths relative to `path`.
pub fn subtree(
    reader: &dyn AuthenticatedObjects,
    tree: &TreeTable,
    path: &str,
    directory: u64,
    limit: usize,
    out: &mut Vec<(String, u64, InodeValue)>,
) -> ContentResult<bool> {
    let mut stack = vec![(directory, path.to_owned())];
    while let Some((serial, path)) = stack.pop() {
        let Some(value) = tree.value(reader, serial)? else {
            return Err(ContentError::InvalidRecord("listed directory record"));
        };
        let mut children = Vec::new();
        list_directory(reader, value.content_root, |name, child| {
            children.push((join(&path, name), child));
            Ok(true)
        })?;
        let serials = children
            .iter()
            .map(|(_, serial)| *serial)
            .collect::<Vec<_>>();
        let values = tree.values(reader, &serials)?;
        for ((child, serial), value) in children.into_iter().zip(values).rev() {
            let value = value.ok_or(ContentError::InvalidRecord("bound inode record"))?;
            if out.len() >= limit {
                return Ok(false);
            }
            if value.kind == InodeKind::Directory {
                stack.push((serial, child.clone()));
            }
            out.push((child, serial, value));
        }
    }
    Ok(true)
}

/// One side of a changed path.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct EntryFacts {
    /// Inode serial.
    pub serial: u64,
    /// Inode value.
    pub value: InodeValue,
}

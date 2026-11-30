//! What a Commit would capture now, as `workspace status` lists it (call
//! surface 2.0): one bounded read of the active generation's overlay rows,
//! the same indexed windows the Dirty check and a capture read, each
//! change named by its path with its kind and whether it is a folder.
//!
//! At most [`ROWS`] overlay rows are read, changed name bindings first,
//! then changed inodes; `partial` says rows were left unread. A changed
//! name is one entry: a whiteout over a name the base binds is `removed`, a
//! name the base did not bind is `added`, a name the base binds rebound to
//! another inode is `modified`; a folder renamed or removed is that one
//! entry. A changed file the base holds is `modified`; a base folder whose
//! mode changed is `modified`. A row that is no change (an inode created
//! and unbound again, a base folder whose mode equals the base, a file a
//! Commit kept for its newer mtime alone, which the overlay leaves out of
//! its window) is no entry. `under` keeps the entries at or below one folder, filtered within
//! the same read. Paths are found as the Dirty check finds them.
//!
//! A [`Page`] reads on from where an earlier read stopped ([`Position`]: a
//! name binding, or a changed inode once every binding was read), at most
//! its own number of rows, and says where the next page starts. A page
//! that holds only some of the bindings streams the rest of them, keeping
//! only which inode each binds, so a name on it whose folder was made or
//! renamed on another page still has its path, and a name whose inode
//! changed on another page still has its kind (read from the changed
//! inodes over the serials it wants); a changed inode a binding names is
//! that binding's entry, on whichever page holds it. Pages are
//! read in overlay order, not path order, and a page may hold no entry at
//! or below `under` while a later one does. A base file changed and then
//! removed can be named twice, `removed` by its whiteout's page and
//! `modified` by its inode's, when those are two pages.
use super::super::{Failure, Service};
use super::dirty::{join, Names, DEPTH, WALK};
use crate::store::BoundWorkspace;
use layerfs_content::compare::{locate, TreeTable};
use layerfs_content::filesystem::tree::attribute::{read_portable, AttributeReadWork};
use layerfs_content::filesystem::{FilesystemRootId, PathName};
use layerfs_content::object::inode_leaf::InodeKind;
use layerfs_content::ObjectId;
use std::collections::{BTreeMap, BTreeSet};

/// Overlay rows one read takes.
pub(crate) const ROWS: usize = 256;

/// One change: its path, `added`, `modified` or `removed`, and whether it
/// is a folder.
pub(crate) type Change = (String, &'static str, bool);

/// Name bindings a page streams to name its paths; past them a path a
/// binding beyond would name is left out and the page is `partial`.
pub(crate) const STREAM: usize = 262_144;

/// Where a read starts: after one name binding, or, every binding read,
/// after one changed inode (serial 0 is before the first).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Position {
    /// After the binding of `name` in folder inode `parent`.
    Entry(u64, Vec<u8>),
    /// After changed inode `serial`.
    Inode(u64),
}

impl Position {
    /// Its text: `e<parent>.<name as hex>` or `i<serial>`.
    pub(crate) fn text(&self) -> String {
        match self {
            Self::Entry(parent, name) => {
                use std::fmt::Write;
                let mut hex = String::with_capacity(name.len() * 2);
                for byte in name {
                    let _ = write!(hex, "{byte:02x}");
                }
                format!("e{parent}.{hex}")
            }
            Self::Inode(serial) => format!("i{serial}"),
        }
    }

    /// The position `text` names, or `None` when it names none.
    pub(crate) fn parse(text: &str) -> Option<Self> {
        if let Some(serial) = text.strip_prefix('i') {
            return serial.parse().ok().map(Self::Inode);
        }
        let (parent, hex) = text.strip_prefix('e')?.split_once('.')?;
        if hex.len() % 2 != 0 || hex.len() > 510 {
            return None;
        }
        let name = (0..hex.len())
            .step_by(2)
            .map(|at| u8::from_str_radix(hex.get(at..at + 2)?, 16).ok())
            .collect::<Option<Vec<u8>>>()?;
        Some(Self::Entry(parent.parse().ok()?, name))
    }
}

/// One page of a paged read: where it starts (the first row when `None`)
/// and the most rows it reads.
#[derive(Clone, Debug)]
pub(crate) struct Page {
    pub from: Option<Position>,
    pub rows: usize,
}

/// The changes one bounded read found.
pub(crate) struct Changed {
    /// The changes, in path order.
    pub entries: Vec<Change>,
    /// Whether a row's path was not found, or, read as no page, whether
    /// overlay rows were left unread.
    pub partial: bool,
    /// Where the next read starts, when rows were left unread.
    pub next: Option<Position>,
}

/// The serials whose base paths name `starts`: each start followed up the
/// `local` bindings to the first serial none binds.
fn unbound(
    local: &BTreeMap<u64, (u64, String)>,
    starts: impl Iterator<Item = u64>,
) -> BTreeSet<u64> {
    let mut wanted = BTreeSet::new();
    for start in starts {
        let mut serial = start;
        let mut depth = 0;
        while let Some((parent, _)) = local.get(&serial) {
            if depth >= DEPTH {
                break;
            }
            serial = *parent;
            depth += 1;
        }
        if !local.contains_key(&serial) {
            wanted.insert(serial);
        }
    }
    wanted
}

impl Service {
    /// The changes of bound Workspace `workspace`, at or below `under`:
    /// the first [`ROWS`] rows, or one `page` of them.
    pub(crate) fn changed(
        &self,
        workspace: &BoundWorkspace,
        under: Option<&str>,
        page: Option<&Page>,
    ) -> Result<Changed, Failure> {
        let route = workspace.route();
        let binding = workspace.snapshot().map_err(Failure::Workspace)?;
        let state = self.job(route, |client, route| client.state(route))?;
        let rows = page.map_or(ROWS, |page| page.rows.max(1));
        let from = page.and_then(|page| page.from.clone());
        let mut next = None;
        let mut names = Vec::new();
        // every binding is on this read when it began at the first and
        // read them to the end
        let mut every_name = from.is_none();
        if let None | Some(Position::Entry(..)) = from {
            let mut after = match &from {
                Some(Position::Entry(parent, name)) => Some((*parent, name.clone())),
                _ => None,
            };
            while names.len() <= rows {
                let window = self.job(route, |client, route| {
                    client.active_directory_entries(route, after.clone())
                })?;
                let Some(last) = window.last() else { break };
                after = Some((last.parent, last.name.clone()));
                names.extend(window);
            }
            if names.len() > rows {
                names.truncate(rows);
                every_name = false;
                next = names
                    .last()
                    .map(|last| Position::Entry(last.parent, last.name.clone()));
            }
        }
        let mut inodes = Vec::new();
        if next.is_none() {
            let start = match &from {
                Some(Position::Inode(serial)) => *serial,
                _ => 0,
            };
            let mut cursor = start;
            let budget = rows - names.len();
            while inodes.len() <= budget {
                let window =
                    self.job(route, |client, route| client.active_inodes(route, cursor))?;
                let Some(last) = window.last() else { break };
                cursor = last.serial;
                inodes.extend(window);
            }
            if inodes.len() > budget {
                inodes.truncate(budget);
                let last = inodes.last().map_or(start, |inode| inode.serial);
                next = Some(Position::Inode(last));
            }
        }
        // a page says where the next starts; one bounded read is partial
        let mut partial = next.is_some() && page.is_none();
        // which inode each binding of the generation binds: this read's
        // own, and on a page that holds only some, the rest streamed
        let mut local = (names.iter())
            .filter_map(|entry| {
                let serial = entry.serial?;
                let name = String::from_utf8_lossy(&entry.name).into_owned();
                Some((serial, (entry.parent, name)))
            })
            .collect::<BTreeMap<_, _>>();
        if page.is_some() && !every_name {
            let mut after: Option<(u64, Vec<u8>)> = None;
            let mut streamed = 0;
            loop {
                if streamed >= STREAM {
                    partial = true;
                    break;
                }
                let window = self.job(route, |client, route| {
                    client.active_directory_entries(route, after.clone())
                })?;
                let Some(last) = window.last() else { break };
                after = Some((last.parent, last.name.clone()));
                streamed += window.len();
                for entry in window {
                    if let Some(serial) = entry.serial {
                        let name = String::from_utf8_lossy(&entry.name).into_owned();
                        local.entry(serial).or_insert((entry.parent, name));
                    }
                }
            }
        }
        let reader = self.store.ports(binding.scope);
        let failed = |error: layerfs_content::ContentError| {
            Failure::Workspace(layerfs_vfs::WorkspaceError::Service(Box::new(error)))
        };
        let base = ObjectId::from_bytes(&state.base_root).map_err(failed)?;
        let tree = TreeTable::open(reader.as_ref(), FilesystemRootId(base)).map_err(failed)?;
        let mut work = AttributeReadWork::default();
        // what each changed inode is: folder or not, and whether it is new
        let mut kinds: BTreeMap<u64, bool> = BTreeMap::new();
        let (mut files, mut modes) = (Vec::new(), Vec::new());
        let mut directories = Vec::new();
        for inode in &inodes {
            let folder = inode.kind == layerfs_overlay::InodeKind::Directory;
            kinds.insert(inode.serial, folder);
            let created = inode.born > state.installed as u64;
            // a changed inode a binding names is that binding's entry
            if local.contains_key(&inode.serial) {
                continue;
            }
            match (folder, created) {
                (false, false) => files.push(inode.serial),
                (true, false) => directories.push((inode.serial, u32::from(inode.mode))),
                // a new inode is named by the binding that made it
                _ => {}
            }
        }
        let serials: Vec<u64> = directories.iter().map(|(serial, _)| *serial).collect();
        let values = tree.values(reader.as_ref(), &serials).map_err(failed)?;
        for ((serial, mode), value) in directories.into_iter().zip(values) {
            let same = match value {
                Some(value) => {
                    read_portable(reader.as_ref(), value.metadata_root, value.kind, &mut work)
                        .map_err(failed)?
                        .mode
                        == mode
                }
                None => false,
            };
            if !same {
                modes.push(serial);
            }
        }
        // on a page, a bound inode changed on another page: its kind from
        // the changed inodes, read over the serials wanted and no further
        if page.is_some() {
            let missing: BTreeSet<u64> = (names.iter())
                .filter_map(|entry| entry.serial)
                .filter(|serial| !kinds.contains_key(serial))
                .collect();
            if let (Some(&low), Some(&high)) = (missing.first(), missing.last()) {
                let mut cursor = low.saturating_sub(1);
                while cursor < high {
                    let window =
                        self.job(route, |client, route| client.active_inodes(route, cursor))?;
                    let Some(last) = window.last() else { break };
                    cursor = last.serial;
                    for inode in window
                        .iter()
                        .filter(|inode| missing.contains(&inode.serial))
                    {
                        let folder = inode.kind == layerfs_overlay::InodeKind::Directory;
                        kinds.insert(inode.serial, folder);
                    }
                }
            }
        }
        // a bound inode not among the changed ones is a base inode under a
        // new name: its kind is the base's
        let unknown: Vec<u64> = (names.iter())
            .filter_map(|entry| entry.serial)
            .filter(|serial| !kinds.contains_key(serial))
            .collect();
        let values = tree.values(reader.as_ref(), &unknown).map_err(failed)?;
        for (serial, value) in unknown.into_iter().zip(values) {
            let folder = value.is_some_and(|value| value.kind == InodeKind::Directory);
            kinds.insert(serial, folder);
        }
        let starts = (names.iter())
            .map(|entry| entry.parent)
            .chain(files.iter().copied())
            .chain(modes.iter().copied());
        let wanted = unbound(&local, starts);
        let found = Names {
            root: tree.root_serial(),
            base: locate(reader.as_ref(), &tree, &wanted, WALK).map_err(failed)?,
            local,
        };
        let mut changes: BTreeMap<String, (&'static str, bool)> = BTreeMap::new();
        for entry in &names {
            let Some(parent) = found.path(entry.parent, 0) else {
                partial = true;
                continue;
            };
            let path = join(&parent, &String::from_utf8_lossy(&entry.name));
            let (change, folder) = match (entry.serial, entry.inherited) {
                (Some(serial), true) => ("modified", kinds.get(&serial) == Some(&true)),
                (Some(serial), false) => ("added", kinds.get(&serial) == Some(&true)),
                (None, true) => {
                    // the base's own entry says whether a folder went
                    let name = PathName::from_bytes(&entry.name).ok();
                    let serial = match name {
                        Some(name) => tree
                            .lookup(reader.as_ref(), entry.parent, &name)
                            .map_err(failed)?,
                        None => None,
                    };
                    let value = match serial {
                        Some(serial) => tree.value(reader.as_ref(), serial).map_err(failed)?,
                        None => None,
                    };
                    let folder = value.is_some_and(|value| value.kind == InodeKind::Directory);
                    ("removed", folder)
                }
                // a name made and removed again changes nothing
                (None, false) => continue,
            };
            changes.insert(path, (change, folder));
        }
        let files = files.into_iter().map(|serial| (serial, false));
        for (serial, folder) in files.chain(modes.into_iter().map(|serial| (serial, true))) {
            match found.path(serial, 0) {
                Some(path) => {
                    changes.entry(path).or_insert(("modified", folder));
                }
                None => partial = true,
            }
        }
        let under = under
            .map(|folder| folder.trim_matches('/'))
            .filter(|folder| !folder.is_empty())
            .map(|folder| format!("/{folder}"));
        let inside = |path: &str| match under.as_deref() {
            None => true,
            Some(folder) => {
                path == folder
                    || path
                        .strip_prefix(folder)
                        .is_some_and(|rest| rest.starts_with('/'))
            }
        };
        let entries = (changes.into_iter())
            .filter(|(path, _)| inside(path))
            .map(|(path, (change, folder))| (path, change, folder))
            .collect();
        Ok(Changed {
            entries,
            partial,
            next,
        })
    }
}

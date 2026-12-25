//! What a Commit would capture now, as `workspace status` lists it (call
//! surface 2.0): one bounded read of the active generation's overlay rows,
//! the same indexed windows the Dirty check and a capture read, each
//! change named by its path with its kind and whether it is a folder.
//!
//! At most [`ROWS`] overlay rows are read, changed name bindings first,
//! then changed inodes; `partial` says rows were left unread, or that a
//! Commit held changes the read cannot list: one in flight, a refused one
//! still folding back, one that captured during the read, or one whose merge
//! conflicted and is the local base until a Commit publishes it. A changed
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
use super::scoped;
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
    /// Whether a row's path was not found or, read as no page, overlay rows
    /// were left unread.
    pub partial: bool,
    /// Whether a Commit held changes the read cannot list. The answer is
    /// `partial` then too, but reading on is worth it: the rest is listed.
    pub held: bool,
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
        let under = under
            .map(|folder| folder.trim_matches('/'))
            .filter(|folder| !folder.is_empty())
            .map(|folder| format!("/{folder}"));
        let target_inodes = if under.is_some() {
            inodes.iter().map(|inode| inode.serial).collect()
        } else {
            BTreeSet::new()
        };
        let mut bindings = BTreeSet::new();
        let mut local = BTreeMap::new();
        let mut remember = |entry: &layerfs_overlay::DirectoryEntry, own_page: bool| {
            let Some(serial) = entry.serial else { return };
            if let Some(scope) = &under {
                // Only changed inodes on this page can need suppression. For all
                // their aliases in one parent, one bit distinguishes the exact
                // selected name from a sibling just outside the selected path.
                if target_inodes.contains(&serial) {
                    let exact = scope
                        .rsplit('/')
                        .next()
                        .is_some_and(|name| name.as_bytes() == entry.name);
                    bindings.insert((serial, entry.parent, exact));
                }
            } else {
                let binding = || {
                    (
                        entry.parent,
                        String::from_utf8_lossy(&entry.name).into_owned(),
                    )
                };
                if own_page {
                    local.insert(serial, binding());
                } else {
                    local.entry(serial).or_insert_with(binding);
                }
            }
        };
        for entry in &names {
            remember(entry, true);
        }
        if page.is_some() && !every_name && (under.is_none() || !target_inodes.is_empty()) {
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
                for entry in &window {
                    remember(entry, false);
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
        let mut represented = BTreeSet::new();
        let mut removed_parents = BTreeMap::new();
        let base_paths = if let Some(scope) = &under {
            let wanted = starts
                .chain(bindings.iter().map(|(_, parent, _)| *parent))
                .collect();
            let whiteout_parents = names
                .iter()
                .filter(|entry| entry.serial.is_none() && entry.inherited)
                .map(|entry| entry.parent)
                .collect();
            let scoped = scoped::locate(
                workspace,
                state.base_root,
                scope,
                &wanted,
                &whiteout_parents,
            )?;
            if !scoped.removed_parents.is_empty() {
                removed_parents = locate(reader.as_ref(), &tree, &scoped.removed_parents, WALK)
                    .map_err(failed)?;
                partial |= removed_parents.len() != scoped.removed_parents.len();
            }
            partial |= scoped.partial;
            let (parent_path, _) = scope.rsplit_once('/').expect("absolute scope");
            let parent_path = if parent_path.is_empty() {
                "/"
            } else {
                parent_path
            };
            for (serial, parent, exact) in bindings {
                if scoped.names.get(&parent).is_some_and(|path| {
                    scoped::inside(path, scope) || (exact && path == parent_path)
                }) {
                    represented.insert(serial);
                }
            }
            scoped.names
        } else {
            locate(reader.as_ref(), &tree, &unbound(&local, starts), WALK).map_err(failed)?
        };
        let found = Names {
            root: tree.root_serial(),
            base: base_paths,
            local,
        };
        let mut changes: BTreeMap<String, (&'static str, bool)> = BTreeMap::new();
        for entry in &names {
            let parent = found.path(entry.parent, 0).or_else(|| {
                if entry.serial.is_none() && entry.inherited {
                    removed_parents.get(&entry.parent).cloned()
                } else {
                    None
                }
            });
            let Some(parent) = parent else {
                partial |= under.is_none();
                continue;
            };
            let path = join(&parent, &String::from_utf8_lossy(&entry.name));
            if under
                .as_ref()
                .is_some_and(|scope| !scoped::inside(&path, scope))
            {
                continue;
            }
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
            if represented.contains(&serial) {
                continue;
            }
            match found.path(serial, 0) {
                Some(path)
                    if under
                        .as_ref()
                        .is_none_or(|scope| scoped::inside(&path, scope)) =>
                {
                    changes.entry(path).or_insert(("modified", folder));
                }
                None => partial |= under.is_none(),
                _ => {}
            }
        }
        let entries = (changes.into_iter())
            .map(|(path, (change, folder))| (path, change, folder))
            .collect();
        // Each job has its own short observation, and the windows hold active
        // rows only. What a Commit captured is in none of them until it
        // published or, refused, gave it back: the read cannot call its list
        // complete when it began with such a capture or one was taken since.
        // Nor when a Commit's merge conflicted: that published nothing and
        // left the merge as the local base, in no row and uncommitted.
        let end = self.job(route, |client, route| client.observe_state(route))?;
        let held = state.captured.is_some()
            || state.consolidating.is_some()
            || end.active != state.active
            || state.base_root != *binding.effective_root.as_bytes();
        // A moving namespace cannot prove a negative for the selected subtree
        // across those observations.
        if under.is_some() {
            partial |= end.revision != state.revision
                || end.active != state.active
                || end.installed != state.installed
                || end.captured != state.captured
                || end.consolidating != state.consolidating
                || end.base_root != state.base_root;
        }
        Ok(Changed {
            entries,
            partial,
            held,
            next,
        })
    }
}

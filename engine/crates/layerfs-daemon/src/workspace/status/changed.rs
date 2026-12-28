//! What a Commit would capture now, as `workspace status` lists it (call
//! surface 2.0): one bounded read of the overlay rows that the installed base
//! does not hold yet, each change named by its path with its kind and whether
//! it is a folder.
//!
//! At most [`ROWS`] overlay rows are read, changed name bindings first,
//! then changed inodes; `partial` says rows were left unread, or that the
//! list lacks a change: a Commit was saved during the read, or its merge
//! conflicted and is the local base, in no row, until a Commit publishes it.
//! What a Commit captured is listed until then, also while a refused one
//! folds back. A changed
//! name is one entry: a whiteout over a name the base binds is `removed`, a
//! name the base did not bind is `added`, a name the base binds rebound to
//! another inode is `modified`; a folder renamed or removed is that one
//! entry. A name of a removed folder is no entry when its path exists: the
//! folder was made again, or another one was moved there, and what is new in
//! that one is `added`. A changed file the base holds is `modified`; a base
//! folder whose mode changed is `modified`. A row that is no change (an inode
//! created and unbound again, a name bound to the inode it had in the base, a
//! base folder whose mode equals the base, a file a Commit kept for its newer
//! mtime alone, which the overlay leaves out of its window) is no entry.
//! `under` keeps the entries at or below one folder, filtered within the same
//! read.
//!
//! A [`Page`] reads on from where an earlier read stopped ([`Position`]: a
//! name binding, or a changed inode once every binding was read), at most
//! its own number of rows, and says where the next page starts. Pages are
//! read in overlay order, not path order, and a page may hold no entry at
//! or below `under` while a later one does.
//!
//! [`Places`] finds the folder of each changed name, and of each changed inode the
//! names of the base that still bind it. An inode with all its names among
//! them is listed by the first, in the order of fewest components and
//! then of names. One with more has a name that is a changed binding, which is
//! its entry, on whichever page holds it.
use super::super::{Failure, Service};
use super::pass::Pass;
use super::places::{content, Places};
use crate::store::BoundWorkspace;
use layerfs_content::filesystem::tree::attribute::{read_portable, AttributeReadWork};
use layerfs_content::filesystem::PathName;
use layerfs_content::object::inode_leaf::{InodeKind, InodeValue};
use layerfs_overlay::{ChangedName, Inode, WorkspaceState};
use layerfs_vfs::Route;
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};

/// Overlay rows one read takes.
pub(crate) const ROWS: usize = 256;

/// One change: its path, `added`, `modified` or `removed`, and whether it
/// is a folder.
pub(crate) type Change = (String, &'static str, bool);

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
    /// Whether a Commit's merge conflicted, whose changes are in no row. The
    /// answer is `partial` then too, but reading on is worth it: the rest is
    /// listed.
    pub held: bool,
    /// Where the next read starts, when rows were left unread.
    pub next: Option<Position>,
    /// Whether an inode was left to a changed name that this page lacks: it
    /// is the entry of another page.
    pub elsewhere: bool,
}

/// The rows of one read.
struct Rows {
    names: Vec<ChangedName>,
    inodes: Vec<Inode>,
    /// Whether these are all changed names there are.
    every_name: bool,
    next: Option<Position>,
}

/// The entries of one read by path: the change, and whether it is a folder's.
#[derive(Default)]
struct Entries {
    by_path: BTreeMap<String, (&'static str, bool)>,
    /// Whether a row's path was not found.
    lost: bool,
    elsewhere: bool,
}

/// Whether the absolute `path` is the hidden relative `hid` or below it.
/// Both are normalized: `hid` has no leading `/`, `path` does. A `hid` that
/// arrives with a leading `/` matches nothing: a match would read the hidden
/// path as never hidden and list the bind's own whiteout as a user change,
/// the failure this filter exists to prevent. The contract is pinned by
/// `a_leading_slash_hidden_name_matches_nothing` in tests/workspace.
pub fn is_hidden(path: &str, hid: &str) -> bool {
    if hid.starts_with('/') {
        return false;
    }
    let rest = match path.strip_prefix('/') {
        Some(rest) => rest,
        None => return false,
    };
    rest == hid || rest.starts_with(&format!("{hid}/"))
}

/// Whether `path` is at or below `scope`; every path is without one.
fn inside(path: &str, scope: Option<&str>) -> bool {
    scope.is_none_or(|scope| {
        (path.strip_prefix(scope)).is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
    })
}

/// Fewest components first, then by the names on the way.
fn walk_order(left: &str, right: &str) -> Ordering {
    (left.split('/').count().cmp(&right.split('/').count()))
        .then_with(|| left.split('/').cmp(right.split('/')))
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
        self.changed_with(workspace, under, page, &mut Pass::default())
    }

    /// [`Self::changed`] for one of several pages, which share `pass`.
    pub(super) fn changed_with(
        &self,
        workspace: &BoundWorkspace,
        under: Option<&str>,
        page: Option<&Page>,
        pass: &mut Pass,
    ) -> Result<Changed, Failure> {
        let route = workspace.route();
        let binding = workspace.snapshot().map_err(Failure::Workspace)?;
        let state = self.job(route, |client, route| client.state(route))?;
        let scope = under
            .map(|folder| folder.trim_matches('/'))
            .filter(|folder| !folder.is_empty())
            .map(|folder| format!("/{folder}"));
        let rows = page.map_or(ROWS, |page| page.rows.max(1));
        let read = self.changed_rows(route, page.and_then(|page| page.from.as_ref()), rows)?;
        // a page says where the next starts; one bounded read is partial
        let mut partial = read.next.is_some() && page.is_none();
        let mut entries = Entries::default();
        if !(read.names.is_empty() && read.inodes.is_empty()) {
            // Under a folder, a changed inode with more names than the base
            // knows of may have a changed one there.
            let inodes = read.inodes.iter().filter(|_| scope.is_some());
            pass.for_read(&state, inodes.map(|inode| inode.serial).collect());
            let mut places = Places::open(self, route, binding.scope, &state, pass)?;
            // The paths this bind hides with a whiteout (#1699), each with
            // its marker's frontier serial: a whiteout over one of them is
            // what the mount wrote, not a deletion a user made, so it is no
            // uncommitted change, and a name made again under one is a new
            // name. Read once per read; an empty set is the common case and
            // costs one kept-markers check.
            let hidden = workspace.hidden_names().map_err(Failure::Workspace)?;
            entries.name(&mut places, &read, &state, scope.as_deref(), &hidden)?;
            partial |= entries.lost;
        }
        // Each job has its own short observation. When a Commit has replaced the
        // base meanwhile, the rows read are changes no more and the names found
        // may be of either: none is told. And a moving namespace cannot prove a
        // negative for the selected subtree.
        let end = self.job(route, |client, route| client.observe_state(route))?;
        if end.installed != state.installed || end.base_root != state.base_root {
            entries.by_path.clear();
            partial = true;
        }
        partial |= scope.is_some()
            && (end.revision != state.revision
                || end.active != state.active
                || end.captured != state.captured
                || end.consolidating != state.consolidating);
        Ok(Changed {
            entries: (entries.by_path.into_iter())
                .map(|(path, (change, folder))| (path, change, folder))
                .collect(),
            partial,
            held: state.base_root != *binding.effective_root.as_bytes(),
            next: read.next,
            elsewhere: entries.elsewhere,
        })
    }

    /// At most `rows` overlay rows from `from` on: names, then inodes.
    fn changed_rows(
        &self,
        route: Route,
        from: Option<&Position>,
        rows: usize,
    ) -> Result<Rows, Failure> {
        let mut read = Rows {
            names: Vec::new(),
            inodes: Vec::new(),
            every_name: from.is_none(),
            next: None,
        };
        let mut cursor = 0;
        let mut after = match from {
            Some(Position::Entry(parent, name)) => Some((*parent, name.clone())),
            Some(Position::Inode(serial)) => {
                cursor = *serial;
                None
            }
            None => None,
        };
        let names = !matches!(from, Some(Position::Inode(_)));
        while names && read.names.len() <= rows {
            let left = rows + 1 - read.names.len();
            let window = self.job(route, |client, route| {
                client.changed_names(route, after.take(), left)
            })?;
            let Some((last, _)) = window.last() else {
                break;
            };
            after = Some((last.parent, last.name.clone()));
            read.names.extend(window);
        }
        if read.names.len() > rows {
            read.names.truncate(rows);
            read.every_name = false;
            let last = read.names.last();
            read.next = last.map(|(last, _)| Position::Entry(last.parent, last.name.clone()));
            return Ok(read);
        }
        let budget = rows - read.names.len();
        let start = cursor;
        while read.inodes.len() <= budget {
            let left = budget + 1 - read.inodes.len();
            let window = self.job(route, |client, route| {
                client.changed_inodes(route, cursor, left)
            })?;
            let Some(last) = window.last() else { break };
            cursor = last.serial;
            read.inodes.extend(window);
        }
        if read.inodes.len() > budget {
            read.inodes.truncate(budget);
            let last = read.inodes.last().map_or(start, |inode| inode.serial);
            read.next = Some(Position::Inode(last));
        }
        Ok(read)
    }
}

/// What one read knows of its rows before it looks for their places.
struct Known {
    /// The inode each changed name bound in the base, in the rows' order.
    had: Vec<Option<u64>>,
    /// The base values of the inodes whose kind or mode the rows leave open.
    values: BTreeMap<u64, InodeValue>,
}

impl Known {
    fn read(places: &Places<'_>, read: &Rows) -> Result<Self, Failure> {
        let reader = places.reader.as_ref();
        let inherited = |(entry, _): &&ChangedName| entry.inherited;
        let asked = (read.names.iter().filter(inherited))
            .map(|(entry, _)| Ok((entry.parent, PathName::from_bytes(&entry.name)?)))
            .collect::<Result<Vec<_>, _>>()
            .map_err(content)?;
        let mut bound = (places.tree.lookups(reader, &asked))
            .map_err(content)?
            .into_iter();
        let had: Vec<Option<u64>> = (read.names.iter())
            .map(|(entry, _)| {
                if entry.inherited {
                    bound.next().flatten()
                } else {
                    None
                }
            })
            .collect();
        let of_names = (read.names.iter().zip(&had)).filter_map(|((entry, kind), had)| {
            match (entry.serial, kind) {
                (Some(serial), None) => Some(serial),
                (None, _) => *had,
                _ => None,
            }
        });
        let of_folders = (read.inodes.iter())
            .filter(|inode| inode.kind == layerfs_overlay::InodeKind::Directory)
            .map(|inode| inode.serial);
        let serials: BTreeSet<u64> = of_names.chain(of_folders).collect();
        let serials: Vec<u64> = serials.into_iter().collect();
        let values = places.tree.values(reader, &serials).map_err(content)?;
        let values = (serials.into_iter().zip(values))
            .filter_map(|(serial, value)| Some((serial, value?)))
            .collect();
        Ok(Self { had, values })
    }

    /// Whether the base holds `serial`, read from the changed inodes' values
    /// (#1699): a name the base does not hold is one the bind's whiteout hid
    /// and a name made again is new. `frontier` is the marker's serial; a
    /// zero frontier names no marker and holds nothing.
    fn holds(&self, serial: u64, frontier: u64) -> bool {
        frontier != 0 && self.values.contains_key(&serial)
    }

    /// Whether the base holds `serial` as a folder.
    fn folder(&self, serial: u64) -> bool {
        let value = self.values.get(&serial);
        value.is_some_and(|value| value.kind == InodeKind::Directory)
    }

    /// Whether the mode of a folder's changed row is the base's.
    fn same_mode(&self, places: &Places<'_>, inode: &Inode) -> Result<bool, Failure> {
        let Some(value) = self.values.get(&inode.serial) else {
            return Ok(false);
        };
        let mut work = AttributeReadWork::default();
        let reader = places.reader.as_ref();
        let base = read_portable(reader, value.metadata_root, value.kind, &mut work);
        Ok(base.map_err(content)?.mode == u32::from(inode.mode))
    }
}

impl Entries {
    /// Adds the changes of `read` at or below `scope`.
    fn name(
        &mut self,
        places: &mut Places<'_>,
        read: &Rows,
        state: &WorkspaceState,
        scope: Option<&str>,
        hidden: &[(String, u64)],
    ) -> Result<(), Failure> {
        let known = Known::read(places, read)?;
        let root = places.tree.root_serial();
        // The changed inodes of the base that the Workspace still binds, each
        // with its count of names and whether it is a folder. A new one is
        // named by the binding that made it, one with no name left by the
        // whiteouts of those it had; the root is bound nowhere and has none.
        let mut inodes = BTreeMap::new();
        for inode in &read.inodes {
            let folder = inode.kind == layerfs_overlay::InodeKind::Directory;
            let created = inode.born > state.installed as u64;
            let removed = inode.nlink == 0 && inode.serial != root;
            if created || removed || (folder && known.same_mode(places, inode)?) {
                continue;
            }
            if inode.serial == root {
                self.add("/".to_owned(), "modified", true, scope);
            } else {
                inodes.insert(inode.serial, (inode.nlink, folder));
            }
        }
        for (entry, _) in &read.names {
            places.bind(entry);
        }
        // A name that binds what it did is no change: that inode's own row
        // tells the rest. Nor is one made and removed again. A name over a
        // path this bind hides with a whiteout (#1699) is no change either
        // while the row binds nothing: the marker asked for the absence, the
        // saved tree still holds the bytes, and the bind's own whiteout is
        // what removed the name. A name made again under one is listed
        // below, as a new name.
        let changed: Vec<_> = (read.names.iter().zip(&known.had))
            .filter(|((entry, _), had)| entry.serial != **had)
            .filter(|((entry, _), _)| {
                !(entry.serial.is_none()
                    && places.path(entry.parent).is_some_and(|parent| {
                        let path = format!("{parent}/{}", String::from_utf8_lossy(&entry.name));
                        hidden.iter().any(|(hid, _)| is_hidden(&path, hid))
                    }))
            })
            .collect();
        let folders = (changed.iter()).map(|((entry, _), _)| entry.parent);
        let names = places.find(&inodes.keys().copied().collect(), folders.collect())?;
        let removed = (changed.iter()).filter(|((entry, _), _)| entry.serial.is_none());
        let removed = removed
            .map(|((entry, _), _)| Ok((entry.parent, PathName::from_bytes(&entry.name)?)))
            .collect::<Result<Vec<_>, _>>()
            .map_err(content)?;
        let taken = places.taken(&removed)?;
        let mut removed = removed.into_iter();
        let mut renamed = BTreeSet::new();
        for ((entry, kind), had) in changed {
            let (change, folder) = match entry.serial {
                Some(serial) => {
                    renamed.insert(serial);
                    let folder = match kind {
                        Some(kind) => *kind == layerfs_overlay::InodeKind::Directory,
                        None => known.folder(serial),
                    };
                    // A name over a path this bind hides (#1699) that the
                    // base does not hold is a new name, not the hidden path
                    // returning: the bind's whiteout hid it, and what binds
                    // it now was made above the marker's frontier.
                    let recreated = entry.inherited
                        && places.path(entry.parent).is_some_and(|parent| {
                            let path = format!("{parent}/{}", String::from_utf8_lossy(&entry.name));
                            hidden.iter().any(|(hid, frontier)| {
                                is_hidden(&path, hid) && !known.holds(serial, *frontier)
                            })
                        });
                    let change = if entry.inherited && !recreated {
                        "modified"
                    } else {
                        "added"
                    };
                    (change, folder)
                }
                None => {
                    if removed.next().is_some_and(|name| taken.contains(&name)) {
                        continue;
                    }
                    ("removed", had.is_some_and(|serial| known.folder(serial)))
                }
            };
            match places.path(entry.parent) {
                Some(parent) => {
                    let path = format!("{parent}/{}", String::from_utf8_lossy(&entry.name));
                    self.add(path, change, folder, scope);
                }
                None => self.lost = true,
            }
        }
        // Inodes with a name at or below `scope` that a changed name may bind
        // there too, each with the first of those names.
        let mut open = BTreeMap::new();
        for (serial, (links, folder)) in inodes {
            let names = names.get(&serial).map_or(&[][..], Vec::as_slice);
            let mut first: Option<String> = None;
            for (parent, name) in names {
                let Some(parent) = places.path(*parent) else {
                    self.lost = true;
                    continue;
                };
                let path = format!("{parent}/{}", name.as_str());
                if inside(&path, scope)
                    && (first.as_ref()).is_none_or(|first| walk_order(&path, first).is_lt())
                {
                    first = Some(path);
                }
            }
            if names.len() as u64 >= links {
                if let Some(path) = first {
                    self.add(path, "modified", folder, scope);
                }
            } else if scope.is_some() {
                open.extend(first.map(|path| (serial, path)));
            } else if !renamed.contains(&serial) {
                self.lost |= read.every_name;
                self.elsewhere |= !read.every_name;
            }
        }
        if open.is_empty() {
            return Ok(());
        }
        let mut others = places.changed_names_of(&open.keys().copied().collect())?;
        others.retain(|(serial, bound)| !names.get(serial).is_some_and(|had| had.contains(bound)));
        let folders = others.iter().map(|(_, (parent, _))| *parent).collect();
        places.find(&BTreeSet::new(), folders)?;
        for (serial, (parent, name)) in others {
            let Some(parent) = places.path(parent) else {
                self.lost = true;
                continue;
            };
            if inside(&format!("{parent}/{}", name.as_str()), scope) {
                open.remove(&serial);
            }
        }
        for path in open.into_values() {
            self.add(path, "modified", false, scope);
        }
        Ok(())
    }

    /// Lists `path` once. The rows of a tree that changes while they are read
    /// may tell of one path twice: what exists wins over what was removed.
    fn add(&mut self, path: String, change: &'static str, folder: bool, scope: Option<&str>) {
        if inside(&path, scope) {
            let entry = self.by_path.entry(path).or_insert((change, folder));
            if entry.0 == "removed" {
                *entry = (change, folder);
            }
        }
    }
}

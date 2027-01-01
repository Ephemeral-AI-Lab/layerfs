//! What a Commit would capture now, as `workspace status` lists it (call
//! surface 2.0): one bounded read of the overlay rows that the installed base
//! does not hold yet, each change named by its path with its kind and whether
//! it is a folder. It reads this Workspace alone and asks the Store nothing
//! ([`listed_changes`](layerfs_overlay::Overlay::listed_changes) says what a
//! change is and where its path comes from).
//!
//! At most [`ROWS`] overlay rows are read, changed name bindings first,
//! then changed inodes; `partial` says rows were left unread, or that the
//! list lacks a change: one has no name here any more, a Commit was saved
//! during the read, or its merge conflicted and is the local base, in no row,
//! until a Commit publishes it. What a Commit captured is listed until then,
//! also while a refused one folds back. `under` keeps the entries at or below
//! one folder, filtered within the same read.
//!
//! A [`Page`] reads on from where an earlier read stopped ([`Position`]: a
//! name binding, or a changed inode once every binding was read), at most
//! its own number of rows, and says where the next page starts. Pages are
//! read in overlay order, not path order, and a page may hold no entry at
//! or below `under` while a later one does.
//!
//! A changed file is listed once: by the first of its names, in the order of
//! fewest components and then of names, or by one that is a change of its own,
//! on whichever page holds that.
use super::super::{Failure, Service};
use crate::store::BoundWorkspace;
use layerfs_overlay::{ChangePosition, ListedChange, CHANGED_ROWS};
use std::cmp::Ordering;
use std::collections::BTreeMap;

/// Overlay rows one read takes.
pub(crate) const ROWS: usize = 256;

/// One change: its path, `added`, `modified` or `removed`, and whether it
/// is a folder.
pub(crate) type Change = (String, &'static str, bool);

/// Where a read starts, as text: `e<parent>.<name as hex>` or `i<serial>`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Position(ChangePosition);

impl Position {
    pub(crate) fn text(&self) -> String {
        match &self.0 {
            ChangePosition::Name(parent, name) => {
                use std::fmt::Write;
                let mut hex = String::with_capacity(name.len() * 2);
                for byte in name {
                    let _ = write!(hex, "{byte:02x}");
                }
                format!("e{parent}.{hex}")
            }
            ChangePosition::Inode(serial) => format!("i{serial}"),
        }
    }

    /// The position `text` names, or `None` when it names none.
    pub(crate) fn parse(text: &str) -> Option<Self> {
        if let Some(serial) = text.strip_prefix('i') {
            return serial
                .parse()
                .ok()
                .map(|at| Self(ChangePosition::Inode(at)));
        }
        let (parent, hex) = text.strip_prefix('e')?.split_once('.')?;
        if hex.len() % 2 != 0 || hex.len() > 510 {
            return None;
        }
        let name = (0..hex.len())
            .step_by(2)
            .map(|at| u8::from_str_radix(hex.get(at..at + 2)?, 16).ok())
            .collect::<Option<Vec<u8>>>()?;
        Some(Self(ChangePosition::Name(parent.parse().ok()?, name)))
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
}

/// The entries of one read by path: the change, and whether it is a folder's.
#[derive(Default)]
struct Entries(BTreeMap<String, (&'static str, bool)>);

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
        let route = workspace.route();
        let binding = workspace.snapshot().map_err(Failure::Workspace)?;
        let state = self.job(route, |client, route| client.state(route))?;
        let scope = under
            .map(|folder| folder.trim_matches('/'))
            .filter(|folder| !folder.is_empty())
            .map(|folder| format!("/{folder}"));
        let mut left = page.map_or(ROWS, |page| page.rows.max(1));
        let mut next = page.and_then(|page| page.from.clone()).map(|from| from.0);
        let mut entries = Entries::default();
        let mut unnamed = false;
        loop {
            let from = next.clone();
            let rows = left.clamp(1, CHANGED_ROWS);
            let window = self.job(route, |client, route| {
                client.listed_changes(route, from, rows)
            })?;
            if window.rows == 0 {
                next = None;
                break;
            }
            // the rows are read: this window only says that there are more
            if left == 0 {
                break;
            }
            left -= window.rows;
            unnamed |= window.unnamed;
            for change in window.changes {
                unnamed |= !entries.take(change, scope.as_deref());
            }
            next = window.next;
        }
        // a page says where the next starts; one bounded read is partial
        let mut partial = unnamed || (next.is_some() && page.is_none());
        // Each job has its own short observation. When a Commit has replaced the
        // base meanwhile, the rows read are changes no more and the names found
        // may be of either: none is told. And a moving namespace cannot prove a
        // negative for the selected subtree.
        let end = self.job(route, |client, route| client.observe_state(route))?;
        if end.installed != state.installed || end.base_root != state.base_root {
            entries.0.clear();
            partial = true;
        }
        partial |= scope.is_some()
            && (end.revision != state.revision
                || end.active != state.active
                || end.captured != state.captured
                || end.consolidating != state.consolidating);
        Ok(Changed {
            entries: (entries.0.into_iter())
                .map(|(path, (change, folder))| (path, change, folder))
                .collect(),
            partial,
            held: state.base_root != *binding.effective_root.as_bytes(),
            next: next.map(Position),
        })
    }
}

impl Entries {
    /// Takes one change in at the first of its paths at or below `scope`. Lists
    /// that path once: the rows of a tree that changes while they are read may
    /// tell of one path twice, and what exists wins over what was removed.
    /// False when a link that is not known may be there.
    fn take(&mut self, found: ListedChange, scope: Option<&str>) -> bool {
        if found.listed.iter().any(|path| inside(path, scope)) {
            return true;
        }
        let paths = found.paths.into_iter().filter(|path| inside(path, scope));
        let Some(path) = paths.min_by(|left, right| walk_order(left, right)) else {
            return !found.more;
        };
        let change = (found.change, found.folder);
        let entry = self.0.entry(path).or_insert(change);
        if entry.0 == "removed" {
            *entry = change;
        }
        true
    }
}

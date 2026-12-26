//! Path-ordered comparison of two roots that reads the changed entries.
//!
//! [`ChangeWalk`] yields every path of either root in component order (children
//! in name order, each directory before its children) with both sides' entries,
//! and descends below a path only through [`ChangeWalk::enter`], so a caller
//! filters and pages the pairs it is handed.
//!
//! [`ChangeWalk::full`] lists both trees completely. [`Plan::make`] reads
//! only what changed: the inodes whose stored values differ come from the
//! page-skipping difference of the two inode tables, and each one's paths from
//! the caller's [`BindingHints`], every hint checked against the tree it is used
//! for, up to the root. The walk then enters a directory only when its listing
//! changed, a changed inode lies below it, or its identity differs between the
//! sides; inside a directory kept on both sides it visits only the changed names
//! and those paths. Work follows the changed entries times their path depth, not
//! the trees. A pair either walk omits is equal on both sides, and so is
//! everything below it.
//!
//! A stale or absent hint cannot change the answer: a hint is used only when the
//! tree binds that name to that inode. When an inode has fewer checked bindings
//! than its reference count, or more than [`MAXIMUM_CHANGED`] inodes changed,
//! [`Plan::make`] answers `None` and the caller uses [`ChangeWalk::full`].
use std::collections::{btree_map, BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::iter::Peekable;
use std::ops::Bound::{Included, Unbounded};

use super::ahead::{self, Bounds, Folder};
use super::climb::{self, Dirty, Frontiers};
use super::pages::{Difference, DifferenceWork, ReadAhead, READ_AHEAD_PAGES};
use super::tree::{inode_differences, join, EntryFacts, TreeTable};
use crate::error::{ContentError, ContentResult};
use crate::filesystem::name::path::PathName;
use crate::filesystem::tree::directory::read::{
    list_after, lookup, lookup_many, DirectoryReadWork,
};
use crate::filesystem::tree::pages::format::CompactDirectory;
use crate::filesystem::tree::pages::DirectoryRoot;
use crate::object::inode_leaf::{InodeKind, InodeValue};
use crate::object::{AuthenticatedObjects, ObjectId};

/// Changed inodes beyond which [`Plan::make`] leaves the answer to the
/// full walk.
pub const MAXIMUM_CHANGED: usize = 65_536;

/// Names one directory listing window returns.
const WINDOW: usize = 64;

/// Bytes one directory listing window may return.
const WINDOW_BYTES: usize = 8192;

/// Recorded name bindings: where an inode may be bound, in any tree.
pub trait BindingHints {
    /// Every recorded `(parent directory serial, name)` binding of `child`.
    fn bindings_of(&self, child: u64) -> ContentResult<Vec<(u64, PathName)>>;

    /// Batched [`Self::bindings_of`] for a slice of child serials (#274 WS3C).
    fn bindings_of_many(
        &self,
        children: &[u64],
    ) -> ContentResult<HashMap<u64, Vec<(u64, PathName)>>> {
        let mut out = HashMap::with_capacity(children.len());
        for &child in children {
            if let std::collections::hash_map::Entry::Vacant(slot) = out.entry(child) {
                slot.insert(self.bindings_of(child)?);
            }
        }
        Ok(out)
    }
}

/// One path and its entry on each side.
pub type Pair = (String, Option<EntryFacts>, Option<EntryFacts>);

/// One child name with its entry on each side.
type Child = (PathName, [Option<EntryFacts>; 2]);

/// One child name with its serial on each side.
type Bound = (PathName, [Option<u64>; 2]);

/// One side's directory listing, read in windows.
struct Listing {
    root: ObjectId,
    after: Option<PathName>,
    exhausted: bool,
    page: VecDeque<(PathName, u64)>,
}

/// Marked names of one folder on one side, each with the inode it names.
pub(super) type DirtyNames<'a> = Peekable<btree_map::Range<'a, PathName, u64>>;

/// Candidate names from the plan and the ordered difference of the listings.
struct Planned<'a> {
    serial: u64,
    roots: [ObjectId; 2],
    dirty: [Option<DirtyNames<'a>>; 2],
    delta: Option<Difference<CompactDirectory>>,
    next_changed: Option<PathName>,
}

impl Planned<'_> {
    fn names(
        &mut self,
        reader: &dyn AuthenticatedObjects,
        ahead: &mut ReadAhead,
        window: Option<usize>,
    ) -> ContentResult<Vec<PathName>> {
        let mut names = Vec::new();
        let mut bytes = 0;
        let mut work = DifferenceWork::default();
        while window.is_none_or(|limit| names.len() < limit) {
            if self.next_changed.is_none() {
                if let Some(delta) = &mut self.delta {
                    self.next_changed = delta
                        .next(reader, ahead, &mut work)?
                        .map(|(name, _, _)| name);
                    if self.next_changed.is_none() {
                        self.delta = None;
                    }
                }
            }
            let Some(name) = self
                .dirty
                .iter_mut()
                .flatten()
                .filter_map(|dirty| dirty.peek().map(|(name, _)| *name))
                .chain(self.next_changed.as_ref())
                .min()
                .cloned()
            else {
                break;
            };
            if window.is_some() {
                // Account for the name and both possible serials.
                bytes += name.as_bytes().len() + 2 * std::mem::size_of::<u64>();
                if bytes > WINDOW_BYTES {
                    break;
                }
            }
            for dirty in self.dirty.iter_mut().flatten() {
                if dirty.peek().is_some_and(|(next, _)| **next == name) {
                    dirty.next();
                }
            }
            if self.next_changed.as_ref() == Some(&name) {
                self.next_changed = None;
            }
            names.push(name);
        }
        Ok(names)
    }

    fn refill(
        &mut self,
        reader: &dyn AuthenticatedObjects,
        ahead: &mut ReadAhead,
        window: Option<usize>,
    ) -> ContentResult<Vec<Bound>> {
        let names = self.names(reader, ahead, window)?;
        let [left, right] = self.roots;
        let mut work = DirectoryReadWork::default();
        let before = lookup_many(reader, DirectoryRoot(left), &names, &mut work)?;
        if left == right {
            return Ok(names
                .into_iter()
                .zip(before)
                .map(|(name, serial)| (name, [serial; 2]))
                .collect());
        }
        let after = lookup_many(reader, DirectoryRoot(right), &names, &mut work)?;
        Ok(names
            .into_iter()
            .zip(before.into_iter().zip(after))
            .map(|(name, (before, after))| (name, [before, after]))
            .collect())
    }
}

enum Children<'a> {
    Full([Option<Listing>; 2]),
    Planned(Planned<'a>),
}

/// One directory pair being visited.
struct Frame<'a> {
    path: String,
    ready: VecDeque<Child>,
    children: Children<'a>,
}

/// The changed entries of two roots: per side, each directory serial on a
/// path to a changed inode and the names on those paths, each with the inode
/// it names. A plan depends only on the two immutable roots, so one plan
/// serves every page of their difference. Its size follows the changed inodes and their ancestors, at
/// most [`MAXIMUM_CHANGED`] inodes.
#[derive(Debug, Default)]
pub struct Plan {
    dirty: [Dirty; 2],
}

/// A path-ordered walk over two roots.
pub struct ChangeWalk<'a> {
    reader: &'a dyn AuthenticatedObjects,
    sides: [&'a TreeTable; 2],
    /// The changed entries; `None` lists every directory instead.
    plan: Option<&'a Plan>,
    stack: Vec<Frame<'a>>,
    /// SDK page walks batch incrementally; full consumers batch one directory.
    window: Option<usize>,
    ahead: ReadAhead,
    /// Where the walk is read ahead of, and the windows of names read ahead:
    /// each folder and first name.
    bounds: Option<Bounds<'a>>,
    foreseen: HashSet<(u64, PathName)>,
    /// Prelocates each full-listing window's folder listings (#355).
    prelocate: bool,
}

impl<'a> Frame<'a> {
    /// The folder as the walk goes on in it, when the plan leads the walk
    /// there.
    fn folder(&self) -> Option<Folder<'a>> {
        let Children::Planned(planned) = &self.children else {
            return None;
        };
        let children = (self.ready.iter())
            .filter_map(|(name, [left, right])| {
                let (left, right) = (left.as_ref()?, right.as_ref()?);
                (left.serial == right.serial).then(|| (name.clone(), left.serial))
            })
            .collect();
        Some(Folder {
            path: self.path.clone(),
            serial: planned.serial,
            dirty: planned.dirty.clone(),
            children,
        })
    }
}

impl Plan {
    /// The marked names of a folder at or after `from`, each side's own.
    pub(super) fn names(
        &self,
        folder: u64,
        from: Option<&PathName>,
    ) -> [Option<DirtyNames<'_>>; 2] {
        self.dirty.each_ref().map(|folders| {
            let start = from.map_or(Unbounded, Included);
            let names = folders.get(&folder)?;
            Some(names.range::<PathName, _>((start, Unbounded)).peekable())
        })
    }

    /// Per tree, the inodes that differ, in serial order, and the names each
    /// must have there; `None` past [`MAXIMUM_CHANGED`] of them.
    fn frontiers(
        reader: &dyn AuthenticatedObjects,
        left: &TreeTable,
        right: &TreeTable,
    ) -> ContentResult<Option<Frontiers>> {
        let mut changed: BTreeMap<u64, [Option<InodeValue>; 2]> = BTreeMap::new();
        let mut large = false;
        let differed = inode_differences(
            reader,
            Some(left),
            right,
            &mut DifferenceWork::default(),
            |serial, before, after| {
                if changed.len() == MAXIMUM_CHANGED {
                    large = true;
                    return Err(ContentError::OutputRejected);
                }
                changed.insert(serial, [before.copied(), after.copied()]);
                Ok(())
            },
        );
        if large {
            return Ok(None);
        }
        differed?;
        // Each side's changed inodes and the names each must have there.
        let frontiers = [0, 1].map(|side| {
            (changed.iter())
                .filter_map(|(serial, values)| {
                    values[side].map(|v| (*serial, v.namespace_ref_count.max(1)))
                })
                .collect()
        });
        Ok(Some(frontiers))
    }

    /// The changed entries of `left` to `right`, or `None` when an inode's
    /// bindings are not all recorded or more than [`MAXIMUM_CHANGED`] inodes
    /// changed. The recorded names are checked together ([`climb`]).
    pub fn together(
        reader: &dyn AuthenticatedObjects,
        hints: &dyn BindingHints,
        left: &TreeTable,
        right: &TreeTable,
    ) -> ContentResult<Option<Self>> {
        let Some(frontiers) = Self::frontiers(reader, left, right)? else {
            return Ok(None);
        };
        let dirty = climb::together(reader, hints, [left, right], frontiers)?;
        Ok(dirty.map(|dirty| Self { dirty }))
    }

    /// [`Self::together`], each recorded name checked by itself: what a merge
    /// uses.
    pub fn make(
        reader: &dyn AuthenticatedObjects,
        hints: &dyn BindingHints,
        left: &TreeTable,
        right: &TreeTable,
    ) -> ContentResult<Option<Self>> {
        let Some(frontiers) = Self::frontiers(reader, left, right)? else {
            return Ok(None);
        };
        let changed = frontiers.iter().flatten().map(|(serial, _)| *serial);
        let initial: Vec<u64> = changed.collect::<BTreeSet<_>>().into_iter().collect();
        let mut plan = Self::default();
        let mut locator = Locator {
            reader,
            hints,
            recorded: HashMap::new(),
        };
        // #274 WS3C: prefetch recorded bindings for all changed serials at once
        // and climb parent frontiers level-by-level in batched hint queries.
        locator.prefetch(&initial)?;
        for ((side, tree), frontier) in [left, right].into_iter().enumerate().zip(frontiers) {
            let mut marked = HashSet::new();
            let dirty = &mut plan.dirty[side];
            if !locator.locate_batch(tree, dirty, &mut marked, frontier)? {
                return Ok(None);
            }
        }
        Ok(Some(plan))
    }
}

/// Climbs recorded bindings from changed inodes to the root, each binding
/// checked against the tree; one child's recorded bindings are asked once.
struct Locator<'r> {
    reader: &'r dyn AuthenticatedObjects,
    hints: &'r dyn BindingHints,
    recorded: HashMap<u64, Vec<(u64, PathName)>>,
}

impl Locator<'_> {
    fn prefetch(&mut self, children: &[u64]) -> ContentResult<()> {
        let missing: Vec<u64> = children
            .iter()
            .copied()
            .filter(|c| !self.recorded.contains_key(c))
            .collect();
        if missing.is_empty() {
            return Ok(());
        }
        let fetched = self.hints.bindings_of_many(&missing)?;
        for child in missing {
            self.recorded
                .entry(child)
                .or_insert_with(|| fetched.get(&child).cloned().unwrap_or_default());
        }
        Ok(())
    }

    /// Marks the paths of `frontier` in `tree` up to the root into `dirty`,
    /// batching binding-hint lookups once per depth level; false when any
    /// inode has fewer checked bindings than `need`.
    fn locate_batch(
        &mut self,
        tree: &TreeTable,
        dirty: &mut Dirty,
        marked: &mut HashSet<u64>,
        mut frontier: Vec<(u64, u64)>,
    ) -> ContentResult<bool> {
        let root = tree.root_serial();
        while !frontier.is_empty() {
            let mut current = Vec::with_capacity(frontier.len());
            for (child, need) in frontier.drain(..) {
                if child != root && marked.insert(child) {
                    current.push((child, need));
                }
            }
            if current.is_empty() {
                break;
            }
            let ids: Vec<u64> = current.iter().map(|(c, _)| *c).collect();
            self.prefetch(&ids)?;
            let mut next_frontier = Vec::new();
            for (child, need) in current {
                let bindings = self.recorded.get(&child).map(Vec::as_slice).unwrap_or(&[]);
                let mut found = 0;
                for (parent, name) in bindings {
                    if tree.lookup(self.reader, *parent, name)? == Some(child) {
                        found += 1;
                        dirty
                            .entry(*parent)
                            .or_default()
                            .insert(name.clone(), child);
                        if *parent != root && !marked.contains(parent) {
                            next_frontier.push((*parent, 1));
                        }
                    }
                }
                if found < need {
                    return Ok(false);
                }
            }
            frontier = next_frontier;
        }
        Ok(true)
    }
}

impl<'a> ChangeWalk<'a> {
    /// List only the descendants of an already resolved directory, as
    /// additions. Uses the same bounded windows as the two-tree walk.
    pub(crate) fn descendants(
        reader: &'a dyn AuthenticatedObjects,
        tree: &'a TreeTable,
        path: &str,
        dir: EntryFacts,
    ) -> ContentResult<Self> {
        let mut walk = Self::new(reader, tree, tree, None, None);
        walk.enter(&(path.to_owned(), None, Some(dir)))?;
        Ok(walk)
    }

    /// The walk of both whole trees. A resumed walk names the first component
    /// of its resume path as `from`, and the root lists from it.
    pub fn full(
        reader: &'a dyn AuthenticatedObjects,
        left: &'a TreeTable,
        right: &'a TreeTable,
        from: Option<&PathName>,
    ) -> ContentResult<Self> {
        let mut walk = Self::new(reader, left, right, None, None);
        walk.start(from)?;
        Ok(walk)
    }

    /// The walk of the changed entries `plan` holds. A resumed walk names the
    /// first component of its resume path as `from`, and the root visits only
    /// the names at or after it.
    pub fn planned(
        reader: &'a dyn AuthenticatedObjects,
        left: &'a TreeTable,
        right: &'a TreeTable,
        plan: &'a Plan,
        from: Option<&PathName>,
    ) -> ContentResult<Self> {
        let mut walk = Self::new(reader, left, right, Some(plan), None);
        walk.start(from)?;
        Ok(walk)
    }

    /// A planned walk with read-ahead sized for an output page. The walk can
    /// refill as often as it needs, including when the caller filters pairs.
    pub fn planned_page(
        reader: &'a dyn AuthenticatedObjects,
        left: &'a TreeTable,
        right: &'a TreeTable,
        plan: &'a Plan,
        from: Option<&PathName>,
        limit: usize,
    ) -> ContentResult<Self> {
        // The resume component and the next qualifying pair can both be needed.
        let window = limit.saturating_add(2).min(WINDOW);
        let mut walk = Self::new(reader, left, right, Some(plan), Some(window));
        walk.start(from)?;
        Ok(walk)
    }

    fn new(
        reader: &'a dyn AuthenticatedObjects,
        left: &'a TreeTable,
        right: &'a TreeTable,
        plan: Option<&'a Plan>,
        window: Option<usize>,
    ) -> Self {
        Self {
            reader,
            sides: [left, right],
            plan,
            stack: Vec::new(),
            window,
            ahead: ReadAhead::new(
                window
                    .filter(|&limit| limit < WINDOW)
                    .unwrap_or(READ_AHEAD_PAGES),
            ),
            bounds: None,
            foreseen: HashSet::new(),
            prelocate: false,
        }
    }

    /// This walk, a planned page's, with the pages of its next windows of
    /// names read together ([`super::ahead`]), as many names as the page's
    /// window. `resume` is the path the page starts after; the caller enters
    /// nothing but what lies in `scope` or on the way to it. A page that
    /// cannot be read ahead ends the walk, though the caller may have stopped
    /// before it.
    pub fn reading_ahead(mut self, resume: Option<&'a str>, scope: Option<&'a str>) -> Self {
        self.bounds = Some(Bounds { resume, scope });
        self
    }

    /// Before `frame` reads its next window of names: reads it and the
    /// windows after it, unless an earlier window's read took it along.
    fn read_ahead(&mut self, frame: &Frame<'a>) -> ContentResult<()> {
        let (Some(bounds), Some(plan), Some(names)) = (self.bounds, self.plan, self.window) else {
            return Ok(());
        };
        let Some(next) = frame.folder().and_then(|folder| folder.next()) else {
            return Ok(());
        };
        if self.foreseen.remove(&next) {
            return Ok(());
        }
        let folders = self.stack.iter().chain([frame]);
        let folders = folders.filter_map(Frame::folder).collect();
        let windows = ahead::windows(plan, folders, bounds, names, WINDOW_BYTES);
        self.foreseen = windows
            .iter()
            .skip(1)
            .filter_map(ahead::Window::key)
            .collect();
        ahead::read(self.reader, self.sides, &windows)
    }

    /// This walk, for a caller that enters every folder it is handed: each
    /// window of a full listing (at most [`WINDOW`] names) locates the
    /// listings of its folders, both sides, in one demand through
    /// [`AuthenticatedObjects::prelocate`] before they are entered, so
    /// entering them sends no locate of its own (#355). At most 2 x
    /// [`WINDOW`] ids, dropped with the window. A planned walk is unchanged:
    /// it enters only the folders that changed. The walk is depth first, so
    /// when a window's first folder holds more entries than the reader's
    /// locator cache, the others' prelocated listings can be evicted before
    /// they are entered; each then locates its listing on its own, as
    /// without this.
    pub fn prelocating(mut self) -> Self {
        self.prelocate = true;
        self
    }

    /// The listing roots of the folders in `ready`, both sides, in one
    /// demand; fewer than two are left to the reads.
    fn prelocate_listings(&self, ready: &VecDeque<Child>) -> ContentResult<()> {
        let mut ids: Vec<ObjectId> = ready
            .iter()
            .flat_map(|(_, entries)| entries.iter().flatten())
            .filter(|entry| entry.value.kind == InodeKind::Directory)
            .map(|entry| entry.value.content_root)
            .collect();
        ids.sort_unstable();
        ids.dedup();
        if ids.len() < 2 {
            return Ok(());
        }
        self.reader.prelocate(&ids)
    }

    /// Enters the two root directories; the roots themselves are not yielded.
    fn start(&mut self, from: Option<&PathName>) -> ContentResult<()> {
        let root = |tree: &TreeTable| -> ContentResult<Option<EntryFacts>> {
            let serial = tree.root_serial();
            Ok(tree
                .value(self.reader, serial)?
                .map(|value| EntryFacts { serial, value }))
        };
        let pair = ("/".to_owned(), root(self.sides[0])?, root(self.sides[1])?);
        self.enter_from(&pair, from)
    }

    /// Both sides' entries of the bound `names`, values read in one batch per side.
    fn bound(&self, names: Vec<Bound>) -> ContentResult<VecDeque<Child>> {
        let mut values: [Vec<Option<InodeValue>>; 2] = [Vec::new(), Vec::new()];
        for (side, values) in values.iter_mut().enumerate() {
            let serials = names
                .iter()
                .filter_map(|(_, serials)| serials[side])
                .collect::<Vec<_>>();
            *values = self.sides[side].values(self.reader, &serials)?;
        }
        let mut cursor = [values[0].iter(), values[1].iter()];
        let mut out = VecDeque::with_capacity(names.len());
        for (name, serials) in names {
            let mut entries = [None, None];
            for side in 0..2 {
                if let Some(serial) = serials[side] {
                    let value = cursor[side]
                        .next()
                        .copied()
                        .flatten()
                        .ok_or(ContentError::InvalidRecord("bound inode record"))?;
                    entries[side] = Some(EntryFacts { serial, value });
                }
            }
            out.push_back((name, entries));
        }
        Ok(out)
    }

    /// The next window of a full-listing frame, merged by name.
    fn refill(&self, listings: &mut [Option<Listing>; 2]) -> ContentResult<Vec<Bound>> {
        for listing in listings.iter_mut().flatten() {
            if listing.page.is_empty() && !listing.exhausted {
                let page = list_after(
                    self.reader,
                    DirectoryRoot(listing.root),
                    listing.after.as_ref(),
                    WINDOW,
                    WINDOW_BYTES,
                    &mut DirectoryReadWork::default(),
                )?;
                listing.exhausted = page.continuation.is_none();
                listing.after = page.continuation;
                listing.page.extend(page.entries);
            }
        }
        // Names up to the smaller last name of an unfinished side are complete
        // on both sides.
        let bound = listings
            .iter()
            .flatten()
            .filter(|listing| !listing.exhausted)
            .filter_map(|listing| listing.page.back().map(|(name, _)| name.clone()))
            .min();
        let mut merged: BTreeMap<PathName, [Option<u64>; 2]> = BTreeMap::new();
        for (side, listing) in listings.iter_mut().enumerate() {
            let Some(listing) = listing else { continue };
            while let Some((name, _)) = listing.page.front() {
                if bound.as_ref().is_some_and(|bound| name > bound) {
                    break;
                }
                let (name, serial) = listing.page.pop_front().expect("front entry");
                merged.entry(name).or_default()[side] = Some(serial);
            }
        }
        Ok(merged.into_iter().collect())
    }

    /// The next path in component order, with both sides' entries.
    pub fn next_pair(&mut self) -> ContentResult<Option<Pair>> {
        loop {
            let Some(mut frame) = self.stack.pop() else {
                return Ok(None);
            };
            if frame.ready.is_empty() {
                let full = matches!(frame.children, Children::Full(_));
                self.read_ahead(&frame)?;
                let names = match &mut frame.children {
                    Children::Full(listings) => self.refill(listings)?,
                    Children::Planned(plan) => {
                        plan.refill(self.reader, &mut self.ahead, self.window)?
                    }
                };
                frame.ready = self.bound(names)?;
                if self.prelocate && full {
                    self.prelocate_listings(&frame.ready)?;
                }
            }
            let Some((name, [left, right])) = frame.ready.pop_front() else {
                continue;
            };
            let path = join(&frame.path, &name);
            self.stack.push(frame);
            return Ok(Some((path, left, right)));
        }
    }

    /// Descends below `pair`, the pair just yielded, where it can differ.
    pub fn enter(&mut self, pair: &Pair) -> ContentResult<()> {
        self.enter_from(pair, None)
    }

    /// [`Self::enter`] for a resumed walk: only the names at or after `from`
    /// are visited, so a later page does not read the entries earlier pages
    /// listed. A listed directory starts at `from` itself, found by lookup,
    /// then lists after it (#364 item 4).
    pub fn enter_from(
        &mut self,
        (path, left, right): &Pair,
        from: Option<&PathName>,
    ) -> ContentResult<()> {
        let directory = |entry: &Option<EntryFacts>| {
            entry.filter(|entry| entry.value.kind == InodeKind::Directory)
        };
        let frame = match (directory(left), directory(right)) {
            (None, None) => return Ok(()),
            (Some(l), Some(r)) if l.serial == r.serial && self.plan.is_some() => {
                let plan = self.plan.expect("planned walk");
                let dirty = plan.names(l.serial, from);
                let roots = [l.value.content_root, r.value.content_root];
                let delta = (roots[0] != roots[1])
                    .then(|| Difference::new(Some(roots[0]), Some(roots[1]), from.cloned()));
                Frame {
                    path: path.clone(),
                    ready: VecDeque::new(),
                    children: Children::Planned(Planned {
                        serial: l.serial,
                        roots,
                        dirty,
                        delta,
                        next_changed: None,
                    }),
                }
            }
            (l, r) => {
                let mut listings = [None, None];
                for (listing, entry) in listings.iter_mut().zip([l, r]) {
                    let Some(entry) = entry else { continue };
                    let root = entry.value.content_root;
                    let mut page = VecDeque::new();
                    if let Some(from) = from {
                        if let Some(serial) = lookup(self.reader, DirectoryRoot(root), from)? {
                            page.push_back((from.clone(), serial));
                        }
                    }
                    *listing = Some(Listing {
                        root,
                        after: from.cloned(),
                        exhausted: false,
                        page,
                    });
                }
                Frame {
                    path: path.clone(),
                    ready: VecDeque::new(),
                    children: Children::Full(listings),
                }
            }
        };
        self.stack.push(frame);
        Ok(())
    }
}

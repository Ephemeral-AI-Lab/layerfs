//! Depth-first namespace traversal at immutable roots, in name order, with
//! one memo per walk and, for a glob, only the folders it can match.
use super::super::root;
use crate::lookup as args;
use crate::store::StorePorts;
use layerfs_content::{
    compare::memo::{Ahead, Memo},
    filesystem::tree::entries::EntryFacts,
    filesystem::{
        name::path::PathName,
        tree::{
            directory::{
                decode_directory_page,
                read::{list_after, DirectoryReadWork, ListingPage},
                DirectoryPage,
            },
            pages::DirectoryRoot,
        },
    },
    object::inode_leaf::{InodeKind, InodeValue},
    AuthenticatedObjects, ContentResult, ObjectId,
};
use layerfs_protocol::sdk::SdkRefusal;
use std::cell::Cell;
use std::collections::HashMap;

/// Names and inode demands acquired together, bounded independently of the tree.
const DIRECTORY_WINDOW: usize = 64;
pub(crate) const DIRECTORY_BYTES: usize = 8192;
/// A wide walk's names a page (#818 R6): where the Store pays a round trip
/// per demand (PostgreSQL), `file.grep` and `file.glob` let the page's byte
/// bound decide, up to this many names; `DIRECTORY_BYTES` is unchanged.
pub const WIDE_DIRECTORY_WINDOW: usize = 256;

/// How many folders the walk of a wide search reads together (#412), the one
/// it needs and those it comes to next, in its order: as many as it has come
/// to, at least and at most these. The first below the folder it starts from
/// it reads alone, so a search that ends there asks for no other; one that
/// ends early has read few folders it did not come to. Where a demand is no
/// round trip (SQLite), a search does so once it has come to [`ALONE`] folders
/// and while its page is nearly empty: what a page that fills soon would not
/// come to costs more than the folders together save. Any other walk reads a
/// folder when it comes to it.
const REACH: std::ops::RangeInclusive<usize> = 16..=64;
/// Folders a search reads one at a time at first, where that is no round trip.
const ALONE: usize = 256;
/// Leaf pages a folder's first window lies on at most, with the name behind
/// it: a page below a root page is filled to two fifths at least.
const WINDOW_LEAVES: usize = 3;
/// Names one read ahead lists at most. Each is on one inode page, so a demand
/// stays within 8 MiB of pages, as [`Level`](super::level::Level)'s does.
const AHEAD_NAMES: usize = 1_024;
/// Names of folders read ahead and not reached yet, past which the walk
/// reads one folder at a time.
const HELD_NAMES: usize = 4_096;
type Child = (PathName, u64, Option<InodeValue>);

/// One window of a folder: its entries, and the name the next one starts
/// after; none at the folder's end.
#[derive(Default)]
struct Page {
    entries: Vec<Child>,
    after: Option<PathName>,
}

/// Appends `name` onto `buf` matching `entries::join`, returning the previous length.
fn push_child(buf: &mut String, name: &PathName) -> usize {
    let saved = buf.len();
    if buf != "/" {
        buf.push('/');
    }
    buf.push_str(name.as_str());
    saved
}

/// One directory frame retains one bounded window and its next-name boundary.
struct Frame {
    /// Byte length of this directory's path prefix in `Walker::path`.
    len: usize,
    entry: EntryFacts,
    after: Option<PathName>,
    pending: std::vec::IntoIter<Child>,
    exhausted: bool,
}
impl Frame {
    fn new(len: usize, entry: EntryFacts) -> Self {
        Self {
            len,
            entry,
            after: None,
            pending: Vec::new().into_iter(),
            exhausted: false,
        }
    }
}

/// The literal leading folders of an anchored glob, such as `a/b/` for
/// `a/b/**/*.js`: every path it matches starts with them. `None` when the
/// pattern is unanchored or starts with a wildcard. Follows the rule syntax
/// of `merge::Rule::glob`: a leading `!` and a trailing `/` are dropped, a
/// `/` anywhere else anchors, and only `*` and `?` are wildcards.
pub fn leading(pattern: &str) -> Option<String> {
    let body = pattern.strip_prefix('!').unwrap_or(pattern);
    let body = body.strip_suffix('/').unwrap_or(body);
    if !body.contains('/') {
        return None;
    }
    let body = body.strip_prefix('/').unwrap_or(body);
    let literal = &body[..body.find(['*', '?']).unwrap_or(body.len())];
    Some(literal[..literal.rfind('/')? + 1].to_owned())
}

/// True when some path below the folder `path` can start with `folders`.
fn agrees(folders: &str, path: &str) -> bool {
    let path = path.trim_start_matches('/');
    path.is_empty()
        || path.starts_with(folders)
        || folders
            .strip_prefix(path)
            .is_some_and(|s| s.starts_with('/'))
}

pub struct Walker<'a> {
    /// Directory pages and the inode table's upper pages, read once per walk.
    memo: Memo<'a>,
    snap: &'a root::Snap,
    /// Reusable path buffer for the active stack and the last returned entry.
    path: String,
    stack: Vec<Frame>,
    top: Option<(String, EntryFacts)>,
    /// Folders every descended folder agrees with, from [`leading`].
    within: Option<String>,
    /// Names a directory page takes at most.
    window: usize,
    /// How it reads ahead; `None` for a walk that does not.
    reach: Option<std::ops::RangeInclusive<usize>>,
    /// Whether the page of a search is nearly empty; `None` where a demand is a
    /// round trip, which reads ahead in any case.
    few: Option<&'a Cell<bool>>,
    /// Folders the walk has come to.
    came: usize,
    /// First pages read before the walk reached their folders, by the
    /// folder's serial, and the names they hold.
    ahead: HashMap<u64, Page>,
    held: usize,
}
impl<'a> Walker<'a> {
    pub fn new(
        reader: &'a StorePorts,
        snap: &'a root::Snap,
        path: &str,
    ) -> Result<Self, SdkRefusal> {
        Self::within(reader, snap, path, None)
    }

    /// Resume in component order after a saved path. Ancestor directory frames
    /// start after their cursor component, while the cursor directory itself is
    /// entered before its children. Missing components on one side of a diff do
    /// not require walking that side's earlier siblings.
    pub fn after(
        reader: &'a StorePorts,
        snap: &'a root::Snap,
        path: &str,
        after: Option<&str>,
    ) -> Result<Self, SdkRefusal> {
        Self::new(reader, snap, path)?.resume(after, false)
    }

    /// Keep the strict cursor scope check even when the start is a file.
    pub(crate) fn resume(
        mut self,
        after: Option<&str>,
        inclusive: bool,
    ) -> Result<Self, SdkRefusal> {
        let Some(after) = after else {
            return Ok(self);
        };
        let path = match (&self.top, self.stack.first()) {
            (Some((path, _)), _) => path.as_str(),
            (_, Some(frame)) => &self.path[..frame.len],
            _ => return Ok(self),
        };
        let rest = if path == "/" {
            after.strip_prefix('/')
        } else if after == path {
            Some("")
        } else {
            after.strip_prefix(path).and_then(|s| s.strip_prefix('/'))
        }
        .ok_or_else(|| args::invalid("resume path is outside the query path"))?;
        if let Some((ref top_path, _)) = self.top {
            if !inclusive || top_path != after {
                self.top = None;
            }
            return Ok(self);
        }
        let mut components = rest.split('/').filter(|s| !s.is_empty()).peekable();
        while let Some(component) = components.next() {
            let name =
                PathName::new(component).map_err(|_| args::invalid("invalid resume component"))?;
            let Some(frame) = self.stack.last_mut() else {
                break;
            };
            self.path.truncate(frame.len);
            push_child(&mut self.path, &name);
            let parent = DirectoryRoot(frame.entry.value.content_root);
            let child = root::child(&self.memo, &self.snap.tree, parent, &name)?;
            frame.after = Some(name);
            let Some(entry) = child else {
                break;
            };
            if entry.value.kind != InodeKind::Directory {
                if inclusive && components.peek().is_none() {
                    self.top = Some((self.path.clone(), entry));
                }
                break;
            }
            if self
                .within
                .as_deref()
                .is_some_and(|w| !agrees(w, &self.path))
            {
                break;
            }
            self.stack.push(Frame::new(self.path.len(), entry));
        }
        Ok(self)
    }

    /// A walk that descends only into folders that agree with `within`. Its
    /// entries are the full walk's, less those no path starting with
    /// `within` can be, in the same order. A walk from above `within` starts
    /// at `within` itself: the folders on the way are shorter than it.
    /// Lookups, directory pages and inode values are read through `pages`.
    pub fn within(
        pages: &'a dyn AuthenticatedObjects,
        snap: &'a root::Snap,
        path: &str,
        within: Option<String>,
    ) -> Result<Self, SdkRefusal> {
        let memo = Memo::new(pages);
        let entry = root::existing(&memo, snap, path)?;
        Ok(Self::from_entry(memo, snap, path, entry, within))
    }

    /// [`Self::within`] from `path`'s entry, already looked up through
    /// `memo` (#818 R3): the call's one path walk is not repeated, and the
    /// walk reads its pages through the same memo.
    pub fn from_entry(
        memo: Memo<'a>,
        snap: &'a root::Snap,
        path: &str,
        entry: EntryFacts,
        within: Option<String>,
    ) -> Self {
        let (mut stack, mut top, mut buf) = (Vec::new(), None, String::new());
        if entry.value.kind != InodeKind::Directory {
            top = Some((path.to_owned(), entry));
        } else {
            match within.as_deref() {
                None => {
                    buf.push_str(path);
                    stack.push(Frame::new(buf.len(), entry));
                }
                Some(folders) if !agrees(folders, path) => {}
                Some(folders) => {
                    let deeper = format!("/{}", folders.trim_end_matches('/'));
                    let start = if deeper.len() > path.len() {
                        // A name the lookup refuses cannot be walked into.
                        root::find(&memo, &snap.tree, &deeper)
                            .ok()
                            .flatten()
                            .filter(|entry| entry.value.kind == InodeKind::Directory)
                            .map(|entry| (deeper, entry))
                    } else {
                        Some((path.to_owned(), entry))
                    };
                    if let Some((start_path, entry)) = start {
                        buf = start_path;
                        stack.push(Frame::new(buf.len(), entry));
                    }
                }
            }
        }
        Self {
            memo,
            snap,
            path: buf,
            stack,
            top,
            within,
            window: DIRECTORY_WINDOW,
            reach: None,
            few: None,
            came: 0,
            ahead: HashMap::new(),
            held: 0,
        }
    }

    /// [`Self::from_entry`] resumed at `after` in component order (`inclusive`
    /// re-emits `after` itself when it is a non-directory entry so callers like
    /// `file.grep` can resume mid-file; `!inclusive` resumes strictly after
    /// `after`, entering `after`'s children first if `after` is a directory).
    pub fn from_entry_after(
        memo: Memo<'a>,
        snap: &'a root::Snap,
        path: &str,
        entry: EntryFacts,
        within: Option<String>,
        after: Option<&str>,
        inclusive: bool,
    ) -> Result<Self, SdkRefusal> {
        let mut walker = Self::from_entry(memo, snap, path, entry, within);
        // Search may resume past a top-level file. Strict diff cursors
        // still validate scope in resume before skipping that file.
        if walker.top.is_some() && after.is_some_and(|cursor| cursor != path) {
            walker.top = None;
        }
        walker.resume(after, inclusive)
    }

    /// The walk of a search or an export of a Store that takes a round trip
    /// for each demand: pages of up to [`WIDE_DIRECTORY_WINDOW`] names, and
    /// the folders it comes to next read together ([`REACH`]).
    pub fn wide(mut self) -> Self {
        self.window = WIDE_DIRECTORY_WINDOW;
        self.reach = Some(REACH);
        self
    }

    /// Does not descend into the folder `path`, the entry [`Self::next`]
    /// just answered: a folder a search leaves out is not read.
    pub fn skip(&mut self, path: &str) {
        if self
            .stack
            .last()
            .is_some_and(|frame| self.path.get(..frame.len) == Some(path))
        {
            self.stack.pop();
        }
    }

    #[allow(clippy::should_implement_trait)]
    pub fn next(&mut self) -> Result<Option<(String, EntryFacts)>, SdkRefusal> {
        self.next_leaving(&|_| false)
    }

    /// Leave out excluded entries after checking their bindings but before
    /// making a frame. The same predicate keeps them out of read-ahead.
    pub fn next_leaving(
        &mut self,
        excluded: &impl Fn(&str) -> bool,
    ) -> Result<Option<(String, EntryFacts)>, SdkRefusal> {
        self.next_leaving_ref(excluded)
            .map(|opt| opt.map(|(path, entry)| (path.to_owned(), entry)))
    }

    /// Zero-allocation variant of [`Self::next_leaving`] borrowing the entry
    /// path from `Walker::path`.
    pub fn next_leaving_ref(
        &mut self,
        excluded: &impl Fn(&str) -> bool,
    ) -> Result<Option<(&str, EntryFacts)>, SdkRefusal> {
        if let Some((top_path, entry)) = self.top.take() {
            if !excluded(&top_path) {
                self.path = top_path;
                return Ok(Some((self.path.as_str(), entry)));
            }
        }
        loop {
            if let Some(frame) = self.stack.last() {
                self.path.truncate(frame.len);
            }
            let unread = |frame: &Frame| frame.pending.len() == 0 && !frame.exhausted;
            let page = match self.stack.last() {
                Some(frame) if unread(frame) => Some(self.page(excluded)?),
                _ => None,
            };
            let Some(frame) = self.stack.last_mut() else {
                return Ok(None);
            };
            if let Some(page) = page {
                frame.exhausted = page.after.is_none();
                frame.after = page.after;
                frame.pending = page.entries.into_iter();
            }
            let Some((name, serial, value)) = frame.pending.next() else {
                self.stack.pop();
                continue;
            };
            let saved = push_child(&mut self.path, &name);
            let value = value.ok_or_else(|| args::failed("missing bound inode"))?;
            if excluded(&self.path) {
                self.path.truncate(saved);
                continue;
            }
            let entry = EntryFacts { serial, value };
            if value.kind == InodeKind::Directory
                && self.within.as_deref().is_none_or(|w| agrees(w, &self.path))
            {
                self.stack.push(Frame::new(self.path.len(), entry));
            }
            return Ok(Some((self.path.as_str(), entry)));
        }
    }

    /// The next page of the folder on top of the stack: read ahead, or read
    /// now, its first one together with those of the folders after it.
    fn page(&mut self, excluded: &dyn Fn(&str) -> bool) -> Result<Page, SdkRefusal> {
        let Some(frame) = self.stack.last() else {
            return Ok(Page::default());
        };
        let (serial, folder) = (frame.entry.serial, frame.entry.value.content_root);
        if frame.after.is_none() {
            self.came += 1;
            if !self.ahead.contains_key(&serial) {
                self.together((serial, folder), excluded);
            }
            if let Some(page) = self.ahead.remove(&serial) {
                self.held -= page.entries.len();
                return Ok(page);
            }
        } else if self.few.is_some_and(Cell::get) {
            // A search that goes on in a folder takes what a page may hold.
            self.window = WIDE_DIRECTORY_WINDOW;
        }
        let after = self.stack.last().and_then(|frame| frame.after.as_ref());
        let mut pages = (self.list(&self.memo, folder, after))
            .and_then(|window| self.bound(&self.memo, vec![(serial, window)]))
            .map_err(args::content)?;
        Ok(pages.pop().unwrap_or_default().1)
    }

    /// Reads and holds the first page of `folder`, by its serial and root,
    /// and those of the folders after it, unless the walk is to read `folder`
    /// alone. A failure is met where the walk reaches the folder that failed:
    /// from here on it reads each alone, and what failed is not read again
    /// ([`Ahead`] over the call's caches).
    fn together(&mut self, folder: (u64, ObjectId), excluded: &dyn Fn(&str) -> bool) {
        let Some(reach) = &self.reach else { return };
        let more = self.came.clamp(*reach.start(), *reach.end()) - 1;
        // It has come to the folder it starts from and to this one.
        let first = self.came == 2;
        let alone = (self.few).is_some_and(|few| self.came < ALONE || !few.get());
        if first || alone || self.held >= HELD_NAMES {
            return;
        }
        let mut folders = self.upcoming(more, excluded);
        if folders.is_empty() {
            return;
        }
        folders.insert(0, folder);
        let ahead = Ahead(&self.memo);
        let windows = self.windows(&ahead, &folders);
        match windows.and_then(|windows| self.bound(&ahead, windows)) {
            Ok(pages) => {
                let names = pages.iter().map(|(_, page)| page.entries.len());
                self.held += names.sum::<usize>();
                self.ahead.extend(pages);
            }
            Err(_) => self.reach = None,
        }
    }

    /// One window of the names in `folder` after the name `after`.
    fn list(
        &self,
        reader: &dyn AuthenticatedObjects,
        folder: ObjectId,
        after: Option<&PathName>,
    ) -> ContentResult<ListingPage> {
        list_after(
            reader,
            DirectoryRoot(folder),
            after,
            self.window,
            DIRECTORY_BYTES,
            &mut DirectoryReadWork::default(),
        )
    }

    /// The first windows of `folders`: the root pages in one demand and, only
    /// if the first folder has more pages, the leaves of its window in a
    /// second one, with those of the others. None if it has pages between
    /// these: any demand here would be for the others alone. A folder that
    /// needs more than was read is left out, and so are those past
    /// [`AHEAD_NAMES`], where one of several pages counts as a full window.
    fn windows(
        &self,
        reader: &dyn AuthenticatedObjects,
        folders: &[(u64, ObjectId)],
    ) -> ContentResult<Vec<(u64, ListingPage)>> {
        let roots: Vec<ObjectId> = folders.iter().map(|(_, root)| *root).collect();
        let pages = reader.read_canonical_batch(&roots)?;
        let mut pages = (pages.iter())
            .map(|page| decode_directory_page(page))
            .peekable();
        let levels = match pages.peek() {
            Some(Ok(first)) => first.level(),
            _ => 0,
        };
        if levels > 1 {
            return Ok(Vec::new());
        }
        let (mut read, mut leaves, mut names) = (Vec::new(), Vec::new(), 0);
        for (folder, page) in folders.iter().zip(pages) {
            let (count, below) = match page? {
                DirectoryPage::Leaf { entries } => (entries.len().min(self.window), Vec::new()),
                DirectoryPage::Branch {
                    level: 1, children, ..
                } if levels == 1 => (self.window, children),
                DirectoryPage::Branch { .. } => continue,
            };
            names += count;
            if names > AHEAD_NAMES {
                break;
            }
            read.push(*folder);
            leaves.extend(below.iter().take(WINDOW_LEAVES).map(|(_, leaf)| *leaf));
        }
        // The caller's memo holds them for the listings.
        if !leaves.is_empty() {
            reader.read_canonical_batch(&leaves)?;
        }
        let list = |(serial, root)| Ok((serial, self.list(reader, root, None)?));
        read.into_iter().map(list).collect()
    }

    /// `windows` with the inode values of their names, read together.
    fn bound(
        &self,
        reader: &dyn AuthenticatedObjects,
        windows: Vec<(u64, ListingPage)>,
    ) -> ContentResult<Vec<(u64, Page)>> {
        let names = windows.iter().flat_map(|(_, window)| &window.entries);
        let serials: Vec<u64> = names.map(|(_, serial)| *serial).collect();
        let mut values = self.snap.tree.values(reader, &serials)?.into_iter();
        drop(serials);
        let pages = windows.into_iter().map(|(folder, window)| {
            let entries = (window.entries.into_iter())
                .zip(values.by_ref())
                .map(|((name, serial), value)| (name, serial, value))
                .collect();
            let after = window.continuation;
            (folder, Page { entries, after })
        });
        Ok(pages.collect())
    }

    /// The folders the walk comes to after the one on top of the stack, in
    /// its order, whose first pages are not held: `count` at most.
    fn upcoming(&self, count: usize, excluded: &dyn Fn(&str) -> bool) -> Vec<(u64, ObjectId)> {
        let mut folders = Vec::new();
        let mut buf = String::new();
        for frame in self.stack.iter().rev() {
            if frame.pending.len() == 0 {
                continue;
            }
            buf.clear();
            buf.push_str(&self.path[..frame.len]);
            let mut open = vec![(buf.len(), frame.pending.as_slice().iter())];
            while let Some((dir_len, children)) = open.last_mut() {
                if folders.len() == count {
                    return folders;
                }
                buf.truncate(*dir_len);
                let Some((name, serial, value)) = children.next() else {
                    open.pop();
                    continue;
                };
                let Some(value) = value.filter(|value| value.kind == InodeKind::Directory) else {
                    continue;
                };
                push_child(&mut buf, name);
                if self.within.as_deref().is_some_and(|w| !agrees(w, &buf)) || excluded(&buf) {
                    continue;
                }
                match self.ahead.get(serial) {
                    Some(page) => open.push((buf.len(), page.entries.iter())),
                    None => folders.push((*serial, value.content_root)),
                }
            }
        }
        folders
    }
}

pub fn walk(
    reader: &StorePorts,
    snap: &root::Snap,
    path: &str,
    visit: impl FnMut(&str, EntryFacts) -> Result<bool, SdkRefusal>,
) -> Result<(), SdkRefusal> {
    walk_within(reader, snap, path, None, visit)
}

/// [`walk_within`] from `path`'s entry, looked up through `memo`
/// ([`Walker::from_entry`]), leaving out every path `excluded` says, and
/// not descending into an excluded folder; its directory pages take at most
/// [`WIDE_DIRECTORY_WINDOW`] names when `wide` (#818 R6), and it then reads
/// the folders it comes to next together ([`REACH`]).
#[allow(clippy::too_many_arguments)]
pub fn walk_excluding<'a>(
    memo: Memo<'a>,
    snap: &'a root::Snap,
    path: &str,
    entry: EntryFacts,
    within: Option<String>,
    wide: bool,
    excluded: impl Fn(&str) -> bool,
    visit: impl FnMut(&str, EntryFacts) -> Result<bool, SdkRefusal>,
) -> Result<(), SdkRefusal> {
    walk_excluding_after(
        memo, snap, path, entry, within, wide, None, false, excluded, visit,
    )
}

/// [`walk_excluding`] resumed from `after` in component order (see
/// [`Walker::from_entry_after`]).
#[allow(clippy::too_many_arguments)]
pub fn walk_excluding_after<'a>(
    memo: Memo<'a>,
    snap: &'a root::Snap,
    path: &str,
    entry: EntryFacts,
    within: Option<String>,
    wide: bool,
    after: Option<&str>,
    inclusive: bool,
    excluded: impl Fn(&str) -> bool,
    visit: impl FnMut(&str, EntryFacts) -> Result<bool, SdkRefusal>,
) -> Result<(), SdkRefusal> {
    let none = Cell::new(false);
    let few = (!wide).then_some(&none);
    search(
        memo, snap, path, entry, within, few, after, inclusive, excluded, visit,
    )
}

/// [`walk_excluding_after`] of a search that fills a page: `few` says whether
/// the page is nearly empty, and is `None` for a `wide` one.
#[allow(clippy::too_many_arguments)]
pub fn search<'a>(
    memo: Memo<'a>,
    snap: &'a root::Snap,
    path: &str,
    entry: EntryFacts,
    within: Option<String>,
    few: Option<&'a Cell<bool>>,
    after: Option<&str>,
    inclusive: bool,
    excluded: impl Fn(&str) -> bool,
    mut visit: impl FnMut(&str, EntryFacts) -> Result<bool, SdkRefusal>,
) -> Result<(), SdkRefusal> {
    let mut walker = Walker::from_entry_after(memo, snap, path, entry, within, after, inclusive)?;
    if few.is_none() {
        walker = walker.wide();
    } else {
        walker.reach = Some(REACH);
        walker.few = few;
    }
    if walker
        .stack
        .last()
        .is_some_and(|frame| excluded(&walker.path[..frame.len]))
    {
        walker.stack.pop();
    }
    while let Some((path, entry)) = walker.next_leaving_ref(&excluded)? {
        if !visit(path, entry)? {
            break;
        }
    }
    Ok(())
}

/// [`walk`] through a [`Walker::within`].
pub fn walk_within(
    pages: &dyn AuthenticatedObjects,
    snap: &root::Snap,
    path: &str,
    within: Option<String>,
    mut visit: impl FnMut(&str, EntryFacts) -> Result<bool, SdkRefusal>,
) -> Result<(), SdkRefusal> {
    let mut walker = Walker::within(pages, snap, path, within)?;
    while let Some((path, entry)) = walker.next()? {
        if !visit(&path, entry)? {
            break;
        }
    }
    Ok(())
}

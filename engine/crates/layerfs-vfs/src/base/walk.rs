//! Directories a walk of a cold tree reads ahead.
//!
//! A cold directory costs the walk that comes to it one demand for its page,
//! one for its entries' values and, when the walk looks at its files, one for
//! their lengths, and the walk waits for each. So the directories a walk has
//! still ahead of it are kept in the order it comes to them, as far as what
//! was read names them ([`Walks`]), and the lookup of one of them first reads
//! a window: this directory and the ones after it, all their pages in one
//! demand, their entries' values in one, and the lengths of their files in one
//! if the walk has looked at files. The lookup then finds what it needs in
//! memory.
//!
//! A path down the tree is no walk. A lookup tells one that comes to the very
//! directory listed next, past all that lies below the one before it; from
//! there on that walk reads ahead. What a window reads is cached like any
//! other object, and a walk that ends leaves one window at most that nothing
//! used.
use crate::base::streams::{Binding, Sibling, SIBLING_PREFETCH_MIN_CACHE};
use crate::{BaseView, CanonicalClient, WorkspaceResult};
use layerfs_content::filesystem::limits::MINIMUM_INODE_LEAF_ROWS;
use layerfs_content::filesystem::tree::directory::{
    list_after, root_shape, root_shapes, visit_after_bytes, DirectoryReadWork,
};
use layerfs_content::filesystem::tree::inode::{visit_many, InodeReadWork};
use layerfs_content::filesystem::{DirectoryRoot, PathName, Resolved};
use layerfs_content::object::inode_leaf::InodeKind;
use layerfs_content::{ContentError, ContentResult, ObjectId};
use std::collections::{BTreeSet, VecDeque};
use std::sync::Arc;

/// Directories in a walk's first window and in every later one.
const WINDOWS: [usize; 2] = [8, 64];
/// Entries of all the directories of one window: as many as one planned
/// level asks the values of.
const WINDOW_ENTRIES: usize = BaseView::PLAN_SERIALS;
/// Directories kept of one walk's way ahead: 4 KiB.
const KEPT: usize = 512;
/// Walks kept, whatever the number of Workspaces: about 1.2 MiB at most.
const WALKS: usize = 256;
/// Walks looked through for the nearest one, the last heard of first: the
/// cache's lock is held meanwhile.
const SEARCHED: usize = 32;
/// Entries of one directory looked through for the directories among them,
/// and their encoded bytes. One row is at most 265 bytes.
const LISTED_ENTRIES: usize = 256;
const LISTED_BYTES: usize = 64 * 1024;
/// Multi-leaf directory scans tracked across all Workspaces (at most ~19 KiB).
const DIR_SCANS: usize = 32;
/// Directories whose looked-at pages are kept, across all Workspaces.
const FOLDERS: usize = 32;
/// Pages of a directory looked at in one demand, about 256 names each: as
/// many names as one planned level asks the values of.
const LEAVES_AT_ONCE: usize = 4;
/// Most serials one bounded inode-leaf prefetch wave examines from cached
/// directory leaves (matches 32 directory leaves of ~256 entries).
const PREFETCH_INODE_SERIALS: usize = 8_192;
/// Most distinct `serial / MINIMUM_INODE_LEAF_ROWS` spans one inode-leaf
/// prefetch wave covers, keeping scattered serials within one bounded wave.
const MAX_INODE_SPANS: usize = 160;
/// Most inode pages demanded per wave when warming cached directory entries
/// (at most 2 MiB of 8 KiB pages).
const PREFETCH_INODE_PAGES: usize = 256;

/// Bounded per-directory sequential scan state for multi-leaf sibling reads.
#[derive(Default)]
pub(crate) struct DirScans(VecDeque<DirScan>);

struct DirScan {
    dir: Binding,
    last_end: Option<Vec<u8>>,
    expected_next: Option<Vec<u8>>,
    streak: u8,
    prefetched_until: Option<Vec<u8>>,
}

/// How a sibling miss in a multi-leaf directory relates to the last window.
pub(crate) enum SiblingScan {
    /// Exact continuation at the entry immediately after the previous window.
    Sequential {
        streak: u8,
        prefetched_until: Option<Vec<u8>>,
    },
    /// Forward of the previous window end; caller checks a short cached prefix
    /// to allow intervening subdirectories or symlinks without extra I/O.
    CheckAfter {
        last_end: Vec<u8>,
        streak: u8,
        prefetched_until: Option<Vec<u8>>,
    },
    /// First miss or non-sequential jump.
    Reset,
}

impl DirScans {
    pub(crate) fn check_sibling_miss(&self, dir: Binding, name: &[u8]) -> SiblingScan {
        let Some(scan) = self.0.iter().rev().find(|scan| scan.dir == dir) else {
            return SiblingScan::Reset;
        };
        if scan.expected_next.as_deref() == Some(name) {
            return SiblingScan::Sequential {
                streak: scan.streak.saturating_add(1),
                prefetched_until: scan.prefetched_until.clone(),
            };
        }
        if let Some(last_end) = scan.last_end.as_deref().filter(|end| name > *end) {
            return SiblingScan::CheckAfter {
                last_end: last_end.to_vec(),
                streak: scan.streak.saturating_add(1),
                prefetched_until: scan.prefetched_until.clone(),
            };
        }
        SiblingScan::Reset
    }

    pub(crate) fn record_sibling_window(
        &mut self,
        dir: Binding,
        streak: u8,
        last_end: Option<Vec<u8>>,
        expected_next: Option<Vec<u8>>,
        prefetched_until: Option<Vec<u8>>,
    ) {
        if let Some(at) = self.0.iter().position(|scan| scan.dir == dir) {
            self.0.remove(at);
        }
        if self.0.len() == DIR_SCANS {
            self.0.pop_front();
        }
        self.0.push_back(DirScan {
            dir,
            last_end,
            expected_next,
            streak,
            prefetched_until,
        });
    }
}

/// The directories whose files were asked for last, for programs that go
/// through one against the order of its names, as one with a stack of its own
/// does. [`DirScans`] has nothing for them: all it reads lies after the name
/// asked for, where they have been.
#[derive(Default)]
pub(crate) struct Folders(VecDeque<(Binding, Seen)>);

/// The whole pages of one directory that were looked at, by the branch above
/// them.
#[derive(Clone, Default)]
pub(crate) struct Seen {
    /// The name asked for last.
    last: Option<Box<[u8]>>,
    /// Looks that went back one after the other.
    times: u8,
    /// Whether a program goes back here: two looks did, or the first one came
    /// from a folder where it did, and none went forward since.
    sure: bool,
    branch: Option<ObjectId>,
    /// One bit for each child of `branch`.
    taken: Vec<u64>,
}
impl Seen {
    /// How many pages to take beside the one asked for: none for the first
    /// files a program asks of a directory, more once it keeps coming back.
    pub(crate) fn more(&self) -> usize {
        match self.times {
            0..=3 => 0,
            4..=6 => 1,
            _ => LEAVES_AT_ONCE - 1,
        }
    }
    pub(crate) fn holds(&self, branch: ObjectId, place: usize) -> bool {
        self.branch == Some(branch)
            && (self.taken.get(place / 64)).is_some_and(|bits| (bits >> (place % 64)) & 1 == 1)
    }
}
impl Folders {
    /// Notes a look for `name` in `folder`, whose length nothing remembers.
    /// What was seen of the folder, when a program goes back through it. One
    /// look back does not tell: of files asked for in no order, every other one
    /// lies before the last.
    pub(crate) fn look(&mut self, folder: Binding, name: &[u8]) -> Option<Seen> {
        let at = self.0.iter().rposition(|(seen, _)| *seen == folder);
        let mut seen = at
            .and_then(|at| self.0.remove(at))
            .map_or_else(Seen::default, |(_, seen)| seen);
        match seen.last.as_deref() {
            Some(last) if name < last => {
                seen.times = seen.times.saturating_add(1);
                seen.sure |= seen.times > 1;
            }
            Some(_) => (seen.times, seen.sure) = (0, false),
            None => {
                seen.sure = self.0.back().is_some_and(|(_, before)| before.sure);
                seen.times = u8::from(seen.sure);
            }
        }
        seen.last = Some(name.into());
        if self.0.len() == FOLDERS {
            self.0.pop_front();
        }
        self.0.push_back((folder, seen.clone()));
        seen.sure.then_some(seen)
    }
    /// The pages at `places` of `branch` were looked at.
    pub(crate) fn took(&mut self, folder: Binding, branch: ObjectId, places: &[usize]) {
        let Some((_, seen)) = self.0.iter_mut().rev().find(|(seen, _)| *seen == folder) else {
            return;
        };
        if seen.branch != Some(branch) {
            seen.branch = Some(branch);
            seen.taken.clear();
        }
        for place in places {
            if seen.taken.len() <= place / 64 {
                seen.taken.resize(place / 64 + 1, 0);
            }
            seen.taken[place / 64] |= 1 << (place % 64);
        }
    }
}

/// The walks one cache allowance follows, the one heard of last at the end.
/// They live with the cache and not with a client, as its read streams do.
#[derive(Default)]
pub(crate) struct Walks(VecDeque<Walk>);

/// One walk of the tree at `root`, its directories by serial.
#[derive(Clone)]
struct Walk {
    root: ObjectId,
    /// The directory it came to last.
    last: u64,
    /// The directories it has still to come to, the next one at the end.
    ahead: Vec<u64>,
    /// Where the bottom of `ahead` continues in its parent when memory or the
    /// listing window stopped before that directory's end.
    more: Option<(u64, PathName)>,
    /// Which of [`WINDOWS`] it reads next: the first until it is known.
    window: usize,
    looks_at_files: bool,
    /// The directories of its last window, when that asked for no lengths.
    unmeasured: Vec<u64>,
    /// The last directory with files whose lengths it asked for.
    measured: Option<u64>,
}
impl Walk {
    fn new(root: ObjectId) -> Self {
        Self {
            root,
            last: 0,
            ahead: Vec::new(),
            more: None,
            window: 0,
            looks_at_files: false,
            unmeasured: Vec::new(),
            measured: None,
        }
    }
}

impl Walks {
    /// The walk that comes to `directory`, an entry of `parent`, and whether
    /// it had this very one next. If none had, it is the walk that came to
    /// `parent` last and goes down, or a new one: walks of one tree each keep
    /// their own way. A new one takes over what the nearest walk with
    /// `directory` ahead has after it, and reads ahead once it comes to that.
    fn coming_to(&mut self, root: ObjectId, parent: u64, directory: u64) -> (Walk, bool) {
        let next = |walk: &Walk| walk.root == root && walk.ahead.last() == Some(&directory);
        let down = |walk: &Walk| {
            walk.root == root && walk.last == parent && !walk.ahead.contains(&directory)
        };
        let at = self.0.iter().position(next);
        let is_next = at.is_some();
        let at = at.or_else(|| self.0.iter().position(down));
        if let Some(walk) = at.and_then(|at| self.0.remove(at)) {
            return (walk, is_next);
        }
        let passed = |walk: &Walk| walk.ahead.iter().rev().position(|next| *next == directory);
        let nearest = (self.0.iter().rev().take(SEARCHED))
            .filter(|walk| walk.root == root)
            .filter_map(|walk| Some((passed(walk)?, walk)))
            .min_by_key(|(passed, _)| *passed);
        let mut walk = nearest.map_or_else(|| Walk::new(root), |(_, walk)| walk.clone());
        walk.more = None;
        walk.window = 0;
        walk.unmeasured.clear();
        walk.measured = None;
        (walk, false)
    }

    fn keep(&mut self, mut walk: Walk) {
        // Without what it comes to last.
        if walk.ahead.capacity() > KEPT {
            let drop = walk.ahead.len().saturating_sub(KEPT);
            if drop > 0 {
                walk.more = None;
            }
            walk.ahead = walk.ahead.split_off(drop);
        }
        if self.0.len() == WALKS {
            self.0.pop_front();
        }
        self.0.push_back(walk);
    }

    /// Notes that a walk looks at a file of `directory`, and returns the
    /// directories its last window read without lengths.
    fn looking_at_files(&mut self, root: ObjectId, directory: u64) -> Vec<u64> {
        let walk = (self.0.iter_mut())
            .filter(|walk| walk.root == root && !walk.looks_at_files)
            .find(|walk| walk.last == directory || walk.unmeasured.contains(&directory));
        walk.map_or_else(Vec::new, |walk| {
            walk.looks_at_files = true;
            std::mem::take(&mut walk.unmeasured)
        })
    }
    /// The walk that looked at a file of `directory` has the lengths of its last
    /// window, whose last directory with files is `last`.
    fn measured(&mut self, root: ObjectId, directory: u64, last: Option<u64>) {
        let walk = (self.0.iter_mut()).find(|walk| walk.root == root && walk.last == directory);
        if let Some(walk) = walk {
            walk.measured = last;
        }
    }
}

/// One directory of a window, with all its entries.
struct Listed {
    serial: u64,
    entries: Vec<(PathName, Resolved)>,
}
impl Listed {
    fn of(&self, kind: InodeKind) -> impl DoubleEndedIterator<Item = (&PathName, Resolved)> {
        (self.entries.iter())
            .filter(move |(_, entry)| entry.value.kind == kind)
            .map(|(name, entry)| (name, *entry))
    }
}

impl BaseView {
    /// Brings a walk to the cold directory `found`, `name` in `parent`, before
    /// its lookup reads it, and reads the walk's window there. A window only
    /// guesses: an object it cannot read is no failure of the lookup, which
    /// reads what it needs itself. A demand that fails as a whole is, and the
    /// lookup's own demand is answered with it.
    pub(crate) fn walk_to(&self, parent: u64, name: &PathName, found: u64) {
        // A client that cannot read from the Store reads nothing ahead and
        // must not move a walk that the client which can follows.
        if self.client().resident {
            return;
        }
        let _ = self.come_to(parent, name, found);
    }

    fn come_to(&self, parent: u64, name: &PathName, found: u64) -> WorkspaceResult<()> {
        let client = self.client();
        let root = self.identity().0;
        let (mut walk, next) = client.state()?.walks.coming_to(root, parent, found);
        match walk.ahead.iter().rposition(|ahead| *ahead == found) {
            Some(at) => walk.ahead.truncate(at + 1),
            None => {
                // As far as memory says what follows it in its parent.
                let empty = walk.ahead.is_empty();
                let (after, more) = self.in_memory().directories_in_memory(parent, name);
                walk.ahead.extend(after.into_iter().rev());
                walk.ahead.push(found);
                if empty {
                    walk.more = more.map(|cursor| (parent, cursor));
                }
            }
        }
        walk.last = found;
        let read = if next || walk.window > 0 {
            self.with_client(client.guessing()).read_window(&mut walk)
        } else {
            walk.ahead.pop();
            Ok(())
        };
        client.state()?.walks.keep(walk);
        read
    }

    /// This view, of what is in memory alone.
    pub(crate) fn in_memory(&self) -> Self {
        let cache = self.client().cache.clone();
        self.with_client(Arc::new(CanonicalClient::resident(cache)))
    }

    /// Warms inode pages for cached directory entries past `after` in one
    /// bounded guessing wave per level without reading directory pages or
    /// touching `InodeMemo`. Returns the last warmed name.
    pub(crate) fn warm_directory_inodes(
        &self,
        parent: u64,
        after: Option<&[u8]>,
    ) -> Option<Vec<u8>> {
        let client = self.client();
        if client.is_resident() || client.cache_capacity() < SIBLING_PREFETCH_MIN_CACHE {
            return None;
        }
        let in_memory = self.in_memory();
        let directory = in_memory.inode(parent).ok()?.value;
        if directory.kind != InodeKind::Directory {
            return None;
        }
        let dir_root = DirectoryRoot(directory.content_root);
        if !root_shape(in_memory.client().as_ref(), dir_root).is_ok_and(|(level, _)| level > 0) {
            return None;
        }
        let mut serials = Vec::new();
        let mut spans = BTreeSet::new();
        let mut last_name = Vec::new();
        let _ = visit_after_bytes(
            in_memory.client().as_ref(),
            dir_root,
            after,
            &mut DirectoryReadWork::default(),
            |name, serial| {
                let span = serial / MINIMUM_INODE_LEAF_ROWS;
                if serials.len() >= PREFETCH_INODE_SERIALS
                    || (!spans.contains(&span) && spans.len() >= MAX_INODE_SPANS)
                {
                    return Ok(false);
                }
                spans.insert(span);
                serials.push(serial);
                last_name.clear();
                last_name.extend_from_slice(name.as_bytes());
                Ok(true)
            },
        );
        if serials.is_empty() {
            return None;
        }
        let guessing = client.guessing();
        visit_many(
            guessing.as_ref(),
            self.table(),
            &serials,
            PREFETCH_INODE_PAGES,
            &mut InodeReadWork::default(),
            |_, _| {},
        )
        .ok()?;
        (!last_name.is_empty()).then_some(last_name)
    }

    fn read_window(&self, walk: &mut Walk) -> WorkspaceResult<()> {
        let size = WINDOWS[walk.window];
        walk.window = (walk.window + 1).min(WINDOWS.len() - 1);
        let in_memory = self.in_memory();
        let mut cold = Vec::new();
        let mut refilled = false;
        for _ in 0..2 * size {
            if walk.ahead.is_empty() && !refilled {
                refilled = true;
                if let Some((parent, after)) = walk.more.take() {
                    let (dirs, next_after) = self.directories_after(parent, Some(&after))?;
                    walk.more = next_after.map(|cursor| (parent, cursor));
                    walk.ahead.extend(dirs.into_iter().rev());
                }
            }
            let Some(serial) = walk.ahead.pop() else {
                break;
            };
            match in_memory.directories(serial, None) {
                // Something else read it: the ones below it are next.
                Ok(below) => walk.ahead.extend(below.into_iter().rev()),
                Err(_) => cold.push(serial),
            }
            if cold.len() == size {
                break;
            }
        }
        let (read, left) = self.listed(&cold)?;
        walk.ahead.extend(left.into_iter().rev());
        for directory in read.iter().rev() {
            let below = directory.of(InodeKind::Directory).rev();
            walk.ahead.extend(below.map(|(_, entry)| entry.serial));
        }
        if walk.looks_at_files {
            walk.measured = self.measure(&read, walk.measured)?;
            return Ok(());
        }
        walk.unmeasured = read.iter().map(|directory| directory.serial).collect();
        Ok(())
    }

    /// A lookup comes to a file of `directory` whose length nothing asked for
    /// yet: a walk that did not look at files before does now, and the lengths
    /// its last window left out are asked for.
    pub(crate) fn look_at_files(&self, directory: u64) {
        // A memory-only client cannot ask for lengths, so it must not take the
        // walk's unmeasured window from the client that can.
        if self.client().resident {
            return;
        }
        let _ = self.measure_read(directory);
    }

    fn measure_read(&self, directory: u64) -> WorkspaceResult<()> {
        let client = self.client();
        let root = self.identity().0;
        let window = client.state()?.walks.looking_at_files(root, directory);
        if window.is_empty() {
            return Ok(());
        }
        let view = self.with_client(client.guessing());
        let last = view.measure(&view.listed(&window)?.0, None)?;
        client.state()?.walks.measured(root, directory, last);
        Ok(())
    }

    /// Remembers the lengths of the files of `read`, asked for in one demand, and
    /// that these directories follow `before`. The last one with files.
    fn measure(&self, read: &[Listed], mut before: Option<u64>) -> WorkspaceResult<Option<u64>> {
        let client = self.client();
        let files = read
            .iter()
            .flat_map(|directory| directory.of(InodeKind::RegularFile));
        let roots: Vec<ObjectId> = files.map(|(_, file)| file.value.content_root).collect();
        client.provide_lengths(&roots)?;
        for directory in read {
            let siblings: Vec<Sibling<'_>> = directory
                .of(InodeKind::RegularFile)
                .filter(|(_, file)| file.value.namespace_ref_count == 1)
                .map(|(name, file)| Sibling {
                    name: name.as_bytes(),
                    serial: file.serial,
                    root: file.value.content_root,
                })
                .collect();
            client.remember_siblings((self.identity().0, directory.serial), &siblings)?;
            if !siblings.is_empty() {
                let mut state = client.state()?;
                if let Some(before) = before {
                    state
                        .streams
                        .follows((self.identity().0, before), directory.serial);
                }
                before = Some(directory.serial);
            }
        }
        Ok(before)
    }

    /// Directories following `after` in `directory` that are already in memory,
    /// plus the last checked name when the parent continues past what is cached.
    fn directories_in_memory(
        &self,
        directory: u64,
        after: &PathName,
    ) -> (Vec<u64>, Option<PathName>) {
        let mut page = None;
        for limit in [LISTED_ENTRIES, 64, 16, 4, 1] {
            if let Ok(found) = self.list(directory, Some(after), limit, LISTED_BYTES) {
                page = Some(found);
                break;
            }
        }
        let Some(page) = page else {
            return (Vec::new(), None);
        };
        let mut dirs = Vec::new();
        let mut last_checked = None;
        let mut truncated = false;
        for (name, serial) in &page.entries {
            match self.inode(*serial) {
                Ok(resolved) => {
                    last_checked = Some(name.clone());
                    if resolved.value.kind == InodeKind::Directory {
                        dirs.push(*serial);
                    }
                }
                Err(_) => {
                    truncated = true;
                    break;
                }
            }
        }
        let more = if truncated {
            last_checked.or_else(|| Some(after.clone()))
        } else {
            page.continuation
        };
        (dirs, more)
    }

    /// The directories among the next entries of `directory` after `after`,
    /// in listing order, with the continuation name when more entries follow.
    fn directories_after(
        &self,
        directory: u64,
        after: Option<&PathName>,
    ) -> ContentResult<(Vec<u64>, Option<PathName>)> {
        let page = self.list(directory, after, LISTED_ENTRIES, LISTED_BYTES)?;
        let serials: Vec<u64> = page.entries.iter().map(|(_, serial)| *serial).collect();
        let values = self.values(&serials)?;
        let table = self.table().root;
        let client = self.client();
        let mut dirs = Vec::new();
        for (serial, value) in serials.into_iter().zip(values) {
            if let Some(value) = value {
                client.remember_inode(table, serial, value);
                if value.kind == InodeKind::Directory {
                    dirs.push(serial);
                }
            }
        }
        Ok((dirs, page.continuation))
    }

    /// The directories among the next entries of `directory` after `after`,
    /// in listing order.
    fn directories(&self, directory: u64, after: Option<&PathName>) -> ContentResult<Vec<u64>> {
        self.directories_after(directory, after)
            .map(|(dirs, _)| dirs)
    }

    /// The inodes of `serials`, their values in one wave.
    fn resolved(&self, serials: &[u64]) -> ContentResult<Vec<Resolved>> {
        let values = self.values(serials)?;
        (serials.iter().zip(values))
            .map(|(serial, value)| {
                let value = value.ok_or(ContentError::InvalidRecord("bound inode is absent"))?;
                Ok(Resolved {
                    serial: *serial,
                    value,
                })
            })
            .collect()
    }

    /// All entries of `directories`, [`WINDOW_ENTRIES`] at most: their pages
    /// in one demand, the entries' values in one wave. Then the serials of
    /// those there was no room for; one that no window holds is in neither.
    fn listed(&self, directories: &[u64]) -> ContentResult<(Vec<Listed>, Vec<u64>)> {
        let client = self.client();
        let table = self.table().root;
        let directories = self.resolved(directories)?;
        let roots: Vec<DirectoryRoot> = directories
            .iter()
            .map(|directory| DirectoryRoot(directory.value.content_root))
            .collect();
        let shapes = root_shapes(client.as_ref(), &roots)?;
        let work = &mut DirectoryReadWork::default();
        let mut room = WINDOW_ENTRIES;
        let (mut pages, mut serials, mut left) = (Vec::new(), Vec::new(), Vec::new());
        for ((directory, root), (level, count)) in directories.iter().zip(roots).zip(shapes) {
            let count = usize::try_from(count).unwrap_or(usize::MAX);
            if level != 0 || count > WINDOW_ENTRIES {
                continue;
            }
            if count > room {
                room = 0;
                left.push(directory.serial);
                continue;
            }
            room -= count;
            let page = list_after(client.as_ref(), root, None, count.max(1), usize::MAX, work)?;
            if page.entries.len() != count {
                return Err(ContentError::InvalidRecord("directory entry count"));
            }
            serials.extend(page.entries.iter().map(|(_, serial)| *serial));
            pages.push((directory.serial, page.entries));
        }
        let mut found = self.resolved(&serials)?.into_iter();
        let mut listed = Vec::with_capacity(pages.len());
        for (serial, names) in pages {
            let mut entries = Vec::with_capacity(names.len());
            for ((name, _), entry) in names.into_iter().zip(found.by_ref()) {
                client.remember_inode(table, entry.serial, entry.value);
                entries.push((name, entry));
            }
            listed.push(Listed { serial, entries });
        }
        Ok((listed, left))
    }
}

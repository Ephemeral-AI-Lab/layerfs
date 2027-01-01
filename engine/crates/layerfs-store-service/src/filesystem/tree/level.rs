//! A breadth-first namespace walk for counts (#1303). Totals need no path
//! order and no resume cursor, so this walk lists a frontier of folders
//! together instead of one folder window per demand. A chunk takes up to
//! [`WIDE_ROOTS`] (256) folders off the frontier, so a level of N folders
//! takes N / 256 chunks, rounded up, and each chunk:
//!
//! - reads its folders' root pages in one demand ([`Cached::hold_each`]);
//! - lists each folder's next window, 256 names or 8 KiB of names at most
//!   ([`list_after`]). A folder whose names fill more than one 8 KiB tree
//!   page has pages below its root, and the listing reads each of those in a
//!   demand of its own, for that folder only, as it reaches it: a level of
//!   large folders still costs reads per folder;
//! - binds the names it listed through the inode tree, one demand per level
//!   of that tree for each [`VALUES`] (1,024) names.
//!
//! Two memos ([`Memo`], 256 pages each, the least recently used evicted)
//! serve the pages read before: one the directory pages, one the inode
//! tree's, so a chunk's 256 root pages do not evict the inode tree's upper
//! pages. A tree of small folders costs a few demands per chunk instead of
//! two per folder window.
//!
//! The walk lists at most `limit` names; a count gives its budget and one
//! more (see [`Level`]). A chunk takes 256 folders even when fewer names
//! are left, so near the limit the walk still reads root pages 256 at a
//! time; the chunk that reaches the limit may have read the root pages of
//! folders it then does not list.
//!
//! Memory, at the most, for a count's 10,001 names, however long the
//! paths (an entry's path is built when the walk answers it):
//!
//! - the walk's state, about 10 MiB: every name listed once (at most 255
//!   bytes) with the index of the folder it is in, the folders still to
//!   list (each may keep the name its next window starts after), and the
//!   bound values not yet answered;
//! - one chunk's root pages, 256 of at most 8 KiB (2 MiB), held by
//!   [`Cached`];
//! - one inode wave: at most [`VALUES`] pages of 8 KiB (8 MiB), held twice
//!   while the memo answers, then beside their decoded rows (up to 100 a
//!   leaf, about 13 KiB a page): about 22 MiB, on a tree whose serials are
//!   so scattered that each lands on a leaf of its own;
//! - the two memos, 4 MiB.
//!
//! About 38 MiB in all, beside the call's object cache.
//!
//! [`Walker`](super::walk::Walker) stays the walk for paths in order (diff,
//! paged results, resume): this one answers the same entries, in another
//! order.
use super::{
    super::{
        cache::{Cached, WIDE_ROOTS},
        root,
    },
    walk::{DIRECTORY_BYTES, WIDE_DIRECTORY_WINDOW},
};
use crate::lookup as args;
use layerfs_content::{
    compare::memo::Memo,
    filesystem::tree::entries::EntryFacts,
    filesystem::{
        limits::MAXIMUM_PAGE_BYTES,
        name::path::PathName,
        tree::{
            directory::read::{list_after, DirectoryReadWork},
            pages::DirectoryRoot,
        },
    },
    object::inode_leaf::{InodeKind, InodeValue},
    ObjectId,
};
use layerfs_protocol::sdk::SdkRefusal;
use layerfs_storage::policy::{READ_CANONICAL_BYTES_LIMIT, READ_OBJECT_LIMIT};
use std::collections::VecDeque;

/// Serials one inode `values` read binds at most. Each serial is on one
/// page of each level of the inode tree, so a level's demand names at most
/// this many pages of at most [`MAXIMUM_PAGE_BYTES`]: 8 MiB, a quarter of
/// the storage reader's byte limit for one demand and within its object
/// limit. Each wave is a round trip on PostgreSQL: a count of 10,000 names
/// took 45 round trips with waves of 1,024 names and 65 with 512 (#1303,
/// `read_round_trips` `level_chunks`), and 31 with 4,096 on a build that
/// also took one folder a chunk near the limit, which costs no Store work
/// on that shape; so the wave stays as wide as 8 MiB of pages allows.
const VALUES: usize = 1_024;
const _: () = assert!(
    VALUES <= READ_OBJECT_LIMIT && VALUES * MAXIMUM_PAGE_BYTES <= READ_CANONICAL_BYTES_LIMIT / 4
);

/// A name the walk listed, and the folder it is in: the index of that
/// folder's own name, or `None` for the path the walk is below.
struct Name {
    parent: Option<usize>,
    name: PathName,
}

/// A folder still to list: its name (as [`Name::parent`] gives it), its
/// directory root, and the name its next window starts after.
struct Folder {
    at: Option<usize>,
    root: DirectoryRoot,
    after: Option<PathName>,
}

/// The entries below a folder (the folder left out), or the one file or
/// symlink a path names, each once, in frontier order: a folder's first
/// window after the folders queued before it, and a folder of more names
/// than a window takes (256, or 8 KiB of names) a window at a time, its next
/// window queued behind the folders queued meanwhile, deeper ones included.
/// It lists at most `limit` names in all: a caller that counts under a
/// budget gives the budget and one more, so the entry after the last it
/// may count shows the count stopped. A file or symlink path is answered
/// whatever the limit: it lists no name.
pub struct Level<'a> {
    cached: &'a Cached<'a>,
    /// Directory pages read before, at most 256.
    directories: Memo<'a>,
    /// Inode tree pages read before, at most 256: the upper pages stay.
    inodes: Memo<'a>,
    snap: &'a root::Snap,
    /// The path the walk is below.
    path: String,
    /// Every name listed, in the order listed.
    names: Vec<Name>,
    frontier: VecDeque<Folder>,
    /// Entries bound and not yet answered: the name, its serial and value.
    ready: VecDeque<(Option<usize>, u64, Option<InodeValue>)>,
    /// Names the walk may still list.
    left: u64,
}

impl<'a> Level<'a> {
    /// The walk below `path`, refused as [`root::existing`] refuses it.
    pub fn new(
        cached: &'a Cached<'a>,
        snap: &'a root::Snap,
        path: &str,
        limit: u64,
    ) -> Result<Self, SdkRefusal> {
        let directories = Memo::new(cached);
        let entry = root::existing(&directories, snap, path)?;
        let mut level = Self {
            cached,
            directories,
            inodes: Memo::new(cached),
            snap,
            path: path.to_owned(),
            names: Vec::new(),
            frontier: VecDeque::new(),
            ready: VecDeque::new(),
            left: limit,
        };
        if entry.value.kind == InodeKind::Directory {
            level.frontier.push_back(Folder {
                at: None,
                root: DirectoryRoot(entry.value.content_root),
                after: None,
            });
        } else {
            level
                .ready
                .push_back((None, entry.serial, Some(entry.value)));
        }
        Ok(level)
    }

    #[allow(clippy::should_implement_trait)]
    pub fn next(&mut self) -> Result<Option<(String, EntryFacts)>, SdkRefusal> {
        if self.ready.is_empty() {
            self.fill()?;
        }
        let Some((at, serial, value)) = self.ready.pop_front() else {
            return Ok(None);
        };
        let value = value.ok_or_else(|| args::failed("missing bound inode"))?;
        Ok(Some((self.path_of(at), EntryFacts { serial, value })))
    }

    /// The path of a listed name (`None`: the walk's own path), joined as
    /// [`layerfs_content::filesystem::tree::entries::join`] joins a parent and a name.
    fn path_of(&self, at: Option<usize>) -> String {
        let mut chain = Vec::new();
        let mut next = at;
        while let Some(index) = next {
            chain.push(index);
            next = self.names[index].parent;
        }
        let mut path = self.path.clone();
        for index in chain.into_iter().rev() {
            if path != "/" {
                path.push('/');
            }
            path.push_str(self.names[index].name.as_str());
        }
        path
    }

    /// Lists chunks of the frontier until one answers an entry, or nothing
    /// is left to list. A folder with more names than its window took goes
    /// back on the frontier after its window; a listed folder joins it.
    fn fill(&mut self) -> Result<(), SdkRefusal> {
        while self.ready.is_empty() && self.left > 0 && !self.frontier.is_empty() {
            let take = self.frontier.len().min(WIDE_ROOTS);
            let chunk: Vec<Folder> = self.frontier.drain(..take).collect();
            let roots: Vec<ObjectId> = chunk.iter().map(|folder| folder.root.0).collect();
            self.cached.hold_each(&roots).map_err(args::content)?;
            let mut listed = Vec::new();
            for mut folder in chunk {
                if self.left == 0 {
                    break;
                }
                let window = usize::try_from(self.left)
                    .unwrap_or(usize::MAX)
                    .min(WIDE_DIRECTORY_WINDOW);
                let page = list_after(
                    &self.directories,
                    folder.root,
                    folder.after.as_ref(),
                    window,
                    DIRECTORY_BYTES,
                    &mut DirectoryReadWork::default(),
                )
                .map_err(args::content)?;
                self.left = self.left.saturating_sub(page.entries.len() as u64);
                for (name, serial) in page.entries {
                    listed.push((self.names.len(), serial));
                    self.names.push(Name {
                        parent: folder.at,
                        name,
                    });
                }
                if let Some(after) = page.continuation {
                    folder.after = Some(after);
                    self.frontier.push_back(folder);
                }
            }
            for part in listed.chunks(VALUES) {
                let serials: Vec<u64> = part.iter().map(|(_, serial)| *serial).collect();
                let values = self
                    .snap
                    .tree
                    .values(&self.inodes, &serials)
                    .map_err(args::content)?;
                for (&(at, serial), value) in part.iter().zip(values) {
                    if let Some(value) = value.filter(|value| value.kind == InodeKind::Directory) {
                        self.frontier.push_back(Folder {
                            at: Some(at),
                            root: DirectoryRoot(value.content_root),
                            after: None,
                        });
                    }
                    self.ready.push_back((Some(at), serial, value));
                }
            }
        }
        Ok(())
    }
}

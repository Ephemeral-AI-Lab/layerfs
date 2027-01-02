//! The rows of one Init, in memory: one for each entry of the source.
//!
//! Entries are numbered as they are placed: breadth first, the names of one
//! folder in the order of their bytes. So the names of a folder follow one
//! another, and the list of folders is also the scan's queue. The names of
//! one file (a hard link) all lead to the number of the first.
//!
//! A file takes 104 bytes and its name. Records and names lie in blocks that
//! never move, and both orders are sorted in place. Bytes are counted before
//! they are taken, and an Init that would hold more than [`LIMIT`] is refused.
use super::stamp::Stamp;
use crate::error::{ProjectError as Failure, SourceRefusal};
use layerfs_content::filesystem::tree::attribute::PortableMetadata;
use layerfs_content::{object::inode_leaf::InodeKind, ObjectId};
use std::{
    ffi::OsStr,
    mem::size_of,
    ops::Range,
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
};

/// Bytes the rows of one Init may take: about nine million files.
const LIMIT: usize = 1 << 30;
/// Records of one block.
const RECORDS: usize = 16_384;
/// Bytes of one block of names; a name never crosses into the next.
const NAMES: usize = 1 << 20;
/// `st_mode` of a regular file without its permission bits.
const REGULAR: u32 = 0o100_000;

/// The id of what an entry holds; zeros until it is known.
type Root = [u8; 32];

/// One name in the source.
#[derive(Clone, Copy)]
pub(crate) struct Entry {
    mtime_seconds: i64,
    mtime_nanoseconds: u32,
    name_at: u32,
    /// Its record among the files, folders or links.
    record: u32,
    /// The permission bits as the host has them, those of a link too.
    mode: u16,
    name_bytes: u8,
    pub(crate) kind: InodeKind,
}
impl Entry {
    /// The attributes stored for it: every link has mode 0777.
    pub(crate) fn metadata(&self) -> PortableMetadata {
        PortableMetadata {
            mode: match self.kind {
                InodeKind::Symlink => 0o777,
                _ => u32::from(self.mode),
            },
            mtime_seconds: self.mtime_seconds,
            mtime_nanoseconds: self.mtime_nanoseconds,
        }
    }
    /// Whether `found` has the mode and time this entry was scanned with.
    pub(crate) fn still(&self, found: &Stamp) -> bool {
        u32::from(self.mode) == found.mode & 0o7777
            && self.mtime_seconds == found.mtime
            && i64::from(self.mtime_nanoseconds) == found.mtime_nsec
    }
}

/// One name of a regular file: the evidence its entry has no room for.
struct File {
    dev: u64,
    ino: u64,
    len: u64,
    ctime: i64,
    ctime_nsec: i64,
    root: Root,
    /// The number of the file's first name, and there how many follow it.
    first: u32,
    later: u32,
}

/// One folder and the numbers of its names.
struct Folder {
    position: u32,
    parent: u32,
    children_from: u32,
    children: u32,
    root: Root,
}

const _: () = assert!(size_of::<Entry>() == 24 && size_of::<File>() == 80);
const _: () = assert!(size_of::<Folder>() == 48 && size_of::<Root>() == 32);

/// What the rows take of the memory they may.
struct Memory {
    held: usize,
    most: usize,
    limit: usize,
    /// Entries held, for a refusal.
    entries: u64,
}
impl Memory {
    fn take(&mut self, bytes: usize) -> Result<(), Failure> {
        if bytes > self.limit - self.held {
            return Err(Failure::TooManyEntries {
                entries: self.entries,
            });
        }
        self.held += bytes;
        self.most = self.most.max(self.held);
        Ok(())
    }
    fn give(&mut self, bytes: usize) {
        self.held -= bytes;
    }
}

/// Records found by their index, in blocks that stay where they are.
struct Blocks<T>(Vec<Vec<T>>);
impl<T> Blocks<T> {
    fn len(&self) -> u32 {
        let full = self.0.len().saturating_sub(1) * RECORDS;
        (full + self.0.last().map_or(0, Vec::len)) as u32
    }
    /// Adds `record` and answers its index, which the limit keeps in 32 bits.
    fn push(&mut self, memory: &mut Memory, record: T) -> Result<u32, Failure> {
        let at = self.len();
        if at as usize == self.0.len() * RECORDS {
            memory.take(RECORDS * size_of::<T>())?;
            self.0.push(Vec::with_capacity(RECORDS));
        }
        self.0[at as usize / RECORDS].push(record);
        Ok(at)
    }
    fn get(&self, at: u32) -> &T {
        &self.0[at as usize / RECORDS][at as usize % RECORDS]
    }
    fn get_mut(&mut self, at: u32) -> &mut T {
        &mut self.0[at as usize / RECORDS][at as usize % RECORDS]
    }
}

/// Every name of the source, each in one of the blocks.
struct Names(Vec<Vec<u8>>);
impl Names {
    fn push(&mut self, memory: &mut Memory, name: &[u8]) -> Result<u32, Failure> {
        if (self.0.last()).is_none_or(|block| block.len() + name.len() > NAMES) {
            memory.take(NAMES)?;
            self.0.push(Vec::with_capacity(NAMES));
        }
        let block = self.0.len() - 1;
        let at = block * NAMES + self.0[block].len();
        self.0[block].extend_from_slice(name);
        Ok(at as u32)
    }
    fn of(&self, entry: &Entry) -> &[u8] {
        let at = entry.name_at as usize;
        &self.0[at / NAMES][at % NAMES..][..usize::from(entry.name_bytes)]
    }
}

/// The rows of one Init.
pub(crate) struct Rows {
    source: PathBuf,
    entries: Blocks<Entry>,
    files: Blocks<File>,
    folders: Blocks<Folder>,
    links: Blocks<Root>,
    names: Names,
    /// The names of the folder being read, before they are numbered.
    children: Vec<Entry>,
    /// Names that are not the first of their file.
    aliases: u32,
    memory: Memory,
}
impl Rows {
    /// No row yet; paths begin with `source`.
    pub(crate) fn new(source: &Path) -> Self {
        Self::within(source, LIMIT)
    }
    /// Rows that may take `limit` bytes.
    pub(crate) fn within(source: &Path, limit: usize) -> Self {
        Self {
            source: source.to_owned(),
            entries: Blocks(Vec::new()),
            files: Blocks(Vec::new()),
            folders: Blocks(Vec::new()),
            links: Blocks(Vec::new()),
            names: Names(Vec::new()),
            children: Vec::new(),
            aliases: 0,
            memory: Memory {
                held: 0,
                most: 0,
                limit,
                entries: 0,
            },
        }
    }

    fn observed(
        &mut self,
        name: &[u8],
        kind: InodeKind,
        stamp: &Stamp,
        record: u32,
    ) -> Result<Entry, Failure> {
        Ok(Entry {
            mtime_seconds: stamp.mtime,
            mtime_nanoseconds: stamp.mtime_nsec as u32,
            name_at: self.names.push(&mut self.memory, name)?,
            record,
            mode: (stamp.mode & 0o7777) as u16,
            name_bytes: name.len() as u8,
            kind,
        })
    }
    fn folder(&mut self, position: u32, parent: u32) -> Result<u32, Failure> {
        let folder = Folder {
            position,
            parent,
            children_from: 0,
            children: 0,
            root: Root::default(),
        };
        self.folders.push(&mut self.memory, folder)
    }

    /// Adds the source itself: entry 0 and folder 0.
    pub(crate) fn root(&mut self, stamp: &Stamp) -> Result<(), Failure> {
        let record = self.folder(0, 0)?;
        let root = self.observed(b"", InodeKind::Directory, stamp, record)?;
        self.entries.push(&mut self.memory, root)?;
        self.memory.entries = 1;
        Ok(())
    }

    /// Adds one name of the folder being read, checked by the scan.
    pub(crate) fn child(
        &mut self,
        name: &[u8],
        kind: InodeKind,
        stamp: &Stamp,
    ) -> Result<(), Failure> {
        let record = match kind {
            InodeKind::RegularFile => {
                let file = File {
                    dev: stamp.dev,
                    ino: stamp.ino,
                    len: stamp.len,
                    ctime: stamp.ctime,
                    ctime_nsec: stamp.ctime_nsec,
                    root: Root::default(),
                    first: 0,
                    later: 0,
                };
                self.files.push(&mut self.memory, file)?
            }
            InodeKind::Directory | InodeKind::Symlink => 0,
        };
        let child = self.observed(name, kind, stamp, record)?;
        let room = self.children.capacity();
        if self.children.len() == room {
            // Both are held while the names move into the wider one.
            let wider = (room * 2).max(64);
            self.memory.take(wider * size_of::<Entry>())?;
            let mut children = Vec::with_capacity(wider);
            children.append(&mut self.children);
            self.children = children;
            self.memory.give(room * size_of::<Entry>());
        }
        self.children.push(child);
        self.memory.entries += 1;
        Ok(())
    }

    /// Numbers the names added since the last call, in the order of their
    /// bytes, as those of `folder`, and answers their numbers.
    pub(crate) fn place(&mut self, folder: u32) -> Result<Range<u32>, Failure> {
        let mut children = std::mem::take(&mut self.children);
        let names = &self.names;
        children.sort_unstable_by(|a, b| names.of(a).cmp(names.of(b)));
        let from = self.entries.len();
        for mut child in children.drain(..) {
            let position = self.entries.len();
            match child.kind {
                InodeKind::RegularFile => self.files.get_mut(child.record).first = position,
                InodeKind::Directory => child.record = self.folder(position, folder)?,
                InodeKind::Symlink => {
                    child.record = self.links.push(&mut self.memory, Root::default())?;
                }
            }
            self.entries.push(&mut self.memory, child)?;
        }
        self.children = children;
        let placed = from..self.entries.len();
        let folder = self.folders.get_mut(folder);
        (folder.children_from, folder.children) = (from, placed.len() as u32);
        Ok(placed)
    }

    /// Ends the scan: gives every name of one file, known by its device and
    /// inode, the number of the first. A later name that was scanned with
    /// other evidence is a source that changed.
    pub(crate) fn join(&mut self) -> Result<(), Failure> {
        let children = std::mem::take(&mut self.children);
        self.memory.give(children.capacity() * size_of::<Entry>());
        drop(children);
        let order_bytes = self.files.len() as usize * size_of::<u32>();
        self.memory.take(order_bytes)?;
        let mut order: Vec<u32> = (0..self.files.len()).collect();
        order.sort_unstable_by_key(|file| {
            let file = self.files.get(*file);
            (file.dev, file.ino, file.first)
        });
        let mut changed: Option<u32> = None;
        let mut head = 0;
        for at in 1..order.len() {
            let (one, other) = (self.files.get(order[head]), self.files.get(order[at]));
            if (one.dev, one.ino) != (other.dev, other.ino) {
                head = at;
                continue;
            }
            let (first, position) = (one.first, other.first);
            if self.stamp(first) != self.stamp(position) {
                changed = Some(changed.map_or(position, |least| least.min(position)));
            }
            self.files.get_mut(order[at]).first = first;
            self.files.get_mut(order[head]).later += 1;
            self.aliases += 1;
        }
        self.memory.give(order_bytes);
        match changed {
            Some(position) => Err(Failure::InvalidInput {
                reason: SourceRefusal::Changed,
                path: self.path_of(position),
            }),
            None => Ok(()),
        }
    }

    /// Entries, the source itself included.
    pub(crate) fn len(&self) -> u32 {
        self.entries.len()
    }
    pub(crate) fn folders(&self) -> u32 {
        self.folders.len()
    }
    /// Names of regular files that are not the first of their file.
    pub(crate) fn aliases(&self) -> u32 {
        self.aliases
    }
    /// Regular files, each counted once.
    pub(crate) fn unique_files(&self) -> u32 {
        self.files.len() - self.aliases
    }
    /// The most bytes the rows and their sorts held at once.
    pub(crate) fn most_bytes(&self) -> usize {
        self.memory.most
    }
    pub(crate) fn entry(&self, position: u32) -> &Entry {
        self.entries.get(position)
    }
    /// The number of `folder` as an entry.
    pub(crate) fn position(&self, folder: u32) -> u32 {
        self.folders.get(folder).position
    }
    /// The numbers of the names in `folder`.
    pub(crate) fn children(&self, folder: u32) -> Range<u32> {
        let folder = self.folders.get(folder);
        folder.children_from..folder.children_from + folder.children
    }
    /// The number of the first name of what `position` names.
    pub(crate) fn first(&self, position: u32) -> u32 {
        let entry = self.entry(position);
        match entry.kind {
            InodeKind::RegularFile => self.files.get(entry.record).first,
            InodeKind::Directory | InodeKind::Symlink => position,
        }
    }
    /// The names after the first one of the regular file at `position`.
    pub(crate) fn later(&self, position: u32) -> u32 {
        self.files.get(self.entry(position).record).later
    }
    /// Each name in `folder`, in order, with the number it binds.
    pub(crate) fn bindings(&self, folder: u32) -> impl Iterator<Item = (&[u8], u32)> {
        let children = self.children(folder);
        children.map(|position| (self.name(position), self.first(position)))
    }
    pub(crate) fn name(&self, position: u32) -> &[u8] {
        self.names.of(self.entry(position))
    }

    /// The host path of `folder`.
    pub(crate) fn path(&self, folder: u32) -> PathBuf {
        let (mut names, mut at) = (Vec::new(), folder);
        while at != 0 {
            let folder = self.folders.get(at);
            names.push(self.name(folder.position));
            at = folder.parent;
        }
        let mut path = self.source.clone();
        path.extend(names.iter().rev().map(|name| OsStr::from_bytes(name)));
        path
    }
    /// The host path of the entry at `position`, for a refusal.
    fn path_of(&self, position: u32) -> PathBuf {
        let folder = (0..self.folders()).find(|folder| self.children(*folder).contains(&position));
        let folder = self.path(folder.unwrap_or(0));
        folder.join(OsStr::from_bytes(self.name(position)))
    }

    /// The evidence the regular file at `position` was scanned with.
    pub(crate) fn stamp(&self, position: u32) -> Stamp {
        let entry = self.entry(position);
        let file = self.files.get(entry.record);
        Stamp {
            dev: file.dev,
            ino: file.ino,
            len: file.len,
            mode: REGULAR | u32::from(entry.mode),
            mtime: entry.mtime_seconds,
            mtime_nsec: i64::from(entry.mtime_nanoseconds),
            ctime: file.ctime,
            ctime_nsec: file.ctime_nsec,
        }
    }

    /// The next regular file of `walk` and its host path.
    pub(crate) fn next_file(&self, walk: &mut Walk) -> Option<(u32, PathBuf)> {
        while walk.next < self.len() {
            let position = walk.next;
            walk.next += 1;
            let regular = self.entry(position).kind == InodeKind::RegularFile;
            if !regular || (self.first(position) != position) != walk.later {
                continue;
            }
            // Numbers follow the folders, so the walk never turns back.
            while !self.children(walk.folder).contains(&position) {
                walk.folder += 1;
                walk.path = None;
            }
            let folder = walk.folder;
            let path = walk.path.get_or_insert_with(|| self.path(folder));
            return Some((position, path.join(OsStr::from_bytes(self.name(position)))));
        }
        None
    }

    /// Notes what the entry at `position` holds.
    pub(crate) fn set_root(&mut self, position: u32, root: ObjectId) {
        let Entry { kind, record, .. } = *self.entry(position);
        *match kind {
            InodeKind::RegularFile => &mut self.files.get_mut(record).root,
            InodeKind::Directory => &mut self.folders.get_mut(record).root,
            InodeKind::Symlink => self.links.get_mut(record),
        } = root.to_bytes();
    }
    /// What the entry at `position` holds, once it is known.
    pub(crate) fn root_of(&self, position: u32) -> Option<ObjectId> {
        let Entry { kind, record, .. } = *self.entry(position);
        let root = match kind {
            InodeKind::RegularFile => &self.files.get(record).root,
            InodeKind::Directory => &self.folders.get(record).root,
            InodeKind::Symlink => self.links.get(record),
        };
        match *root == Root::default() {
            true => None,
            false => ObjectId::from_bytes(root).ok(),
        }
    }
}

/// A walk over the regular files in the order of their numbers: over the
/// first name of each, or over the later names.
#[derive(Default)]
pub(crate) struct Walk {
    next: u32,
    folder: u32,
    /// The host path of `folder`, once one of its names was asked for.
    path: Option<PathBuf>,
    later: bool,
}
impl Walk {
    pub(crate) fn later_names() -> Self {
        Self {
            later: true,
            ..Self::default()
        }
    }
}

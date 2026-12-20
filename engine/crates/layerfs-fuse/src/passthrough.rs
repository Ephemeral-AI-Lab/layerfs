//! FUSE read passthrough for unchanged committed files (layerfs-project#413).
//!
//! A regular file opened read-only that has no row in its Workspace (its
//! bytes are committed content, named by its content root) is answered with
//! `FOPEN_PASSTHROUGH` on a local copy of that content: the kernel reads the
//! copy itself and sends no READ. Copies live in the daemon's own directory
//! on the Sandbox's disk, one per content root, shared by the daemon's
//! mounts. Each is written once, under a temporary name that is renamed when
//! its written ranges cover the content's length; it is never written
//! again. Past [`CACHE_BYTES`] the least recently used are evicted, never
//! one an inode uses as its backing file. Copies outlive the mount that made
//! them (a later mount of the same content reuses them); the directory is
//! emptied when the daemon starts, so no copy outlives the daemon that
//! wrote it.
//!
//! A copy is made from bytes the daemon already serves. The first read-only
//! open of content with no copy is answered as before, and every READ reply
//! of that handle whose bytes the engine read at the base root of the open,
//! with no local row, is also written at its offset into the temporary file.
//! When the written ranges cover the file it is renamed. When the last such
//! handle closes with ranges missing, those ranges are read from the Store on
//! a thread of its own, only when the readers wrote at least half the file or
//! at most [`FILL_GAPS`] are missing (otherwise the copy is dropped); that
//! thread stops at its next block when the mount ends. Each complete 8 MiB
//! block starts its write-back at once, so a copy leaves no dirty pages
//! behind for a later Commit to wait on. A copy is started only while the
//! cache's disk keeps [`DISK_RESERVE`] (or a tenth of the disk, if more)
//! free beside it. Later opens of that content pass through.
//!
//! Kernel rules (Linux 6.12, `fs/fuse/iomode.c`, `fs/fuse/file.c`,
//! `fs/fuse/passthrough.c`): an inode is in cached mode (some open without
//! passthrough) or in passthrough mode (some open with it), never both; an
//! open that does not fit the inode's mode fails with EIO (the kernel sends
//! its RELEASE before it returns); every passthrough open of an inode reads
//! its one backing file; and a mapping made through a passthrough open maps
//! the backing file itself. So a file must not change while it is in
//! passthrough mode, and a writer must never be given the copy:
//! - passthrough is answered only to a read-only open, and only when the
//!   mount counts no cached open of the inode;
//! - an open for writing is the ordinary cached open.
//!   While the inode is in passthrough mode the kernel refuses it with
//!   **EIO**: a user-visible change. Without passthrough the writer would
//!   be admitted; with it, a file some process holds open read-only (a
//!   reader, a running program's binary) cannot be opened for writing until
//!   that reader closes. Otherwise no passthrough open is answered while it
//!   is open;
//! - a size change (truncate) of an inode in passthrough mode is refused
//!   with ETXTBSY, unless it comes through a handle that is not a
//!   passthrough one (a cached open, or a writer admitted beside the
//!   backing: the kernel gave that open, so it had left passthrough mode).
//!   `O_TRUNC` never reaches OPEN (`atomic_o_trunc` is not negotiated: it
//!   would change every mount): the kernel opens, then truncates with a
//!   size SETATTR through the new handle. An `O_RDONLY | O_TRUNC` open
//!   (POSIX leaves it unspecified) answered with passthrough therefore
//!   fails with ETXTBSY and is released; it never shows stale bytes;
//! - every passthrough open pins its serial in the Workspace
//!   (`layerfs_vfs::KernelPins`) until its RELEASE, so a merged Commit that
//!   changes the file's content, or brings back a file the Workspace
//!   removed, is refused (`LiveConflict`); a merge that changes only its
//!   metadata, or removes it, installs. The pin is taken only by an open
//!   that can pass through, after its Store reads; an open answered the
//!   ordinary way keeps none;
//! - an inode's backing is answered only while nothing wrote the inode
//!   since it was registered and no content mutation (WRITE, size SETATTR)
//!   is in flight, and a copy is registered only when nothing changed the
//!   inode while its open decided and none is in flight ([`OpenTable`]): a
//!   truncate admitted but still queued (behind a Commit's mutation hold)
//!   keeps the old copy from being registered;
//! - the backing id is registered while its inode has a passthrough open and
//!   is closed at the last RELEASE (the kernel leaves the inode's mode before
//!   it sends that RELEASE). Every id of a connection is freed by the kernel
//!   when the connection ends.
//!
//! A reader can still get **EIO** in two narrow windows the daemon cannot
//! see: the kernel applies an OPEN reply in the opener's own context, so
//! when a reader registered a copy and a writer was admitted at the same
//! moment, the writer's reply may be applied first and the reader's
//! passthrough open then fails; and when the kernel left passthrough mode
//! (its last passthrough RELEASE still on its way) and admitted a writer
//! that has not written yet, a reader answered from the backing fails. A
//! writer admitted beside a backing is not counted as a cached open (while
//! the kernel is in passthrough mode it refuses that writer and sends its
//! RELEASE), so readers meanwhile keep passing through instead of failing.
//!
//! A mapping outlives its open: after `mmap` and `close` the pin and the
//! passthrough mode end at the RELEASE, but the mapping still shows the copy
//! it mapped, like a `MAP_PRIVATE` view of the old content, even after a
//! writer or a Commit changed the file. An evicted or unlinked copy stays
//! valid while mapped.
//!
//! Anything else is the ordinary cached open: a kernel without passthrough,
//! a writeback mount (6.12 refuses both together), a mount whose backing
//! ioctl was refused for good (EPERM, ELOOP, EOPNOTSUPP: no further one is
//! tried), content with no complete copy, a file with a row in its
//! Workspace that is not already in passthrough mode (a chmod or utimes
//! writes a metadata row: such a file passes through again once a Commit
//! folded the row), or a file under [`MIN_BYTES`].
use fuser::{BackingId, FileAttr, FileHandle, FopenFlags, Generation, ReplyCreate, ReplyOpen};
use layerfs_content::object::inode_leaf::InodeKind;
use layerfs_overlay::KernelMount;
use layerfs_vfs::{ports::mount::RequestServices, BaseContent, BaseView, Pin};
use nix::{
    errno::Errno as OsErrno,
    fcntl::{posix_fadvise, PosixFadviseAdvice},
};
use std::{
    collections::{BTreeMap, HashMap},
    fs::{self, File, OpenOptions},
    io::{self, Write},
    os::unix::fs::{DirBuilderExt, FileExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        mpsc::{self, SyncSender},
        Arc, Mutex, MutexGuard, OnceLock,
    },
    thread,
    time::{Duration, Instant},
};

/// Bytes of copies one daemon keeps; past it the least recently used go.
pub const CACHE_BYTES: u64 = 2 << 30;
/// Smaller files are always served as before: each passthrough open costs a
/// visit, an `open(2)` of the copy and the backing ioctl.
pub const MIN_BYTES: u64 = 1 << 20;
/// Copies being written at once; a further first open makes none. A copy
/// no READ reply wrote for [`STALE`] does not count.
const PARTIALS: usize = 2;
/// How long a copy being written may go without a write and still count
/// against [`PARTIALS`]: a reader that holds a file open and reads nothing
/// keeps no other content from getting a copy.
const STALE: Duration = Duration::from_secs(5);
/// Unlinks of the cache's files waiting for its unlink thread; a further one
/// is done where it is asked for.
const UNLINKS: usize = 64;
/// Bytes read from the Store per step of a gap fill, and the blocks whose
/// write-back starts as soon as each is complete.
const PIECE: u64 = 8 << 20;
/// Missing bytes a closed copy has filled from the Store whatever share of
/// the file its readers wrote.
pub const FILL_GAPS: u64 = 8 << 20;
/// Free bytes a copy leaves on the cache's disk, at least.
pub const DISK_RESERVE: u64 = 1 << 30;

/// A content root: what a copy is named by.
pub type Content = [u8; 32];

static CACHE: OnceLock<Arc<ContentCache>> = OnceLock::new();

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poison| poison.into_inner())
}
fn hex(content: &Content) -> String {
    use std::fmt::Write as _;
    content
        .iter()
        .fold(String::with_capacity(64), |mut text, byte| {
            let _ = write!(text, "{byte:02x}");
            text
        })
}
/// Whether a gap fill is worth its Store reads: the readers wrote at least
/// half of the `length` bytes, or at most [`FILL_GAPS`] are `missing`.
pub fn worth_filling(length: u64, missing: u64) -> bool {
    missing <= FILL_GAPS || length.saturating_sub(missing).saturating_mul(2) >= length
}
/// Whether a disk with `available` of `total` bytes free takes a copy of
/// `length` bytes and still keeps [`DISK_RESERVE`], or a tenth of the disk
/// if more, free.
pub fn room(length: u64, available: u64, total: u64) -> bool {
    available >= length.saturating_add(DISK_RESERVE.max(total / 10))
}

/// The daemon's copies of committed content, shared by its mounts.
pub struct ContentCache {
    directory: PathBuf,
    budget: u64,
    state: Mutex<Copies>,
    /// Numbers temporary and evicted file names: no two ever share one.
    names: AtomicU64,
    /// The unlink thread's queue, started at the first unlink; `None` when
    /// it could not start.
    unlinks: OnceLock<Option<Mutex<SyncSender<PathBuf>>>>,
}
#[derive(Default)]
struct Copies {
    /// Complete copies: length and last use.
    held: HashMap<Content, (u64, u64)>,
    used: u64,
    clock: u64,
    /// Copies being written.
    partial: HashMap<Content, Arc<Partial>>,
    /// Copies whose file is being made outside the lock, and their bytes.
    starting: usize,
    starting_bytes: u64,
    /// Complete copies registered as backing files, by registrations: never
    /// evicted while registered.
    busy: HashMap<Content, usize>,
}
/// A complete copy a mount registered as an inode's backing file; it is not
/// evicted until this is dropped (the inode's last passthrough RELEASE).
pub struct CopyUse {
    cache: Arc<ContentCache>,
    content: Content,
}
impl Drop for CopyUse {
    fn drop(&mut self) {
        let mut copies = lock(&self.cache.state);
        if let Some(count) = copies.busy.get_mut(&self.content) {
            *count -= 1;
            if *count == 0 {
                copies.busy.remove(&self.content);
            }
        }
    }
}
/// The end of a gap fill ([`ContentCache::fill`]), run when its thread ends
/// however it ends: the copy is renamed when complete, else given up.
struct FillEnd {
    cache: Arc<ContentCache>,
    partial: Arc<Partial>,
    failed: bool,
}
impl Drop for FillEnd {
    fn drop(&mut self) {
        let next = {
            let mut progress = lock(&self.partial.progress);
            progress.writing = progress.writing.saturating_sub(1);
            progress.filling = false;
            if self.failed || !progress.complete(self.partial.length) {
                progress.failed = true;
            }
            self.partial.next(&mut progress)
        };
        self.cache.settle(&self.partial, next);
    }
}
/// A slot of [`PARTIALS`] taken while a copy's file is made outside the
/// cache's lock; given back when ended, or when dropped by a panic.
struct Starting<'a> {
    cache: &'a ContentCache,
    length: u64,
    open: bool,
}
impl Starting<'_> {
    fn end(mut self, copies: &mut Copies) {
        self.open = false;
        copies.starting -= 1;
        copies.starting_bytes -= self.length;
    }
}
impl Drop for Starting<'_> {
    fn drop(&mut self) {
        if self.open {
            let mut copies = lock(&self.cache.state);
            copies.starting -= 1;
            copies.starting_bytes -= self.length;
        }
    }
}
/// One copy being written: its temporary file and the ranges in place.
pub struct Partial {
    content: Content,
    /// The content's own length, read from the content when it was started.
    length: u64,
    file: File,
    /// Its temporary file, a name of its own.
    path: PathBuf,
    progress: Mutex<Progress>,
}
#[derive(Default)]
struct Progress {
    /// Disjoint written ranges, start to end.
    covered: BTreeMap<u64, u64>,
    /// Writes under way (tees and the gap fill).
    writing: u32,
    /// Open handles whose READs are written here.
    readers: u32,
    filling: bool,
    failed: bool,
    /// Renamed or removed: nothing is written any more.
    done: bool,
    /// When a READ reply or the fill last wrote here (or it started).
    last: Option<Instant>,
}
impl Progress {
    fn contains(&self, start: u64, end: u64) -> bool {
        self.covered
            .range(..=start)
            .next_back()
            .is_some_and(|(_, &stop)| stop >= end)
    }
    fn insert(&mut self, mut start: u64, mut end: u64) {
        if let Some((&before, &stop)) = self.covered.range(..=start).next_back() {
            if stop >= start {
                start = before;
                end = end.max(stop);
            }
        }
        let joined: Vec<(u64, u64)> = self
            .covered
            .range(start..=end)
            .map(|(&from, &to)| (from, to))
            .collect();
        for (from, to) in joined {
            self.covered.remove(&from);
            end = end.max(to);
        }
        self.covered.insert(start, end);
    }
    fn complete(&self, length: u64) -> bool {
        self.contains(0, length)
    }
    fn covered_bytes(&self) -> u64 {
        self.covered.iter().map(|(start, end)| end - start).sum()
    }
    /// Counts against [`PARTIALS`]: written to lately, or being filled.
    fn active(&self) -> bool {
        !self.done && (self.filling || self.last.is_some_and(|last| last.elapsed() < STALE))
    }
    fn gaps(&self, length: u64) -> Vec<(u64, u64)> {
        let mut gaps = Vec::new();
        let mut at = 0;
        for (&start, &end) in &self.covered {
            if start > at {
                gaps.push((at, start));
            }
            at = at.max(end);
        }
        if at < length {
            gaps.push((at, length));
        }
        gaps
    }
}
/// What a change to a partial copy calls for, decided under its lock.
enum Next {
    Nothing,
    Rename,
    Remove,
}
impl Partial {
    /// The content's length: the size the complete copy must have.
    pub fn length(&self) -> u64 {
        self.length
    }
    /// Starts writing `start..end` of the temporary file back to disk now,
    /// so a copy leaves no dirty pages for later Commits to wait behind.
    /// `POSIX_FADV_DONTNEED` starts write-back of the range's dirty pages
    /// without waiting, then drops the range's pages that are already clean;
    /// pages still under write-back stay cached. Passthrough reads of the
    /// copy may so find some of it on disk only (measured in
    /// layerfs-project#413: second read of a fresh copy).
    fn write_back(&self, start: u64, end: u64) {
        let _ = posix_fadvise(
            &self.file,
            start as i64,
            (end - start) as i64,
            PosixFadviseAdvice::POSIX_FADV_DONTNEED,
        );
    }
    /// The [`PIECE`] blocks `start..end` touches that are now complete.
    fn complete_blocks(&self, progress: &Progress, start: u64, end: u64) -> Vec<(u64, u64)> {
        let mut blocks = Vec::new();
        let mut block = start / PIECE * PIECE;
        while block < end {
            let stop = (block + PIECE).min(self.length);
            if progress.contains(block, stop) {
                blocks.push((block, stop));
            }
            block += PIECE;
        }
        blocks
    }
    /// Counts one more handle writing its READs here; false once done.
    fn join(&self) -> bool {
        let mut progress = lock(&self.progress);
        if progress.done || progress.failed {
            return false;
        }
        progress.readers += 1;
        true
    }
    fn next(&self, progress: &mut Progress) -> Next {
        if progress.done || progress.writing > 0 {
            return Next::Nothing;
        }
        if progress.failed {
            if progress.readers == 0 && !progress.filling {
                progress.done = true;
                return Next::Remove;
            }
            return Next::Nothing;
        }
        if progress.complete(self.length) {
            progress.done = true;
            return Next::Rename;
        }
        Next::Nothing
    }
}
/// Writes at a moving offset of a file.
struct At<'a>(&'a File, u64);
impl Write for At<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.write_all_at(bytes, self.1)?;
        self.1 += bytes.len() as u64;
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
/// Where a gap fill reads the committed bytes of its copy.
pub trait Source: Send {
    /// The content's length; a fill whose copy has another is given up.
    fn length(&mut self) -> io::Result<u64>;
    /// Writes exactly `length` bytes from `offset` into `into`.
    fn read(&mut self, offset: u64, length: u64, into: &mut dyn Write) -> io::Result<()>;
}
/// The Store's committed content, opened on the fill's own thread.
struct Committed {
    base: BaseView,
    content: Content,
    open: Option<BaseContent>,
}
impl Committed {
    fn source(&mut self) -> io::Result<&BaseContent> {
        if self.open.is_none() {
            self.open = Some(self.base.content(self.content).map_err(io::Error::other)?);
        }
        Ok(self.open.as_ref().expect("opened content"))
    }
}
impl Source for Committed {
    fn length(&mut self) -> io::Result<u64> {
        Ok(self.source()?.length())
    }
    fn read(&mut self, offset: u64, length: u64, into: &mut dyn Write) -> io::Result<()> {
        self.source()?
            .read(offset, length, into)
            .map_err(io::Error::other)
    }
}
impl ContentCache {
    /// Empties `directory` (a copy an earlier daemon left is never trusted)
    /// and makes it the cache of every later mount of this process.
    pub fn install(directory: &Path) -> io::Result<()> {
        CACHE
            .set(Self::at(directory, CACHE_BYTES)?)
            .map_err(|_| io::Error::other("passthrough cache installed twice"))
    }
    /// A cache of at most `budget` bytes in `directory`, emptied first.
    pub fn at(directory: &Path, budget: u64) -> io::Result<Arc<Self>> {
        match fs::remove_dir_all(directory) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        fs::DirBuilder::new().mode(0o700).create(directory)?;
        Ok(Arc::new(Self {
            directory: directory.to_owned(),
            budget,
            state: Mutex::default(),
            names: AtomicU64::new(0),
            unlinks: OnceLock::new(),
        }))
    }
    pub(crate) fn installed() -> Option<Arc<Self>> {
        CACHE.get().cloned()
    }
    /// Where the complete copy of `content` lives.
    pub fn path(&self, content: &Content) -> PathBuf {
        self.directory.join(hex(content))
    }
    /// Where the copy of `content` is being written, while it is.
    pub fn temporary(&self, content: &Content) -> Option<PathBuf> {
        lock(&self.state)
            .partial
            .get(content)
            .map(|partial| partial.path.clone())
    }
    /// A file name of the cache's own that nothing else ever has.
    fn unique(&self, content: &Content, kind: &str) -> PathBuf {
        let number = self.names.fetch_add(1, Ordering::Relaxed);
        self.directory
            .join(format!(".{}.{number}.{kind}", hex(content)))
    }
    /// The length of the complete copy of `content`, if there is one.
    pub fn held(&self, content: &Content) -> Option<u64> {
        lock(&self.state)
            .held
            .get(content)
            .map(|(length, _)| *length)
    }
    /// Keeps the complete copy of `content` from eviction until the answer
    /// is dropped: it is an inode's backing file.
    pub fn in_use(self: &Arc<Self>, content: Content) -> CopyUse {
        *lock(&self.state).busy.entry(content).or_default() += 1;
        CopyUse {
            cache: self.clone(),
            content,
        }
    }
    /// The complete copy, opened read-only and kept from eviction from the
    /// moment it is found (under the same lock) until the [`CopyUse`] is
    /// dropped; its use is recorded.
    fn open(self: &Arc<Self>, content: &Content) -> Option<(File, CopyUse)> {
        let used = {
            let mut copies = lock(&self.state);
            copies.clock += 1;
            let clock = copies.clock;
            copies.held.get_mut(content)?.1 = clock;
            *copies.busy.entry(*content).or_default() += 1;
            CopyUse {
                cache: self.clone(),
                content: *content,
            }
        };
        match File::open(self.path(content)) {
            Ok(file) => Some((file, used)),
            Err(error) => {
                drop(used);
                if error.kind() == io::ErrorKind::NotFound {
                    // Gone behind the cache: forgotten, so it can be copied
                    // again.
                    let mut copies = lock(&self.state);
                    if !copies.busy.contains_key(content) {
                        if let Some((length, _)) = copies.held.remove(content) {
                            copies.used -= length;
                        }
                    }
                }
                None
            }
        }
    }
    /// Whether the cache's disk takes `length` more bytes ([`room`]) beside
    /// what the copies being written still have to write (`reserved`).
    fn fits(&self, length: u64, reserved: u64) -> bool {
        rustix::fs::statvfs(&self.directory).is_ok_and(|disk| {
            room(
                length.saturating_add(reserved),
                disk.f_bavail.saturating_mul(disk.f_frsize),
                disk.f_blocks.saturating_mul(disk.f_frsize),
            )
        })
    }
    /// Bytes the copies being written, or being started, have still to
    /// write (their files are sparse until written).
    fn reserved(copies: &Copies) -> u64 {
        copies
            .partial
            .values()
            .map(|partial| {
                let progress = lock(&partial.progress);
                if progress.done {
                    0
                } else {
                    partial.length.saturating_sub(progress.covered_bytes())
                }
            })
            .sum::<u64>()
            + copies.starting_bytes
    }
    /// Copies being written that count against [`PARTIALS`].
    fn active(copies: &Copies) -> usize {
        copies
            .partial
            .values()
            .filter(|partial| lock(&partial.progress).active())
            .count()
            + copies.starting
    }
    /// Whether a copy of `content` (`length` bytes, the file's size) could
    /// be started or joined now: checked before the content is read from
    /// the Store, so no read is spent on a copy that cannot start.
    /// [`Self::partial`] checks it all again.
    pub fn may_start(&self, content: &Content, length: u64) -> bool {
        if length < MIN_BYTES || length > self.budget / 2 {
            return false;
        }
        let reserved = {
            let copies = lock(&self.state);
            if copies.held.contains_key(content) {
                return false;
            }
            if copies.partial.contains_key(content) {
                return true;
            }
            if Self::active(&copies) >= PARTIALS {
                return false;
            }
            Self::reserved(&copies)
        };
        self.fits(length, reserved)
    }
    /// Unlinks `path` on the cache's unlink thread: freeing a large file
    /// takes time no request should wait for. Done here when the thread
    /// could not start or its queue is full.
    fn unlink(&self, path: PathBuf) {
        let queue = self.unlinks.get_or_init(|| {
            let (send, receive) = mpsc::sync_channel::<PathBuf>(UNLINKS);
            thread::Builder::new()
                .name("layerfs-unlink".into())
                .spawn(move || {
                    for path in receive {
                        let _ = fs::remove_file(path);
                    }
                })
                .ok()
                .map(|_| Mutex::new(send))
        });
        let left = match queue {
            Some(send) => lock(send).try_send(path).err().map(|error| match error {
                mpsc::TrySendError::Full(path) | mpsc::TrySendError::Disconnected(path) => path,
            }),
            None => Some(path),
        };
        if let Some(path) = left {
            let _ = fs::remove_file(path);
        }
    }
    /// Takes a copy being written out of the directory at once (a rename)
    /// and unlinks it later ([`Self::unlink`]).
    fn discard(&self, partial: &Partial) {
        let aside = self.unique(&partial.content, "removed");
        match fs::rename(&partial.path, &aside) {
            Ok(()) => self.unlink(aside),
            Err(_) => self.unlink(partial.path.clone()),
        }
    }
    /// The copy of `content` (`length` bytes: the content's own length)
    /// being written, started if there is none, fewer than [`PARTIALS`] are
    /// (stale ones not counted) and its disk has room beside the bytes the
    /// others still write; joined by one more reading handle. The file is
    /// made (disk space read, created, sized) outside the cache's lock.
    pub fn partial(&self, content: Content, length: u64) -> Option<Arc<Partial>> {
        if length < MIN_BYTES || length > self.budget / 2 {
            return None;
        }
        let (slot, reserved) = {
            let mut copies = lock(&self.state);
            if copies.held.contains_key(&content) {
                return None;
            }
            match copies.partial.get(&content) {
                Some(partial) if partial.length == length => {
                    let partial = partial.clone();
                    drop(copies);
                    return partial.join().then_some(partial);
                }
                Some(_) => return None,
                None if Self::active(&copies) >= PARTIALS => return None,
                None => {
                    let reserved = Self::reserved(&copies);
                    copies.starting += 1;
                    copies.starting_bytes += length;
                    (
                        Starting {
                            cache: self,
                            length,
                            open: true,
                        },
                        reserved,
                    )
                }
            }
        };
        let made = self.make(content, length, reserved);
        let mut copies = lock(&self.state);
        slot.end(&mut copies);
        let made = made?;
        if copies.held.contains_key(&content) || copies.partial.contains_key(&content) {
            // Another open started (or finished) the same copy meanwhile.
            let theirs = copies
                .partial
                .get(&content)
                .filter(|partial| partial.length == length)
                .cloned();
            drop(copies);
            self.unlink(made.path);
            return theirs.filter(|partial| partial.join());
        }
        let partial = Arc::new(made);
        copies.partial.insert(content, partial.clone());
        drop(copies);
        partial.join().then_some(partial)
    }
    /// A new temporary file of `length` bytes for `content`, if its disk
    /// has room ([`room`]) beside `reserved`.
    fn make(&self, content: Content, length: u64, reserved: u64) -> Option<Partial> {
        if !self.fits(length, reserved) {
            return None;
        }
        let path = self.unique(&content, "part");
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o400)
            .open(&path)
            .ok()?;
        if file.set_len(length).is_err() {
            self.unlink(path);
            return None;
        }
        Some(Partial {
            content,
            length,
            file,
            path,
            progress: Mutex::new(Progress {
                last: Some(Instant::now()),
                ..Progress::default()
            }),
        })
    }
    /// Writes one READ reply's bytes at `offset` of the copy being written;
    /// bytes past the content's length are never written.
    pub fn tee(&self, partial: &Arc<Partial>, offset: u64, bytes: &[u8]) {
        let end = offset + bytes.len() as u64;
        if bytes.is_empty() || end > partial.length {
            return;
        }
        {
            let mut progress = lock(&partial.progress);
            if progress.done || progress.failed || progress.contains(offset, end) {
                return;
            }
            progress.writing += 1;
        }
        let written = partial.file.write_all_at(bytes, offset).is_ok();
        let (blocks, next) = {
            let mut progress = lock(&partial.progress);
            progress.writing -= 1;
            let mut blocks = Vec::new();
            if written {
                progress.insert(offset, end);
                progress.last = Some(Instant::now());
                blocks = partial.complete_blocks(&progress, offset, end);
            } else {
                progress.failed = true;
            }
            (blocks, partial.next(&mut progress))
        };
        for (start, stop) in blocks {
            partial.write_back(start, stop);
        }
        self.settle(partial, next);
    }
    /// One reading handle closed. True when it was the last and ranges are
    /// missing that are worth a fill ([`worth_filling`]): the caller then
    /// fills them ([`Self::fill`]) or gives up. Missing ranges not worth it
    /// drop the copy.
    pub fn leave(&self, partial: &Arc<Partial>) -> bool {
        let (fill, next) = {
            let mut progress = lock(&partial.progress);
            progress.readers = progress.readers.saturating_sub(1);
            let missing = progress.readers == 0
                && !progress.done
                && !progress.failed
                && !progress.filling
                && !progress.complete(partial.length);
            let gaps: u64 = progress
                .gaps(partial.length)
                .iter()
                .map(|(start, end)| end - start)
                .sum();
            let fill = missing && worth_filling(partial.length, gaps);
            if fill {
                progress.filling = true;
            } else if missing {
                progress.failed = true;
            }
            (fill, partial.next(&mut progress))
        };
        self.settle(partial, next);
        fill
    }
    /// Reads the missing ranges from `source` on a thread of its own. The
    /// thread stops at its next block once `ended` is set (the mount ended),
    /// gives the copy up and drops `source` with its Store client.
    pub fn fill(
        self: &Arc<Self>,
        partial: Arc<Partial>,
        mut source: Box<dyn Source>,
        ended: Arc<AtomicBool>,
    ) {
        let (cache, kept) = (self.clone(), partial.clone());
        let spawned = thread::Builder::new()
            .name("layerfs-copy".into())
            .spawn(move || {
                let gaps = {
                    let mut progress = lock(&partial.progress);
                    progress.writing += 1;
                    progress.gaps(partial.length)
                };
                // Ends the fill however the thread ends, a panic included:
                // a jammed `writing` or `filling` would keep the copy (and
                // its slot) forever.
                let mut fill = FillEnd {
                    cache,
                    partial: partial.clone(),
                    failed: true,
                };
                let filled = (|| {
                    if source.length()? != partial.length {
                        return Err(io::Error::other("content length differs"));
                    }
                    for (start, end) in gaps {
                        let mut offset = start;
                        while offset < end {
                            if ended.load(Ordering::Acquire) {
                                return Err(io::Error::other("the mount ended"));
                            }
                            let piece = PIECE.min(end - offset);
                            {
                                // READ replies may have written it meanwhile.
                                let progress = lock(&partial.progress);
                                if progress.complete(partial.length) {
                                    return Ok(());
                                }
                                if progress.contains(offset, offset + piece) {
                                    offset += piece;
                                    continue;
                                }
                            }
                            source.read(offset, piece, &mut At(&partial.file, offset))?;
                            lock(&partial.progress).insert(offset, offset + piece);
                            partial.write_back(offset, offset + piece);
                            offset += piece;
                        }
                    }
                    Ok::<_, io::Error>(())
                })();
                drop(source);
                fill.failed = filled.is_err();
            });
        if spawned.is_err() {
            self.abandon(&kept);
        }
    }
    /// Gives up a copy whose last reader closed with ranges missing.
    pub fn abandon(&self, partial: &Arc<Partial>) {
        let next = {
            let mut progress = lock(&partial.progress);
            progress.filling = false;
            progress.failed = true;
            partial.next(&mut progress)
        };
        self.settle(partial, next);
    }
    /// A copy is renamed when its ranges cover the content's length, whether
    /// READ replies or a fill completed it: that coverage is the guard (no
    /// byte past the length is ever written, and the file was sized to the
    /// length when it was started). The size check before the rename only
    /// catches a file changed behind the cache; such a copy is removed.
    /// What [`Next`] calls for: a rename, a record and the evicted copies
    /// renamed aside (metadata work, done here), or a copy taken out of the
    /// directory; every unlink is left to the unlink thread.
    fn settle(&self, partial: &Arc<Partial>, next: Next) {
        let content = partial.content;
        let forget = |copies: &mut Copies| {
            if copies
                .partial
                .get(&content)
                .is_some_and(|current| Arc::ptr_eq(current, partial))
            {
                copies.partial.remove(&content);
            }
        };
        match next {
            Next::Nothing => {}
            Next::Rename => {
                let renamed = partial
                    .file
                    .metadata()
                    .is_ok_and(|meta| meta.len() == partial.length)
                    && fs::rename(&partial.path, self.path(&content)).is_ok();
                let evicted = {
                    let mut copies = lock(&self.state);
                    forget(&mut copies);
                    if renamed {
                        self.admit(&mut copies, content, partial.length)
                    } else {
                        Vec::new()
                    }
                };
                if !renamed {
                    self.discard(partial);
                }
                for path in evicted {
                    self.unlink(path);
                }
            }
            Next::Remove => {
                self.discard(partial);
                forget(&mut lock(&self.state));
            }
        }
    }
    /// Records a renamed copy, evicting the least recently used ones past the
    /// budget; a copy registered as a backing file is never evicted (the
    /// cache may then stay above its budget until it is released). Evicted
    /// copies are renamed aside here and returned, to be unlinked after the
    /// lock.
    fn admit(&self, copies: &mut Copies, content: Content, length: u64) -> Vec<PathBuf> {
        let mut evicted = Vec::new();
        // Copies whose rename aside failed: kept, and counted, as they are.
        let mut kept = Vec::new();
        while copies.used + length > self.budget {
            let Some(oldest) = copies
                .held
                .iter()
                .filter(|(content, _)| {
                    !copies.busy.contains_key(*content) && !kept.contains(*content)
                })
                .min_by_key(|(_, (_, used))| *used)
                .map(|(content, _)| *content)
            else {
                break;
            };
            let aside = self.unique(&oldest, "evicted");
            match fs::rename(self.path(&oldest), &aside) {
                Ok(()) => evicted.push(aside),
                // Gone already: nothing on disk to count.
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(_) => {
                    kept.push(oldest);
                    continue;
                }
            }
            if let Some((old, _)) = copies.held.remove(&oldest) {
                copies.used -= old;
            }
        }
        copies.clock += 1;
        copies.used += length;
        copies.held.insert(content, (length, copies.clock));
        evicted
    }
}

/// How one read-only open is answered.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Choice {
    /// The ordinary open: the kernel's page cache, READs to the daemon.
    Cached,
    /// The inode is in passthrough mode: its backing id.
    Through,
    /// The first passthrough open of the inode: register its copy.
    Register,
}
/// The decision for one read-only open of a regular file. `cached` counts
/// the inode's open cached handles (admitted writers among them, but not a
/// writer admitted beside a backing, which the kernel refuses), `inflight`
/// the mutations of its content (WRITE, size SETATTR) not yet replied.
/// `backing` is `Some` while the inode has a backing file, `Some(true)` when
/// no byte of the inode was written since that backing was registered.
/// `quiet` says nothing that could change the file's bytes happened since
/// this open began (no writer admitted or released, no CREATE, no mutation
/// arrived or replied: [`OpenTable`]). `unchanged` is the content the file
/// has when it has no row in the Workspace, and `held` says a complete copy
/// of that content exists.
///
/// A backing is answered on the inode's own record, not on its rows: while
/// the inode is in passthrough mode the kernel refuses writers and the
/// daemon refuses size changes and merged Commits that change its content,
/// so a metadata change (chmod, utimes) leaves its bytes, and its later
/// opens, as they were. A write since the backing was registered, a
/// mutation in flight, or a cached open beside it means the kernel already
/// left passthrough mode (only the last passthrough RELEASE is still on its
/// way): the ordinary open is right then, and were the kernel still in that
/// mode it would refuse the open, never show other bytes.
pub fn choose(
    cached: u32,
    inflight: u32,
    backing: Option<bool>,
    quiet: bool,
    unchanged: Option<&Content>,
    held: bool,
) -> Choice {
    if cached > 0 || inflight > 0 {
        return Choice::Cached;
    }
    match backing {
        Some(true) => Choice::Through,
        Some(false) => Choice::Cached,
        None if quiet && unchanged.is_some() && held => Choice::Register,
        None => Choice::Cached,
    }
}

struct Backing {
    id: Arc<BackingId>,
    /// The inode's write count when the backing was registered.
    writes: u64,
    /// Keeps the copy from eviction while the kernel may read it.
    _copy: CopyUse,
}
#[derive(Default)]
struct InodeOpens {
    cached: u32,
    through: u32,
    /// Writers admitted while the inode had a backing: the kernel refuses
    /// them while it is in passthrough mode (their RELEASE comes at once),
    /// so they do not make it cached. Counted as cached once the backing
    /// goes (the kernel admitted the ones still open).
    refusable: u32,
    /// Read-only opens deciding now: they keep these counts.
    deciding: u32,
    /// Content mutations arrived and not yet replied.
    inflight: u32,
    /// Writers admitted or released, CREATEs, content mutations arrived or
    /// replied.
    changes: u64,
    /// Content mutations arrived or replied.
    writes: u64,
    /// Present exactly while `through` is above zero.
    backing: Option<Backing>,
}
impl InodeOpens {
    fn idle(&self) -> bool {
        self.cached == 0
            && self.through == 0
            && self.refusable == 0
            && self.deciding == 0
            && self.inflight == 0
    }
}
struct Handle {
    serial: u64,
    through: bool,
    /// A cached open that may write: its admission and its RELEASE change
    /// the inode.
    writer: bool,
    /// A writer admitted beside a backing ([`InodeOpens::refusable`]).
    refusable: bool,
    /// The copy this handle's READs are written into, and the base root the
    /// file had that content at.
    tee: Option<(Arc<Partial>, [u8; 32])>,
    /// A passthrough handle's pin of its serial in the Workspace.
    _pin: Option<Pin>,
}
/// What a read-only open saw of its inode when it began ([`OpenTable::begin`]).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Mark(u64);
/// One mount's open handles, per inode, and what changed each inode while
/// an open of it was deciding (layerfs-project#413).
///
/// A read-only open reads the file's content outside the mount's lock, and
/// only then decides under it. A writer that opens, writes and closes in
/// between, or a path truncate, leaves no cached open behind and no backing
/// to refuse it: the open must not then register the copy of the content it
/// read. So it begins ([`Self::begin`]) before it reads anything, and is
/// answered [`Choice::Register`] only when its inode's change count is
/// still the one it began with and no content mutation is in flight. A
/// writer counts at admission, before its OPEN is answered, and again at
/// its RELEASE, after its last write; a CREATE counts at its reply. A
/// content mutation (WRITE, size SETATTR) counts when it arrives
/// ([`Self::start`]), stays in flight while it waits behind a Commit's
/// mutation hold or other requests, and counts again once replied
/// ([`Self::done`]), so one admitted before an open began but applied after
/// its read is seen. Unlink, link and rename change names, not any serial's
/// content (an open is of a serial); preallocation and range copies are
/// not implemented (ENOSYS).
#[derive(Default)]
pub struct OpenTable {
    inodes: HashMap<u64, InodeOpens>,
    handles: HashMap<u64, Handle>,
}
impl OpenTable {
    /// A read-only open of `serial` begins: its inode's counts are kept
    /// until [`Self::finish`].
    pub fn begin(&mut self, serial: u64) -> Mark {
        let inode = self.inodes.entry(serial).or_default();
        inode.deciding += 1;
        Mark(inode.changes)
    }
    /// That open decided.
    pub fn finish(&mut self, serial: u64) {
        if let Some(inode) = self.inodes.get_mut(&serial) {
            inode.deciding = inode.deciding.saturating_sub(1);
            self.prune(serial);
        }
    }
    /// A cached open of `serial` through `handle`; a `writer` changes it.
    pub fn admit(&mut self, serial: u64, handle: u64, writer: bool) {
        self.count(serial, handle, writer, None);
    }
    /// A content mutation of `serial` arrived: in flight until [`Self::done`].
    pub fn start(&mut self, serial: u64) {
        let inode = self.inodes.entry(serial).or_default();
        inode.inflight += 1;
        inode.changes += 1;
        inode.writes += 1;
    }
    /// That mutation was replied (applied or refused).
    pub fn done(&mut self, serial: u64) {
        if let Some(inode) = self.inodes.get_mut(&serial) {
            inode.inflight = inode.inflight.saturating_sub(1);
            inode.changes += 1;
            inode.writes += 1;
            self.prune(serial);
        }
    }
    /// The decision ([`choose`]) for a read-only open of `serial` that began
    /// at `mark`.
    pub fn choice(
        &self,
        serial: u64,
        mark: Mark,
        unchanged: Option<&Content>,
        held: bool,
    ) -> Choice {
        let Some(inode) = self.inodes.get(&serial) else {
            return Choice::Cached;
        };
        choose(
            inode.cached,
            inode.inflight,
            inode
                .backing
                .as_ref()
                .map(|backing| backing.writes == inode.writes),
            inode.changes == mark.0,
            unchanged,
            held,
        )
    }
    /// RELEASE of `handle`; false for a handle not counted.
    pub fn release(&mut self, handle: u64) -> bool {
        self.remove(handle).is_some()
    }
    fn prune(&mut self, serial: u64) {
        if self.inodes.get(&serial).is_some_and(InodeOpens::idle) {
            self.inodes.remove(&serial);
        }
    }
    fn count(
        &mut self,
        serial: u64,
        handle: u64,
        writer: bool,
        pin: Option<Pin>,
    ) -> &mut InodeOpens {
        let through = pin.is_some();
        let inode = self.inodes.entry(serial).or_default();
        let refusable = writer && !through && inode.backing.is_some();
        if through {
            inode.through += 1;
        } else if refusable {
            inode.refusable += 1;
        } else {
            inode.cached += 1;
        }
        if writer {
            inode.changes += 1;
        }
        self.handles.insert(
            handle,
            Handle {
                serial,
                through,
                writer,
                refusable,
                tee: None,
                _pin: pin,
            },
        );
        self.inodes.get_mut(&serial).expect("counted inode")
    }
    /// The handle's record and, at its inode's last passthrough RELEASE,
    /// its backing.
    fn remove(&mut self, handle: u64) -> Option<(Handle, Option<Backing>)> {
        let entry = self.handles.remove(&handle)?;
        let mut closed = None;
        if let Some(inode) = self.inodes.get_mut(&entry.serial) {
            if entry.through {
                inode.through = inode.through.saturating_sub(1);
            } else if entry.refusable && inode.refusable > 0 {
                inode.refusable -= 1;
            } else {
                inode.cached = inode.cached.saturating_sub(1);
            }
            if entry.writer {
                inode.changes += 1;
            }
            if inode.through == 0 {
                closed = inode.backing.take();
                // The kernel left passthrough mode: writers it admitted
                // beside the backing are ordinary cached opens now.
                inode.cached += std::mem::take(&mut inode.refusable);
            }
            self.prune(entry.serial);
        }
        Some((entry, closed))
    }
}

/// A content mutation of one file in flight for read passthrough: arrived,
/// not yet replied ([`OpenTable::start`]); done when dropped, after its
/// request's reply.
pub(crate) struct Mutating {
    passthrough: Arc<Passthrough>,
    serial: u64,
}
impl Drop for Mutating {
    fn drop(&mut self) {
        lock(&self.passthrough.opens).done(self.serial);
    }
}

/// One mount's passthrough state.
pub struct Passthrough {
    cache: Option<Arc<ContentCache>>,
    on: AtomicBool,
    /// The kernel refused a backing file for good on this mount: no further
    /// one is registered and no copy started.
    refused: AtomicBool,
    opens: Mutex<OpenTable>,
    /// Handles whose READs are written into a copy.
    teeing: AtomicUsize,
    /// Set when the mount ends: its gap fills stop.
    ended: Arc<AtomicBool>,
}
/// What an open is replied with, decided under the mount's lock.
enum Answer {
    Cached,
    Through(Arc<BackingId>),
}
/// The facts of an open file with no row in its Workspace.
struct Facts {
    content: Content,
    /// The base root the file has that content at.
    root: [u8; 32],
    base: BaseView,
}
/// A read-only open that began ([`OpenTable::begin`]); it finishes when
/// dropped, also when its request is dropped half way.
struct Begun<'a> {
    opens: &'a Mutex<OpenTable>,
    serial: u64,
    done: bool,
}
impl Begun<'_> {
    fn finish(&mut self, opens: &mut OpenTable) {
        if !self.done {
            self.done = true;
            opens.finish(self.serial);
        }
    }
}
impl Drop for Begun<'_> {
    fn drop(&mut self) {
        if !self.done {
            lock(self.opens).finish(self.serial);
        }
    }
}
/// A read-only open's handle not yet answered ([`Passthrough::open`]):
/// released when dropped armed, as its RELEASE would.
struct Unanswered<'a> {
    passthrough: &'a Passthrough,
    handle: u64,
    armed: bool,
}
impl Drop for Unanswered<'_> {
    fn drop(&mut self) {
        if self.armed {
            // Gaps dropped unfilled give their copy up.
            drop(self.passthrough.released(self.handle));
        }
    }
}
/// A copy whose last reading handle closed with ranges missing; the RELEASE
/// that returned it fills them ([`Passthrough::fill`]).
pub struct Gaps {
    cache: Arc<ContentCache>,
    partial: Option<Arc<Partial>>,
    ended: Arc<AtomicBool>,
}
impl Drop for Gaps {
    /// Gaps nobody filled: the copy is given up.
    fn drop(&mut self) {
        if let Some(partial) = self.partial.take() {
            self.cache.abandon(&partial);
        }
    }
}
impl Passthrough {
    /// A writeback mount never asks for passthrough (6.12 refuses the pair).
    pub(crate) fn new(writeback: bool) -> Self {
        Self {
            cache: if writeback {
                None
            } else {
                ContentCache::installed()
            },
            on: AtomicBool::new(false),
            refused: AtomicBool::new(false),
            opens: Mutex::default(),
            teeing: AtomicUsize::new(0),
            ended: Arc::new(AtomicBool::new(false)),
        }
    }
    /// Whether INIT asks the kernel for passthrough.
    pub(crate) fn wanted(&self) -> bool {
        self.cache.is_some()
    }
    /// INIT's outcome; set before any open.
    pub(crate) fn negotiated(&self, on: bool) {
        self.on.store(
            on && self.cache.is_some() && !self.ended.load(Ordering::Acquire),
            Ordering::Release,
        );
    }
    fn on(&self) -> bool {
        self.on.load(Ordering::Acquire)
    }
    /// A WRITE of `serial` arrived: in flight until the returned value is
    /// dropped after its reply. It ends the passthrough of the inode's
    /// current backing and refuses a registration meanwhile.
    pub(crate) fn mutating(self: &Arc<Self>, serial: u64) -> Option<Mutating> {
        if !self.on() {
            return None;
        }
        lock(&self.opens).start(serial);
        Some(Mutating {
            passthrough: self.clone(),
            serial,
        })
    }
    /// Whether SETATTR may change the size of `serial` through `handle`:
    /// never while the inode is in passthrough mode, unless `handle` is a
    /// non-passthrough open of it (cached, or a writer admitted beside the
    /// backing: the kernel admitted it, so it had left that mode; only the
    /// last RELEASE is still on its way). An
    /// admitted size change is in flight ([`Self::mutating`]) from this
    /// decision, under the same lock.
    pub(crate) fn resize(
        self: &Arc<Self>,
        serial: u64,
        handle: Option<u64>,
    ) -> Result<Option<Mutating>, ()> {
        if !self.on() {
            return Ok(None);
        }
        let mut opens = lock(&self.opens);
        let passing = opens
            .inodes
            .get(&serial)
            .is_some_and(|inode| inode.backing.is_some());
        let admitted = !passing
            || handle
                .and_then(|handle| opens.handles.get(&handle))
                .is_some_and(|entry| entry.serial == serial && !entry.through);
        if !admitted {
            return Err(());
        }
        opens.start(serial);
        Ok(Some(Mutating {
            passthrough: self.clone(),
            serial,
        }))
    }
    /// OPEN of a regular file whose handle the engine recorded. `writer`:
    /// the open may write. `O_TRUNC` never reaches OPEN (`atomic_o_trunc`
    /// is not negotiated): the kernel truncates with a size SETATTR after
    /// the open, which [`Self::resize`] decides.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn open(
        &self,
        reply: ReplyOpen,
        services: &Arc<dyn RequestServices>,
        mount: KernelMount,
        serial: u64,
        handle: u64,
        writer: bool,
        length: u64,
        flags: FopenFlags,
    ) {
        let fh = FileHandle(handle);
        let Some(cache) = self.cache.as_ref().filter(|_| self.on()) else {
            return reply.opened(fh, flags);
        };
        if writer {
            // The ordinary open, counted as a change before it is answered.
            // An inode in passthrough mode makes the kernel refuse it (EIO)
            // and send its RELEASE first.
            lock(&self.opens).admit(serial, handle, true);
            return reply.opened(fh, flags);
        }
        // Begun before anything is read: a change from here on refuses the
        // registration below (`OpenTable`).
        let (mark, passing) = {
            let mut opens = lock(&self.opens);
            let mark = opens.begin(serial);
            let passing = opens.inodes[&serial].backing.is_some();
            (mark, passing)
        };
        let mut begun = Begun {
            opens: &self.opens,
            serial,
            done: false,
        };
        let worth = passing || (length >= MIN_BYTES && !self.refused.load(Ordering::Acquire));
        let pins = services.pins();
        // Installs before the base is read: one completed after it shows.
        let installs = pins.as_ref().map(|pins| pins.installs());
        // An inode in passthrough mode is answered on its record alone.
        let facts = if worth && !passing {
            unchanged(services, mount, serial, handle).await
        } else {
            None
        };
        let content = facts.as_ref().map(|facts| facts.content);
        // A held copy is kept from eviction from the moment it is found.
        let mut copy = content.as_ref().and_then(|content| cache.open(content));
        // A copy is sized by its content, read from the content itself, and
        // only when one could start now (the file's size stands in for the
        // check, `partial` checks again).
        let start = match (&copy, facts) {
            (None, Some(facts))
                if !self.refused.load(Ordering::Acquire)
                    && cache.may_start(&facts.content, length) =>
            {
                facts
                    .base
                    .content(facts.content)
                    .ok()
                    .map(|source| (facts.content, facts.root, source.length()))
            }
            _ => None,
        };
        // Until the reply is sent: a handle counted below whose reply never
        // goes out (a panic: the reply then fails with EIO and no RELEASE
        // comes) is released here, its pin and backing with it.
        let mut unanswered = Unanswered {
            passthrough: self,
            handle,
            armed: true,
        };
        let answer = {
            let mut opens = lock(&self.opens);
            let choice = opens.choice(serial, mark, content.as_ref(), copy.is_some());
            begun.finish(&mut opens);
            // Pinned here, after the decision and with no await until the
            // pin is in the table or dropped. A backing means its handles
            // hold pins of the serial, so no fence covers it (a fence is
            // refused while a changed serial is pinned, and an exempt one is
            // not fenced) and no install changed its content since: such an
            // open is pinned with no further check. A first registration
            // read the base itself: a merged Commit that changes the file's
            // content meets this pin (refused), fenced the serial first (no
            // pin: served as before), or installed before the pin, which the
            // install count shows (served as before).
            let pin = |check: bool| {
                pins.as_ref().and_then(|pins| {
                    pins.pin(serial)
                        .filter(|_| !check || Some(pins.installs()) == installs)
                })
            };
            match choice {
                Choice::Through => match pin(false) {
                    Some(pin) => {
                        let inode = opens.count(serial, handle, false, Some(pin));
                        let backing = inode.backing.as_ref().expect("passthrough inode");
                        Answer::Through(backing.id.clone())
                    }
                    // No pin of a serial with a backing: not reached (see
                    // above); the kernel would refuse the ordinary open.
                    None => {
                        opens.count(serial, handle, false, None);
                        Answer::Cached
                    }
                },
                Choice::Register if !self.refused.load(Ordering::Acquire) => {
                    match (copy.take(), pin(true)) {
                        (Some((file, used)), Some(pin)) => match reply.open_backing(&file) {
                            Ok(id) => {
                                let id = Arc::new(id);
                                let inode = opens.count(serial, handle, false, Some(pin));
                                inode.backing = Some(Backing {
                                    id: id.clone(),
                                    writes: inode.writes,
                                    _copy: used,
                                });
                                Answer::Through(id)
                            }
                            Err(error) => {
                                if matches!(
                                    error.raw_os_error().map(OsErrno::from_raw),
                                    Some(OsErrno::EPERM | OsErrno::ELOOP | OsErrno::EOPNOTSUPP)
                                ) {
                                    self.refused.store(true, Ordering::Release);
                                }
                                opens.count(serial, handle, false, None);
                                Answer::Cached
                            }
                        },
                        _ => {
                            opens.count(serial, handle, false, None);
                            Answer::Cached
                        }
                    }
                }
                _ => {
                    opens.count(serial, handle, false, None);
                    Answer::Cached
                }
            }
        };
        drop(copy);
        // A first open of content with no copy feeds one: started outside
        // the mount's lock (a file and its size on disk), and attached
        // before the open is answered, so no READ of it comes earlier.
        if let (Answer::Cached, Some((content, root, length))) = (&answer, start) {
            if let Some(partial) = cache.partial(content, length) {
                let attached = {
                    let mut opens = lock(&self.opens);
                    match opens.handles.get_mut(&handle) {
                        Some(entry) => {
                            entry.tee = Some((partial.clone(), root));
                            self.teeing.fetch_add(1, Ordering::AcqRel);
                            true
                        }
                        // The mount ended meanwhile.
                        None => false,
                    }
                };
                if !attached && cache.leave(&partial) {
                    cache.abandon(&partial);
                }
            }
        }
        unanswered.armed = false;
        match answer {
            Answer::Cached => reply.opened(fh, flags),
            Answer::Through(id) => reply.opened_passthrough(fh, FopenFlags::empty(), &id),
        }
    }
    /// A READ reply of `handle`: written into the copy the handle feeds when
    /// its bytes are the content of the open (read at the open's base root,
    /// with no local row).
    pub(crate) fn read(&self, handle: u64, offset: u64, bytes: &[u8], inherited: Option<[u8; 32]>) {
        if self.teeing.load(Ordering::Acquire) == 0 {
            return;
        }
        let (Some(cache), Some(inherited)) = (&self.cache, inherited) else {
            return;
        };
        let tee = lock(&self.opens)
            .handles
            .get(&handle)
            .and_then(|entry| entry.tee.as_ref())
            .filter(|(_, root)| *root == inherited)
            .map(|(partial, _)| partial.clone());
        if let Some(partial) = tee {
            cache.tee(&partial, offset, bytes);
        }
    }
    /// CREATE's open handle, counted as a cached writer. A CREATE never
    /// meets an inode in passthrough mode through this mount (the kernel
    /// holds its positive entry); if it did, the kernel would refuse this
    /// open (EIO), never map the copy.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn created(
        &self,
        reply: ReplyCreate,
        ttl: &Duration,
        attributes: &FileAttr,
        generation: Generation,
        serial: u64,
        handle: u64,
        flags: FopenFlags,
    ) {
        if self.on() {
            lock(&self.opens).admit(serial, handle, true);
        }
        reply.created(ttl, attributes, generation, FileHandle(handle), flags)
    }
    /// RELEASE of a file handle. The kernel has already left the handle's
    /// mode; the last passthrough handle of an inode closes its backing id,
    /// and each passthrough handle drops its pin. Answers the copy the handle
    /// fed when its ranges must now be filled.
    pub(crate) fn released(&self, handle: u64) -> Option<Gaps> {
        let (entry, closed) = lock(&self.opens).remove(handle)?;
        drop(closed);
        let (partial, _) = entry.tee?;
        self.teeing.fetch_sub(1, Ordering::AcqRel);
        let cache = self.cache.clone()?;
        cache.leave(&partial).then(|| Gaps {
            cache,
            partial: Some(partial),
            ended: self.ended.clone(),
        })
    }
    /// Fills the ranges a closed copy misses from the Store on a thread of
    /// its own; without a Store reader the copy is given up.
    pub(crate) async fn fill(mut gaps: Gaps, services: &Arc<dyn RequestServices>) {
        let Ok(base) = services.base().await else {
            return;
        };
        if let Some(partial) = gaps.partial.take() {
            let source = Committed {
                base,
                content: partial.content,
                open: None,
            };
            gaps.cache
                .fill(partial, Box::new(source), gaps.ended.clone());
        }
    }
    /// The mount ended (its drain completed, or it is dropped): its gap
    /// fills stop, every pin and backing id it held is dropped, and the
    /// copies its open handles fed are given up. Request futures still
    /// retained elsewhere keep this value alive, so this runs when the
    /// session releases the mount, not only on drop. Idempotent.
    pub(crate) fn end(&self) {
        self.ended.store(true, Ordering::Release);
        self.on.store(false, Ordering::Release);
        let opens = std::mem::take(&mut *lock(&self.opens));
        self.teeing.store(0, Ordering::Release);
        let Some(cache) = &self.cache else {
            return;
        };
        for (_, entry) in opens.handles {
            if let Some((partial, _)) = entry.tee {
                if cache.leave(&partial) {
                    cache.abandon(&partial);
                }
            }
        }
    }
}
impl Drop for Passthrough {
    fn drop(&mut self) {
        self.end();
    }
}

/// The content of an open file with no row in its Workspace, the base root
/// it has that content at, and that base: one read visit through the new
/// handle, then the inode at that base. `None` for a changed file or any
/// failure.
async fn unchanged(
    services: &Arc<dyn RequestServices>,
    mount: KernelMount,
    serial: u64,
    handle: u64,
) -> Option<Facts> {
    let visit = services
        .read_visit(mount, serial, Some(handle), 0, 1)
        .await
        .ok()?;
    let (root, value, local) = {
        let window = visit.get();
        (window.root, window.base, window.local.is_some())
    };
    drop(visit);
    if local {
        return None;
    }
    let base = services.base().await.ok()?;
    if base.identity().0.to_bytes() != root {
        return None;
    }
    let value = match value {
        Some(value) => value,
        None => base.inode(serial).ok()?.value,
    };
    (value.kind == InodeKind::RegularFile).then(|| Facts {
        content: value.content_root.to_bytes(),
        root,
        base,
    })
}

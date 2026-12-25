//! The source's git indexes, imported as a mount shows their files.
//!
//! git keeps each tracked file's times, inode number, owner and length beside
//! its object in the index, and reads the file again when one of them
//! differs. The source's numbers never match a mount's, so the first `git
//! status` in every Workspace of an imported repository read every tracked
//! file. Init reads every file once and knows what a mount will show for it,
//! so it writes that into the entry of each file whose content is the entry's
//! object: it digests the content, unless the entry matches the file in the
//! source and git would not look further there either. A copy of the source
//! in its place has none of its numbers, and keeps their [`evidence`]. Every
//! other entry loses its stat data, as git itself marks one it has to compare
//! with its file.
//!
//! Each `.git` the scan meets names an index: a repository's, one nested in
//! it, a submodule's or a linked worktree's with a relative `gitdir`. Names,
//! objects, flags and extensions stay as they are. An index that is not
//! understood whole (a split index, SHA-256 names, a wrong checksum) and one
//! after the first [`INDEXES`] is imported as the source has it, and so is one
//! over [`INDEX_BYTES`] or one that would take the copies over
//! [`COPIES_BYTES`]: the copies on disk are bounded.
//!
//! An index grows with its repository, so none is held: it is copied as it is
//! read to a file without a name, beside the backing of the import, and one
//! that cannot be copied is an ordinary file. Until it is written, an entry's
//! stat data in the copy is what finds the entry by its path and what Init
//! learned of the file. In memory are the heads of the
//! chains of entries, [`CHAINS`] of them (twice while an index is read), and
//! one window of each stream.
use super::sha1::Sha1;
use crate::backing::Stamp;
use crate::error::{content, storage, ProjectError as Failure};
use crate::namespace::ImportProgress;
use layerfs_content::filesystem::inode_number;
use layerfs_content::{construct_stream, inode_leaf::InodeKind, ObjectId};
use layerfs_persistence::unnamed_file;
use layerfs_storage::{Save, Storage};
use layerfs_telemetry::timer::Timing;
use std::{
    ffi::{OsStr, OsString},
    fs::{self, File, Metadata},
    hash::{DefaultHasher, Hash, Hasher},
    io::{self, BufRead, BufReader, ErrorKind, Read, Seek, SeekFrom},
    os::unix::{
        ffi::{OsStrExt, OsStringExt},
        fs::{FileExt, MetadataExt},
    },
    path::{Component, Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        OnceLock,
    },
    time::{Instant, SystemTime, UNIX_EPOCH},
};

/// Indexes one Init writes at most.
const INDEXES: usize = 4096;
/// Bytes of one index copied: a larger one is imported as the source has it.
const INDEX_BYTES: u64 = 256 << 20;
/// Bytes of all copies together: a later index is imported as the source has it.
const COPIES_BYTES: u64 = 1 << 30;
/// Chains the entries of all indexes are found by.
const CHAINS: usize = 1 << 16;
/// Bytes one stream reads at a time.
const WINDOW: usize = 64 * 1024;
/// A path longer than this names no file of a mount.
const PATH_BYTES: usize = 4096;
/// A `.git` file longer than this names no directory.
const GITDIR_BYTES: u64 = 8192;

/// Bytes of an entry's stat data, ten words, and where some of them are.
const STAT: usize = 40;
const MODIFIED: usize = 8;
const INODE: usize = 20;
const MODE: usize = 24;
const LENGTH: usize = 36;
/// What a copy has in their place until its index is written: where the entry
/// before this one in its chain starts, the hash of its path, whether Init
/// found the file unchanged, the file's position at [`INODE`], and first the
/// evidence of the source, then the file's modification time.
const BEFORE: usize = 0;
const HASH: usize = 8;
const FILLED: usize = 16;
const EVIDENCE: usize = 28;
/// Bytes of an object name and of the index's own checksum.
const NAME: usize = 20;

/// The user a mount shows as every file's owner: the one its Sandbox runs
/// commands as. The default is every Sandbox's but a native one's.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CommandUser {
    /// Shown user id.
    pub uid: u32,
    /// Shown group id.
    pub gid: u32,
}
impl Default for CommandUser {
    fn default() -> Self {
        Self { uid: 501, gid: 20 }
    }
}

/// The entry of one tracked file: where it starts in the copies, and its
/// words and object name there.
pub(crate) struct Tracked<'a> {
    copies: &'a File,
    at: u64,
    bytes: [u8; STAT + NAME],
}
impl Tracked<'_> {
    /// Whether git in the source takes the file for unchanged without a look
    /// at its content; `file` is the source's or its copy's.
    pub(crate) fn unchanged(&self, file: &Metadata) -> bool {
        let entry = long(&self.bytes, EVIDENCE);
        let kept = (file.atime(), file.atime_nsec());
        entry != 0 && (entry == evidence(file) || evidence_time(entry) == kept)
    }

    /// Whether `content` is the entry's object.
    pub(crate) fn names(&self, content: Sha1) -> bool {
        self.bytes[STAT..] == content.finish()
    }

    /// Notes in the entry of an unchanged file what a mount shows of it.
    pub(crate) fn fill(self, position: u64, stamp: &Stamp) -> io::Result<()> {
        let mut bytes = self.bytes;
        put(&mut bytes, FILLED, &1u32.to_be_bytes());
        put(&mut bytes, INODE, &(position as u32).to_be_bytes());
        put(&mut bytes, EVIDENCE, &(stamp.mtime as u32).to_be_bytes());
        let nanoseconds = stamp.mtime_nsec as u32;
        put(&mut bytes, EVIDENCE + 4, &nanoseconds.to_be_bytes());
        put(&mut bytes, LENGTH, &(stamp.len as u32).to_be_bytes());
        let at = self.at + FILLED as u64;
        self.copies.write_all_at(&bytes[FILLED..STAT], at)
    }
}

/// One index in the copies.
struct Index {
    file: PathBuf,
    stamp: Stamp,
    at: u64,
    /// The index file's own position, once its job was set aside.
    position: OnceLock<u64>,
}

/// One index file as imported: its position, content root and modification
/// time.
pub(crate) struct Written {
    pub position: u64,
    pub root: ObjectId,
    pub mtime_seconds: i64,
    pub mtime_nanoseconds: u32,
}

/// Every git index one Init found in its source.
pub(crate) struct GitIndexes {
    user: CommandUser,
    source: PathBuf,
    /// When this Init began, in seconds, before it read any tracked file.
    began: i64,
    /// Where `copies` is made.
    directory: PathBuf,
    /// The indexes one behind the other, in a file without a name; none
    /// before the first index.
    copies: Option<File>,
    /// Where the last entry of each chain starts; empty without an index.
    /// Two paths of one hash only cost the first its match: what fills an
    /// entry was compared with the entry's own object.
    chains: Vec<u64>,
    indexes: Vec<Index>,
}
impl GitIndexes {
    /// The indexes of `source`, for mounts that show every file as `user`'s,
    /// copied to a file in `directory`.
    pub(crate) fn new(source: &Path, user: CommandUser, directory: PathBuf) -> Self {
        let began = SystemTime::now().duration_since(UNIX_EPOCH);
        Self {
            user,
            source: source.to_owned(),
            began: began.map_or(0, |began| began.as_secs() as i64),
            directory,
            copies: None,
            chains: Vec::new(),
            indexes: Vec::new(),
        }
    }

    /// Takes in the index of the work tree at `directory`, whose `.git` is of
    /// `kind`. One that is not whole, or cannot be read or copied here, is an
    /// ordinary file of the import, which reports what is wrong with it.
    pub(crate) fn open(
        &mut self,
        directory: &Path,
        kind: InodeKind,
        stop: Option<&AtomicBool>,
        deadline: Instant,
    ) {
        let git = match kind {
            InodeKind::Directory => Some(directory.join(".git")),
            InodeKind::RegularFile => self.gitdir(directory),
            InodeKind::Symlink => None,
        };
        let Some(file) = git.map(|git| git.join("index")) else {
            return;
        };
        let found = opened(&file)
            .filter(|(stamp, _)| stamp.len <= INDEX_BYTES && self.indexes.len() < INDEXES);
        let Some((stamp, source)) = found else {
            return;
        };
        self.chains.resize(CHAINS, 0);
        let before_it = self.chains.clone();
        let before = self
            .copies
            .as_ref()
            .map_or(0, |copies| copies.metadata().map_or(0, |meta| meta.len()));
        match self.copy(directory, (&source, &stamp), stop, deadline) {
            Ok(Some(at)) => self.indexes.push(Index {
                file,
                stamp,
                at,
                position: OnceLock::new(),
            }),
            // No chain leads into its copy, which may lack what they name.
            _ => {
                self.chains = before_it;
                if let Some(copies) = &self.copies {
                    // A copy that failed or was refused leaves no bytes behind.
                    let _ = copies.set_len(before);
                    if before == 0 && self.indexes.is_empty() {
                        self.copies = None;
                    }
                }
            }
        }
    }

    /// Copies the index `source` of the work tree at `directory`, its entries
    /// into their chains, and returns where the copy starts; none for one that
    /// is not whole.
    fn copy(
        &mut self,
        directory: &Path,
        (source, stamp): (&File, &Stamp),
        stop: Option<&AtomicBool>,
        deadline: Instant,
    ) -> io::Result<Option<u64>> {
        let before = self
            .copies
            .as_ref()
            .map_or(0, |copies| copies.metadata().map_or(0, |meta| meta.len()));
        if before.saturating_add(stamp.len) > COPIES_BYTES {
            return Ok(None);
        }
        let copies = match &mut self.copies {
            Some(copies) => copies,
            none => none.insert(unnamed_file(&self.directory)?),
        };
        let start = copies.seek(SeekFrom::End(0))?;
        let chains = &mut self.chains;
        let mut path = directory.join("").into_os_string().into_vec();
        let work_tree = path.len();
        let mut index = Stream::new(
            source,
            stamp.len,
            stop,
            deadline,
            |checksum, entry, name, at| {
                checksum.update(entry);
                if !compares(entry) {
                    return;
                }
                path.truncate(work_tree);
                path.extend_from_slice(name);
                let key = hash(path.as_slice());
                let before = std::mem::replace(&mut chains[key as usize % CHAINS], start + at);
                // git looks at the content of a file that is not older than its
                // index, whatever the entry says.
                let older = word(entry, MODIFIED) < stamp.mtime as u32;
                let known = [0, 4, 8, 12, INODE, 28, 32, LENGTH].map(|at| word(entry, at));
                put(entry, BEFORE, &before.to_be_bytes());
                put(entry, HASH, &key.to_be_bytes());
                put(entry, FILLED, &[0; 8]);
                let evidence = if older { hash(known) } else { 0 };
                put(entry, EVIDENCE, &evidence.to_be_bytes());
            },
        )?;
        io::copy(&mut index, copies)?;
        let whole = index.right && stamp.matches_file(&source.metadata()?);
        Ok(whole.then_some(start))
    }

    /// The directory a `.git` file in `directory` names by a relative path
    /// inside the source. An absolute one does not exist in a mount.
    fn gitdir(&self, directory: &Path) -> Option<PathBuf> {
        let mut text = Vec::new();
        let file = File::open(directory.join(".git")).ok()?;
        file.take(GITDIR_BYTES).read_to_end(&mut text).ok()?;
        let named = text.strip_prefix(b"gitdir: ")?;
        let named = named.strip_suffix(b"\n").unwrap_or(named);
        let named = PathBuf::from(OsString::from_vec(named.to_vec()));
        let mut path = directory.to_owned();
        for component in named.components() {
            match component {
                Component::Normal(name) => path.push(name),
                Component::ParentDir if path.pop() => {}
                Component::CurDir => {}
                _ => return None,
            }
        }
        path.starts_with(&self.source).then_some(path)
    }

    /// The entry of the file at `path`, when an index tracks it.
    pub(crate) fn find(&self, path: &Path) -> io::Result<Option<Tracked<'_>>> {
        let Some(copies) = &self.copies else {
            return Ok(None);
        };
        let key = hash(path.as_os_str().as_bytes());
        let mut at = self.chains[key as usize % CHAINS];
        let mut bytes = [0; STAT + NAME];
        // No entry starts where the copies do: a head comes first.
        while at > 0 {
            copies.read_exact_at(&mut bytes, at)?;
            if long(&bytes, HASH) == key {
                return Ok(Some(Tracked { copies, at, bytes }));
            }
            let before = long(&bytes, BEFORE);
            // A chain only leads backwards; one that does not ends here.
            if before >= at {
                break;
            }
            at = before;
        }
        Ok(None)
    }

    /// Compares the symbolic link `name` of `directory`, placed at `position`,
    /// with its entry.
    pub(crate) fn link(
        &self,
        (directory, name): (&Path, &[u8]),
        position: u64,
        target: &[u8],
        stamp: &Stamp,
    ) -> io::Result<()> {
        let Some(entry) = self.find(&directory.join(OsStr::from_bytes(name)))? else {
            return Ok(());
        };
        let mut content = Sha1::blob(target.len() as u64);
        content.update(target);
        match entry.names(content) {
            true => entry.fill(position, stamp),
            false => Ok(()),
        }
    }

    /// Sets the index file at `path` aside, to be written once every file is
    /// read; false for any other file, and for an index that changed since it
    /// was read, which is then refused as any other file is.
    pub(crate) fn set_aside(&self, path: &Path, position: u64, stamp: Stamp) -> bool {
        path.file_name() == Some(OsStr::new("index"))
            && self
                .indexes
                .iter()
                .find(|index| index.file == path && index.stamp == stamp)
                .filter(|_| fs::symlink_metadata(path).is_ok_and(|now| stamp.matches_file(&now)))
                .is_some_and(|index| index.position.set(position).is_ok())
    }

    /// Constructs every index set aside through the open tree save. The root
    /// directory's serial is `root_serial`; the answer is in position order.
    pub(crate) fn save(
        self,
        root_serial: u64,
        store: &Storage,
        save: &Save<'_>,
        progress: &mut ImportProgress,
    ) -> Result<Vec<Written>, Failure> {
        let policy = store.policy().construction();
        let capacities = policy.capacities();
        let mut written = Vec::new();
        let Some(mut copies) = self.copies.as_ref() else {
            return Ok(written);
        };
        for index in &self.indexes {
            let Some(position) = index.position.get() else {
                continue;
            };
            let mut newest = 0;
            copies.seek(SeekFrom::Start(index.at))?;
            let stop = progress.stop().map(|stop| &**stop);
            let deadline = progress.deadline();
            let mut shown = Stream::new(
                copies,
                index.stamp.len,
                stop,
                deadline,
                |checksum, entry, _, _| {
                    if compares(entry) {
                        newest = newest.max(show(entry, root_serial, self.user));
                    }
                    checksum.update(entry);
                },
            )?;
            let (built, _) = Timing::disabled("history.import_git_index", |scope| {
                construct_stream(
                    policy,
                    &capacities,
                    &mut shown,
                    &mut save.sink(),
                    scope.child("content.construct"),
                )
            });
            progress.tick()?;
            let root = match save.take_failure() {
                Some(error) => return Err(storage(error)),
                None => built.map_err(content)?.root,
            };
            // git reads a file again whose recorded time is not older than
            // its index: a change within that second would show the same
            // time. What Init compared can change in a mount only after Init
            // began, so an index that is not newer than a file it was written
            // with moves behind it, and no index moves past that beginning.
            let own = index.stamp.mtime;
            let mtime_seconds = own.max(i64::from(newest) + 1).min(self.began);
            written.push(Written {
                position: *position,
                root,
                mtime_seconds,
                mtime_nanoseconds: match mtime_seconds == own {
                    true => index.stamp.mtime_nsec as u32,
                    false => 0,
                },
            });
        }
        written.sort_unstable_by_key(|index| index.position);
        Ok(written)
    }
}

/// Gives an entry of a copy the stat data a mount shows, or none when Init did
/// not find its file unchanged, and returns the modification time in it. git
/// takes a file for changed whose entry has no length, however little else it
/// is told to compare, and looks at its content.
fn show(entry: &mut [u8], root_serial: u64, user: CommandUser) -> u32 {
    let mode = word(entry, MODE);
    let mut stat = [0, 0, 0, 0, 0, 0, mode, 0, 0, 0];
    if word(entry, FILLED) != 0 {
        let (seconds, nanoseconds) = (word(entry, EVIDENCE), word(entry, EVIDENCE + 4));
        let serial = root_serial + u64::from(word(entry, INODE));
        // No file is shown with inode number 0.
        let inode = inode_number(root_serial, serial).unwrap_or(0) as u32;
        // A mount shows the one stored time as change and modification time.
        stat = [
            seconds,
            nanoseconds,
            seconds,
            nanoseconds,
            0,
            inode,
            mode,
            user.uid,
            user.gid,
            word(entry, LENGTH),
        ];
    }
    for (at, value) in stat.iter().enumerate() {
        put(entry, at * 4, &value.to_be_bytes());
    }
    stat[2]
}

/// The regular file at `path` and its evidence.
fn opened(path: &Path) -> Option<(Stamp, File)> {
    let found = fs::symlink_metadata(path).ok()?;
    let file = found.is_file().then(|| File::open(path).ok())??;
    let stamp = Stamp::of(&found);
    let same = stamp.matches_file(&file.metadata().ok()?);
    same.then_some((stamp, file))
}

/// The numbers git compares of `file` with its index entry, hashed; 0 stands
/// for none.
pub fn evidence(file: &Metadata) -> u64 {
    hash([
        file.ctime() as u32,
        file.ctime_nsec() as u32,
        file.mtime() as u32,
        file.mtime_nsec() as u32,
        file.ino() as u32,
        file.uid(),
        file.gid(),
        file.len() as u32,
    ])
}
/// The access time, in seconds and nanoseconds, by which the copy of a file
/// keeps the source's `evidence` until Init reads it. A file system that keeps
/// less of a time costs a digest.
pub fn evidence_time(evidence: u64) -> (i64, i64) {
    let nanoseconds = (evidence & u64::from(u32::MAX)) % 1_000_000_000;
    ((evidence >> 33) as i64, nanoseconds as i64)
}

/// Whether git compares stat data for `entry`: a regular file or a symbolic
/// link, and no side of an unfinished merge.
fn compares(entry: &[u8]) -> bool {
    matches!(word(entry, MODE) >> 12, 0o10 | 0o12) && entry[STAT + NAME] & 0x30 == 0
}

/// One index of version 2, 3 or 4 with SHA-1 names, read as the bytes it
/// becomes: `each` is given every entry whole, with its path and where it
/// starts, may change its bytes and counts them in the checksum. What is no
/// such index, or has a part elsewhere, is invalid data or ends early.
struct Stream<'a, R, F> {
    from: BufReader<R>,
    /// Ends the reading once it is set.
    stop: Option<&'a AtomicBool>,
    /// Ends the reading once this moment is reached.
    deadline: Instant,
    each: F,
    version: u32,
    /// Entries, and bytes of the extension reached, still to be read.
    entries: u32,
    extension: usize,
    /// Where the checksum starts.
    end: u64,
    /// The head, entry, part of an extension or checksum handed out now, how
    /// much of it was, and where it starts.
    piece: Vec<u8>,
    given: usize,
    at: u64,
    /// The path of the entry last read, from the work tree.
    path: Vec<u8>,
    checksum: Sha1,
    /// Whether the index was read to its end, with a right checksum or none.
    right: bool,
}
impl<'a, R: Read, F: FnMut(&mut Sha1, &mut [u8], &[u8], u64)> Stream<'a, R, F> {
    fn new(
        from: R,
        len: u64,
        stop: Option<&'a AtomicBool>,
        deadline: Instant,
        each: F,
    ) -> io::Result<Self> {
        let mut stream = Self {
            from: BufReader::with_capacity(WINDOW, from),
            stop,
            deadline,
            each,
            version: 0,
            entries: 0,
            extension: 0,
            end: len.saturating_sub(NAME as u64),
            piece: Vec::new(),
            given: 0,
            at: 0,
            path: Vec::new(),
            checksum: Sha1::new(),
            right: false,
        };
        stream.more(12)?;
        stream.checksum.update(&stream.piece);
        stream.version = word(&stream.piece, 4);
        stream.entries = word(&stream.piece, 8);
        let known = &stream.piece[..4] == b"DIRC" && (2..=4).contains(&stream.version);
        known
            .then_some(stream)
            .ok_or_else(|| ErrorKind::InvalidData.into())
    }

    /// Reads `bytes` more of the piece.
    fn more(&mut self, bytes: usize) -> io::Result<()> {
        let from = self.piece.len();
        self.piece.resize(from + bytes, 0);
        self.from.read_exact(&mut self.piece[from..])
    }

    /// Reads the next piece; none after the checksum.
    fn next(&mut self) -> io::Result<()> {
        self.at += self.piece.len() as u64;
        self.given = 0;
        self.piece.clear();
        if self.entries > 0 {
            self.entries -= 1;
            self.entry()?;
            (self.each)(&mut self.checksum, &mut self.piece, &self.path, self.at);
        } else if self.at < self.end {
            if self.extension > 0 {
                self.more(self.extension.min(WINDOW))?;
                self.extension -= self.piece.len();
            } else {
                self.more(8)?;
                self.extension = word(&self.piece, 4) as usize;
                // A name in lower case is an extension git must understand;
                // `sdir` only says that some entries are whole directories.
                if !self.piece[0].is_ascii_uppercase() && &self.piece[..4] != b"sdir" {
                    return Err(ErrorKind::InvalidData.into());
                }
            }
            self.checksum.update(&self.piece);
        } else if self.at == self.end && self.extension == 0 {
            self.more(NAME)?;
            // git was told to write none.
            if self.piece != [0; NAME] {
                let checksum = std::mem::replace(&mut self.checksum, Sha1::new()).finish();
                self.right = self.piece == checksum;
                self.piece.copy_from_slice(&checksum);
            } else {
                self.right = true;
            }
        } else if self.at != self.end + NAME as u64 {
            return Err(ErrorKind::InvalidData.into());
        }
        Ok(())
    }

    /// Reads one entry whole, and its path.
    fn entry(&mut self) -> io::Result<()> {
        self.more(STAT + NAME + 2)?;
        // The extended flag: two more bytes, from version 3 on.
        if self.piece[STAT + NAME] & 0x40 != 0 {
            self.more(2)?;
        }
        let mut dropped = self.path.len();
        if self.version == 4 {
            dropped = 0;
            while dropped <= PATH_BYTES {
                self.more(1)?;
                let byte = usize::from(self.piece[self.piece.len() - 1]);
                dropped = dropped * 128 + byte % 128;
                if byte < 128 {
                    break;
                }
                dropped += 1;
            }
        }
        let kept = self.path.len().checked_sub(dropped);
        self.path.truncate(kept.ok_or(ErrorKind::InvalidData)?);
        let (from, most) = (self.piece.len(), PATH_BYTES - self.path.len());
        (&mut self.from)
            .take(most as u64)
            .read_until(0, &mut self.piece)?;
        let name = self.piece[from..].strip_suffix(&[0]);
        self.path
            .extend_from_slice(name.ok_or(ErrorKind::InvalidData)?);
        // Up to eight bytes of zero, one of them read, fill the last eight.
        if self.version < 4 {
            self.more(self.piece.len().next_multiple_of(8) - self.piece.len())?;
        }
        Ok(())
    }
}
impl<R: Read, F: FnMut(&mut Sha1, &mut [u8], &[u8], u64)> Read for Stream<'_, R, F> {
    fn read(&mut self, to: &mut [u8]) -> io::Result<usize> {
        if self.stop.is_some_and(|stop| stop.load(Ordering::Acquire)) {
            return Err(io::Error::other("stopped"));
        }
        if Instant::now() >= self.deadline {
            return Err(io::Error::other("deadline"));
        }
        let mut filled = 0;
        while filled < to.len() {
            if self.given == self.piece.len() {
                self.next()?;
                if self.piece.is_empty() {
                    break;
                }
            }
            let some = (self.piece.len() - self.given).min(to.len() - filled);
            to[filled..filled + some].copy_from_slice(&self.piece[self.given..self.given + some]);
            self.given += some;
            filled += some;
        }
        Ok(filled)
    }
}

fn hash(value: impl Hash) -> u64 {
    let mut hash = DefaultHasher::new();
    value.hash(&mut hash);
    hash.finish()
}

fn word(bytes: &[u8], at: usize) -> u32 {
    u32::from_be_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
}
fn long(bytes: &[u8], at: usize) -> u64 {
    (u64::from(word(bytes, at)) << 32) | u64::from(word(bytes, at + 4))
}
fn put(bytes: &mut [u8], at: usize, value: &[u8]) {
    bytes[at..at + value.len()].copy_from_slice(value);
}

//! Fast parallel work-stealing `openat(2)` + `getattrlistbulk(2)` live tree
//! scanner and zero-allocation streaming diff against `Manifest` for mounted
//! macOS APFSX Workspaces.
use super::{
    manifest::{EntryKind, Manifest, ManifestEntry},
    oracle::{LazyOracleSnapshot, LazyScanOracle},
};
use layerfs_os::process::{
    open_dir_at, open_dir_fd, readlink_at, visit_dir_bulk_fd, BulkEntryKind, BulkEntryRef,
};
use std::{
    collections::{BTreeMap, VecDeque},
    ffi::OsStr,
    fs::{self, Permissions},
    io,
    os::{
        fd::{AsRawFd, OwnedFd, RawFd},
        unix::{
            ffi::OsStrExt,
            fs::{MetadataExt, PermissionsExt},
        },
    },
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Condvar, Mutex,
    },
};

const PARALLEL_SUBDIR_MIN: usize = 2;
const MAX_SCAN_THREADS: usize = 8;
/// The root directory macOS `fseventsd` keeps its own bookkeeping in.
const FSEVENTSD: &[u8] = b".fseventsd";
/// The root directory macOS volume management creates for per-volume Trash.
const TRASHES: &[u8] = b".Trashes";

/// Whether `name`, one entry of `/.fseventsd`, is the volume's own
/// `fseventsd` bookkeeping: its UUID file and name-prefixed state
/// (`fseventsd-uuid`, `fseventsd-journal`) and its log segments, whose names
/// are 16 lowercase hexadecimal digits.
fn is_fseventsd_entry(name: &[u8]) -> bool {
    name.starts_with(b"fseventsd-")
        || (name.len() == 16
            && name
                .iter()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(b)))
}

/// Whether `(rel, kind)` is the volume's own `fseventsd` bookkeeping rather
/// than tree content: `fseventsd` creates the directory `/.fseventsd` and, in
/// it, regular files — its UUID file and its log segments — on a writable APFS
/// volume shortly after it is mounted, whatever the mount flags, so a mounted
/// Workspace shows them with no user change at all.
///
/// Only a directory named `/.fseventsd` whose listed entries are all its own
/// regular files is bookkeeping: a regular file or symbolic link with that
/// name is the user's, as is a directory holding anything else (the `F6`
/// guard's `/.fseventsd/no_log`) or an entry that is not a regular file below
/// it, and those stay changes like any other.
fn is_fseventsd_bookkeeping(rel: &[u8], kind: EntryKind, dir_holds_user_entries: bool) -> bool {
    if rel == FSEVENTSD {
        return kind == EntryKind::Dir && !dir_holds_user_entries;
    }
    kind == EntryKind::File
        && rel
            .strip_prefix(b".fseventsd/")
            .is_some_and(is_fseventsd_entry)
}

/// Whether `rels` (`/`-separated, no leading slash, with their kinds) hold an
/// entry below `/.fseventsd` that is not one of `fseventsd`'s own files.
fn fseventsd_holds_user_entries<'a>(rels: impl Iterator<Item = (&'a [u8], EntryKind)>) -> bool {
    rels.filter_map(|(rel, kind)| Some((rel.strip_prefix(b".fseventsd/")?, kind)))
        .any(|(name, kind)| kind != EntryKind::File || !is_fseventsd_entry(name))
}

fn is_uid_dir_name(name: &[u8]) -> bool {
    !name.is_empty() && name.iter().all(u8::is_ascii_digit)
}

/// Whether `rels` hold anything below `/.Trashes` other than empty numeric
/// per-UID directories created by macOS volume management.
fn trashes_holds_user_entries<'a>(rels: impl Iterator<Item = (&'a [u8], EntryKind)>) -> bool {
    rels.filter_map(|(rel, kind)| Some((rel.strip_prefix(b".Trashes/")?, kind)))
        .any(|(name, kind)| kind != EntryKind::Dir || !is_uid_dir_name(name))
}

/// Whether `(rel, kind)` is empty macOS `/.Trashes` volume bookkeeping absent
/// from the committed base manifest.
fn is_trashes_bookkeeping(
    rel: &[u8],
    kind: EntryKind,
    dir_holds_user_entries: bool,
    in_base: bool,
) -> bool {
    if in_base || dir_holds_user_entries {
        return false;
    }
    if rel == TRASHES {
        return kind == EntryKind::Dir;
    }
    kind == EntryKind::Dir && rel.strip_prefix(b".Trashes/").is_some_and(is_uid_dir_name)
}

pub struct LiveScan {
    pub root_mode: u32,
    pub root_mtime_sec: i64,
    pub root_mtime_nsec: u32,
    pub entries: BTreeMap<Vec<u8>, ManifestEntry>,
}

/// Outcome of streaming [`scan_diff`] against a known `Manifest`.
pub(crate) enum ScanDiffOutcome {
    Clean,
    /// Exact pigeonhole proof: zero manifest entries were removed.
    Delta {
        root_mode: u32,
        root_mtime_sec: i64,
        root_mtime_nsec: u32,
        upserted: Vec<(Vec<u8>, ManifestEntry)>,
    },
    /// At least one manifest entry is absent on disk.
    HasRemovals,
}

type SavedMeta = (u32, i64, u32);
type RestoredDir = (Vec<u8>, PathBuf, SavedMeta);

struct WorkQueue {
    dirs: VecDeque<(Vec<u8>, u32)>,
    active: usize,
    failed: bool,
}

struct SharedWork {
    queue: Mutex<WorkQueue>,
    cv: Condvar,
    idle: AtomicUsize,
    failed: AtomicBool,
}

impl SharedWork {
    fn new(dirs: VecDeque<(Vec<u8>, u32)>) -> Self {
        Self {
            queue: Mutex::new(WorkQueue {
                dirs,
                active: 0,
                failed: false,
            }),
            cv: Condvar::new(),
            idle: AtomicUsize::new(0),
            failed: AtomicBool::new(false),
        }
    }

    fn mark_failed(&self) {
        self.failed.store(true, Ordering::Release);
        if let Ok(mut g) = self.queue.lock() {
            g.failed = true;
            self.cv.notify_all();
        }
    }

    fn push_stolen(&self, stolen: &mut Vec<(Vec<u8>, u32)>) {
        if stolen.is_empty() {
            return;
        }
        if let Ok(mut g) = self.queue.lock() {
            if !g.failed {
                g.dirs.extend(stolen.drain(..));
                self.cv.notify_all();
            }
        }
    }
}

/// Walks `work_dir` using `openat(2)` + `getattrlistbulk(2)`, dynamically
/// fanning out subdirectories across a bounded worker pool while keeping open
/// FDs bounded to tree depth. Restricted directories (`mode & 0o500 != 0o500`)
/// stay readable and searchable until all descendants finish, then restore
/// deepest-first on both success and error.
pub fn scan_live(work_dir: &Path) -> Result<LiveScan, String> {
    scan_live_with_oracle(work_dir, None, None)
}

/// [`scan_live`], skipping any directory proven untouched by `oracle` by
/// copying its descendant entries straight from `manifest` in RAM (zero
/// syscalls and zero HTTP faults on lazy mounts).
pub(crate) fn scan_live_with_oracle(
    work_dir: &Path,
    manifest: Option<&Manifest>,
    oracle: Option<&LazyScanOracle>,
) -> Result<LiveScan, String> {
    let mut entries = BTreeMap::new();
    let trash_in_base = manifest.is_some_and(|m| m.entries.contains_key(TRASHES));
    let (root_mode, root_mtime_sec, root_mtime_nsec) =
        run_walk(work_dir, None, manifest, oracle, |collected, restored| {
            for chunk in collected {
                for (rel, entry) in chunk {
                    entries.insert(rel, entry);
                }
            }
            for (rel, entry) in restored {
                entries.insert(rel, entry);
            }
            let more = fseventsd_holds_user_entries(
                entries.iter().map(|(rel, e)| (rel.as_slice(), e.kind)),
            );
            let trash_more =
                trashes_holds_user_entries(entries.iter().map(|(rel, e)| (rel.as_slice(), e.kind)));
            entries.retain(|rel, e| {
                !is_fseventsd_bookkeeping(rel, e.kind, more)
                    && !is_trashes_bookkeeping(rel, e.kind, trash_more, trash_in_base)
            });
        })?;
    Ok(LiveScan {
        root_mode,
        root_mtime_sec,
        root_mtime_nsec,
        entries,
    })
}

/// Streams `work_dir` via `openat(2)` + `getattrlistbulk(2)` and compares each
/// entry inline against `manifest` with zero allocations for unchanged entries.
pub(crate) fn scan_diff(work_dir: &Path, manifest: &Manifest) -> Result<ScanDiffOutcome, String> {
    scan_diff_with_oracle(work_dir, manifest, None)
}

/// [`scan_diff`], skipping subtrees proven untouched by `oracle` on lazy HTTP
/// mounts (O(touched dirs) instead of O(total tree)).
pub(crate) fn scan_diff_with_oracle(
    work_dir: &Path,
    manifest: &Manifest,
    oracle: Option<&LazyScanOracle>,
) -> Result<ScanDiffOutcome, String> {
    let mut upserted: Vec<(Vec<u8>, ManifestEntry)> = Vec::new();
    let mut seen_in_manifest = 0usize;
    let (root_mode, root_mtime_sec, root_mtime_nsec) = run_walk(
        work_dir,
        Some((manifest, &mut seen_in_manifest)),
        Some(manifest),
        oracle,
        |chunks, restored| {
            for chunk in chunks {
                upserted.extend(chunk);
            }
            if !restored.is_empty() {
                let mut by_rel: BTreeMap<Vec<u8>, ManifestEntry> = restored.into_iter().collect();
                for (rel, entry) in &mut upserted {
                    if let Some(updated) = by_rel.remove(rel.as_slice()) {
                        *entry = updated;
                    }
                }
                upserted.extend(by_rel);
            }
            let more = fseventsd_holds_user_entries(
                upserted.iter().map(|(rel, e)| (rel.as_slice(), e.kind)),
            );
            let trash_more = trashes_holds_user_entries(
                upserted.iter().map(|(rel, e)| (rel.as_slice(), e.kind)),
            );
            let trash_in_base = manifest.entries.contains_key(TRASHES);
            upserted.retain(|(rel, e)| {
                !is_fseventsd_bookkeeping(rel, e.kind, more)
                    && !is_trashes_bookkeeping(rel, e.kind, trash_more, trash_in_base)
            });
        },
    )?;
    if seen_in_manifest < manifest.entries.len() {
        return Ok(ScanDiffOutcome::HasRemovals);
    }
    if upserted.is_empty() && root_mode == manifest.root_mode {
        return Ok(ScanDiffOutcome::Clean);
    }
    Ok(ScanDiffOutcome::Delta {
        root_mode,
        root_mtime_sec,
        root_mtime_nsec,
        upserted,
    })
}

/// Returns true when `work_dir` matches `manifest` with zero modifications.
pub fn is_clean_against_manifest(work_dir: &Path, manifest: &Manifest) -> Result<bool, String> {
    Ok(matches!(
        scan_diff(work_dir, manifest)?,
        ScanDiffOutcome::Clean
    ))
}

pub(crate) fn matches_manifest(live: &LiveScan, manifest: &Manifest) -> bool {
    if live.root_mode != manifest.root_mode || live.entries.len() != manifest.entries.len() {
        return false;
    }
    for (rel, cur) in &live.entries {
        let Some(prev) = manifest.entries.get(rel) else {
            return false;
        };
        if !prev.matches_live(cur) {
            return false;
        }
    }
    true
}

struct WorkerCtx<'a> {
    work_dir: &'a Path,
    root_fd: RawFd,
    diff_mode: bool,
    manifest: Option<&'a Manifest>,
    oracle: Option<&'a LazyOracleSnapshot<'a>>,
    shared: Option<&'a SharedWork>,
    buf: Vec<u8>,
    rel_buf: Vec<u8>,
    out: Vec<(Vec<u8>, ManifestEntry)>,
    restored: Vec<RestoredDir>,
    seen_in_manifest: usize,
}

impl<'a> WorkerCtx<'a> {
    fn new(
        work_dir: &'a Path,
        root_fd: RawFd,
        diff_mode: bool,
        manifest: Option<&'a Manifest>,
        oracle: Option<&'a LazyOracleSnapshot<'a>>,
        shared: Option<&'a SharedWork>,
    ) -> Self {
        Self {
            work_dir,
            root_fd,
            diff_mode,
            manifest,
            oracle,
            shared,
            buf: vec![0u8; 64 * 1024],
            rel_buf: Vec::with_capacity(256),
            out: Vec::new(),
            restored: Vec::new(),
            seen_in_manifest: 0,
        }
    }

    fn copy_untouched_subtree(&mut self, dir_rel: &[u8]) {
        let Some(manifest) = self.manifest else {
            return;
        };
        let mut lo = Vec::with_capacity(dir_rel.len() + 1);
        lo.extend_from_slice(dir_rel);
        lo.push(b'/');
        let mut hi = Vec::with_capacity(dir_rel.len() + 1);
        hi.extend_from_slice(dir_rel);
        hi.push(b'0'); // '/' + 1 == '0' in ASCII
        let bounds = (
            std::ops::Bound::Included(lo.as_slice()),
            std::ops::Bound::Excluded(hi.as_slice()),
        );
        for (rel, entry) in manifest.entries.range::<[u8], _>(bounds) {
            self.out.push((rel.clone(), entry.clone()));
        }
    }

    fn record_entry(
        &mut self,
        parent_fd: RawFd,
        dir_rel_len: usize,
        item: BulkEntryRef<'_>,
    ) -> Result<Option<(Vec<u8>, u32)>, String> {
        if item.kind == BulkEntryKind::Other {
            let p = join_os_path(self.work_dir, &self.rel_buf);
            return Err(format!("unsupported special file at {}", p.display()));
        }
        // Fast zero-allocation path for unchanged non-symlink manifest entries
        // in diff mode (plus Lazy Block-Access Oracle subtree pruning).
        if self.diff_mode && item.kind != BulkEntryKind::Symlink {
            if let Some(manifest) = self.manifest {
                if let Some(prev) = manifest.entries.get(self.rel_buf.as_slice()) {
                    self.seen_in_manifest += 1;
                    if prev.matches_bulk_ref(item) {
                        let child_dir = if item.kind == BulkEntryKind::Dir {
                            if let Some(desc_count) = self
                                .oracle
                                .and_then(|o| o.untouched_descendant_count(self.rel_buf.as_slice()))
                            {
                                self.seen_in_manifest += desc_count;
                                None
                            } else {
                                Some((self.rel_buf.clone(), item.mode))
                            }
                        } else {
                            None
                        };
                        self.rel_buf.truncate(dir_rel_len);
                        return Ok(child_dir);
                    }
                    let child_dir = (item.kind == BulkEntryKind::Dir)
                        .then(|| (self.rel_buf.clone(), item.mode));
                    let entry =
                        ManifestEntry::from_bulk_ref(0, item, None).expect("non-other entry kind");
                    self.out.push((self.rel_buf.clone(), entry));
                    self.rel_buf.truncate(dir_rel_len);
                    return Ok(child_dir);
                }
            }
        }
        let mut child_dir =
            (item.kind == BulkEntryKind::Dir).then(|| (self.rel_buf.clone(), item.mode));
        let link_target = if item.kind == BulkEntryKind::Symlink {
            let target = readlink_at(parent_fd, item.name).map_err(|e| {
                let p = join_os_path(self.work_dir, &self.rel_buf);
                format!("readlink {}: {e}", p.display())
            })?;
            Some(target)
        } else {
            None
        };
        let entry =
            ManifestEntry::from_bulk_ref(0, item, link_target).expect("non-other entry kind");
        if self.diff_mode {
            if let Some(manifest) = self.manifest {
                if let Some(prev) = manifest.entries.get(self.rel_buf.as_slice()) {
                    self.seen_in_manifest += 1;
                    if !prev.matches_live(&entry) {
                        self.out.push((self.rel_buf.clone(), entry));
                    }
                } else {
                    self.out.push((self.rel_buf.clone(), entry));
                }
            }
        } else if item.kind == BulkEntryKind::Dir {
            let untouched = self
                .manifest
                .and_then(|m| m.entries.get(self.rel_buf.as_slice()))
                .is_some_and(|prev| prev.matches_live(&entry))
                && self
                    .oracle
                    .and_then(|o| o.untouched_descendant_count(self.rel_buf.as_slice()))
                    .is_some();
            if untouched {
                let rel = self.rel_buf.clone();
                self.out.push((rel.clone(), entry));
                self.copy_untouched_subtree(&rel);
                child_dir = None;
            } else {
                self.out.push((self.rel_buf.clone(), entry));
            }
        } else {
            self.out.push((self.rel_buf.clone(), entry));
        }
        self.rel_buf.truncate(dir_rel_len);
        Ok(child_dir)
    }

    fn walk_dir_fd(&mut self, dir_rel: &[u8], fd: OwnedFd) -> Result<(), String> {
        if self
            .shared
            .is_some_and(|s| s.failed.load(Ordering::Acquire))
        {
            return Ok(());
        }
        let mut child_dirs: Vec<(Vec<u8>, u32)> = Vec::new();
        let mut scratch = std::mem::take(&mut self.buf);
        self.rel_buf.clear();
        self.rel_buf.extend_from_slice(dir_rel);
        let base_len = self.rel_buf.len();
        let raw_fd = fd.as_raw_fd();
        let visit_res = visit_dir_bulk_fd(raw_fd, &mut scratch, |item| {
            if base_len > 0 {
                self.rel_buf.push(b'/');
            }
            self.rel_buf.extend_from_slice(item.name);
            if let Some(cd) = self.record_entry(raw_fd, base_len, item)? {
                child_dirs.push(cd);
            }
            Ok::<(), String>(())
        });
        self.buf = scratch;
        match visit_res {
            Ok(Ok(())) => {}
            Ok(Err(err)) => return Err(err),
            Err(e) => {
                let p = join_os_path(self.work_dir, dir_rel);
                return Err(format!("read_dir_bulk {}: {e}", p.display()));
            }
        }
        if child_dirs.is_empty() {
            return Ok(());
        }
        // Check for idle peer workers before every sibling descent so skewed
        // subtrees (such as `engine/crates/*`) immediately fan out across cores.
        while let Some((child_rel, child_mode)) = child_dirs.pop() {
            if self
                .shared
                .is_some_and(|s| s.failed.load(Ordering::Acquire))
            {
                return Ok(());
            }
            if let Some(shared) = self.shared {
                if !child_dirs.is_empty() && shared.idle.load(Ordering::Relaxed) > 0 {
                    let keep = child_dirs.len() / 2;
                    let mut stolen = child_dirs.split_off(keep);
                    shared.push_stolen(&mut stolen);
                }
            }
            let name = match child_rel.iter().rposition(|&b| b == b'/') {
                Some(pos) => &child_rel[pos + 1..],
                None => child_rel.as_slice(),
            };
            let child_fd = self.open_child_dir(raw_fd, &child_rel, name, child_mode)?;
            self.walk_dir_fd(&child_rel, child_fd)?;
        }
        Ok(())
    }

    fn open_top_dir(&mut self, dir_rel: &[u8], dir_mode: u32) -> Result<OwnedFd, String> {
        if !dir_rel.contains(&b'/') {
            return self.open_child_dir(self.root_fd, dir_rel, dir_rel, dir_mode);
        }
        let dir_path = join_os_path(self.work_dir, dir_rel);
        if dir_mode & 0o500 != 0o500 {
            let saved = elevate_dir(&dir_path)?;
            self.restored
                .push((dir_rel.to_vec(), dir_path.clone(), saved));
            return open_dir_fd(&dir_path)
                .map_err(|e| format!("open_dir {}: {e}", dir_path.display()));
        }
        match open_dir_fd(&dir_path) {
            Ok(fd) => Ok(fd),
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
                let saved = elevate_dir(&dir_path)?;
                self.restored
                    .push((dir_rel.to_vec(), dir_path.clone(), saved));
                open_dir_fd(&dir_path)
                    .map_err(|err| format!("open_dir {}: {err}", dir_path.display()))
            }
            Err(e) => Err(format!("open_dir {}: {e}", dir_path.display())),
        }
    }

    fn open_child_dir(
        &mut self,
        parent_fd: RawFd,
        child_rel: &[u8],
        name: &[u8],
        child_mode: u32,
    ) -> Result<OwnedFd, String> {
        if child_mode & 0o500 != 0o500 {
            let dir_path = join_os_path(self.work_dir, child_rel);
            let saved = elevate_dir(&dir_path)?;
            self.restored
                .push((child_rel.to_vec(), dir_path.clone(), saved));
            return open_dir_at(parent_fd, name)
                .map_err(|e| format!("open_dir_at {}: {e}", dir_path.display()));
        }
        match open_dir_at(parent_fd, name) {
            Ok(fd) => Ok(fd),
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
                let dir_path = join_os_path(self.work_dir, child_rel);
                let saved = elevate_dir(&dir_path)?;
                self.restored
                    .push((child_rel.to_vec(), dir_path.clone(), saved));
                open_dir_at(parent_fd, name)
                    .map_err(|err| format!("open_dir_at {}: {err}", dir_path.display()))
            }
            Err(e) => {
                let dir_path = join_os_path(self.work_dir, child_rel);
                Err(format!("open_dir_at {}: {e}", dir_path.display()))
            }
        }
    }
}

fn run_walk(
    work_dir: &Path,
    mut diff_target: Option<(&Manifest, &mut usize)>,
    manifest_ref: Option<&Manifest>,
    oracle: Option<&LazyScanOracle>,
    mut consume: impl FnMut(Vec<Vec<(Vec<u8>, ManifestEntry)>>, Vec<(Vec<u8>, ManifestEntry)>),
) -> Result<(u32, i64, u32), String> {
    let mut root_meta = fs::symlink_metadata(work_dir)
        .map_err(|e| format!("lstat root {}: {e}", work_dir.display()))?;
    let root_orig = root_meta.mode() & 0o1777;
    let mut top_restored = if root_orig & 0o500 != 0o500 {
        let saved = elevate_dir(work_dir)?;
        Some(saved)
    } else {
        None
    };

    // Snapshot the lazy block-access oracle BEFORE any `open_dir_fd` or
    // `getattrlistbulk` call so our own listing of top-level directory inodes
    // does not self-invalidate untouched subtrees during this scan.
    let oracle_snap = oracle.map(LazyScanOracle::snapshot);
    let oracle_ref = oracle_snap.as_ref();

    let root_fd = match open_dir_fd(work_dir) {
        Ok(fd) => fd,
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied && top_restored.is_none() => {
            let saved = elevate_dir(work_dir)?;
            top_restored = Some(saved);
            match open_dir_fd(work_dir) {
                Ok(fd) => fd,
                Err(err) => {
                    restore_top(work_dir, top_restored);
                    return Err(format!("open_dir {}: {err}", work_dir.display()));
                }
            }
        }
        Err(e) => {
            restore_top(work_dir, top_restored);
            return Err(format!("open_dir {}: {e}", work_dir.display()));
        }
    };

    let diff_mode = diff_target.is_some();
    let raw_root_fd = root_fd.as_raw_fd();
    let mut top_ctx = WorkerCtx::new(
        work_dir,
        raw_root_fd,
        diff_mode,
        manifest_ref,
        oracle_ref,
        None,
    );
    let mut subdirs: VecDeque<(Vec<u8>, u32)> = VecDeque::new();
    let top_err: Option<String> = if let (Some(manifest), Some(oracle_snap)) =
        (manifest_ref, oracle_ref)
    {
        // Oracle-first root listing: read directory entries via `getdirentries`
        // (`d_type`, zero `stat`/`INODE` fetches) and prune untouched top-level
        // directories BEFORE calling `lstat`, avoiding thousands of HTTP INODE
        // round-trips on large lazy mounts and keeping them unread for future commits.
        match fs::read_dir(work_dir) {
            Ok(iter) => {
                let mut err_out = None;
                for item in iter {
                    let de = match item {
                        Ok(d) => d,
                        Err(e) => {
                            err_out = Some(format!("read_dir {}: {e}", work_dir.display()));
                            break;
                        }
                    };
                    let fname = de.file_name();
                    let name_bytes = fname.as_bytes();
                    if let Ok(ft) = de.file_type() {
                        if ft.is_dir() {
                            if let Some(prev) = manifest.entries.get(name_bytes) {
                                if prev.kind == EntryKind::Dir {
                                    if let Some(desc_count) =
                                        oracle_snap.untouched_descendant_count(name_bytes)
                                    {
                                        if diff_mode {
                                            top_ctx.seen_in_manifest += 1 + desc_count;
                                        } else {
                                            top_ctx.out.push((name_bytes.to_vec(), prev.clone()));
                                            top_ctx.copy_untouched_subtree(name_bytes);
                                        }
                                        continue;
                                    }
                                }
                            }
                        }
                    }
                    let meta = match fs::symlink_metadata(de.path()) {
                        Ok(m) => m,
                        Err(e) => {
                            err_out = Some(format!("lstat {}: {e}", de.path().display()));
                            break;
                        }
                    };
                    let ftype = meta.mode() & 0o170000;
                    let kind = match ftype {
                        0o040000 => BulkEntryKind::Dir,
                        0o100000 => BulkEntryKind::File,
                        0o120000 => BulkEntryKind::Symlink,
                        _ => BulkEntryKind::Other,
                    };
                    let b_ref = BulkEntryRef {
                        name: name_bytes,
                        kind,
                        mode: meta.mode() & 0o7777,
                        size: if kind == BulkEntryKind::Dir {
                            0
                        } else {
                            meta.size()
                        },
                        mtime_sec: meta.mtime(),
                        mtime_nsec: meta.mtime_nsec().clamp(0, 999_999_999) as u32,
                        ctime_sec: meta.ctime(),
                        ctime_nsec: meta.ctime_nsec().clamp(0, 999_999_999) as u32,
                        ino: meta.ino(),
                    };
                    top_ctx.rel_buf.clear();
                    top_ctx.rel_buf.extend_from_slice(name_bytes);
                    match top_ctx.record_entry(raw_root_fd, 0, b_ref) {
                        Ok(Some(cd)) => subdirs.push_back(cd),
                        Ok(None) => {}
                        Err(e) => {
                            err_out = Some(e);
                            break;
                        }
                    }
                }
                err_out
            }
            Err(e) => Some(format!("read_dir {}: {e}", work_dir.display())),
        }
    } else {
        let mut top_scratch = std::mem::take(&mut top_ctx.buf);
        let top_visit = visit_dir_bulk_fd(raw_root_fd, &mut top_scratch, |item| {
            top_ctx.rel_buf.clear();
            top_ctx.rel_buf.extend_from_slice(item.name);
            if let Some(cd) = top_ctx.record_entry(raw_root_fd, 0, item)? {
                subdirs.push_back(cd);
            }
            Ok::<(), String>(())
        });
        top_ctx.buf = top_scratch;
        match top_visit {
            Ok(Ok(())) => None,
            Ok(Err(err)) => Some(err),
            Err(err) => Some(format!("read_dir_bulk {}: {err}", work_dir.display())),
        }
    };
    if let Some(err) = top_err {
        drop(root_fd);
        restore_top(work_dir, top_restored);
        return Err(err);
    }

    let mut all_restored: Vec<RestoredDir> = Vec::new();
    let mut collected_chunks: Vec<Vec<(Vec<u8>, ManifestEntry)>> = vec![top_ctx.out];
    let mut total_seen = top_ctx.seen_in_manifest;

    let max_threads = if manifest_ref.is_some_and(|m| m.entries.len() < 20_000) {
        4
    } else {
        MAX_SCAN_THREADS
    };
    let parallel_min = if manifest_ref.is_some_and(|m| m.entries.len() < 256) {
        8
    } else {
        PARALLEL_SUBDIR_MIN
    };
    let scan_res: Result<(), String> = if subdirs.len() >= parallel_min {
        let workers = std::thread::available_parallelism()
            .map(usize::from)
            .unwrap_or(4)
            .clamp(2, max_threads)
            .min(subdirs.len().max(2));
        let shared = SharedWork::new(subdirs);
        type WorkerOut = (
            Vec<RestoredDir>,
            usize,
            Result<Vec<(Vec<u8>, ManifestEntry)>, String>,
        );
        let scope_out: Result<Vec<WorkerOut>, String> = std::thread::scope(|s| {
            let mut handles = Vec::with_capacity(workers);
            for idx in 0..workers {
                let shared_ref = &shared;
                let builder = std::thread::Builder::new().name(format!("layerfs-apfs-scan-{idx}"));
                let handle = builder
                    .spawn_scoped(s, move || -> WorkerOut {
                        let mut ctx = WorkerCtx::new(
                            work_dir,
                            raw_root_fd,
                            diff_mode,
                            manifest_ref,
                            oracle_ref,
                            Some(shared_ref),
                        );
                        let run = (|| -> Result<(), String> {
                            loop {
                                let item = {
                                    let mut guard = shared_ref
                                        .queue
                                        .lock()
                                        .map_err(|_| "apfs scan queue poisoned".to_owned())?;
                                    loop {
                                        if guard.failed {
                                            return Ok(());
                                        }
                                        if let Some(dir) = guard.dirs.pop_front() {
                                            guard.active += 1;
                                            break Some(dir);
                                        }
                                        if guard.active == 0 {
                                            shared_ref.cv.notify_all();
                                            break None;
                                        }
                                        shared_ref.idle.fetch_add(1, Ordering::Relaxed);
                                        let waited = shared_ref
                                            .cv
                                            .wait(guard)
                                            .map_err(|_| "apfs scan queue poisoned".to_owned());
                                        shared_ref.idle.fetch_sub(1, Ordering::Relaxed);
                                        guard = waited?;
                                    }
                                };
                                let Some((dir_rel, dir_mode)) = item else {
                                    break;
                                };
                                let res = ctx
                                    .open_top_dir(&dir_rel, dir_mode)
                                    .and_then(|fd| ctx.walk_dir_fd(&dir_rel, fd));
                                let mut guard = shared_ref
                                    .queue
                                    .lock()
                                    .map_err(|_| "apfs scan queue poisoned".to_owned())?;
                                guard.active -= 1;
                                match res {
                                    Ok(()) => {
                                        if guard.active == 0 && guard.dirs.is_empty() {
                                            shared_ref.cv.notify_all();
                                        }
                                    }
                                    Err(err) => {
                                        shared_ref.failed.store(true, Ordering::Release);
                                        guard.failed = true;
                                        shared_ref.cv.notify_all();
                                        return Err(err);
                                    }
                                }
                            }
                            Ok(())
                        })();
                        let out = run.map(|()| ctx.out);
                        (ctx.restored, ctx.seen_in_manifest, out)
                    })
                    .map_err(|e| format!("spawn scan worker: {e}"));
                match handle {
                    Ok(h) => handles.push(h),
                    Err(err) => {
                        shared.mark_failed();
                        for h in handles {
                            if let Ok((restored, _, _)) = h.join() {
                                all_restored.extend(restored);
                            }
                        }
                        return Err(err);
                    }
                }
            }
            let mut all = Vec::with_capacity(handles.len());
            let mut panicked = false;
            for h in handles {
                match h.join() {
                    Ok(out) => all.push(out),
                    Err(_) => panicked = true,
                }
            }
            if panicked {
                for (restored, _, _) in all {
                    all_restored.extend(restored);
                }
                return Err("apfs scan worker panicked".to_owned());
            }
            Ok(all)
        });
        match scope_out {
            Ok(chunks) => {
                let mut first_err: Option<String> = None;
                for (restored, seen, run) in chunks {
                    all_restored.extend(restored);
                    total_seen += seen;
                    match run {
                        Ok(chunk) => {
                            if !chunk.is_empty() {
                                collected_chunks.push(chunk);
                            }
                        }
                        Err(err) if first_err.is_none() => first_err = Some(err),
                        Err(_) => {}
                    }
                }
                match first_err {
                    Some(err) => Err(err),
                    None => Ok(()),
                }
            }
            Err(err) => Err(err),
        }
    } else if !subdirs.is_empty() {
        let mut ctx = WorkerCtx::new(
            work_dir,
            raw_root_fd,
            diff_mode,
            manifest_ref,
            oracle_ref,
            None,
        );
        let mut loop_res = Ok(());
        while let Some((dir_rel, dir_mode)) = subdirs.pop_front() {
            if let Err(err) = ctx
                .open_top_dir(&dir_rel, dir_mode)
                .and_then(|fd| ctx.walk_dir_fd(&dir_rel, fd))
            {
                loop_res = Err(err);
                break;
            }
        }
        all_restored.extend(ctx.restored);
        total_seen += ctx.seen_in_manifest;
        if loop_res.is_ok() && !ctx.out.is_empty() {
            collected_chunks.push(ctx.out);
        }
        loop_res
    } else {
        Ok(())
    };
    drop(root_fd);

    all_restored.sort_by(|a, b| b.0.len().cmp(&a.0.len()));
    let mut restored_updates: Vec<(Vec<u8>, ManifestEntry)> = Vec::new();
    for (dir_rel, dir_path, saved) in all_restored {
        restore_dir(&dir_path, saved);
        if scan_res.is_ok() {
            if let Ok(post) = fs::symlink_metadata(&dir_path) {
                let post_entry = ManifestEntry::from_meta(0, EntryKind::Dir, &post, None);
                match manifest_ref {
                    Some(manifest) => {
                        if manifest
                            .entries
                            .get(dir_rel.as_slice())
                            .is_none_or(|prev| !prev.matches_live(&post_entry))
                        {
                            restored_updates.push((dir_rel, post_entry));
                        }
                    }
                    None => restored_updates.push((dir_rel, post_entry)),
                }
            }
        }
    }
    if let Some(post) = restore_top(work_dir, top_restored) {
        root_meta = post;
    }
    scan_res?;

    if let Some((_, seen_out)) = diff_target.as_mut() {
        **seen_out = total_seen;
    }
    consume(collected_chunks, restored_updates);

    Ok((
        root_meta.mode() & 0o1777,
        root_meta.mtime(),
        u32::try_from(root_meta.mtime_nsec()).unwrap_or(0),
    ))
}

fn elevate_dir(dir_path: &Path) -> Result<SavedMeta, String> {
    let meta = fs::symlink_metadata(dir_path)
        .map_err(|err| format!("lstat {}: {err}", dir_path.display()))?;
    let orig_mode = meta.mode() & 0o1777;
    let saved = (
        orig_mode,
        meta.mtime(),
        u32::try_from(meta.mtime_nsec()).unwrap_or(0),
    );
    fs::set_permissions(dir_path, Permissions::from_mode(orig_mode | 0o500))
        .map_err(|err| format!("chmod {}: {err}", dir_path.display()))?;
    Ok(saved)
}

fn restore_dir(dir_path: &Path, (orig_mode, orig_mtime_s, orig_mtime_ns): SavedMeta) {
    let _ = fs::set_permissions(dir_path, Permissions::from_mode(orig_mode));
    let _ = layerfs_os::process::set_mtime_nofollow(dir_path, orig_mtime_s, orig_mtime_ns);
}

fn restore_top(work_dir: &Path, saved: Option<SavedMeta>) -> Option<fs::Metadata> {
    let saved = saved?;
    restore_dir(work_dir, saved);
    fs::symlink_metadata(work_dir).ok()
}

fn join_os_path(root: &Path, rel: &[u8]) -> PathBuf {
    let mut p = root.to_path_buf();
    if !rel.is_empty() {
        for part in rel.split(|b| *b == b'/') {
            p.push(OsStr::from_bytes(part));
        }
    }
    p
}

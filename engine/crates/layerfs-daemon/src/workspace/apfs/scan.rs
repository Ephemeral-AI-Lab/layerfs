//! Fast parallel work-stealing `openat(2)` + `getattrlistbulk(2)` live tree
//! scanner and zero-allocation streaming diff against `Manifest` for mounted
//! macOS APFSX Workspaces.
use super::manifest::{EntryKind, Manifest, ManifestEntry};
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
fn fseventsd_holds_user_entries<'a>(
    rels: impl Iterator<Item = (&'a [u8], EntryKind)>,
) -> bool {
    rels.filter_map(|(rel, kind)| Some((rel.strip_prefix(b".fseventsd/")?, kind)))
        .any(|(name, kind)| kind != EntryKind::File || !is_fseventsd_entry(name))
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
    let mut entries = BTreeMap::new();
    let (root_mode, root_mtime_sec, root_mtime_nsec) =
        run_walk(work_dir, None, |collected, restored| {
            for chunk in collected {
                for (rel, entry) in chunk {
                    entries.insert(rel, entry);
                }
            }
            for (rel, entry) in restored {
                entries.insert(rel, entry);
            }
            let more = fseventsd_holds_user_entries(entries.iter().map(|(rel, e)| (rel.as_slice(), e.kind)));
            entries.retain(|rel, e| !is_fseventsd_bookkeeping(rel, e.kind, more));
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
    let mut upserted: Vec<(Vec<u8>, ManifestEntry)> = Vec::new();
    let mut seen_in_manifest = 0usize;
    let (root_mode, root_mtime_sec, root_mtime_nsec) = run_walk(
        work_dir,
        Some((manifest, &mut seen_in_manifest)),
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
            upserted.retain(|(rel, e)| !is_fseventsd_bookkeeping(rel, e.kind, more));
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
    manifest: Option<&'a Manifest>,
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
        manifest: Option<&'a Manifest>,
        shared: Option<&'a SharedWork>,
    ) -> Self {
        Self {
            work_dir,
            manifest,
            shared,
            buf: vec![0u8; 64 * 1024],
            rel_buf: Vec::with_capacity(256),
            out: Vec::new(),
            restored: Vec::new(),
            seen_in_manifest: 0,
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
        let child_dir = if item.kind == BulkEntryKind::Dir {
            Some((self.rel_buf.clone(), item.mode))
        } else {
            None
        };
        // Fast zero-allocation path for unchanged non-symlink manifest entries.
        if item.kind != BulkEntryKind::Symlink {
            if let Some(manifest) = self.manifest {
                if let Some(prev) = manifest.entries.get(self.rel_buf.as_slice()) {
                    self.seen_in_manifest += 1;
                    if prev.matches_bulk_ref(item) {
                        self.rel_buf.truncate(dir_rel_len);
                        return Ok(child_dir);
                    }
                    let entry =
                        ManifestEntry::from_bulk_ref(0, item, None).expect("non-other entry kind");
                    self.out.push((self.rel_buf.clone(), entry));
                    self.rel_buf.truncate(dir_rel_len);
                    return Ok(child_dir);
                }
            }
        }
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
        match self.manifest {
            Some(manifest) => {
                if let Some(prev) = manifest.entries.get(self.rel_buf.as_slice()) {
                    self.seen_in_manifest += 1;
                    if !prev.matches_live(&entry) {
                        self.out.push((self.rel_buf.clone(), entry));
                    }
                } else {
                    self.out.push((self.rel_buf.clone(), entry));
                }
            }
            None => {
                self.out.push((self.rel_buf.clone(), entry));
            }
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

    let manifest_ref = diff_target.as_ref().map(|(m, _)| *m);
    let mut top_ctx = WorkerCtx::new(work_dir, manifest_ref, None);
    let mut subdirs: VecDeque<(Vec<u8>, u32)> = VecDeque::new();
    let mut top_scratch = std::mem::take(&mut top_ctx.buf);
    let raw_root_fd = root_fd.as_raw_fd();
    let top_visit = visit_dir_bulk_fd(raw_root_fd, &mut top_scratch, |item| {
        top_ctx.rel_buf.clear();
        top_ctx.rel_buf.extend_from_slice(item.name);
        if let Some(cd) = top_ctx.record_entry(raw_root_fd, 0, item)? {
            subdirs.push_back(cd);
        }
        Ok::<(), String>(())
    });
    top_ctx.buf = top_scratch;
    drop(root_fd);
    match top_visit {
        Ok(Ok(())) => {}
        Ok(Err(err)) => {
            restore_top(work_dir, top_restored);
            return Err(err);
        }
        Err(err) => {
            restore_top(work_dir, top_restored);
            return Err(format!("read_dir_bulk {}: {err}", work_dir.display()));
        }
    }

    let mut all_restored: Vec<RestoredDir> = Vec::new();
    let mut collected_chunks: Vec<Vec<(Vec<u8>, ManifestEntry)>> = vec![top_ctx.out];
    let mut total_seen = top_ctx.seen_in_manifest;

    let scan_res: Result<(), String> = if subdirs.len() >= PARALLEL_SUBDIR_MIN {
        let workers = std::thread::available_parallelism()
            .map(usize::from)
            .unwrap_or(4)
            .clamp(2, MAX_SCAN_THREADS)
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
                        let mut ctx = WorkerCtx::new(work_dir, manifest_ref, Some(shared_ref));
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
        let mut ctx = WorkerCtx::new(work_dir, manifest_ref, None);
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

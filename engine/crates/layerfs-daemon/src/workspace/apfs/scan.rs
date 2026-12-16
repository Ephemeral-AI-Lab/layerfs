//! Parallel `openat(2)` + `getattrlistbulk(2)` live tree scanner and streaming
//! diff against `Manifest` for mounted macOS APFSX Workspaces.
use super::{
    manifest::{EntryKind, Manifest, ManifestEntry},
    oracle::{LazyOracleSnapshot, LazyScanOracle},
    plan::join_os_path,
};
use layerfs_os::process::{
    open_dir_at, open_dir_fd, readlink_at, visit_dir_bulk_fd, BulkEntryKind, BulkEntryRef,
};
use std::{
    collections::BTreeMap,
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
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
};

const PARALLEL_SUBDIR_MIN: usize = 2;
const MAX_SCAN_THREADS: usize = 8;
const FSEVENTSD: &[u8] = b".fseventsd";
const TRASHES: &[u8] = b".Trashes";

fn is_fseventsd_entry(name: &[u8]) -> bool {
    name.starts_with(b"fseventsd-")
        || (name.len() == 16
            && name
                .iter()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(b)))
}

fn is_uid_dir_name(name: &[u8]) -> bool {
    !name.is_empty() && name.iter().all(u8::is_ascii_digit)
}

fn bookkeeping_flags<'a>(rels: impl Iterator<Item = (&'a [u8], EntryKind)>) -> (bool, bool) {
    let (mut fs_user, mut trash_user) = (false, false);
    for (rel, kind) in rels {
        if let Some(name) = rel.strip_prefix(b".fseventsd/") {
            fs_user |= kind != EntryKind::File || !is_fseventsd_entry(name);
        } else if let Some(name) = rel.strip_prefix(b".Trashes/") {
            trash_user |= kind != EntryKind::Dir || !is_uid_dir_name(name);
        }
    }
    (fs_user, trash_user)
}

fn is_volume_bookkeeping(
    rel: &[u8],
    kind: EntryKind,
    fs_user: bool,
    trash_user: bool,
    trash_in_base: bool,
) -> bool {
    let is_fsev = (rel == FSEVENTSD && kind == EntryKind::Dir && !fs_user)
        || (kind == EntryKind::File
            && rel
                .strip_prefix(b".fseventsd/")
                .is_some_and(is_fseventsd_entry));
    let is_trash = !trash_in_base
        && !trash_user
        && kind == EntryKind::Dir
        && (rel == TRASHES || rel.strip_prefix(b".Trashes/").is_some_and(is_uid_dir_name));
    is_fsev || is_trash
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
    Delta {
        root_mode: u32,
        root_mtime_sec: i64,
        root_mtime_nsec: u32,
        upserted: Vec<(Vec<u8>, ManifestEntry)>,
    },
    HasRemovals,
}

type SavedMeta = (u32, i64, u32);
type RestoredDir = (Vec<u8>, PathBuf, SavedMeta);

/// Walks `work_dir` using `openat(2)` + `getattrlistbulk(2)`, restoring any
/// restricted directories deepest-first on both success and error.
pub fn scan_live(work_dir: &Path) -> Result<LiveScan, String> {
    scan_live_with_oracle(work_dir, None, None)
}

/// [`scan_live`], skipping any directory proven untouched by `oracle`.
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
                entries.extend(chunk);
            }
            entries.extend(restored);
            let (fs_user, trash_user) =
                bookkeeping_flags(entries.iter().map(|(r, e)| (r.as_slice(), e.kind)));
            entries.retain(|r, e| {
                !is_volume_bookkeeping(r, e.kind, fs_user, trash_user, trash_in_base)
            });
        })?;
    Ok(LiveScan {
        root_mode,
        root_mtime_sec,
        root_mtime_nsec,
        entries,
    })
}

/// Streams `work_dir` and compares each entry inline against `manifest`.
pub(crate) fn scan_diff(work_dir: &Path, manifest: &Manifest) -> Result<ScanDiffOutcome, String> {
    scan_diff_with_oracle(work_dir, manifest, None)
}

/// [`scan_diff`], skipping subtrees proven untouched by `oracle`.
pub(crate) fn scan_diff_with_oracle(
    work_dir: &Path,
    manifest: &Manifest,
    oracle: Option<&LazyScanOracle>,
) -> Result<ScanDiffOutcome, String> {
    let mut upserted: Vec<(Vec<u8>, ManifestEntry)> = Vec::new();
    let mut seen_in_manifest = 0usize;
    let trash_in_base = manifest.entries.contains_key(TRASHES);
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
            let (fs_user, trash_user) =
                bookkeeping_flags(upserted.iter().map(|(r, e)| (r.as_slice(), e.kind)));
            upserted.retain(|(r, e)| {
                !is_volume_bookkeeping(r, e.kind, fs_user, trash_user, trash_in_base)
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

pub fn is_clean_against_manifest(work_dir: &Path, manifest: &Manifest) -> Result<bool, String> {
    Ok(matches!(
        scan_diff(work_dir, manifest)?,
        ScanDiffOutcome::Clean
    ))
}

pub(crate) fn matches_manifest(live: &LiveScan, manifest: &Manifest) -> bool {
    live.root_mode == manifest.root_mode
        && live.entries.len() == manifest.entries.len()
        && live.entries.iter().all(|(rel, cur)| {
            manifest
                .entries
                .get(rel)
                .is_some_and(|p| p.matches_live(cur))
        })
}

struct WorkerCtx<'a> {
    work_dir: &'a Path,
    diff_mode: bool,
    manifest: Option<&'a Manifest>,
    oracle: Option<&'a LazyOracleSnapshot<'a>>,
    failed: Option<&'a AtomicBool>,
    buf: Vec<u8>,
    rel_buf: Vec<u8>,
    out: Vec<(Vec<u8>, ManifestEntry)>,
    restored: Vec<RestoredDir>,
    seen_in_manifest: usize,
}

impl<'a> WorkerCtx<'a> {
    fn new(
        work_dir: &'a Path,
        diff_mode: bool,
        manifest: Option<&'a Manifest>,
        oracle: Option<&'a LazyOracleSnapshot<'a>>,
        failed: Option<&'a AtomicBool>,
    ) -> Self {
        Self {
            work_dir,
            diff_mode,
            manifest,
            oracle,
            failed,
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
        let (mut lo, mut hi) = (
            Vec::with_capacity(dir_rel.len() + 1),
            Vec::with_capacity(dir_rel.len() + 1),
        );
        lo.extend_from_slice(dir_rel);
        lo.push(b'/');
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
        if self.diff_mode && item.kind != BulkEntryKind::Symlink {
            if let Some(prev) = self
                .manifest
                .and_then(|m| m.entries.get(self.rel_buf.as_slice()))
            {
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
                let child_dir =
                    (item.kind == BulkEntryKind::Dir).then(|| (self.rel_buf.clone(), item.mode));
                let entry = ManifestEntry::from_bulk_ref(0, item, None).expect("non-other");
                self.out.push((self.rel_buf.clone(), entry));
                self.rel_buf.truncate(dir_rel_len);
                return Ok(child_dir);
            }
        }
        let mut child_dir =
            (item.kind == BulkEntryKind::Dir).then(|| (self.rel_buf.clone(), item.mode));
        let link_target = if item.kind == BulkEntryKind::Symlink {
            let target = readlink_at(parent_fd, item.name).map_err(|e| {
                format!(
                    "readlink {}: {e}",
                    join_os_path(self.work_dir, &self.rel_buf).display()
                )
            })?;
            Some(target)
        } else {
            None
        };
        let entry = ManifestEntry::from_bulk_ref(0, item, link_target).expect("non-other");
        if self.diff_mode {
            if let Some(prev) = self
                .manifest
                .and_then(|m| m.entries.get(self.rel_buf.as_slice()))
            {
                self.seen_in_manifest += 1;
                if !prev.matches_live(&entry) {
                    self.out.push((self.rel_buf.clone(), entry));
                }
            } else {
                self.out.push((self.rel_buf.clone(), entry));
            }
        } else if item.kind == BulkEntryKind::Dir
            && self
                .manifest
                .and_then(|m| m.entries.get(self.rel_buf.as_slice()))
                .is_some_and(|prev| prev.matches_live(&entry))
            && self
                .oracle
                .and_then(|o| o.untouched_descendant_count(self.rel_buf.as_slice()))
                .is_some()
        {
            let rel = self.rel_buf.clone();
            self.out.push((rel.clone(), entry));
            self.copy_untouched_subtree(&rel);
            child_dir = None;
        } else {
            self.out.push((self.rel_buf.clone(), entry));
        }
        self.rel_buf.truncate(dir_rel_len);
        Ok(child_dir)
    }

    fn walk_dir_fd(&mut self, dir_rel: &[u8], fd: OwnedFd) -> Result<(), String> {
        if self.failed.is_some_and(|f| f.load(Ordering::Acquire)) {
            return Ok(());
        }
        let mut child_dirs = Vec::new();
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
                return Err(format!(
                    "read_dir_bulk {}: {e}",
                    join_os_path(self.work_dir, dir_rel).display()
                ));
            }
        }
        for (child_rel, child_mode) in child_dirs {
            if self.failed.is_some_and(|f| f.load(Ordering::Acquire)) {
                return Ok(());
            }
            let name = child_rel
                .rsplit(|&b| b == b'/')
                .next()
                .unwrap_or(child_rel.as_slice());
            let child_fd = self.open_dir_elevating(raw_fd, &child_rel, name, child_mode)?;
            self.walk_dir_fd(&child_rel, child_fd)?;
        }
        Ok(())
    }

    fn open_dir_elevating(
        &mut self,
        parent_fd: RawFd,
        dir_rel: &[u8],
        name: &[u8],
        mode: u32,
    ) -> Result<OwnedFd, String> {
        if mode & 0o500 != 0o500 {
            let dir_path = join_os_path(self.work_dir, dir_rel);
            let saved = elevate_dir(&dir_path)?;
            self.restored
                .push((dir_rel.to_vec(), dir_path.clone(), saved));
            return open_dir_at(parent_fd, name)
                .map_err(|e| format!("open_dir_at {}: {e}", dir_path.display()));
        }
        match open_dir_at(parent_fd, name) {
            Ok(fd) => Ok(fd),
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
                let dir_path = join_os_path(self.work_dir, dir_rel);
                let saved = elevate_dir(&dir_path)?;
                self.restored
                    .push((dir_rel.to_vec(), dir_path.clone(), saved));
                open_dir_at(parent_fd, name)
                    .map_err(|err| format!("open_dir_at {}: {err}", dir_path.display()))
            }
            Err(e) => Err(format!(
                "open_dir_at {}: {e}",
                join_os_path(self.work_dir, dir_rel).display()
            )),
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
    let mut top_restored = ((root_meta.mode() & 0o1777) & 0o500 != 0o500)
        .then(|| elevate_dir(work_dir))
        .transpose()?;

    // Snapshot oracle before any listing so our own reads do not self-invalidate.
    let oracle_snap = oracle.map(LazyScanOracle::snapshot);
    let oracle_ref = oracle_snap.as_ref();

    let root_fd = match open_dir_fd(work_dir) {
        Ok(fd) => fd,
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied && top_restored.is_none() => {
            top_restored = Some(elevate_dir(work_dir)?);
            open_dir_fd(work_dir).map_err(|err| {
                restore_top(work_dir, top_restored);
                format!("open_dir {}: {err}", work_dir.display())
            })?
        }
        Err(e) => {
            restore_top(work_dir, top_restored);
            return Err(format!("open_dir {}: {e}", work_dir.display()));
        }
    };

    let diff_mode = diff_target.is_some();
    let raw_root_fd = root_fd.as_raw_fd();
    let mut top_ctx = WorkerCtx::new(work_dir, diff_mode, manifest_ref, oracle_ref, None);
    let mut subdirs: Vec<(Vec<u8>, u32)> = Vec::new();
    let top_res = list_root_dir(
        work_dir,
        raw_root_fd,
        diff_mode,
        manifest_ref,
        oracle_ref,
        &mut top_ctx,
        &mut subdirs,
    );
    if let Err(err) = top_res {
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
    let scan_res = if subdirs.len() >= parallel_min {
        let workers = std::thread::available_parallelism()
            .map(usize::from)
            .unwrap_or(4)
            .clamp(2, max_threads)
            .min(subdirs.len());
        let next_idx = AtomicUsize::new(0);
        let failed = AtomicBool::new(false);
        let subdirs_ref = &subdirs;
        let scope_out = std::thread::scope(|s| {
            let mut handles = Vec::with_capacity(workers);
            for idx in 0..workers {
                let (next_ref, fail_ref) = (&next_idx, &failed);
                let h = std::thread::Builder::new()
                    .name(format!("layerfs-apfs-scan-{idx}"))
                    .spawn_scoped(s, move || {
                        let mut ctx = WorkerCtx::new(
                            work_dir,
                            diff_mode,
                            manifest_ref,
                            oracle_ref,
                            Some(fail_ref),
                        );
                        let mut run = Ok(());
                        while !fail_ref.load(Ordering::Acquire) {
                            let i = next_ref.fetch_add(1, Ordering::Relaxed);
                            let Some((dir_rel, dir_mode)) = subdirs_ref.get(i) else {
                                break;
                            };
                            if let Err(err) = ctx
                                .open_dir_elevating(raw_root_fd, dir_rel, dir_rel, *dir_mode)
                                .and_then(|fd| ctx.walk_dir_fd(dir_rel, fd))
                            {
                                fail_ref.store(true, Ordering::Release);
                                run = Err(err);
                                break;
                            }
                        }
                        (ctx.restored, ctx.seen_in_manifest, run.map(|()| ctx.out))
                    })
                    .map_err(|e| format!("spawn scan worker: {e}"));
                match h {
                    Ok(handle) => handles.push(handle),
                    Err(err) => {
                        failed.store(true, Ordering::Release);
                        for prev in handles {
                            if let Ok((r, _, _)) = prev.join() {
                                all_restored.extend(r);
                            }
                        }
                        return Err(err);
                    }
                }
            }
            let mut out = Vec::with_capacity(handles.len());
            let mut panicked = false;
            for h in handles {
                match h.join() {
                    Ok(item) => out.push(item),
                    Err(_) => panicked = true,
                }
            }
            if panicked {
                for (r, _, _) in out {
                    all_restored.extend(r);
                }
                return Err("apfs scan worker panicked".to_owned());
            }
            Ok(out)
        });
        scope_out.and_then(|chunks| {
            let mut first_err = None;
            for (restored, seen, run) in chunks {
                all_restored.extend(restored);
                total_seen += seen;
                match run {
                    Ok(chunk) if !chunk.is_empty() => collected_chunks.push(chunk),
                    Ok(_) => {}
                    Err(e) if first_err.is_none() => first_err = Some(e),
                    Err(_) => {}
                }
            }
            first_err.map_or(Ok(()), Err)
        })
    } else if !subdirs.is_empty() {
        let mut ctx = WorkerCtx::new(work_dir, diff_mode, manifest_ref, oracle_ref, None);
        let mut res = Ok(());
        for (dir_rel, dir_mode) in &subdirs {
            if let Err(err) = ctx
                .open_dir_elevating(raw_root_fd, dir_rel, dir_rel, *dir_mode)
                .and_then(|fd| ctx.walk_dir_fd(dir_rel, fd))
            {
                res = Err(err);
                break;
            }
        }
        all_restored.extend(ctx.restored);
        total_seen += ctx.seen_in_manifest;
        if res.is_ok() && !ctx.out.is_empty() {
            collected_chunks.push(ctx.out);
        }
        res
    } else {
        Ok(())
    };
    drop(root_fd);

    all_restored.sort_by(|a, b| b.0.len().cmp(&a.0.len()));
    let mut restored_updates = Vec::new();
    for (dir_rel, dir_path, saved) in all_restored {
        restore_dir(&dir_path, saved);
        if scan_res.is_ok() {
            if let Ok(post) = fs::symlink_metadata(&dir_path) {
                let post_entry = ManifestEntry::from_meta(0, EntryKind::Dir, &post, None);
                if manifest_ref.is_none_or(|m| {
                    m.entries
                        .get(dir_rel.as_slice())
                        .is_none_or(|p| !p.matches_live(&post_entry))
                }) {
                    restored_updates.push((dir_rel, post_entry));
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

fn list_root_dir(
    work_dir: &Path,
    raw_root_fd: RawFd,
    diff_mode: bool,
    manifest_ref: Option<&Manifest>,
    oracle_ref: Option<&LazyOracleSnapshot<'_>>,
    top_ctx: &mut WorkerCtx<'_>,
    subdirs: &mut Vec<(Vec<u8>, u32)>,
) -> Result<(), String> {
    if let (Some(manifest), Some(oracle_snap)) = (manifest_ref, oracle_ref) {
        for item in
            fs::read_dir(work_dir).map_err(|e| format!("read_dir {}: {e}", work_dir.display()))?
        {
            let de = item.map_err(|e| format!("read_dir {}: {e}", work_dir.display()))?;
            let fname = de.file_name();
            let nb = fname.as_bytes();
            if de.file_type().is_ok_and(|ft| ft.is_dir()) {
                if let Some(prev) = manifest
                    .entries
                    .get(nb)
                    .filter(|p| p.kind == EntryKind::Dir)
                {
                    if let Some(desc_count) = oracle_snap.untouched_descendant_count(nb) {
                        if diff_mode {
                            top_ctx.seen_in_manifest += 1 + desc_count;
                        } else {
                            top_ctx.out.push((nb.to_vec(), prev.clone()));
                            top_ctx.copy_untouched_subtree(nb);
                        }
                        continue;
                    }
                }
            }
            let meta = fs::symlink_metadata(de.path())
                .map_err(|e| format!("lstat {}: {e}", de.path().display()))?;
            let kind = match meta.mode() & 0o170000 {
                0o040000 => BulkEntryKind::Dir,
                0o100000 => BulkEntryKind::File,
                0o120000 => BulkEntryKind::Symlink,
                _ => BulkEntryKind::Other,
            };
            let b_ref = BulkEntryRef {
                name: nb,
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
            top_ctx.rel_buf.extend_from_slice(nb);
            if let Some(cd) = top_ctx.record_entry(raw_root_fd, 0, b_ref)? {
                subdirs.push(cd);
            }
        }
        return Ok(());
    }
    let mut top_scratch = std::mem::take(&mut top_ctx.buf);
    let top_visit = visit_dir_bulk_fd(raw_root_fd, &mut top_scratch, |item| {
        top_ctx.rel_buf.clear();
        top_ctx.rel_buf.extend_from_slice(item.name);
        if let Some(cd) = top_ctx.record_entry(raw_root_fd, 0, item)? {
            subdirs.push(cd);
        }
        Ok::<(), String>(())
    });
    top_ctx.buf = top_scratch;
    match top_visit {
        Ok(Ok(())) => Ok(()),
        Ok(Err(err)) => Err(err),
        Err(err) => Err(format!("read_dir_bulk {}: {err}", work_dir.display())),
    }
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
    restore_dir(work_dir, saved?);
    fs::symlink_metadata(work_dir).ok()
}

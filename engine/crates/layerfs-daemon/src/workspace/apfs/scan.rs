//! Fast parallel work-stealing `getattrlistbulk(2)` live tree scanner for
//! mounted macOS APFSX Workspaces.
use super::manifest::{EntryKind, Manifest, ManifestEntry};
use layerfs_os::process::{read_dir_bulk_into, BulkEntry, BulkEntryKind};
use std::{
    collections::{BTreeMap, VecDeque},
    ffi::OsStr,
    fs::{self, Permissions},
    io,
    os::unix::{
        ffi::OsStrExt,
        fs::{MetadataExt, PermissionsExt},
    },
    path::{Path, PathBuf},
    sync::{Condvar, Mutex},
};

const PARALLEL_SUBDIR_MIN: usize = 2;
const MAX_SCAN_THREADS: usize = 8;

pub struct LiveScan {
    pub root_mode: u32,
    pub root_mtime_sec: i64,
    pub root_mtime_nsec: u32,
    pub entries: BTreeMap<Vec<u8>, ManifestEntry>,
}

type SavedMeta = (u32, i64, u32);
type RestoredDir = (Vec<u8>, PathBuf, SavedMeta);

struct WorkQueue {
    dirs: VecDeque<(Vec<u8>, PathBuf, u32)>,
    active: usize,
    failed: bool,
}

/// Walks `work_dir` using `getattrlistbulk(2)`, dynamically fanning out all
/// subdirectories across a bounded worker pool while reusing one buffer per
/// thread. Restricted directories (`mode & 0o500 != 0o500`) stay readable and
/// searchable until all descendants finish, then restore deepest-first.
pub fn scan_live(work_dir: &Path) -> Result<LiveScan, String> {
    let mut root_meta = fs::symlink_metadata(work_dir)
        .map_err(|e| format!("lstat root {}: {e}", work_dir.display()))?;
    let root_orig = root_meta.mode() & 0o1777;
    let mut top_restored = if root_orig & 0o500 != 0o500 {
        let saved = (
            root_orig,
            root_meta.mtime(),
            u32::try_from(root_meta.mtime_nsec()).unwrap_or(0),
        );
        fs::set_permissions(work_dir, Permissions::from_mode(root_orig | 0o500))
            .map_err(|err| format!("chmod {}: {err}", work_dir.display()))?;
        Some(saved)
    } else {
        None
    };

    let mut scratch = vec![0u8; 64 * 1024];
    let mut top_bulk = Vec::new();
    if let Some(saved) = open_bulk(work_dir, &mut scratch, &mut top_bulk)? {
        if top_restored.is_none() {
            top_restored = Some(saved);
        }
    }

    let mut entries = BTreeMap::new();
    let mut subdirs: VecDeque<(Vec<u8>, PathBuf, u32)> = VecDeque::new();
    for item in top_bulk.drain(..) {
        let child_path = work_dir.join(OsStr::from_bytes(&item.name));
        let link_target = if item.kind == BulkEntryKind::Symlink {
            match fs::read_link(&child_path) {
                Ok(target) => Some(target.as_os_str().as_bytes().to_vec()),
                Err(e) => {
                    restore_top(work_dir, top_restored);
                    return Err(format!("readlink {}: {e}", child_path.display()));
                }
            }
        } else {
            None
        };
        let Some(entry) = ManifestEntry::from_bulk(0, &item, link_target) else {
            restore_top(work_dir, top_restored);
            return Err(format!(
                "unsupported special file at {}",
                child_path.display()
            ));
        };
        if entry.kind == EntryKind::Dir {
            subdirs.push_back((item.name.clone(), child_path, item.mode));
        }
        entries.insert(item.name, entry);
    }

    type ScanEntries = Vec<(Vec<u8>, ManifestEntry)>;
    type WorkerOut = (Vec<RestoredDir>, Result<ScanEntries, String>);
    let mut all_restored: Vec<RestoredDir> = Vec::new();
    let scan_res: Result<(), String> = if subdirs.len() >= PARALLEL_SUBDIR_MIN {
        let workers = std::thread::available_parallelism()
            .map(usize::from)
            .unwrap_or(4)
            .clamp(2, MAX_SCAN_THREADS);
        let shared = (
            Mutex::new(WorkQueue {
                dirs: subdirs,
                active: 0,
                failed: false,
            }),
            Condvar::new(),
        );
        let scope_out: Result<Vec<WorkerOut>, String> = std::thread::scope(|s| {
            let mut handles = Vec::with_capacity(workers);
            for idx in 0..workers {
                let shared_ref = &shared;
                let builder = std::thread::Builder::new().name(format!("layerfs-apfs-scan-{idx}"));
                let handle = builder
                    .spawn_scoped(s, move || -> WorkerOut {
                        let mut buf = vec![0u8; 64 * 1024];
                        let mut bulk = Vec::with_capacity(128);
                        let mut local = Vec::new();
                        let mut restored = Vec::new();
                        let mut child_dirs = Vec::new();
                        let (lock, cv) = shared_ref;
                        let run = (|| -> Result<ScanEntries, String> {
                            loop {
                                let item = {
                                    let mut guard = lock
                                        .lock()
                                        .map_err(|_| "apfs scan queue poisoned".to_owned())?;
                                    loop {
                                        if guard.failed {
                                            return Ok(Vec::new());
                                        }
                                        if let Some(dir) = guard.dirs.pop_front() {
                                            guard.active += 1;
                                            break Some(dir);
                                        }
                                        if guard.active == 0 {
                                            cv.notify_all();
                                            break None;
                                        }
                                        guard = cv
                                            .wait(guard)
                                            .map_err(|_| "apfs scan queue poisoned".to_owned())?;
                                    }
                                };
                                let Some((dir_rel, dir_path, dir_mode)) = item else {
                                    break;
                                };
                                child_dirs.clear();
                                let res = scan_one_dir(
                                    &dir_rel,
                                    &dir_path,
                                    dir_mode,
                                    &mut buf,
                                    &mut bulk,
                                    &mut local,
                                    &mut child_dirs,
                                    &mut restored,
                                );
                                let mut guard = lock
                                    .lock()
                                    .map_err(|_| "apfs scan queue poisoned".to_owned())?;
                                guard.active -= 1;
                                match res {
                                    Ok(()) => {
                                        if !child_dirs.is_empty() {
                                            guard.dirs.extend(child_dirs.drain(..));
                                            cv.notify_all();
                                        } else if guard.active == 0 && guard.dirs.is_empty() {
                                            cv.notify_all();
                                        }
                                    }
                                    Err(err) => {
                                        guard.failed = true;
                                        cv.notify_all();
                                        return Err(err);
                                    }
                                }
                            }
                            Ok(local)
                        })();
                        (restored, run)
                    })
                    .map_err(|e| format!("spawn scan worker: {e}"));
                match handle {
                    Ok(h) => handles.push(h),
                    Err(err) => {
                        if let Ok(mut guard) = shared.0.lock() {
                            guard.failed = true;
                            shared.1.notify_all();
                        }
                        for h in handles {
                            if let Ok((restored, _)) = h.join() {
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
                for (restored, _) in all {
                    all_restored.extend(restored);
                }
                return Err("apfs scan worker panicked".to_owned());
            }
            Ok(all)
        });
        match scope_out {
            Ok(chunks) => {
                let mut first_err: Option<String> = None;
                let mut collected = Vec::with_capacity(chunks.len());
                for (restored, run) in chunks {
                    all_restored.extend(restored);
                    match run {
                        Ok(chunk) => collected.push(chunk),
                        Err(err) => {
                            if first_err.is_none() {
                                first_err = Some(err);
                            }
                        }
                    }
                }
                if let Some(err) = first_err {
                    Err(err)
                } else {
                    for chunk in collected {
                        for (rel, entry) in chunk {
                            entries.insert(rel, entry);
                        }
                    }
                    Ok(())
                }
            }
            Err(err) => Err(err),
        }
    } else if !subdirs.is_empty() {
        let mut local = Vec::new();
        let mut child_dirs = Vec::new();
        let mut loop_res = Ok(());
        while let Some((dir_rel, dir_path, dir_mode)) = subdirs.pop_front() {
            child_dirs.clear();
            if let Err(err) = scan_one_dir(
                &dir_rel,
                &dir_path,
                dir_mode,
                &mut scratch,
                &mut top_bulk,
                &mut local,
                &mut child_dirs,
                &mut all_restored,
            ) {
                loop_res = Err(err);
                break;
            }
            subdirs.extend(child_dirs.drain(..));
        }
        if loop_res.is_ok() {
            for (rel, entry) in local {
                entries.insert(rel, entry);
            }
        }
        loop_res
    } else {
        Ok(())
    };

    all_restored.sort_by(|a, b| b.0.len().cmp(&a.0.len()));
    for (dir_rel, dir_path, saved) in all_restored {
        restore_dir(&dir_path, saved);
        if let Ok(post) = fs::symlink_metadata(&dir_path) {
            entries.insert(
                dir_rel,
                ManifestEntry::from_meta(0, EntryKind::Dir, &post, None),
            );
        }
    }
    if let Some(post) = restore_top(work_dir, top_restored) {
        root_meta = post;
    }
    scan_res?;

    Ok(LiveScan {
        root_mode: root_meta.mode() & 0o1777,
        root_mtime_sec: root_meta.mtime(),
        root_mtime_nsec: u32::try_from(root_meta.mtime_nsec()).unwrap_or(0),
        entries,
    })
}

#[allow(clippy::too_many_arguments)]
fn scan_one_dir(
    dir_rel: &[u8],
    dir_path: &Path,
    dir_mode: u32,
    buf: &mut Vec<u8>,
    bulk: &mut Vec<BulkEntry>,
    out: &mut Vec<(Vec<u8>, ManifestEntry)>,
    child_dirs: &mut Vec<(Vec<u8>, PathBuf, u32)>,
    restored: &mut Vec<RestoredDir>,
) -> Result<(), String> {
    if dir_mode & 0o500 != 0o500 {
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
        restored.push((dir_rel.to_vec(), dir_path.to_path_buf(), saved));
        if let Err(err) = read_dir_bulk_into(dir_path, buf, bulk) {
            return Err(format!("read_dir_bulk {}: {err}", dir_path.display()));
        }
    } else if let Some(saved) = open_bulk(dir_path, buf, bulk)? {
        restored.push((dir_rel.to_vec(), dir_path.to_path_buf(), saved));
    }

    for item in bulk.drain(..) {
        let child_path = dir_path.join(OsStr::from_bytes(&item.name));
        let child_rel = join_rel(dir_rel, &item.name);
        let link_target = if item.kind == BulkEntryKind::Symlink {
            let target = fs::read_link(&child_path)
                .map_err(|e| format!("readlink {}: {e}", child_path.display()))?;
            Some(target.as_os_str().as_bytes().to_vec())
        } else {
            None
        };
        let Some(entry) = ManifestEntry::from_bulk(0, &item, link_target) else {
            return Err(format!(
                "unsupported special file at {}",
                child_path.display()
            ));
        };
        if entry.kind == EntryKind::Dir {
            child_dirs.push((child_rel.clone(), child_path, item.mode));
        }
        out.push((child_rel, entry));
    }
    Ok(())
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

fn join_rel(parent: &[u8], name: &[u8]) -> Vec<u8> {
    if parent.is_empty() {
        return name.to_vec();
    }
    let mut out = Vec::with_capacity(parent.len() + 1 + name.len());
    out.extend_from_slice(parent);
    out.push(b'/');
    out.extend_from_slice(name);
    out
}

fn open_bulk(
    dir: &Path,
    buf: &mut Vec<u8>,
    out: &mut Vec<BulkEntry>,
) -> Result<Option<SavedMeta>, String> {
    match read_dir_bulk_into(dir, buf, out) {
        Ok(()) => Ok(None),
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
            let meta = fs::symlink_metadata(dir)
                .map_err(|err| format!("lstat {}: {err}", dir.display()))?;
            let orig_mode = meta.mode() & 0o1777;
            let mtime_s = meta.mtime();
            let mtime_ns = u32::try_from(meta.mtime_nsec()).unwrap_or(0);
            fs::set_permissions(dir, Permissions::from_mode(orig_mode | 0o500))
                .map_err(|err| format!("chmod {}: {err}", dir.display()))?;
            read_dir_bulk_into(dir, buf, out).map_err(|err| {
                let _ = fs::set_permissions(dir, Permissions::from_mode(orig_mode));
                format!("read_dir_bulk {}: {err}", dir.display())
            })?;
            Ok(Some((orig_mode, mtime_s, mtime_ns)))
        }
        Err(e) => Err(format!("read_dir_bulk {}: {e}", dir.display())),
    }
}

/// Returns true when `work_dir` matches `manifest` with zero modifications.
pub fn is_clean_against_manifest(work_dir: &Path, manifest: &Manifest) -> Result<bool, String> {
    let live = scan_live(work_dir)?;
    Ok(matches_manifest(&live, manifest))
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

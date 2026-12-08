//! Fast parallel work-stealing `getattrlistbulk(2)` live tree scanner for
//! mounted macOS APFSX Workspaces.
use super::{
    image::is_macos_fseventsd_dir,
    manifest::{EntryKind, Manifest, ManifestEntry},
    materialize::join_rel,
};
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
const MAX_SCAN_THREADS: usize = 6;

pub(crate) struct LiveScan {
    pub(crate) root_mode: u32,
    pub(crate) root_mtime_sec: i64,
    pub(crate) root_mtime_nsec: u32,
    pub(crate) entries: BTreeMap<Vec<u8>, ManifestEntry>,
}

/// Returns true when `work_dir` matches `manifest` with zero modifications.
pub(crate) fn is_clean_against_manifest(
    work_dir: &Path,
    manifest: &Manifest,
) -> Result<bool, String> {
    let ignore_fseventsd = !manifest.entries.contains_key(b".fseventsd".as_slice());
    let live = scan_live(work_dir, ignore_fseventsd)?;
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

struct WorkQueue {
    dirs: VecDeque<(Vec<u8>, PathBuf)>,
    active: usize,
    failed: bool,
}

/// Walks `work_dir` using `getattrlistbulk(2)`, dynamically fanning out all
/// subdirectories across a bounded worker pool while reusing one buffer per
/// thread.
pub(crate) fn scan_live(work_dir: &Path, ignore_macos_fseventsd: bool) -> Result<LiveScan, String> {
    let mut root_meta = fs::symlink_metadata(work_dir)
        .map_err(|e| format!("lstat root {}: {e}", work_dir.display()))?;
    let mut scratch = vec![0u8; 64 * 1024];
    let mut top_bulk = Vec::new();
    let top_restored = open_bulk(work_dir, &mut scratch, &mut top_bulk)?;

    let mut entries = BTreeMap::new();
    let mut subdirs: VecDeque<(Vec<u8>, PathBuf)> = VecDeque::new();
    for item in top_bulk.drain(..) {
        let child_path = work_dir.join(OsStr::from_bytes(&item.name));
        if ignore_macos_fseventsd
            && item.name == b".fseventsd"
            && is_macos_fseventsd_dir(&child_path)
        {
            let _ = fs::remove_dir_all(&child_path);
            continue;
        }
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
            subdirs.push_back((item.name.clone(), child_path));
        }
        entries.insert(item.name, entry);
    }

    type ScanChunk = Vec<(Vec<u8>, ManifestEntry)>;
    if subdirs.len() >= PARALLEL_SUBDIR_MIN {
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
        let results: Result<Vec<ScanChunk>, String> = std::thread::scope(|s| {
            let mut handles = Vec::with_capacity(workers);
            for idx in 0..workers {
                let shared_ref = &shared;
                let builder = std::thread::Builder::new().name(format!("layerfs-apfs-scan-{idx}"));
                let handle = builder
                    .spawn_scoped(s, move || -> Result<ScanChunk, String> {
                        let mut buf = vec![0u8; 64 * 1024];
                        let mut bulk = Vec::with_capacity(128);
                        let mut local = Vec::new();
                        let mut child_dirs = Vec::new();
                        let (lock, cv) = shared_ref;
                        loop {
                            let item = {
                                let mut guard = lock
                                    .lock()
                                    .map_err(|_| "apfs scan queue poisoned".to_owned())?;
                                loop {
                                    if guard.failed {
                                        return Ok(local);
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
                            let Some((dir_rel, dir_path)) = item else {
                                break;
                            };
                            child_dirs.clear();
                            let res = scan_one_dir(
                                &dir_rel,
                                &dir_path,
                                &mut buf,
                                &mut bulk,
                                &mut local,
                                &mut child_dirs,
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
                    })
                    .map_err(|e| format!("spawn scan worker: {e}"))?;
                handles.push(handle);
            }
            let mut all = Vec::with_capacity(handles.len());
            for h in handles {
                let chunk = h
                    .join()
                    .map_err(|_| "apfs scan worker panicked".to_owned())??;
                all.push(chunk);
            }
            Ok(all)
        });
        for chunk in results? {
            for (rel, entry) in chunk {
                entries.insert(rel, entry);
            }
        }
    } else if !subdirs.is_empty() {
        let mut local = Vec::new();
        let mut child_dirs = Vec::new();
        while let Some((dir_rel, dir_path)) = subdirs.pop_front() {
            child_dirs.clear();
            scan_one_dir(
                &dir_rel,
                &dir_path,
                &mut scratch,
                &mut top_bulk,
                &mut local,
                &mut child_dirs,
            )?;
            subdirs.extend(child_dirs.drain(..));
        }
        for (rel, entry) in local {
            entries.insert(rel, entry);
        }
    }

    if let Some((orig_mode, orig_mtime_s, orig_mtime_ns)) = top_restored {
        let _ = fs::set_permissions(work_dir, Permissions::from_mode(orig_mode));
        let _ = layerfs_os::process::set_mtime_nofollow(work_dir, orig_mtime_s, orig_mtime_ns);
        if let Ok(post) = fs::symlink_metadata(work_dir) {
            root_meta = post;
        }
    }

    Ok(LiveScan {
        root_mode: root_meta.mode() & 0o1777,
        root_mtime_sec: root_meta.mtime(),
        root_mtime_nsec: u32::try_from(root_meta.mtime_nsec()).unwrap_or(0),
        entries,
    })
}

fn scan_one_dir(
    dir_rel: &[u8],
    dir_path: &Path,
    buf: &mut Vec<u8>,
    bulk: &mut Vec<BulkEntry>,
    out: &mut Vec<(Vec<u8>, ManifestEntry)>,
    child_dirs: &mut Vec<(Vec<u8>, PathBuf)>,
) -> Result<(), String> {
    let restored = open_bulk(dir_path, buf, bulk)?;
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
            child_dirs.push((child_rel.clone(), child_path));
        }
        out.push((child_rel, entry));
    }
    if let Some((orig_mode, orig_mtime_s, orig_mtime_ns)) = restored {
        let _ = fs::set_permissions(dir_path, Permissions::from_mode(orig_mode));
        let _ = layerfs_os::process::set_mtime_nofollow(dir_path, orig_mtime_s, orig_mtime_ns);
        if let Ok(post) = fs::symlink_metadata(dir_path) {
            out.push((
                dir_rel.to_vec(),
                ManifestEntry::from_meta(0, EntryKind::Dir, &post, None),
            ));
        }
    }
    Ok(())
}

type SavedMeta = (u32, i64, u32);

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

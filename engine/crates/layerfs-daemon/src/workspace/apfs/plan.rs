//! Direct-from-APFSX Commit planning: diffs the live APFSX mount against its
//! `Manifest`, allocates authoritative serials for new inodes, and builds the
//! minimal `DirectoryUpdate` + `InodeTask` plan.
use super::{
    manifest::{EntryKind, Manifest, ManifestEntry},
    scan::{matches_manifest, scan_incremental, scan_live, IncrementalDelta, LiveScan},
};
use crate::store::BoundWorkspace;
use layerfs_content::filesystem::{DirectoryUpdate, PathName};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    ffi::OsStr,
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
};

/// Files up to this size are read in one buffer for batched `file_roots` lookup.
pub(super) const SMALL_FILE_MAX: u64 = 256 * 1024;

pub(crate) enum DirectPlan {
    Unchanged,
    Changed(Box<ChangePlan>),
}

pub(crate) struct ChangePlan {
    pub(crate) next_manifest: Manifest,
    pub(crate) directories: Vec<DirectoryUpdate>,
    pub(crate) new_inodes: Vec<u64>,
    pub(crate) tasks: Vec<InodeTask>,
    pub(crate) temp_dirs: Vec<Vec<u8>>,
}

pub(crate) enum InodeTask {
    NewDir {
        serial: u64,
        mode: u32,
        mtime_sec: i64,
        mtime_nsec: u32,
    },
    ExistingDir {
        serial: u64,
        mode: u32,
        mtime_sec: i64,
        mtime_nsec: u32,
    },
    NewSymlink {
        serial: u64,
        target: Vec<u8>,
        mtime_sec: i64,
        mtime_nsec: u32,
    },
    NewFile {
        serial: u64,
        rel: Vec<u8>,
        mode: u32,
        size: u64,
        mtime_sec: i64,
        mtime_nsec: u32,
        predecessor_serial: Option<u64>,
    },
    ModifiedFile {
        serial: u64,
        rel: Vec<u8>,
        mode: u32,
        size: u64,
        mtime_sec: i64,
        mtime_nsec: u32,
        mode_only: bool,
    },
}

impl InodeTask {
    fn serial(&self) -> u64 {
        match *self {
            Self::NewDir { serial, .. }
            | Self::ExistingDir { serial, .. }
            | Self::NewSymlink { serial, .. }
            | Self::NewFile { serial, .. }
            | Self::ModifiedFile { serial, .. } => serial,
        }
    }
}

/// Scans `work_dir` against `manifest` (using `searchfs(2)` incremental scan
/// when `search_since` is available) and plans the minimal direct
/// `FilesystemInput` update.
pub(crate) fn plan_direct_commit(
    work_dir: &Path,
    manifest: &Manifest,
    search_since: Option<(i64, u32)>,
    workspace: &BoundWorkspace,
) -> Result<DirectPlan, String> {
    let ignore_fseventsd = !manifest.entries.contains_key(b".fseventsd".as_slice());
    if let Some(since) = search_since {
        if let Some(delta) = scan_incremental(work_dir, manifest, since, ignore_fseventsd)? {
            return plan_from_delta(delta, manifest, workspace);
        }
    }
    let live = scan_live(work_dir, ignore_fseventsd)?;
    if matches_manifest(&live, manifest) {
        return Ok(DirectPlan::Unchanged);
    }
    build_plan(live, manifest, workspace)
}

fn plan_from_delta(
    delta: IncrementalDelta,
    manifest: &Manifest,
    workspace: &BoundWorkspace,
) -> Result<DirectPlan, String> {
    if delta.root_mode == manifest.root_mode && delta.changed.is_empty() {
        return Ok(DirectPlan::Unchanged);
    }

    // If any removed file's `apfs_ino` reappeared at a different path (rename),
    // apply delta to a `LiveScan` and run full `build_plan` to preserve serial reuse.
    let removed_inos: HashSet<u64> = delta
        .changed
        .iter()
        .filter_map(|(rel, live)| {
            live.is_none()
                .then(|| manifest.entries.get(rel).map(|e| e.apfs_ino))
                .flatten()
        })
        .collect();
    if !removed_inos.is_empty() {
        let has_move = delta.changed.iter().any(|(rel, live)| {
            let Some(cur) = live else { return false };
            cur.kind == EntryKind::File
                && removed_inos.contains(&cur.apfs_ino)
                && manifest
                    .entries
                    .get(rel)
                    .is_none_or(|old| old.apfs_ino != cur.apfs_ino)
        });
        if has_move {
            let mut entries = manifest.entries.clone();
            for (rel, live_opt) in delta.changed {
                match live_opt {
                    Some(e) => {
                        entries.insert(rel, e);
                    }
                    None => {
                        entries.remove(&rel);
                    }
                }
            }
            return build_plan(
                LiveScan {
                    root_mode: delta.root_mode,
                    root_mtime_sec: delta.root_mtime_sec,
                    root_mtime_nsec: delta.root_mtime_nsec,
                    entries,
                },
                manifest,
                workspace,
            );
        }
    }

    // Fast O(changed) plan: no directory creation/removal and no cross-path rename.
    let mut need_serials = 0usize;
    for (rel, live_opt) in &delta.changed {
        let Some(cur) = live_opt else { continue };
        match cur.kind {
            EntryKind::Dir => {}
            EntryKind::File => {
                let same = manifest
                    .entries
                    .get(rel)
                    .is_some_and(|old| old.kind == EntryKind::File && old.apfs_ino == cur.apfs_ino);
                if !same {
                    need_serials += 1;
                }
            }
            EntryKind::Symlink => {
                let same = manifest.entries.get(rel).is_some_and(|old| {
                    old.kind == EntryKind::Symlink
                        && old.apfs_ino == cur.apfs_ino
                        && old.link_target == cur.link_target
                });
                if !same {
                    need_serials += 1;
                }
            }
        }
    }

    let mut alloc = SerialPool::reserve(workspace, need_serials)?;
    let mut new_inodes = Vec::with_capacity(need_serials);
    let mut dir_changes: BTreeMap<u64, BTreeMap<PathName, Option<u64>>> = BTreeMap::new();
    let mut tasks: Vec<InodeTask> = Vec::new();
    let mut need_readable_dirs: HashSet<Vec<u8>> = HashSet::new();
    let mut next_entries = manifest.entries.clone();

    if delta.root_mode != manifest.root_mode {
        tasks.push(InodeTask::ExistingDir {
            serial: manifest.root_serial,
            mode: delta.root_mode & 0o1777,
            mtime_sec: delta.root_mtime_sec,
            mtime_nsec: delta.root_mtime_nsec,
        });
    }

    let parent_serial_of = |rel: &[u8]| -> Result<u64, String> {
        let (parent_rel, _) = split_parent(rel);
        if parent_rel.is_empty() {
            Ok(manifest.root_serial)
        } else {
            manifest
                .entries
                .get(parent_rel)
                .filter(|e| e.kind == EntryKind::Dir)
                .map(|e| e.serial)
                .ok_or_else(|| "missing parent dir serial in manifest".to_owned())
        }
    };

    for (rel, live_opt) in delta.changed {
        let (_, leaf) = split_parent(&rel);
        let parent_serial = parent_serial_of(&rel)?;
        let old = manifest.entries.get(&rel);
        match live_opt {
            None => {
                if old.is_some() {
                    next_entries.remove(&rel);
                    dir_changes
                        .entry(parent_serial)
                        .or_default()
                        .insert(path_name(leaf)?, None);
                }
            }
            Some(mut cur) => match cur.kind {
                EntryKind::Dir => {
                    if let Some(old_dir) = old {
                        cur.serial = old_dir.serial;
                        if old_dir.mode != cur.mode {
                            tasks.push(InodeTask::ExistingDir {
                                serial: old_dir.serial,
                                mode: cur.mode & 0o1777,
                                mtime_sec: cur.mtime_sec,
                                mtime_nsec: cur.mtime_nsec,
                            });
                        }
                        next_entries.insert(rel, cur);
                    }
                }
                EntryKind::Symlink => {
                    let reused = old.filter(|o| {
                        o.kind == EntryKind::Symlink
                            && o.apfs_ino == cur.apfs_ino
                            && o.link_target == cur.link_target
                    });
                    if let Some(old_sym) = reused {
                        cur.serial = old_sym.serial;
                        next_entries.insert(rel, cur);
                    } else {
                        let s = alloc.next()?;
                        new_inodes.push(s);
                        cur.serial = s;
                        dir_changes
                            .entry(parent_serial)
                            .or_default()
                            .insert(path_name(leaf)?, Some(s));
                        tasks.push(InodeTask::NewSymlink {
                            serial: s,
                            target: cur.link_target.clone().unwrap_or_default(),
                            mtime_sec: cur.mtime_sec,
                            mtime_nsec: cur.mtime_nsec,
                        });
                        next_entries.insert(rel, cur);
                    }
                }
                EntryKind::File => {
                    let reused =
                        old.filter(|o| o.kind == EntryKind::File && o.apfs_ino == cur.apfs_ino);
                    if let Some(prev) = reused {
                        cur.serial = prev.serial;
                        if !prev.matches_live(&cur) {
                            let mode_only = cur.size > SMALL_FILE_MAX
                                && cur.size == prev.size
                                && cur.mtime_sec == prev.mtime_sec
                                && cur.mtime_nsec == prev.mtime_nsec
                                && cur.mode != prev.mode;
                            if !mode_only {
                                collect_ancestors(&rel, &mut need_readable_dirs);
                            }
                            tasks.push(InodeTask::ModifiedFile {
                                serial: prev.serial,
                                rel: rel.clone(),
                                mode: cur.mode & 0o777,
                                size: cur.size,
                                mtime_sec: cur.mtime_sec,
                                mtime_nsec: cur.mtime_nsec,
                                mode_only,
                            });
                        }
                        next_entries.insert(rel, cur);
                    } else {
                        let s = alloc.next()?;
                        new_inodes.push(s);
                        cur.serial = s;
                        let predecessor_serial =
                            old.filter(|o| o.kind == EntryKind::File).map(|o| o.serial);
                        collect_ancestors(&rel, &mut need_readable_dirs);
                        dir_changes
                            .entry(parent_serial)
                            .or_default()
                            .insert(path_name(leaf)?, Some(s));
                        tasks.push(InodeTask::NewFile {
                            serial: s,
                            rel: rel.clone(),
                            mode: cur.mode & 0o777,
                            size: cur.size,
                            mtime_sec: cur.mtime_sec,
                            mtime_nsec: cur.mtime_nsec,
                            predecessor_serial,
                        });
                        next_entries.insert(rel, cur);
                    }
                }
            },
        }
    }

    if dir_changes.is_empty() && tasks.is_empty() && new_inodes.is_empty() {
        return Ok(DirectPlan::Unchanged);
    }
    new_inodes.sort_unstable();
    tasks.sort_by_key(InodeTask::serial);
    let directories: Vec<DirectoryUpdate> = dir_changes
        .into_iter()
        .map(|(parent, map)| DirectoryUpdate {
            parent,
            changes: map.into_iter().collect(),
        })
        .collect();
    let mut temp_dirs: Vec<Vec<u8>> = need_readable_dirs.into_iter().collect();
    temp_dirs.sort_by_key(|p| depth(p));

    Ok(DirectPlan::Changed(Box::new(ChangePlan {
        next_manifest: Manifest {
            root_serial: manifest.root_serial,
            root_mode: delta.root_mode,
            root_mtime_sec: delta.root_mtime_sec,
            root_mtime_nsec: delta.root_mtime_nsec,
            entries: next_entries,
        },
        directories,
        new_inodes,
        tasks,
        temp_dirs,
    })))
}

fn build_plan(
    live: LiveScan,
    manifest: &Manifest,
    workspace: &BoundWorkspace,
) -> Result<DirectPlan, String> {
    let mut removed_dirs: HashSet<Vec<u8>> = HashSet::new();
    for (rel, old) in &manifest.entries {
        if old.kind == EntryKind::Dir {
            let replaced = match live.entries.get(rel) {
                None => true,
                Some(cur) => cur.kind != EntryKind::Dir || cur.apfs_ino != old.apfs_ino,
            };
            if replaced {
                removed_dirs.insert(rel.clone());
            }
        }
    }

    let mut reusable_file_ino: HashMap<u64, (u64, ManifestEntry)> = HashMap::new();
    for (rel, old) in &manifest.entries {
        if old.kind == EntryKind::File && !ancestor_in(rel, &removed_dirs) {
            reusable_file_ino
                .entry(old.apfs_ino)
                .or_insert_with(|| (old.serial, old.clone()));
        }
    }

    let mut new_dir_rels: Vec<Vec<u8>> = Vec::new();
    let mut new_sym_rels: Vec<Vec<u8>> = Vec::new();
    let mut new_file_inos: BTreeSet<u64> = BTreeSet::new();
    let mut surviving_dir_serial: HashMap<Vec<u8>, u64> = HashMap::new();
    let mut surviving_sym_serial: HashMap<Vec<u8>, u64> = HashMap::new();

    for (rel, cur) in &live.entries {
        let under_removed = ancestor_in(rel, &removed_dirs);
        match cur.kind {
            EntryKind::Dir => {
                if !under_removed {
                    if let Some(old) = manifest.entries.get(rel) {
                        if old.kind == EntryKind::Dir && old.apfs_ino == cur.apfs_ino {
                            surviving_dir_serial.insert(rel.clone(), old.serial);
                            continue;
                        }
                    }
                }
                new_dir_rels.push(rel.clone());
            }
            EntryKind::Symlink => {
                if !under_removed {
                    if let Some(old) = manifest.entries.get(rel) {
                        if old.kind == EntryKind::Symlink
                            && old.apfs_ino == cur.apfs_ino
                            && old.link_target == cur.link_target
                        {
                            surviving_sym_serial.insert(rel.clone(), old.serial);
                            continue;
                        }
                    }
                }
                new_sym_rels.push(rel.clone());
            }
            EntryKind::File => {
                if !reusable_file_ino.contains_key(&cur.apfs_ino) {
                    new_file_inos.insert(cur.apfs_ino);
                }
            }
        }
    }

    let needed = new_dir_rels.len() + new_sym_rels.len() + new_file_inos.len();
    let mut alloc = SerialPool::reserve(workspace, needed)?;

    let mut new_inodes: Vec<u64> = Vec::with_capacity(needed);
    let mut dir_serials: HashMap<Vec<u8>, u64> = surviving_dir_serial;
    let mut new_dir_set: HashSet<u64> = HashSet::new();
    for rel in &new_dir_rels {
        let s = alloc.next()?;
        new_inodes.push(s);
        dir_serials.insert(rel.clone(), s);
        new_dir_set.insert(s);
    }

    let mut sym_serials: HashMap<Vec<u8>, u64> = surviving_sym_serial;
    for rel in &new_sym_rels {
        let s = alloc.next()?;
        new_inodes.push(s);
        sym_serials.insert(rel.clone(), s);
    }

    let mut new_file_serial_by_ino: HashMap<u64, u64> = HashMap::with_capacity(new_file_inos.len());
    for ino in new_file_inos {
        let s = alloc.next()?;
        new_inodes.push(s);
        new_file_serial_by_ino.insert(ino, s);
    }
    new_inodes.sort_unstable();

    let mut next_entries: BTreeMap<Vec<u8>, ManifestEntry> = BTreeMap::new();
    for (rel, cur) in &live.entries {
        let serial = match cur.kind {
            EntryKind::Dir => dir_serials[rel],
            EntryKind::Symlink => sym_serials[rel],
            EntryKind::File => reusable_file_ino
                .get(&cur.apfs_ino)
                .map(|(s, _)| *s)
                .unwrap_or_else(|| new_file_serial_by_ino[&cur.apfs_ino]),
        };
        let mut entry = cur.clone();
        entry.serial = serial;
        next_entries.insert(rel.clone(), entry);
    }

    let mut dir_changes: BTreeMap<u64, BTreeMap<PathName, Option<u64>>> = BTreeMap::new();
    for &s in &new_dir_set {
        dir_changes.entry(s).or_default();
    }

    for (rel, old) in &manifest.entries {
        if ancestor_in(rel, &removed_dirs) {
            continue;
        }
        let (parent_rel, leaf) = split_parent(rel);
        let parent_serial = if parent_rel.is_empty() {
            manifest.root_serial
        } else {
            match dir_serials.get(parent_rel) {
                Some(&s) if !new_dir_set.contains(&s) => s,
                _ => continue,
            }
        };
        match next_entries.get(rel) {
            None => {
                dir_changes
                    .entry(parent_serial)
                    .or_default()
                    .insert(path_name(leaf)?, None);
            }
            Some(next) if next.serial != old.serial => {
                dir_changes
                    .entry(parent_serial)
                    .or_default()
                    .insert(path_name(leaf)?, Some(next.serial));
            }
            _ => {}
        }
    }

    for (rel, next) in &next_entries {
        let (parent_rel, leaf) = split_parent(rel);
        let parent_serial = if parent_rel.is_empty() {
            manifest.root_serial
        } else {
            dir_serials[parent_rel]
        };
        let is_new_parent = new_dir_set.contains(&parent_serial);
        let changed_binding = is_new_parent
            || match manifest.entries.get(rel) {
                None => true,
                Some(old) => old.serial != next.serial,
            };
        if changed_binding {
            dir_changes
                .entry(parent_serial)
                .or_default()
                .insert(path_name(leaf)?, Some(next.serial));
        }
    }

    let directories: Vec<DirectoryUpdate> = dir_changes
        .into_iter()
        .map(|(parent, map)| DirectoryUpdate {
            parent,
            changes: map.into_iter().collect(),
        })
        .collect();

    let mut tasks: Vec<InodeTask> = Vec::new();
    if live.root_mode != manifest.root_mode {
        tasks.push(InodeTask::ExistingDir {
            serial: manifest.root_serial,
            mode: live.root_mode & 0o1777,
            mtime_sec: live.root_mtime_sec,
            mtime_nsec: live.root_mtime_nsec,
        });
    }

    let mut seen_file_serials: HashSet<u64> = HashSet::new();
    let mut need_readable_dirs: HashSet<Vec<u8>> = HashSet::new();

    for (rel, next) in &next_entries {
        match next.kind {
            EntryKind::Dir => {
                if new_dir_set.contains(&next.serial) {
                    tasks.push(InodeTask::NewDir {
                        serial: next.serial,
                        mode: next.mode & 0o1777,
                        mtime_sec: next.mtime_sec,
                        mtime_nsec: next.mtime_nsec,
                    });
                } else if let Some(old) = manifest.entries.get(rel) {
                    if old.mode != next.mode {
                        tasks.push(InodeTask::ExistingDir {
                            serial: next.serial,
                            mode: next.mode & 0o1777,
                            mtime_sec: next.mtime_sec,
                            mtime_nsec: next.mtime_nsec,
                        });
                    }
                }
            }
            EntryKind::Symlink => {
                if new_inodes.binary_search(&next.serial).is_ok() {
                    tasks.push(InodeTask::NewSymlink {
                        serial: next.serial,
                        target: next.link_target.clone().unwrap_or_default(),
                        mtime_sec: next.mtime_sec,
                        mtime_nsec: next.mtime_nsec,
                    });
                }
            }
            EntryKind::File => {
                if !seen_file_serials.insert(next.serial) {
                    continue;
                }
                if new_inodes.binary_search(&next.serial).is_ok() {
                    let predecessor_serial = manifest
                        .entries
                        .get(rel)
                        .filter(|old| old.kind == EntryKind::File)
                        .map(|old| old.serial);
                    collect_ancestors(rel, &mut need_readable_dirs);
                    tasks.push(InodeTask::NewFile {
                        serial: next.serial,
                        rel: rel.clone(),
                        mode: next.mode & 0o777,
                        size: next.size,
                        mtime_sec: next.mtime_sec,
                        mtime_nsec: next.mtime_nsec,
                        predecessor_serial,
                    });
                } else if let Some((_, prev)) = reusable_file_ino.get(&next.apfs_ino) {
                    if prev.matches_live(next) {
                        continue;
                    }
                    let mode_only = next.size > SMALL_FILE_MAX
                        && next.size == prev.size
                        && next.mtime_sec == prev.mtime_sec
                        && next.mtime_nsec == prev.mtime_nsec
                        && next.mode != prev.mode;
                    if !mode_only {
                        collect_ancestors(rel, &mut need_readable_dirs);
                    }
                    tasks.push(InodeTask::ModifiedFile {
                        serial: next.serial,
                        rel: rel.clone(),
                        mode: next.mode & 0o777,
                        size: next.size,
                        mtime_sec: next.mtime_sec,
                        mtime_nsec: next.mtime_nsec,
                        mode_only,
                    });
                }
            }
        }
    }

    if directories.is_empty() && tasks.is_empty() && new_inodes.is_empty() {
        return Ok(DirectPlan::Unchanged);
    }

    tasks.sort_by_key(InodeTask::serial);
    let mut temp_dirs: Vec<Vec<u8>> = need_readable_dirs.into_iter().collect();
    temp_dirs.sort_by_key(|p| depth(p));

    let next_manifest = Manifest {
        root_serial: manifest.root_serial,
        root_mode: live.root_mode,
        root_mtime_sec: live.root_mtime_sec,
        root_mtime_nsec: live.root_mtime_nsec,
        entries: next_entries,
    };

    Ok(DirectPlan::Changed(Box::new(ChangePlan {
        next_manifest,
        directories,
        new_inodes,
        tasks,
        temp_dirs,
    })))
}

struct SerialPool {
    next: u64,
    end: u64,
}

impl SerialPool {
    fn reserve(workspace: &BoundWorkspace, needed: usize) -> Result<Self, String> {
        if needed == 0 {
            return Ok(Self { next: 0, end: 0 });
        }
        let op = workspace
            .operation()
            .map_err(|e| format!("apfs commit serial op: {e}"))?;
        let ask = u64::try_from(needed).map_err(|_| "serial count overflow".to_owned())?;
        let (start, count) = op
            .ports()
            .reserve_pooled(ask)
            .map_err(|e| format!("reserve serials ({ask}): {e}"))?;
        if count < ask {
            return Err(format!("short serial reservation: got {count}, need {ask}"));
        }
        Ok(Self {
            next: start,
            end: start + count,
        })
    }

    fn next(&mut self) -> Result<u64, String> {
        if self.next >= self.end {
            return Err("serial pool exhausted".to_owned());
        }
        let s = self.next;
        self.next += 1;
        Ok(s)
    }
}

fn ancestor_in(rel: &[u8], dirs: &HashSet<Vec<u8>>) -> bool {
    if dirs.is_empty() {
        return false;
    }
    let mut prefix = rel;
    while let Some(pos) = prefix.iter().rposition(|b| *b == b'/') {
        prefix = &prefix[..pos];
        if dirs.contains(prefix) {
            return true;
        }
    }
    false
}

fn collect_ancestors(rel: &[u8], out: &mut HashSet<Vec<u8>>) {
    let mut prefix = rel;
    while let Some(pos) = prefix.iter().rposition(|b| *b == b'/') {
        prefix = &prefix[..pos];
        if !out.insert(prefix.to_vec()) {
            break;
        }
    }
}

fn split_parent(rel: &[u8]) -> (&[u8], &[u8]) {
    match rel.iter().rposition(|b| *b == b'/') {
        Some(pos) => (&rel[..pos], &rel[pos + 1..]),
        None => (&[], rel),
    }
}

fn depth(rel: &[u8]) -> usize {
    rel.iter().filter(|b| **b == b'/').count()
}

fn path_name(bytes: &[u8]) -> Result<PathName, String> {
    let text =
        std::str::from_utf8(bytes).map_err(|_| format!("non-utf8 path component {:?}", bytes))?;
    PathName::new(text).map_err(|e| format!("invalid name {text:?}: {e}"))
}

pub(crate) fn join_os_path(root: &Path, rel: &[u8]) -> PathBuf {
    let mut p = root.to_path_buf();
    for part in rel.split(|b| *b == b'/') {
        p.push(OsStr::from_bytes(part));
    }
    p
}

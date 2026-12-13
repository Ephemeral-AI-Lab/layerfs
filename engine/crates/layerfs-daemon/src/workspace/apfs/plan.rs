//! Direct-from-APFSX Commit planning: diffs the live APFSX mount against its
//! `Manifest`, allocates authoritative serials for new inodes, and builds the
//! minimal `DirectoryUpdate` + `InodeTask` plan.
use super::{
    manifest::{EntryKind, Manifest, ManifestEntry},
    oracle::LazyScanOracle,
    scan::{
        matches_manifest, scan_diff_with_oracle, scan_live_with_oracle, LiveScan, ScanDiffOutcome,
    },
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

pub enum DirectPlan {
    Unchanged,
    Changed(Box<ChangePlan>),
}

pub(crate) struct ManifestDelta {
    pub root_mode: u32,
    pub root_mtime_sec: i64,
    pub root_mtime_nsec: u32,
    pub upserted: Vec<(Vec<u8>, ManifestEntry)>,
}

impl ManifestDelta {
    pub(crate) fn apply_to(self, manifest: &mut Manifest) {
        manifest.root_mode = self.root_mode;
        manifest.root_mtime_sec = self.root_mtime_sec;
        manifest.root_mtime_nsec = self.root_mtime_nsec;
        for (rel, entry) in self.upserted {
            manifest.entries.insert(rel, entry);
        }
    }
}

pub struct ChangePlan {
    pub next_manifest: Manifest,
    pub(crate) manifest_delta: Option<ManifestDelta>,
    pub directories: Vec<DirectoryUpdate>,
    pub new_inodes: Vec<u64>,
    pub tasks: Vec<InodeTask>,
    pub temp_dirs: Vec<Vec<u8>>,
    pub toggled_files: Vec<Vec<u8>>,
}

pub enum InodeTask {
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

/// Scans `work_dir` via live `getattrlistbulk(2)` against `manifest` and
/// plans the minimal direct `FilesystemInput` update with full `next_manifest`.
pub fn plan_direct_commit(
    work_dir: &Path,
    manifest: &Manifest,
    workspace: &BoundWorkspace,
) -> Result<DirectPlan, String> {
    let plan = plan_direct_commit_fast(work_dir, manifest, None, workspace)?;
    match plan {
        DirectPlan::Unchanged => Ok(DirectPlan::Unchanged),
        DirectPlan::Changed(mut cp) => {
            if let Some(delta) = cp.manifest_delta.take() {
                let mut next = manifest.clone();
                delta.apply_to(&mut next);
                cp.next_manifest = next;
            }
            Ok(DirectPlan::Changed(cp))
        }
    }
}

/// Streaming zero-allocation fast path used by `ApfsExport`: uses [`scan_diff`]
/// to avoid building a full `LiveScan` or cloning `Manifest` when no entries
/// were removed or directories replaced.
pub(crate) fn plan_direct_commit_fast(
    work_dir: &Path,
    manifest: &Manifest,
    oracle: Option<&LazyScanOracle>,
    workspace: &BoundWorkspace,
) -> Result<DirectPlan, String> {
    match scan_diff_with_oracle(work_dir, manifest, oracle)? {
        ScanDiffOutcome::Clean => Ok(DirectPlan::Unchanged),
        ScanDiffOutcome::Delta {
            root_mode,
            root_mtime_sec,
            root_mtime_nsec,
            upserted,
        } => {
            if let Some(plan) = build_delta_plan(
                root_mode,
                root_mtime_sec,
                root_mtime_nsec,
                upserted,
                manifest,
                workspace,
            )? {
                return Ok(plan);
            }
            let live = scan_live_with_oracle(work_dir, Some(manifest), oracle)?;
            if matches_manifest(&live, manifest) {
                return Ok(DirectPlan::Unchanged);
            }
            build_plan(live, manifest, workspace)
        }
        ScanDiffOutcome::HasRemovals => {
            let live = scan_live_with_oracle(work_dir, Some(manifest), oracle)?;
            if matches_manifest(&live, manifest) {
                return Ok(DirectPlan::Unchanged);
            }
            build_plan(live, manifest, workspace)
        }
    }
}

fn build_delta_plan(
    root_mode: u32,
    root_mtime_sec: i64,
    root_mtime_nsec: u32,
    mut upserted: Vec<(Vec<u8>, ManifestEntry)>,
    manifest: &Manifest,
    workspace: &BoundWorkspace,
) -> Result<Option<DirectPlan>, String> {
    let has_replaced_dir = upserted.iter().any(|(rel, cur)| {
        manifest.entries.get(rel).is_some_and(|old| {
            old.kind == EntryKind::Dir
                && (cur.kind != EntryKind::Dir || cur.apfs_ino != old.apfs_ino)
        })
    });
    if has_replaced_dir {
        return Ok(None);
    }

    upserted.sort_unstable_by(|a, b| a.0.cmp(&b.0));

    let mut reusable_file_ino: HashMap<u64, (u64, ManifestEntry)> = HashMap::new();
    let mut unknown_file_inos: HashSet<u64> = HashSet::new();
    for (rel, cur) in &upserted {
        if cur.kind != EntryKind::File {
            continue;
        }
        if let Some(old) = manifest.entries.get(rel) {
            if old.kind == EntryKind::File && old.apfs_ino == cur.apfs_ino {
                reusable_file_ino
                    .entry(old.apfs_ino)
                    .or_insert_with(|| (old.serial, old.clone()));
                continue;
            }
        }
        unknown_file_inos.insert(cur.apfs_ino);
    }
    if !unknown_file_inos.is_empty() {
        for old in manifest.entries.values() {
            if old.kind == EntryKind::File && unknown_file_inos.contains(&old.apfs_ino) {
                reusable_file_ino
                    .entry(old.apfs_ino)
                    .or_insert_with(|| (old.serial, old.clone()));
            }
        }
    }

    let mut new_dir_rels: Vec<Vec<u8>> = Vec::new();
    let mut new_sym_rels: Vec<Vec<u8>> = Vec::new();
    let mut new_file_inos: BTreeSet<u64> = BTreeSet::new();
    let mut surviving_dir_serial: HashMap<Vec<u8>, u64> = HashMap::new();
    let mut surviving_sym_serial: HashMap<Vec<u8>, u64> = HashMap::new();

    for (rel, cur) in &upserted {
        match cur.kind {
            EntryKind::Dir => {
                if let Some(old) = manifest.entries.get(rel) {
                    if old.kind == EntryKind::Dir && old.apfs_ino == cur.apfs_ino {
                        surviving_dir_serial.insert(rel.clone(), old.serial);
                        continue;
                    }
                }
                new_dir_rels.push(rel.clone());
            }
            EntryKind::Symlink => {
                if let Some(old) = manifest.entries.get(rel) {
                    if old.kind == EntryKind::Symlink
                        && old.apfs_ino == cur.apfs_ino
                        && old.link_target == cur.link_target
                    {
                        surviving_sym_serial.insert(rel.clone(), old.serial);
                        continue;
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

    // Verify every upserted entry's parent resolves to root, a new dir, or an
    // existing manifest dir before reserving serials.
    let new_dir_rel_set: HashSet<&[u8]> = new_dir_rels.iter().map(|r| r.as_slice()).collect();
    for (rel, _) in &upserted {
        let (parent_rel, _) = split_parent(rel);
        if parent_rel.is_empty() || new_dir_rel_set.contains(parent_rel) {
            continue;
        }
        let ok = manifest
            .entries
            .get(parent_rel)
            .is_some_and(|e| e.kind == EntryKind::Dir);
        if !ok {
            return Ok(None);
        }
    }

    let needed = new_dir_rels.len() + new_sym_rels.len() + new_file_inos.len();
    let mut alloc = SerialPool::reserve(workspace, needed)?;

    let mut new_inodes: Vec<u64> = Vec::with_capacity(needed);
    let mut dir_serials: HashMap<Vec<u8>, u64> = surviving_dir_serial;
    let mut new_dir_set: HashSet<u64> = HashSet::with_capacity(new_dir_rels.len());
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

    let mut next_upserted: Vec<(Vec<u8>, ManifestEntry)> = Vec::with_capacity(upserted.len());
    for (rel, mut cur) in upserted {
        let serial = match cur.kind {
            EntryKind::Dir => dir_serials[&rel],
            EntryKind::Symlink => sym_serials[&rel],
            EntryKind::File => reusable_file_ino
                .get(&cur.apfs_ino)
                .map(|(s, _)| *s)
                .unwrap_or_else(|| new_file_serial_by_ino[&cur.apfs_ino]),
        };
        cur.serial = serial;
        next_upserted.push((rel, cur));
    }

    let mut dir_changes: BTreeMap<u64, BTreeMap<PathName, Option<u64>>> = BTreeMap::new();
    for &s in &new_dir_set {
        dir_changes.entry(s).or_default();
    }

    for (rel, next) in &next_upserted {
        let (parent_rel, leaf) = split_parent(rel);
        let parent_serial = if parent_rel.is_empty() {
            manifest.root_serial
        } else if let Some(&s) = dir_serials.get(parent_rel) {
            s
        } else {
            manifest.entries[parent_rel].serial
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
    if root_mode != manifest.root_mode {
        tasks.push(InodeTask::ExistingDir {
            serial: manifest.root_serial,
            mode: root_mode & 0o1777,
            mtime_sec: root_mtime_sec,
            mtime_nsec: root_mtime_nsec,
        });
    }

    let mut seen_file_serials: HashSet<u64> = HashSet::new();
    let mut need_readable_dirs: HashSet<Vec<u8>> = HashSet::new();
    let mut toggled_files: Vec<Vec<u8>> = Vec::new();

    for (rel, next) in &next_upserted {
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
                    if next.mode & 0o400 == 0 {
                        toggled_files.push(rel.clone());
                    }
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
                        if next.mode & 0o400 == 0 {
                            toggled_files.push(rel.clone());
                        }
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
        return Ok(Some(DirectPlan::Unchanged));
    }

    tasks.sort_by_key(InodeTask::serial);
    let mut temp_dirs: Vec<Vec<u8>> = need_readable_dirs.into_iter().collect();
    temp_dirs.sort_by_key(|p| depth(p));

    let placeholder = Manifest {
        root_serial: manifest.root_serial,
        root_mode,
        root_mtime_sec,
        root_mtime_nsec,
        entries: BTreeMap::new(),
    };
    Ok(Some(DirectPlan::Changed(Box::new(ChangePlan {
        next_manifest: placeholder,
        manifest_delta: Some(ManifestDelta {
            root_mode,
            root_mtime_sec,
            root_mtime_nsec,
            upserted: next_upserted,
        }),
        directories,
        new_inodes,
        tasks,
        temp_dirs,
        toggled_files,
    }))))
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
    let mut toggled_files: Vec<Vec<u8>> = Vec::new();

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
                    if next.mode & 0o400 == 0 {
                        toggled_files.push(rel.clone());
                    }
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
                        if next.mode & 0o400 == 0 {
                            toggled_files.push(rel.clone());
                        }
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
        manifest_delta: None,
        directories,
        new_inodes,
        tasks,
        temp_dirs,
        toggled_files,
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

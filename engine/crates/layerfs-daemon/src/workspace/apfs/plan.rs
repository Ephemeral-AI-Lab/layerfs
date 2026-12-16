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

/// Streaming zero-allocation fast path used by `ApfsExport`.
pub(crate) fn plan_direct_commit_fast(
    work_dir: &Path,
    manifest: &Manifest,
    oracle: Option<&LazyScanOracle>,
    workspace: &BoundWorkspace,
) -> Result<DirectPlan, String> {
    match scan_diff_with_oracle(work_dir, manifest, oracle)? {
        ScanDiffOutcome::Clean => return Ok(DirectPlan::Unchanged),
        ScanDiffOutcome::Delta {
            root_mode,
            root_mtime_sec,
            root_mtime_nsec,
            upserted,
        } => {
            if let Some(plan) = build_delta_plan(
                (root_mode, root_mtime_sec, root_mtime_nsec),
                upserted,
                manifest,
                workspace,
            )? {
                return Ok(plan);
            }
        }
        ScanDiffOutcome::HasRemovals => {}
    }
    let live = scan_live_with_oracle(work_dir, Some(manifest), oracle)?;
    if matches_manifest(&live, manifest) {
        return Ok(DirectPlan::Unchanged);
    }
    build_full_plan(live, manifest, workspace)
}

struct SerialAssignment {
    new_inodes: Vec<u64>,
    dir_serials: HashMap<Vec<u8>, u64>,
    new_dir_set: HashSet<u64>,
    sym_serials: HashMap<Vec<u8>, u64>,
    new_file_serial_by_ino: HashMap<u64, u64>,
}

impl SerialAssignment {
    fn serial_for(
        &self,
        rel: &[u8],
        cur: &ManifestEntry,
        reusable_file_ino: &HashMap<u64, (u64, ManifestEntry)>,
    ) -> u64 {
        match cur.kind {
            EntryKind::Dir => self.dir_serials[rel],
            EntryKind::Symlink => self.sym_serials[rel],
            EntryKind::File => reusable_file_ino
                .get(&cur.apfs_ino)
                .map(|(s, _)| *s)
                .unwrap_or_else(|| self.new_file_serial_by_ino[&cur.apfs_ino]),
        }
    }
}

fn assign_serials<'a>(
    items: impl Iterator<Item = (&'a Vec<u8>, &'a ManifestEntry)>,
    removed_dirs: &HashSet<Vec<u8>>,
    reusable_file_ino: &HashMap<u64, (u64, ManifestEntry)>,
    manifest: &Manifest,
    validate_delta_parents: bool,
    workspace: &BoundWorkspace,
) -> Result<Option<SerialAssignment>, String> {
    let mut new_dir_rels: Vec<Vec<u8>> = Vec::new();
    let mut new_sym_rels: Vec<Vec<u8>> = Vec::new();
    let mut new_file_inos: BTreeSet<u64> = BTreeSet::new();
    let mut dir_serials: HashMap<Vec<u8>, u64> = HashMap::new();
    let mut sym_serials: HashMap<Vec<u8>, u64> = HashMap::new();
    let mut rels_for_parent_check: Vec<&[u8]> = Vec::new();

    for (rel, cur) in items {
        if validate_delta_parents {
            rels_for_parent_check.push(rel.as_slice());
        }
        let under_removed = ancestor_in(rel, removed_dirs);
        match cur.kind {
            EntryKind::Dir => {
                if !under_removed
                    && manifest
                        .entries
                        .get(rel)
                        .is_some_and(|o| o.kind == EntryKind::Dir && o.apfs_ino == cur.apfs_ino)
                {
                    dir_serials.insert(rel.clone(), manifest.entries[rel].serial);
                } else {
                    new_dir_rels.push(rel.clone());
                }
            }
            EntryKind::Symlink => {
                if !under_removed
                    && manifest.entries.get(rel).is_some_and(|o| {
                        o.kind == EntryKind::Symlink
                            && o.apfs_ino == cur.apfs_ino
                            && o.link_target == cur.link_target
                    })
                {
                    sym_serials.insert(rel.clone(), manifest.entries[rel].serial);
                } else {
                    new_sym_rels.push(rel.clone());
                }
            }
            EntryKind::File => {
                if !reusable_file_ino.contains_key(&cur.apfs_ino) {
                    new_file_inos.insert(cur.apfs_ino);
                }
            }
        }
    }

    if validate_delta_parents {
        let new_dir_rel_set: HashSet<&[u8]> = new_dir_rels.iter().map(Vec::as_slice).collect();
        for rel in rels_for_parent_check {
            let (parent_rel, _) = split_parent(rel);
            if parent_rel.is_empty() || new_dir_rel_set.contains(parent_rel) {
                continue;
            }
            if !manifest
                .entries
                .get(parent_rel)
                .is_some_and(|e| e.kind == EntryKind::Dir)
            {
                return Ok(None);
            }
        }
    }

    let needed = new_dir_rels.len() + new_sym_rels.len() + new_file_inos.len();
    let mut alloc = SerialPool::reserve(workspace, needed)?;
    let mut new_inodes = Vec::with_capacity(needed);
    let mut new_dir_set = HashSet::with_capacity(new_dir_rels.len());
    for rel in new_dir_rels {
        let s = alloc.next()?;
        new_inodes.push(s);
        dir_serials.insert(rel, s);
        new_dir_set.insert(s);
    }
    for rel in new_sym_rels {
        let s = alloc.next()?;
        new_inodes.push(s);
        sym_serials.insert(rel, s);
    }
    let mut new_file_serial_by_ino = HashMap::with_capacity(new_file_inos.len());
    for ino in new_file_inos {
        let s = alloc.next()?;
        new_inodes.push(s);
        new_file_serial_by_ino.insert(ino, s);
    }
    new_inodes.sort_unstable();
    Ok(Some(SerialAssignment {
        new_inodes,
        dir_serials,
        new_dir_set,
        sym_serials,
        new_file_serial_by_ino,
    }))
}

#[allow(clippy::type_complexity)]
fn assemble_updates_and_tasks<'a>(
    root_info: (u32, i64, u32),
    next_items: impl Iterator<Item = (&'a Vec<u8>, &'a ManifestEntry)> + Clone,
    dir_changes: &mut BTreeMap<u64, BTreeMap<PathName, Option<u64>>>,
    assigned: &SerialAssignment,
    reusable_file_ino: &HashMap<u64, (u64, ManifestEntry)>,
    manifest: &Manifest,
) -> Result<
    (
        Vec<DirectoryUpdate>,
        Vec<InodeTask>,
        Vec<Vec<u8>>,
        Vec<Vec<u8>>,
    ),
    String,
> {
    for &s in &assigned.new_dir_set {
        dir_changes.entry(s).or_default();
    }
    for (rel, next) in next_items.clone() {
        let (parent_rel, leaf) = split_parent(rel);
        let parent_serial = if parent_rel.is_empty() {
            manifest.root_serial
        } else if let Some(&s) = assigned.dir_serials.get(parent_rel) {
            s
        } else {
            manifest.entries[parent_rel].serial
        };
        let changed = assigned.new_dir_set.contains(&parent_serial)
            || manifest
                .entries
                .get(rel)
                .is_none_or(|old| old.serial != next.serial);
        if changed {
            dir_changes
                .entry(parent_serial)
                .or_default()
                .insert(path_name(leaf)?, Some(next.serial));
        }
    }
    let directories: Vec<DirectoryUpdate> = std::mem::take(dir_changes)
        .into_iter()
        .map(|(parent, map)| DirectoryUpdate {
            parent,
            changes: map.into_iter().collect(),
        })
        .collect();

    let mut tasks = Vec::new();
    let (root_mode, root_mtime_sec, root_mtime_nsec) = root_info;
    if root_mode != manifest.root_mode {
        tasks.push(InodeTask::ExistingDir {
            serial: manifest.root_serial,
            mode: root_mode & 0o1777,
            mtime_sec: root_mtime_sec,
            mtime_nsec: root_mtime_nsec,
        });
    }

    let mut seen_file_serials = HashSet::new();
    let mut need_readable_dirs = HashSet::new();
    let mut toggled_files = Vec::new();
    for (rel, next) in next_items {
        match next.kind {
            EntryKind::Dir => {
                if assigned.new_dir_set.contains(&next.serial) {
                    tasks.push(InodeTask::NewDir {
                        serial: next.serial,
                        mode: next.mode & 0o1777,
                        mtime_sec: next.mtime_sec,
                        mtime_nsec: next.mtime_nsec,
                    });
                } else if manifest
                    .entries
                    .get(rel)
                    .is_some_and(|old| old.mode != next.mode)
                {
                    tasks.push(InodeTask::ExistingDir {
                        serial: next.serial,
                        mode: next.mode & 0o1777,
                        mtime_sec: next.mtime_sec,
                        mtime_nsec: next.mtime_nsec,
                    });
                }
            }
            EntryKind::Symlink => {
                if assigned.new_inodes.binary_search(&next.serial).is_ok() {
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
                if assigned.new_inodes.binary_search(&next.serial).is_ok() {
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
    tasks.sort_by_key(InodeTask::serial);
    let mut temp_dirs: Vec<Vec<u8>> = need_readable_dirs.into_iter().collect();
    temp_dirs.sort_by_key(|p| depth(p));
    Ok((directories, tasks, temp_dirs, toggled_files))
}

fn build_delta_plan(
    root_info: (u32, i64, u32),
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
    let mut unknown_inos: HashSet<u64> = HashSet::new();
    for (rel, cur) in &upserted {
        if cur.kind != EntryKind::File {
            continue;
        }
        if let Some(old) = manifest
            .entries
            .get(rel)
            .filter(|o| o.kind == EntryKind::File && o.apfs_ino == cur.apfs_ino)
        {
            reusable_file_ino
                .entry(old.apfs_ino)
                .or_insert_with(|| (old.serial, old.clone()));
        } else {
            unknown_inos.insert(cur.apfs_ino);
        }
    }
    if !unknown_inos.is_empty() {
        for old in manifest.entries.values() {
            if old.kind == EntryKind::File && unknown_inos.contains(&old.apfs_ino) {
                reusable_file_ino
                    .entry(old.apfs_ino)
                    .or_insert_with(|| (old.serial, old.clone()));
            }
        }
    }

    let empty_removed = HashSet::new();
    let Some(assigned) = assign_serials(
        upserted.iter().map(|(r, e)| (r, e)),
        &empty_removed,
        &reusable_file_ino,
        manifest,
        true,
        workspace,
    )?
    else {
        return Ok(None);
    };

    for (rel, cur) in &mut upserted {
        cur.serial = assigned.serial_for(rel, cur, &reusable_file_ino);
    }
    let mut dir_changes = BTreeMap::new();
    let (directories, tasks, temp_dirs, toggled_files) = assemble_updates_and_tasks(
        root_info,
        upserted.iter().map(|(r, e)| (r, e)),
        &mut dir_changes,
        &assigned,
        &reusable_file_ino,
        manifest,
    )?;
    if directories.is_empty() && tasks.is_empty() && assigned.new_inodes.is_empty() {
        return Ok(Some(DirectPlan::Unchanged));
    }
    let (root_mode, root_mtime_sec, root_mtime_nsec) = root_info;
    Ok(Some(DirectPlan::Changed(Box::new(ChangePlan {
        next_manifest: Manifest {
            root_serial: manifest.root_serial,
            root_mode,
            root_mtime_sec,
            root_mtime_nsec,
            entries: BTreeMap::new(),
        },
        manifest_delta: Some(ManifestDelta {
            root_mode,
            root_mtime_sec,
            root_mtime_nsec,
            upserted,
        }),
        directories,
        new_inodes: assigned.new_inodes,
        tasks,
        temp_dirs,
        toggled_files,
    }))))
}

fn build_full_plan(
    live: LiveScan,
    manifest: &Manifest,
    workspace: &BoundWorkspace,
) -> Result<DirectPlan, String> {
    let removed_dirs: HashSet<Vec<u8>> = manifest
        .entries
        .iter()
        .filter(|(rel, old)| {
            old.kind == EntryKind::Dir
                && live
                    .entries
                    .get(*rel)
                    .is_none_or(|cur| cur.kind != EntryKind::Dir || cur.apfs_ino != old.apfs_ino)
        })
        .map(|(rel, _)| rel.clone())
        .collect();

    let mut reusable_file_ino: HashMap<u64, (u64, ManifestEntry)> = HashMap::new();
    for (rel, old) in &manifest.entries {
        if old.kind == EntryKind::File && !ancestor_in(rel, &removed_dirs) {
            reusable_file_ino
                .entry(old.apfs_ino)
                .or_insert_with(|| (old.serial, old.clone()));
        }
    }

    let assigned = assign_serials(
        live.entries.iter(),
        &removed_dirs,
        &reusable_file_ino,
        manifest,
        false,
        workspace,
    )?
    .expect("full plan validates no delta parents");

    let mut next_entries = BTreeMap::new();
    for (rel, cur) in &live.entries {
        let mut entry = cur.clone();
        entry.serial = assigned.serial_for(rel, cur, &reusable_file_ino);
        next_entries.insert(rel.clone(), entry);
    }

    let mut dir_changes: BTreeMap<u64, BTreeMap<PathName, Option<u64>>> = BTreeMap::new();
    for (rel, old) in &manifest.entries {
        if ancestor_in(rel, &removed_dirs) {
            continue;
        }
        let (parent_rel, leaf) = split_parent(rel);
        let parent_serial = if parent_rel.is_empty() {
            manifest.root_serial
        } else {
            match assigned.dir_serials.get(parent_rel) {
                Some(&s) if !assigned.new_dir_set.contains(&s) => s,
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

    let root_info = (live.root_mode, live.root_mtime_sec, live.root_mtime_nsec);
    let (directories, tasks, temp_dirs, toggled_files) = assemble_updates_and_tasks(
        root_info,
        next_entries.iter(),
        &mut dir_changes,
        &assigned,
        &reusable_file_ino,
        manifest,
    )?;
    if directories.is_empty() && tasks.is_empty() && assigned.new_inodes.is_empty() {
        return Ok(DirectPlan::Unchanged);
    }
    Ok(DirectPlan::Changed(Box::new(ChangePlan {
        next_manifest: Manifest {
            root_serial: manifest.root_serial,
            root_mode: live.root_mode,
            root_mtime_sec: live.root_mtime_sec,
            root_mtime_nsec: live.root_mtime_nsec,
            entries: next_entries,
        },
        manifest_delta: None,
        directories,
        new_inodes: assigned.new_inodes,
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
    if !rel.is_empty() {
        for part in rel.split(|b| *b == b'/') {
            p.push(OsStr::from_bytes(part));
        }
    }
    p
}

//! Incremental reconciliation of a mounted APFSX tree after a merged Commit
//! installed a root other than the one the Workspace showed: only the paths
//! that differ between the two roots are touched, so every other file and
//! directory keeps its APFS inode, open descriptors and lazy-oracle state.
use super::{
    manifest::{EntryKind, Manifest, ManifestEntry},
    materialize::{clear_dir_contents, materialize_files, portable_of, FileTask},
    plan::join_os_path,
};
use layerfs_content::{
    compare::{root_changes, EntryFacts},
    filesystem::{tree::attribute::AttributeReadWork, FilesystemRootId, SymlinkTarget},
    object::inode_leaf::{InodeKind, InodeValue},
    AuthenticatedObjects, ObjectId,
};
use layerfs_os::process::set_mtime_nofollow;
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    ffi::OsStr,
    fs::{self, Permissions},
    io,
    os::unix::{
        ffi::OsStrExt,
        fs::{symlink, MetadataExt, PermissionsExt},
    },
    path::{Path, PathBuf},
};

struct Change {
    rel: Vec<u8>,
    left: Option<EntryFacts>,
    right: Option<EntryFacts>,
}

struct FileGroup {
    value: InodeValue,
    before: Option<InodeValue>,
    paths: Vec<Vec<u8>>,
}

/// True when the entry `left` describes must leave the disk before `right`
/// can be written: a kind change, a file rebound to another inode, or a
/// symlink with another target. A directory is kept and patched in place.
fn replaces(left: &EntryFacts, right: Option<&EntryFacts>) -> bool {
    let Some(right) = right else { return true };
    match (left.value.kind, right.value.kind) {
        (InodeKind::Directory, InodeKind::Directory) => false,
        (InodeKind::RegularFile, InodeKind::RegularFile) => left.serial != right.serial,
        (InodeKind::Symlink, InodeKind::Symlink) => {
            left.value.content_root != right.value.content_root
        }
        _ => true,
    }
}

fn parent_of(rel: &[u8]) -> &[u8] {
    rel.iter()
        .rposition(|&b| b == b'/')
        .map_or(&rel[..0], |i| &rel[..i])
}

fn path_of(work_dir: &Path, rel: &[u8]) -> PathBuf {
    if rel.is_empty() {
        work_dir.to_path_buf()
    } else {
        join_os_path(work_dir, rel)
    }
}

fn lstat(path: &Path) -> Result<fs::Metadata, String> {
    fs::symlink_metadata(path).map_err(|e| format!("lstat {}: {e}", path.display()))
}

fn chmod(path: &Path, mode: u32) -> Result<(), String> {
    fs::set_permissions(path, Permissions::from_mode(mode))
        .map_err(|e| format!("chmod {}: {e}", path.display()))
}

fn set_mtime(path: &Path, sec: i64, nsec: u32) -> Result<(), String> {
    set_mtime_nofollow(path, sec, nsec).map_err(|e| format!("utimens {}: {e}", path.display()))
}

fn remove_path(path: &Path) -> Result<(), String> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(format!("lstat {}: {e}", path.display())),
    };
    if meta.is_dir() {
        clear_dir_contents(path)?;
        fs::remove_dir(path).map_err(|e| format!("rmdir {}: {e}", path.display()))
    } else {
        fs::remove_file(path).map_err(|e| format!("unlink {}: {e}", path.display()))
    }
}

/// Drops `rel` and everything beneath it from `manifest`.
fn forget(manifest: &mut Manifest, rel: &[u8]) {
    manifest.entries.remove(rel);
    let mut prefix = rel.to_vec();
    prefix.push(b'/');
    let below: Vec<Vec<u8>> = manifest
        .entries
        .range(prefix.clone()..)
        .take_while(|(key, _)| key.starts_with(&prefix))
        .map(|(key, _)| key.clone())
        .collect();
    for key in below {
        manifest.entries.remove(&key);
    }
}

fn mode_of(manifest: &Manifest, rel: &[u8]) -> Option<u32> {
    if rel.is_empty() {
        return Some(manifest.root_mode);
    }
    manifest
        .entries
        .get(rel)
        .filter(|entry| entry.kind == EntryKind::Dir)
        .map(|entry| entry.mode)
}

/// Patches `work_dir` (which shows `shown`, as `manifest` records) into the
/// tree of `installed`, and updates `manifest` to match. Store reads happen
/// before and between filesystem steps; the first failed step is returned
/// and leaves the tree partly patched.
pub(crate) fn reconcile_installed(
    objects: &dyn AuthenticatedObjects,
    shown: ObjectId,
    installed: ObjectId,
    work_dir: &Path,
    manifest: &mut Manifest,
) -> Result<(), String> {
    let found = root_changes(
        objects,
        FilesystemRootId(shown),
        FilesystemRootId(installed),
        usize::MAX,
    )
    .map_err(|e| format!("installed changes: {e}"))?;
    if found.truncated {
        return Err("installed changes truncated".to_owned());
    }
    let changes: Vec<Change> = found
        .entries
        .into_iter()
        .map(|change| Change {
            rel: change.path.trim_start_matches('/').as_bytes().to_vec(),
            left: change.left,
            right: change.right,
        })
        .collect();
    if changes.is_empty() {
        return Ok(());
    }
    let mut attr = AttributeReadWork::default();

    // Directories whose entries or metadata this reconcile changes; each is
    // given its installed mode and mtime at the end, deepest first.
    let mut dirs: BTreeSet<Vec<u8>> = BTreeSet::new();
    let mut right_dirs: HashMap<Vec<u8>, EntryFacts> = HashMap::new();
    let is_dir =
        |facts: &Option<EntryFacts>| facts.is_some_and(|f| f.value.kind == InodeKind::Directory);
    for change in &changes {
        let metadata_only = is_dir(&change.left) && is_dir(&change.right);
        if !change.rel.is_empty() && !metadata_only {
            dirs.insert(parent_of(&change.rel).to_vec());
        }
        if let Some(right) = change
            .right
            .filter(|r| r.value.kind == InodeKind::Directory)
        {
            dirs.insert(change.rel.clone());
            right_dirs.insert(change.rel.clone(), right);
        }
    }

    // 1. Give the owner rwx on existing directories on the way, so 0500 or
    // 0000 directories can be entered and changed.
    let mut opened: BTreeSet<Vec<u8>> = BTreeSet::new();
    for dir in &dirs {
        let ends = std::iter::once(0)
            .chain(
                dir.iter()
                    .enumerate()
                    .filter(|(_, &b)| b == b'/')
                    .map(|(i, _)| i),
            )
            .chain((!dir.is_empty()).then_some(dir.len()));
        for end in ends {
            let ancestor = &dir[..end];
            if let Some(mode) = mode_of(manifest, ancestor) {
                if mode & 0o700 != 0o700 && opened.insert(ancestor.to_vec()) {
                    chmod(&path_of(work_dir, ancestor), mode | 0o700)?;
                }
            }
        }
    }
    dirs.extend(opened);

    // 2. Remove what the installed root no longer has, deepest first.
    for change in changes.iter().rev() {
        let Some(left) = change.left.as_ref() else {
            continue;
        };
        if change.rel.is_empty() || !replaces(left, change.right.as_ref()) {
            continue;
        }
        remove_path(&path_of(work_dir, &change.rel))?;
        forget(manifest, &change.rel);
    }

    // 3. Create directories, parents first.
    for change in &changes {
        let Some(right) = change.right.as_ref() else {
            continue;
        };
        if right.value.kind != InodeKind::Directory || change.rel.is_empty() {
            continue;
        }
        if change
            .left
            .as_ref()
            .is_some_and(|l| !replaces(l, Some(right)))
        {
            continue;
        }
        let path = path_of(work_dir, &change.rel);
        if let Err(e) = fs::create_dir(&path) {
            if !(e.kind() == io::ErrorKind::AlreadyExists && lstat(&path)?.is_dir()) {
                return Err(format!("mkdir {}: {e}", path.display()));
            }
        }
    }

    // 4. Regular files, grouped by inode so hardlinks stay one APFS inode.
    let mut groups: BTreeMap<u64, FileGroup> = BTreeMap::new();
    let mut symlinks: Vec<(&Change, EntryFacts)> = Vec::new();
    for change in &changes {
        let Some(right) = change.right else { continue };
        match right.value.kind {
            InodeKind::RegularFile => {
                let group = groups.entry(right.serial).or_insert_with(|| FileGroup {
                    value: right.value,
                    before: None,
                    paths: Vec::new(),
                });
                if let Some(left) = change.left.filter(|l| l.serial == right.serial) {
                    group.before = Some(left.value);
                }
                group.paths.push(change.rel.clone());
            }
            InodeKind::Symlink => symlinks.push((change, right)),
            InodeKind::Directory => {}
        }
    }
    reconcile_files(objects, work_dir, manifest, groups, &mut attr)?;
    reconcile_symlinks(objects, work_dir, manifest, &symlinks, &mut attr)?;

    // 5. Directory modes and mtimes, deepest first, root last.
    for rel in dirs.iter().rev() {
        let path = path_of(work_dir, rel);
        let (serial, mode, mtime_sec, mtime_nsec) = if let Some(right) = right_dirs.get(rel) {
            let meta = portable_of(objects, right.value, &mut attr)?;
            (
                right.serial,
                meta.mode & 0o1777,
                meta.mtime_seconds,
                meta.mtime_nanoseconds,
            )
        } else if rel.is_empty() {
            (
                manifest.root_serial,
                manifest.root_mode,
                manifest.root_mtime_sec,
                manifest.root_mtime_nsec,
            )
        } else {
            match manifest.entries.get(rel) {
                Some(entry) if entry.kind == EntryKind::Dir => {
                    (entry.serial, entry.mode, entry.mtime_sec, entry.mtime_nsec)
                }
                _ => continue,
            }
        };
        chmod(&path, mode)?;
        set_mtime(&path, mtime_sec, mtime_nsec)?;
        let meta = lstat(&path)?;
        if rel.is_empty() {
            manifest.root_serial = serial;
            manifest.root_mode = meta.mode() & 0o1777;
            manifest.root_mtime_sec = meta.mtime();
            manifest.root_mtime_nsec = u32::try_from(meta.mtime_nsec()).unwrap_or(0);
        } else {
            manifest.entries.insert(
                rel.clone(),
                ManifestEntry::from_meta(serial, EntryKind::Dir, &meta, None),
            );
        }
    }
    Ok(())
}

fn reconcile_files(
    objects: &dyn AuthenticatedObjects,
    work_dir: &Path,
    manifest: &mut Manifest,
    groups: BTreeMap<u64, FileGroup>,
    attr: &mut AttributeReadWork,
) -> Result<(), String> {
    if groups.is_empty() {
        return Ok(());
    }
    let on_disk = |manifest: &Manifest, rel: &[u8], serial: u64| {
        manifest
            .entries
            .get(rel)
            .is_some_and(|e| e.kind == EntryKind::File && e.serial == serial)
    };
    // A surviving path that already holds each inode, if any.
    let mut held: HashMap<u64, Vec<u8>> = HashMap::new();
    let mut unresolved: HashSet<u64> = HashSet::new();
    for (serial, group) in &groups {
        match group.paths.iter().find(|p| on_disk(manifest, p, *serial)) {
            Some(rel) => {
                held.insert(*serial, rel.clone());
            }
            None => {
                unresolved.insert(*serial);
            }
        }
    }
    if !unresolved.is_empty() {
        for (rel, entry) in &manifest.entries {
            if entry.kind == EntryKind::File && unresolved.remove(&entry.serial) {
                held.insert(entry.serial, rel.clone());
            }
        }
    }

    let mut tasks: Vec<FileTask> = Vec::new();
    let mut retimed: Vec<(Vec<u8>, u64)> = Vec::new();
    let mut links: Vec<(Vec<u8>, Vec<u8>, u64)> = Vec::new();
    for (serial, group) in &groups {
        let meta = portable_of(objects, group.value, attr)?;
        let (mode, mtime_sec, mtime_nsec) = (
            meta.mode & 0o777,
            meta.mtime_seconds,
            meta.mtime_nanoseconds,
        );
        let source = match held.get(serial) {
            Some(rel) => {
                let path = path_of(work_dir, rel);
                match group.before {
                    Some(before) if before.content_root != group.value.content_root => {
                        chmod(&path, 0o600)?;
                        tasks.push(FileTask {
                            rel: rel.clone(),
                            path,
                            serial: *serial,
                            content_root: group.value.content_root,
                            mode,
                            mtime_sec,
                            mtime_nsec,
                        });
                    }
                    Some(before) if before != group.value => {
                        chmod(&path, mode)?;
                        set_mtime(&path, mtime_sec, mtime_nsec)?;
                        retimed.push((rel.clone(), *serial));
                    }
                    _ => {}
                }
                rel.clone()
            }
            None => {
                let rel = group.paths[0].clone();
                tasks.push(FileTask {
                    path: path_of(work_dir, &rel),
                    rel: rel.clone(),
                    serial: *serial,
                    content_root: group.value.content_root,
                    mode,
                    mtime_sec,
                    mtime_nsec,
                });
                rel
            }
        };
        for rel in &group.paths {
            if *rel != source && !on_disk(manifest, rel, *serial) {
                links.push((source.clone(), rel.clone(), *serial));
            }
        }
    }

    let mut written: BTreeMap<Vec<u8>, ManifestEntry> = BTreeMap::new();
    if !tasks.is_empty() {
        materialize_files(objects, tasks, &mut written)?;
    }
    let mut touched = retimed;
    touched.extend(
        written
            .iter()
            .map(|(rel, entry)| (rel.clone(), entry.serial)),
    );
    manifest.entries.extend(written);
    for (source, rel, serial) in links {
        let (from, to) = (path_of(work_dir, &source), path_of(work_dir, &rel));
        fs::hard_link(&from, &to)
            .map_err(|e| format!("hard_link {} -> {}: {e}", from.display(), to.display()))?;
        touched.push((rel, serial));
    }

    // Refresh every manifest entry of a touched inode: writing, chmod and
    // linking change its ctime on all of its names.
    let mut shared: HashSet<u64> = HashSet::new();
    for (rel, serial) in touched {
        let meta = lstat(&path_of(work_dir, &rel))?;
        if meta.nlink() > 1 {
            shared.insert(serial);
        }
        manifest.entries.insert(
            rel,
            ManifestEntry::from_meta(serial, EntryKind::File, &meta, None),
        );
    }
    if !shared.is_empty() {
        for (rel, entry) in manifest.entries.iter_mut() {
            if entry.kind == EntryKind::File && shared.contains(&entry.serial) {
                let meta = lstat(&join_os_path(work_dir, rel))?;
                *entry = ManifestEntry::from_meta(entry.serial, EntryKind::File, &meta, None);
            }
        }
    }
    Ok(())
}

fn reconcile_symlinks(
    objects: &dyn AuthenticatedObjects,
    work_dir: &Path,
    manifest: &mut Manifest,
    symlinks: &[(&Change, EntryFacts)],
    attr: &mut AttributeReadWork,
) -> Result<(), String> {
    if symlinks.is_empty() {
        return Ok(());
    }
    let ids: Vec<ObjectId> = symlinks
        .iter()
        .map(|(_, right)| right.value.content_root)
        .collect();
    let targets = objects
        .read_canonical_batch(&ids)
        .map_err(|e| format!("reconcile readlink batch: {e}"))?;
    for ((change, right), canonical) in symlinks.iter().zip(targets) {
        let path = path_of(work_dir, &change.rel);
        let target = SymlinkTarget::decode(&canonical)
            .map_err(|e| format!("decode symlink {}: {e}", path.display()))?
            .as_bytes()
            .to_vec();
        let kept = change
            .left
            .as_ref()
            .is_some_and(|left| !replaces(left, Some(right)));
        if !kept {
            symlink(OsStr::from_bytes(&target), &path)
                .map_err(|e| format!("symlink {}: {e}", path.display()))?;
        }
        let meta = portable_of(objects, right.value, attr)?;
        set_mtime(&path, meta.mtime_seconds, meta.mtime_nanoseconds)?;
        let meta = lstat(&path)?;
        manifest.entries.insert(
            change.rel.clone(),
            ManifestEntry::from_meta(right.serial, EntryKind::Symlink, &meta, Some(target)),
        );
    }
    Ok(())
}

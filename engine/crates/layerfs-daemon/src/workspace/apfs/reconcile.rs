//! Incremental reconciliation of a mounted APFSX tree after a merged Commit
//! installed a root other than the one the Workspace showed.
use super::{
    manifest::{EntryKind, Manifest, ManifestEntry},
    materialize::{clear_dir_contents, materialize_files, portable_of, FileTask},
    plan::join_os_path,
};
use layerfs_content::{
    compare::{root_changes, EntryFacts, TreeTable},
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
    path::Path,
};

struct Change {
    rel: Vec<u8>,
    disk: Option<EntryFacts>,
    right: Option<EntryFacts>,
}

struct FileGroup {
    value: InodeValue,
    paths: Vec<Vec<u8>>,
}

fn replaces(disk: &EntryFacts, right: Option<&EntryFacts>) -> bool {
    let Some(right) = right else { return true };
    match (disk.value.kind, right.value.kind) {
        (InodeKind::Directory, InodeKind::Directory) => false,
        (InodeKind::RegularFile, InodeKind::RegularFile) => disk.serial != right.serial,
        (InodeKind::Symlink, InodeKind::Symlink) => {
            disk.value.content_root != right.value.content_root
        }
        _ => true,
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
        Ok(m) => m,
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

fn forget(manifest: &mut Manifest, rel: &[u8]) {
    manifest.entries.remove(rel);
    let mut prefix = rel.to_vec();
    prefix.push(b'/');
    let below: Vec<Vec<u8>> = manifest
        .entries
        .range(prefix.clone()..)
        .take_while(|(k, _)| k.starts_with(&prefix))
        .map(|(k, _)| k.clone())
        .collect();
    for key in below {
        manifest.entries.remove(&key);
    }
}

pub(crate) fn reconcile_installed(
    objects: &dyn AuthenticatedObjects,
    shown: ObjectId,
    installed: ObjectId,
    work_dir: &Path,
    manifest: &mut Manifest,
) -> Result<bool, String> {
    let found = root_changes(
        objects,
        FilesystemRootId(shown),
        FilesystemRootId(installed),
        usize::MAX,
    )
    .map_err(|e| format!("installed changes: {e}"))?;
    let shown_tree = TreeTable::open(objects, FilesystemRootId(shown))
        .map_err(|e| format!("shown root: {e}"))?;
    if found.truncated || shown_tree.root_serial() != manifest.root_serial {
        return Ok(false);
    }
    #[cfg(feature = "daemon-fault")]
    if crate::workspace::fault::fires(crate::workspace::fault::FaultPoint::ApfsReconcileUnprovable)
    {
        return Ok(false);
    }
    let mut changes = Vec::with_capacity(found.entries.len());
    let mut known = Vec::new();
    for change in found.entries {
        let rel = change.path.trim_start_matches('/').as_bytes().to_vec();
        let disk = if rel.is_empty() {
            Some((EntryKind::Dir, manifest.root_serial))
        } else {
            manifest.entries.get(&rel).map(|e| (e.kind, e.serial))
        };
        if let Some((kind, serial)) = disk {
            known.push((Some(changes.len()), kind, serial));
        }
        changes.push(Change {
            rel,
            disk: None,
            right: change.right,
        });
    }
    if changes.is_empty() {
        return Ok(true);
    }
    let wanted: HashSet<u64> = changes
        .iter()
        .filter_map(|c| c.right.filter(|r| r.value.kind == InodeKind::RegularFile))
        .map(|r| r.serial)
        .collect();
    let present: BTreeSet<u64> = manifest
        .entries
        .values()
        .filter(|e| e.kind == EntryKind::File && wanted.contains(&e.serial))
        .map(|e| e.serial)
        .collect();
    known.extend(present.into_iter().map(|s| (None, EntryKind::File, s)));
    let serials: Vec<u64> = known.iter().map(|(_, _, s)| *s).collect();
    let values = shown_tree
        .values(objects, &serials)
        .map_err(|e| format!("shown values: {e}"))?;
    let mut shown_files = HashMap::new();
    for ((index, kind, serial), value) in known.into_iter().zip(values) {
        let Some(value) = value.filter(|v| {
            matches!(
                (kind, v.kind),
                (EntryKind::File, InodeKind::RegularFile)
                    | (EntryKind::Dir, InodeKind::Directory)
                    | (EntryKind::Symlink, InodeKind::Symlink)
            )
        }) else {
            return Ok(false);
        };
        match index {
            Some(i) => changes[i].disk = Some(EntryFacts { serial, value }),
            None => {
                shown_files.insert(serial, value);
            }
        }
    }
    let mut attr = AttributeReadWork::default();

    let (mut dirs, mut right_dirs) = (BTreeSet::new(), HashMap::new());
    let is_dir = |f: &Option<EntryFacts>| f.is_some_and(|x| x.value.kind == InodeKind::Directory);
    for c in &changes {
        if !c.rel.is_empty() && !(is_dir(&c.disk) && is_dir(&c.right)) {
            let parent = c
                .rel
                .iter()
                .rposition(|&b| b == b'/')
                .map_or(&c.rel[..0], |i| &c.rel[..i]);
            dirs.insert(parent.to_vec());
        }
        if let Some(right) = c.right.filter(|r| r.value.kind == InodeKind::Directory) {
            dirs.insert(c.rel.clone());
            right_dirs.insert(c.rel.clone(), right);
        }
    }

    // 1. Ensure existing ancestor dirs are owner-rwx before mutating children.
    let mut opened = BTreeSet::new();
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
            let anc = &dir[..end];
            let mode = if anc.is_empty() {
                Some(manifest.root_mode)
            } else {
                manifest
                    .entries
                    .get(anc)
                    .filter(|e| e.kind == EntryKind::Dir)
                    .map(|e| e.mode)
            };
            if let Some(m) = mode.filter(|m| m & 0o700 != 0o700) {
                if opened.insert(anc.to_vec()) {
                    chmod(&join_os_path(work_dir, anc), m | 0o700)?;
                }
            }
        }
    }
    dirs.extend(opened);

    // 2. Remove replaced/deleted entries deepest first.
    for c in changes.iter().rev() {
        if !c.rel.is_empty()
            && c.disk
                .as_ref()
                .is_some_and(|d| replaces(d, c.right.as_ref()))
        {
            remove_path(&join_os_path(work_dir, &c.rel))?;
            forget(manifest, &c.rel);
        }
    }

    // 3. Create new directories parents first.
    for c in &changes {
        let Some(right) = c
            .right
            .as_ref()
            .filter(|r| r.value.kind == InodeKind::Directory)
        else {
            continue;
        };
        if c.rel.is_empty() || c.disk.as_ref().is_some_and(|d| !replaces(d, Some(right))) {
            continue;
        }
        let path = join_os_path(work_dir, &c.rel);
        if let Err(e) = fs::create_dir(&path) {
            if !(e.kind() == io::ErrorKind::AlreadyExists && lstat(&path)?.is_dir()) {
                return Err(format!("mkdir {}: {e}", path.display()));
            }
        }
    }

    // 4. Regular files (grouped for hardlinks) and symlinks.
    let (mut groups, mut symlinks) = (BTreeMap::<u64, FileGroup>::new(), Vec::new());
    for c in &changes {
        let Some(right) = c.right else { continue };
        match right.value.kind {
            InodeKind::RegularFile => groups
                .entry(right.serial)
                .or_insert_with(|| FileGroup {
                    value: right.value,
                    paths: Vec::new(),
                })
                .paths
                .push(c.rel.clone()),
            InodeKind::Symlink => symlinks.push((c, right)),
            InodeKind::Directory => {}
        }
    }
    reconcile_files(objects, work_dir, manifest, groups, &shown_files, &mut attr)?;
    reconcile_symlinks(objects, work_dir, manifest, &symlinks, &mut attr)?;

    // 5. Restore directory modes and mtimes deepest first, root last.
    for rel in dirs.iter().rev() {
        let path = join_os_path(work_dir, rel);
        let (serial, mode, m_s, m_ns) = if let Some(right) = right_dirs.get(rel) {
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
        } else if let Some(e) = manifest
            .entries
            .get(rel)
            .filter(|e| e.kind == EntryKind::Dir)
        {
            (e.serial, e.mode, e.mtime_sec, e.mtime_nsec)
        } else {
            continue;
        };
        chmod(&path, mode)?;
        set_mtime(&path, m_s, m_ns)?;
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
    Ok(true)
}

fn reconcile_files(
    objects: &dyn AuthenticatedObjects,
    work_dir: &Path,
    manifest: &mut Manifest,
    groups: BTreeMap<u64, FileGroup>,
    shown_files: &HashMap<u64, InodeValue>,
    attr: &mut AttributeReadWork,
) -> Result<(), String> {
    if groups.is_empty() {
        return Ok(());
    }
    let on_disk = |m: &Manifest, rel: &[u8], serial: u64| {
        m.entries
            .get(rel)
            .is_some_and(|e| e.kind == EntryKind::File && e.serial == serial)
    };
    let (mut held, mut unresolved) = (HashMap::new(), HashSet::new());
    for (serial, g) in &groups {
        if let Some(rel) = g.paths.iter().find(|p| on_disk(manifest, p, *serial)) {
            held.insert(*serial, rel.clone());
        } else {
            unresolved.insert(*serial);
        }
    }
    if !unresolved.is_empty() {
        for (rel, e) in &manifest.entries {
            if e.kind == EntryKind::File && unresolved.remove(&e.serial) {
                held.insert(e.serial, rel.clone());
            }
        }
    }

    let (mut tasks, mut touched, mut links) = (Vec::new(), Vec::new(), Vec::new());
    for (serial, group) in &groups {
        let meta = portable_of(objects, group.value, attr)?;
        let (mode, m_s, m_ns) = (
            meta.mode & 0o777,
            meta.mtime_seconds,
            meta.mtime_nanoseconds,
        );
        let source = match held.get(serial) {
            Some(rel) => {
                let path = join_os_path(work_dir, rel);
                match shown_files.get(serial) {
                    Some(b) if b.content_root != group.value.content_root => {
                        chmod(&path, 0o600)?;
                        tasks.push(FileTask {
                            rel: rel.clone(),
                            path,
                            serial: *serial,
                            content_root: group.value.content_root,
                            mode,
                            mtime_sec: m_s,
                            mtime_nsec: m_ns,
                        });
                    }
                    Some(b) if *b != group.value => {
                        chmod(&path, mode)?;
                        set_mtime(&path, m_s, m_ns)?;
                        touched.push((rel.clone(), *serial));
                    }
                    _ => {}
                }
                rel.clone()
            }
            None => {
                let rel = group.paths[0].clone();
                tasks.push(FileTask {
                    path: join_os_path(work_dir, &rel),
                    rel: rel.clone(),
                    serial: *serial,
                    content_root: group.value.content_root,
                    mode,
                    mtime_sec: m_s,
                    mtime_nsec: m_ns,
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

    let mut written = BTreeMap::new();
    if !tasks.is_empty() {
        materialize_files(objects, tasks, &mut written)?;
    }
    touched.extend(written.iter().map(|(r, e)| (r.clone(), e.serial)));
    manifest.entries.extend(written);
    for (source, rel, serial) in links {
        let (from, to) = (
            join_os_path(work_dir, &source),
            join_os_path(work_dir, &rel),
        );
        fs::hard_link(&from, &to)
            .map_err(|e| format!("hard_link {} -> {}: {e}", from.display(), to.display()))?;
        touched.push((rel, serial));
    }

    let mut shared = HashSet::new();
    for (rel, serial) in touched {
        let meta = lstat(&join_os_path(work_dir, &rel))?;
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
    let ids: Vec<ObjectId> = symlinks.iter().map(|(_, r)| r.value.content_root).collect();
    let targets = objects
        .read_canonical_batch(&ids)
        .map_err(|e| format!("reconcile readlink batch: {e}"))?;
    for ((change, right), canonical) in symlinks.iter().zip(targets) {
        let path = join_os_path(work_dir, &change.rel);
        let target = SymlinkTarget::decode(&canonical)
            .map_err(|e| format!("decode symlink {}: {e}", path.display()))?
            .as_bytes()
            .to_vec();
        if !change
            .disk
            .as_ref()
            .is_some_and(|d| !replaces(d, Some(right)))
        {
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

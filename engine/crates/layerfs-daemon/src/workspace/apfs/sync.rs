//! Incremental filesystem diff synchronization from a mounted APFSX Workspace
//! root into the Workspace's `Overlay` via `Workspace::mutate`.
use super::{
    image::is_macos_fseventsd_dir,
    manifest::{EntryKind, Manifest, ManifestEntry},
    materialize::join_rel,
};
use crate::store::{BoundWorkspace, StoreOperation};
use layerfs_content::filesystem::{PathName, SymlinkTarget};
use layerfs_overlay::WRITE_WINDOW;
use layerfs_vfs::{
    Operation, Outcome, OverlayJobs, Position, SourceView, Time, ViewStat, WriteData,
};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    ffi::OsStr,
    fs::{self, File, Permissions},
    io::{self, Read},
    os::unix::{
        ffi::OsStrExt,
        fs::{MetadataExt, PermissionsExt},
    },
    path::{Path, PathBuf},
};

struct LiveScan {
    root_mode: u32,
    root_mtime_sec: i64,
    root_mtime_nsec: u32,
    entries: BTreeMap<Vec<u8>, ManifestEntry>,
}

/// Fast check returning true if `work_dir` matches `manifest` with zero edits.
pub(crate) fn is_clean_against_manifest(
    work_dir: &Path,
    manifest: &Manifest,
) -> Result<bool, String> {
    let ignore_fseventsd = !manifest.entries.contains_key(b".fseventsd".as_slice());
    let live = scan_live(work_dir, ignore_fseventsd)?;
    Ok(matches_manifest(&live, manifest))
}

/// Synchronizes all changes in `work_dir` since `manifest` into `workspace`'s
/// overlay, updating `manifest` in place. Returns `Ok(true)` if any mutation
/// was applied, `Ok(false)` when completely unchanged.
pub(crate) fn sync_to_overlay(
    work_dir: &Path,
    workspace: &BoundWorkspace,
    manifest: &mut Manifest,
) -> Result<bool, String> {
    let ignore_fseventsd = !manifest.entries.contains_key(b".fseventsd".as_slice());
    let live = scan_live(work_dir, ignore_fseventsd)?;
    if matches_manifest(&live, manifest) {
        return Ok(false);
    }

    let mut session = SyncSession::open(workspace)?;
    let mut changed = false;

    // 1. Collect paths to unlink/rmdir: absent in live, kind changed, symlink
    //    target changed, inode replaced, or under a directory being replaced.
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
    let mut removals: Vec<(Vec<u8>, EntryKind)> = Vec::new();
    for (rel, old) in &manifest.entries {
        let under_removed_dir = ancestor_in(rel, &removed_dirs);
        let replace = under_removed_dir
            || match live.entries.get(rel) {
                None => true,
                Some(cur) => {
                    cur.kind != old.kind
                        || (old.kind == EntryKind::Symlink && cur.link_target != old.link_target)
                        || (old.kind == EntryKind::File && cur.apfs_ino != old.apfs_ino)
                        || (old.kind == EntryKind::Dir && cur.apfs_ino != old.apfs_ino)
                }
            };
        if replace {
            removals.push((rel.clone(), old.kind));
        }
    }
    // Deepest paths first so children unlink before their parent rmdir.
    removals.sort_by(|a, b| depth(&b.0).cmp(&depth(&a.0)).then_with(|| b.0.cmp(&a.0)));
    for (rel, kind) in removals {
        let (parent_rel, leaf) = split_parent(&rel);
        let parent = parent_serial(manifest, parent_rel)?;
        let name = path_name(leaf)?;
        let op = match kind {
            EntryKind::Dir => Operation::Rmdir { parent, name },
            EntryKind::File | EntryKind::Symlink => Operation::Unlink { parent, name },
        };
        let t = now_time();
        session.apply(op, t)?;
        manifest.entries.remove(&rel);
        changed = true;
    }

    // 2. Create new directories shallowest-first.
    let mut new_dirs: Vec<(&Vec<u8>, &ManifestEntry)> = live
        .entries
        .iter()
        .filter(|(rel, cur)| cur.kind == EntryKind::Dir && !manifest.entries.contains_key(*rel))
        .collect();
    new_dirs.sort_by(|a, b| depth(a.0).cmp(&depth(b.0)).then_with(|| a.0.cmp(b.0)));
    for (rel, cur) in new_dirs {
        let (parent_rel, leaf) = split_parent(rel);
        let parent = parent_serial(manifest, parent_rel)?;
        let name = path_name(leaf)?;
        let stat = session
            .apply(
                Operation::Mkdir {
                    parent,
                    name,
                    mode: cur.mode & 0o1777,
                },
                entry_time(cur),
            )?
            .ok_or_else(|| "mkdir returned no stat".to_owned())?;
        let mut entry = cur.clone();
        entry.serial = stat.serial;
        manifest.entries.insert(rel.clone(), entry);
        changed = true;
    }

    // 3. Regular files & hardlinks.
    // Temporarily ensure any non-traversable ancestor directories (e.g.
    // `chmod 000`) allow opening child files for reading, restoring their
    // exact modes/mtimes once Step 3 finishes.
    let mut temp_dirs: Vec<(Vec<u8>, PathBuf, SavedMeta)> = Vec::new();
    {
        let mut need_dirs: HashSet<Vec<u8>> = HashSet::new();
        for (rel, cur) in &live.entries {
            if cur.kind != EntryKind::File {
                continue;
            }
            let needs_read = match manifest.entries.get(rel) {
                Some(prev) => !prev.matches_live(cur),
                None => true,
            };
            if needs_read {
                let mut prefix = rel.as_slice();
                while let Some(pos) = prefix.iter().rposition(|b| *b == b'/') {
                    prefix = &prefix[..pos];
                    if !need_dirs.insert(prefix.to_vec()) {
                        break;
                    }
                }
            }
        }
        let mut sorted: Vec<Vec<u8>> = need_dirs.into_iter().collect();
        sorted.sort_by_key(|p| depth(p));
        for dir_rel in sorted {
            let dir_path = join_os_path(work_dir, &dir_rel);
            if let Ok(meta) = fs::symlink_metadata(&dir_path) {
                let orig_mode = meta.mode() & 0o1777;
                if orig_mode & 0o100 == 0 {
                    let saved = (
                        orig_mode,
                        meta.mtime(),
                        u32::try_from(meta.mtime_nsec()).unwrap_or(0),
                    );
                    let _ =
                        fs::set_permissions(&dir_path, Permissions::from_mode(orig_mode | 0o500));
                    temp_dirs.push((dir_rel, dir_path, saved));
                }
            }
        }
    }

    let step3 = (|| -> Result<(), String> {
        let mut ino_to_serial: HashMap<u64, u64> = HashMap::new();
        for entry in manifest.entries.values() {
            if entry.kind == EntryKind::File {
                ino_to_serial.entry(entry.apfs_ino).or_insert(entry.serial);
            }
        }
        let mut written_inos: HashSet<u64> = HashSet::new();

        for (rel, cur) in &live.entries {
            if cur.kind != EntryKind::File {
                continue;
            }
            let full_path = join_os_path(work_dir, rel);
            if let Some(prev) = manifest.entries.get(rel).cloned() {
                if prev.matches_live(cur) {
                    continue;
                }
                let serial = prev.serial;
                let content_or_mtime = cur.size != prev.size
                    || cur.mtime_sec != prev.mtime_sec
                    || cur.mtime_nsec != prev.mtime_nsec
                    || (cur.mode == prev.mode
                        && (cur.ctime_sec != prev.ctime_sec || cur.ctime_nsec != prev.ctime_nsec));
                if content_or_mtime && written_inos.insert(cur.apfs_ino) {
                    stream_file_writes(
                        &mut session,
                        serial,
                        &full_path,
                        cur.mode,
                        cur.size,
                        prev.size,
                        entry_time(cur),
                    )?;
                    if cur.mode != prev.mode {
                        session.apply(
                            Operation::SetAttributes {
                                serial,
                                mode: Some(cur.mode & 0o777),
                                mtime: Some(entry_time(cur)),
                                size: None,
                            },
                            entry_time(cur),
                        )?;
                    }
                } else if cur.mode != prev.mode {
                    session.apply(
                        Operation::SetAttributes {
                            serial,
                            mode: Some(cur.mode & 0o777),
                            mtime: Some(entry_time(cur)),
                            size: None,
                        },
                        entry_time(cur),
                    )?;
                }
                let mut updated = cur.clone();
                if cur.mode & 0o400 == 0 {
                    if let Ok(meta) = fs::symlink_metadata(&full_path) {
                        updated = ManifestEntry::from_meta(serial, EntryKind::File, &meta, None);
                    }
                } else {
                    updated.serial = serial;
                }
                manifest.entries.insert(rel.clone(), updated);
                changed = true;
            } else if let Some(&existing_serial) = ino_to_serial.get(&cur.apfs_ino) {
                let (parent_rel, leaf) = split_parent(rel);
                let parent = parent_serial(manifest, parent_rel)?;
                let name = path_name(leaf)?;
                session.apply(
                    Operation::Link {
                        serial: existing_serial,
                        parent,
                        name,
                    },
                    entry_time(cur),
                )?;
                let mut linked = cur.clone();
                linked.serial = existing_serial;
                manifest.entries.insert(rel.clone(), linked);
                changed = true;
            } else {
                let (parent_rel, leaf) = split_parent(rel);
                let parent = parent_serial(manifest, parent_rel)?;
                let name = path_name(leaf)?;
                let stat = session
                    .apply(
                        Operation::Create {
                            parent,
                            name,
                            mode: cur.mode & 0o777,
                        },
                        entry_time(cur),
                    )?
                    .ok_or_else(|| "create returned no stat".to_owned())?;
                let serial = stat.serial;
                // Record the created inode in the manifest immediately so a
                // failure while reading its payload never leaves the overlay
                // ahead of the manifest.
                let mut stub = cur.clone();
                stub.serial = serial;
                stub.size = 0;
                stub.mtime_sec = 0;
                stub.mtime_nsec = 0;
                stub.ctime_sec = 0;
                stub.ctime_nsec = 0;
                manifest.entries.insert(rel.clone(), stub);
                ino_to_serial.insert(cur.apfs_ino, serial);
                changed = true;

                stream_file_writes(
                    &mut session,
                    serial,
                    &full_path,
                    cur.mode,
                    cur.size,
                    0,
                    entry_time(cur),
                )?;
                written_inos.insert(cur.apfs_ino);
                let mut created = cur.clone();
                if cur.mode & 0o400 == 0 {
                    if let Ok(meta) = fs::symlink_metadata(&full_path) {
                        created = ManifestEntry::from_meta(serial, EntryKind::File, &meta, None);
                    }
                } else {
                    created.serial = serial;
                }
                manifest.entries.insert(rel.clone(), created);
            }
        }
        Ok(())
    })();

    for (dir_rel, dir_path, (orig_mode, m_s, m_ns)) in temp_dirs.into_iter().rev() {
        let _ = fs::set_permissions(&dir_path, Permissions::from_mode(orig_mode));
        let _ = layerfs_os::process::set_mtime_nofollow(&dir_path, m_s, m_ns);
        if let Ok(post) = fs::symlink_metadata(&dir_path) {
            if let Some(entry) = manifest.entries.get_mut(&dir_rel) {
                *entry = ManifestEntry::from_meta(entry.serial, EntryKind::Dir, &post, None);
            }
        }
    }
    step3?;

    // 4. Symlinks.
    for (rel, cur) in &live.entries {
        if cur.kind != EntryKind::Symlink {
            continue;
        }
        if let Some(prev) = manifest.entries.get(rel) {
            if prev.matches_live(cur) {
                continue;
            }
            let serial = prev.serial;
            session.apply(
                Operation::SetAttributes {
                    serial,
                    mode: None,
                    mtime: Some(entry_time(cur)),
                    size: None,
                },
                entry_time(cur),
            )?;
            let mut updated = cur.clone();
            updated.serial = serial;
            manifest.entries.insert(rel.clone(), updated);
            changed = true;
            continue;
        }
        let (parent_rel, leaf) = split_parent(rel);
        let parent = parent_serial(manifest, parent_rel)?;
        let name = path_name(leaf)?;
        let raw_target = cur.link_target.as_deref().unwrap_or(&[]);
        let target = SymlinkTarget::new(raw_target.to_vec())
            .map_err(|e| format!("symlink target invalid: {e}"))?;
        let stat = session
            .apply(
                Operation::Symlink {
                    parent,
                    name,
                    target,
                },
                entry_time(cur),
            )?
            .ok_or_else(|| "symlink returned no stat".to_owned())?;
        let serial = stat.serial;
        let mut created = cur.clone();
        created.serial = serial;
        manifest.entries.insert(rel.clone(), created);
        changed = true;
        session.apply(
            Operation::SetAttributes {
                serial,
                mode: None,
                mtime: Some(entry_time(cur)),
                size: None,
            },
            entry_time(cur),
        )?;
    }

    // 5. Existing directory mode/mtime updates (bottom-up).
    let mut dirty_dirs: Vec<(&Vec<u8>, &ManifestEntry)> = live
        .entries
        .iter()
        .filter(|(rel, cur)| {
            cur.kind == EntryKind::Dir
                && manifest
                    .entries
                    .get(*rel)
                    .is_some_and(|prev| prev.mode != cur.mode)
        })
        .collect();
    dirty_dirs.sort_by(|a, b| depth(b.0).cmp(&depth(a.0)));
    for (rel, cur) in dirty_dirs {
        let serial = manifest.entries[rel].serial;
        session.apply(
            Operation::SetAttributes {
                serial,
                mode: Some(cur.mode & 0o1777),
                mtime: Some(entry_time(cur)),
                size: None,
            },
            entry_time(cur),
        )?;
        let mut updated = cur.clone();
        updated.serial = serial;
        manifest.entries.insert(rel.clone(), updated);
        changed = true;
    }
    // Keep non-mode directory stat fingerprints up to date without emitting
    // needless overlay rows for directory mtime changes caused by child edits.
    for (rel, cur) in &live.entries {
        if cur.kind == EntryKind::Dir {
            if let Some(prev) = manifest.entries.get_mut(rel) {
                prev.mtime_sec = cur.mtime_sec;
                prev.mtime_nsec = cur.mtime_nsec;
                prev.ctime_sec = cur.ctime_sec;
                prev.ctime_nsec = cur.ctime_nsec;
            }
        }
    }
    if live.root_mode != manifest.root_mode {
        let t = Time {
            seconds: live.root_mtime_sec,
            nanoseconds: live.root_mtime_nsec,
        };
        session.apply(
            Operation::SetAttributes {
                serial: manifest.root_serial,
                mode: Some(live.root_mode & 0o1777),
                mtime: Some(t),
                size: None,
            },
            t,
        )?;
        manifest.root_mode = live.root_mode;
        changed = true;
    }
    manifest.root_mtime_sec = live.root_mtime_sec;
    manifest.root_mtime_nsec = live.root_mtime_nsec;

    Ok(changed)
}

fn matches_manifest(live: &LiveScan, manifest: &Manifest) -> bool {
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

fn scan_live(work_dir: &Path, ignore_macos_fseventsd: bool) -> Result<LiveScan, String> {
    let mut root_meta = fs::symlink_metadata(work_dir)
        .map_err(|e| format!("lstat root {}: {e}", work_dir.display()))?;
    let mut entries = BTreeMap::new();
    let mut stack: Vec<(Vec<u8>, PathBuf)> = vec![(Vec::new(), work_dir.to_path_buf())];

    while let Some((dir_rel, dir_path)) = stack.pop() {
        let (rd, restored_mode) = open_read_dir(&dir_path)?;
        for item in rd {
            let item = item.map_err(|e| format!("read_dir {}: {e}", dir_path.display()))?;
            let name_os = item.file_name();
            let name_bytes = name_os.as_bytes();
            let child_path = dir_path.join(&name_os);
            if ignore_macos_fseventsd
                && dir_rel.is_empty()
                && name_bytes == b".fseventsd"
                && is_macos_fseventsd_dir(&child_path)
            {
                let _ = fs::remove_dir_all(&child_path);
                continue;
            }
            let child_rel = join_rel(&dir_rel, name_bytes);
            let meta = fs::symlink_metadata(&child_path)
                .map_err(|e| format!("lstat {}: {e}", child_path.display()))?;
            let ft = meta.file_type();
            let (kind, link_target) = if ft.is_file() {
                (EntryKind::File, None)
            } else if ft.is_dir() {
                stack.push((child_rel.clone(), child_path));
                (EntryKind::Dir, None)
            } else if ft.is_symlink() {
                let target = fs::read_link(&child_path)
                    .map_err(|e| format!("readlink {}: {e}", child_path.display()))?;
                (
                    EntryKind::Symlink,
                    Some(target.as_os_str().as_bytes().to_vec()),
                )
            } else {
                return Err(format!(
                    "unsupported special file at {}",
                    child_path.display()
                ));
            };
            entries.insert(
                child_rel,
                ManifestEntry::from_meta(0, kind, &meta, link_target),
            );
        }
        if let Some((orig_mode, orig_mtime_s, orig_mtime_ns)) = restored_mode {
            let _ = fs::set_permissions(&dir_path, Permissions::from_mode(orig_mode));
            let _ = layerfs_os::process::set_mtime_nofollow(&dir_path, orig_mtime_s, orig_mtime_ns);
            if let Ok(post) = fs::symlink_metadata(&dir_path) {
                if dir_rel.is_empty() {
                    root_meta = post;
                } else if let Some(entry) = entries.get_mut(&dir_rel) {
                    *entry = ManifestEntry::from_meta(entry.serial, EntryKind::Dir, &post, None);
                }
            }
        }
    }

    Ok(LiveScan {
        root_mode: root_meta.mode() & 0o1777,
        root_mtime_sec: root_meta.mtime(),
        root_mtime_nsec: u32::try_from(root_meta.mtime_nsec()).unwrap_or(0),
        entries,
    })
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

type SavedMeta = (u32, i64, u32);

fn open_read_dir(dir: &Path) -> Result<(fs::ReadDir, Option<SavedMeta>), String> {
    match fs::read_dir(dir) {
        Ok(rd) => Ok((rd, None)),
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
            let meta = fs::symlink_metadata(dir)
                .map_err(|err| format!("lstat {}: {err}", dir.display()))?;
            let orig_mode = meta.mode() & 0o1777;
            let mtime_s = meta.mtime();
            let mtime_ns = u32::try_from(meta.mtime_nsec()).unwrap_or(0);
            fs::set_permissions(dir, Permissions::from_mode(orig_mode | 0o500))
                .map_err(|err| format!("chmod {}: {err}", dir.display()))?;
            let rd = fs::read_dir(dir).map_err(|err| {
                let _ = fs::set_permissions(dir, Permissions::from_mode(orig_mode));
                format!("read_dir {}: {err}", dir.display())
            })?;
            Ok((rd, Some((orig_mode, mtime_s, mtime_ns))))
        }
        Err(e) => Err(format!("read_dir {}: {e}", dir.display())),
    }
}

fn stream_file_writes(
    session: &mut SyncSession<'_>,
    serial: u64,
    path: &Path,
    mode: u32,
    new_size: u64,
    old_size: u64,
    mtime: Time,
) -> Result<(), String> {
    let (mut file, restore_mode) = open_read_file(path, mode)?;
    let mut buf = vec![0u8; WRITE_WINDOW];
    let mut offset = 0u64;
    let res = (|| -> Result<(), String> {
        loop {
            let mut filled = 0;
            while filled < buf.len() {
                let n = file
                    .read(&mut buf[filled..])
                    .map_err(|e| format!("read {}: {e}", path.display()))?;
                if n == 0 {
                    break;
                }
                filled += n;
            }
            if filled == 0 {
                break;
            }
            session.apply(
                Operation::Write {
                    serial,
                    position: Position::At(offset),
                    data: WriteData::from(&buf[..filled]),
                },
                mtime,
            )?;
            offset += filled as u64;
        }
        if new_size < old_size || offset < old_size {
            session.apply(
                Operation::SetAttributes {
                    serial,
                    mode: None,
                    mtime: Some(mtime),
                    size: Some(offset),
                },
                mtime,
            )?;
        } else {
            session.apply(
                Operation::SetAttributes {
                    serial,
                    mode: None,
                    mtime: Some(mtime),
                    size: None,
                },
                mtime,
            )?;
        }
        Ok(())
    })();
    drop(file);
    if let Some((orig_mode, m_s, m_ns)) = restore_mode {
        let _ = fs::set_permissions(path, Permissions::from_mode(orig_mode));
        let _ = layerfs_os::process::set_mtime_nofollow(path, m_s, m_ns);
    }
    res
}

fn open_read_file(path: &Path, mode: u32) -> Result<(File, Option<SavedMeta>), String> {
    match File::open(path) {
        Ok(f) => Ok((f, None)),
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied && (mode & 0o400 == 0) => {
            let meta = fs::symlink_metadata(path)
                .map_err(|err| format!("lstat {}: {err}", path.display()))?;
            let orig_mode = meta.mode() & 0o777;
            let m_s = meta.mtime();
            let m_ns = u32::try_from(meta.mtime_nsec()).unwrap_or(0);
            fs::set_permissions(path, Permissions::from_mode(orig_mode | 0o400))
                .map_err(|err| format!("chmod {}: {err}", path.display()))?;
            let f = File::open(path).map_err(|err| {
                let _ = fs::set_permissions(path, Permissions::from_mode(orig_mode));
                format!("open {}: {err}", path.display())
            })?;
            Ok((f, Some((orig_mode, m_s, m_ns))))
        }
        Err(e) => Err(format!("open {}: {e}", path.display())),
    }
}

struct SyncSession<'a> {
    workspace: &'a BoundWorkspace,
    op: StoreOperation,
    view: SourceView,
    serials: (u64, u64),
}

impl<'a> SyncSession<'a> {
    fn open(workspace: &'a BoundWorkspace) -> Result<Self, String> {
        let op = workspace
            .operation()
            .map_err(|e| format!("apfs sync operation: {e}"))?;
        let source = op
            .overlay()
            .acquire_diagnostic_source(workspace.route())
            .map_err(|e| format!("apfs sync source: {e}"))?;
        let view = match op.workspace().view_for_source(source) {
            Ok(view) => view,
            Err(e) => {
                let _ = op.overlay().release_base_source(workspace.route(), source);
                return Err(format!("apfs sync view: {e}"));
            }
        };
        Ok(Self {
            workspace,
            op,
            view,
            serials: (0, 0),
        })
    }

    fn next_serial(&mut self) -> Result<u64, String> {
        if self.serials.0 == self.serials.1 {
            let (start, count) = self
                .op
                .ports()
                .reserve_pooled(64)
                .map_err(|e| format!("reserve serials: {e}"))?;
            self.serials = (start, start + count);
        }
        let s = self.serials.0;
        self.serials.0 += 1;
        Ok(s)
    }

    fn apply(&mut self, operation: Operation, now: Time) -> Result<Option<ViewStat>, String> {
        let serial = if operation.creates() {
            Some(self.next_serial()?)
        } else {
            None
        };
        let mut plan = self
            .op
            .workspace()
            .prepare_mutation(&self.view, operation, now, serial)
            .map_err(|e| format!("prepare mutation: {}", e.error))?;
        loop {
            let job = plan
                .job()
                .ok_or_else(|| "missing mutation owner stage".to_owned())?;
            let result = OverlayJobs::namespace(self.op.overlay(), job);
            match plan
                .accept(result)
                .map_err(|e| format!("accept mutation {:?}: {e}", plan.operation()))?
            {
                Some(Outcome::Applied { publication, stat }) => {
                    self.op
                        .overlay()
                        .reply_attempted(publication)
                        .map_err(|e| format!("reply_attempted: {e}"))?;
                    return Ok(stat);
                }
                Some(Outcome::Unchanged { stat }) => return Ok(stat),
                None => plan
                    .supply(&self.view)
                    .map_err(|e| format!("supply base facts: {e}"))?,
            }
        }
    }
}

impl Drop for SyncSession<'_> {
    fn drop(&mut self) {
        let _ = self
            .op
            .overlay()
            .release_base_source(self.workspace.route(), self.view.source());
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

fn parent_serial(manifest: &Manifest, parent_rel: &[u8]) -> Result<u64, String> {
    if parent_rel.is_empty() {
        return Ok(manifest.root_serial);
    }
    manifest
        .entries
        .get(parent_rel)
        .map(|e| e.serial)
        .ok_or_else(|| {
            format!(
                "missing parent serial for {}",
                String::from_utf8_lossy(parent_rel)
            )
        })
}

fn path_name(bytes: &[u8]) -> Result<PathName, String> {
    let text =
        std::str::from_utf8(bytes).map_err(|_| format!("non-utf8 path component {:?}", bytes))?;
    PathName::new(text).map_err(|e| format!("invalid name {text:?}: {e}"))
}

fn join_os_path(root: &Path, rel: &[u8]) -> PathBuf {
    let mut p = root.to_path_buf();
    for part in rel.split(|b| *b == b'/') {
        p.push(OsStr::from_bytes(part));
    }
    p
}

fn entry_time(entry: &ManifestEntry) -> Time {
    Time {
        seconds: entry.mtime_sec,
        nanoseconds: entry.mtime_nsec,
    }
}

fn now_time() -> Time {
    let dur = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    Time {
        seconds: dur.as_secs() as i64,
        nanoseconds: dur.subsec_nanos(),
    }
}

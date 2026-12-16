//! Batched extraction of a committed `BaseView` tree into a mounted APFSX
//! Workspace root, and full reset after merged installs.
use super::manifest::{EntryKind, Manifest, ManifestEntry};
use layerfs_content::{
    file::{
        classify, mapping::decode_chunk_payload, whole_file_payload, ExtentCursor, FileContent,
    },
    filesystem::{
        tree::attribute::{read_portable, AttributeReadWork, PortableMetadata},
        SymlinkTarget,
    },
    object::inode_leaf::{InodeKind, InodeMetadata, InodeValue},
    AuthenticatedObjects, ObjectId,
};
use layerfs_telemetry::timer::Timing;
use layerfs_vfs::BaseView;
use std::{
    collections::{BTreeMap, HashMap},
    ffi::OsStr,
    fs::{self, File, Permissions},
    io::{BufWriter, Seek, SeekFrom, Write},
    os::unix::{
        ffi::OsStrExt,
        fs::{symlink, MetadataExt, PermissionsExt},
    },
    path::{Path, PathBuf},
};

const LIST_ENTRIES: usize = 1024;
const LIST_BYTES: usize = 1024 * 1024;
const ROOT_BATCH: usize = 256;
const CHUNK_BATCH: usize = 128;

pub(super) struct FileTask {
    pub(super) rel: Vec<u8>,
    pub(super) path: PathBuf,
    pub(super) serial: u64,
    pub(super) content_root: ObjectId,
    pub(super) mode: u32,
    pub(super) mtime_sec: i64,
    pub(super) mtime_nsec: u32,
}

/// Extracts the full committed tree of `base` into empty `work_dir` using
/// batched `AuthenticatedObjects::read_canonical_batch` reads and returns the
/// exact on-disk `Manifest`.
pub(crate) fn materialize_root(
    base: &BaseView,
    objects: &dyn AuthenticatedObjects,
    work_dir: &Path,
) -> Result<Manifest, String> {
    let root_serial = base.root().root_inode().serial();
    let root_val = base
        .inode(root_serial)
        .map_err(|e| format!("materialize root inode: {e}"))?
        .value;
    let mut attr_work = AttributeReadWork::default();
    let root_meta_p = portable_of(objects, root_val, &mut attr_work)?;

    let mut stack: Vec<(u64, Vec<u8>, PathBuf)> = vec![(root_serial, Vec::new(), work_dir.into())];
    let mut dirs: Vec<(Vec<u8>, PathBuf, u64, u32, i64, u32)> = Vec::new();
    let mut files: Vec<FileTask> = Vec::new();
    let mut hardlinks: Vec<(Vec<u8>, PathBuf, PathBuf, u64)> = Vec::new();
    let mut symlinks: Vec<(Vec<u8>, PathBuf, u64, ObjectId, i64, u32)> = Vec::new();
    let mut created_files: HashMap<u64, PathBuf> = HashMap::new();

    while let Some((dir_serial, dir_rel, dir_path)) = stack.pop() {
        let mut after: Option<Vec<u8>> = None;
        loop {
            let page = base
                .list_after_bytes(dir_serial, after.as_deref(), LIST_ENTRIES, LIST_BYTES)
                .map_err(|e| format!("materialize list dir {dir_serial}: {e}"))?;
            if page.entries.is_empty() {
                break;
            }
            let serials: Vec<u64> = page.entries.iter().map(|(_, s)| *s).collect();
            let values = base
                .values(&serials)
                .map_err(|e| format!("materialize values: {e}"))?;
            for ((name, serial), value) in page.entries.into_iter().zip(values) {
                let value = value.ok_or_else(|| format!("missing inode {serial}"))?;
                let nb = name.as_str().as_bytes();
                let child_rel = join_rel(&dir_rel, nb);
                let child_path = dir_path.join(OsStr::from_bytes(nb));
                let meta = portable_of(objects, value, &mut attr_work)?;
                match value.kind {
                    InodeKind::Directory => {
                        fs::create_dir(&child_path)
                            .map_err(|e| format!("mkdir {}: {e}", child_path.display()))?;
                        dirs.push((
                            child_rel.clone(),
                            child_path.clone(),
                            serial,
                            meta.mode & 0o1777,
                            meta.mtime_seconds,
                            meta.mtime_nanoseconds,
                        ));
                        stack.push((serial, child_rel, child_path));
                    }
                    InodeKind::RegularFile => {
                        if let Some(first) = created_files.get(&serial) {
                            hardlinks.push((child_rel, child_path, first.clone(), serial));
                        } else {
                            created_files.insert(serial, child_path.clone());
                            files.push(FileTask {
                                rel: child_rel,
                                path: child_path,
                                serial,
                                content_root: value.content_root,
                                mode: meta.mode & 0o777,
                                mtime_sec: meta.mtime_seconds,
                                mtime_nsec: meta.mtime_nanoseconds,
                            });
                        }
                    }
                    InodeKind::Symlink => symlinks.push((
                        child_rel,
                        child_path,
                        serial,
                        value.content_root,
                        meta.mtime_seconds,
                        meta.mtime_nanoseconds,
                    )),
                }
            }
            after = page.continuation.map(|n| n.as_str().as_bytes().to_vec());
            if after.is_none() {
                break;
            }
        }
    }

    let mut entries = BTreeMap::new();
    if !files.is_empty() {
        materialize_files(objects, files, &mut entries)?;
    }

    let mut linked_serials: HashMap<u64, (i64, u32)> = HashMap::new();
    for (rel, path, target_path, serial) in hardlinks {
        fs::hard_link(&target_path, &path).map_err(|e| {
            format!(
                "hard_link {} -> {}: {e}",
                target_path.display(),
                path.display()
            )
        })?;
        let meta =
            fs::symlink_metadata(&path).map_err(|e| format!("lstat {}: {e}", path.display()))?;
        let entry = ManifestEntry::from_meta(serial, EntryKind::File, &meta, None);
        linked_serials.insert(serial, (entry.ctime_sec, entry.ctime_nsec));
        entries.insert(rel, entry);
    }
    if !linked_serials.is_empty() {
        for entry in entries.values_mut() {
            if let Some(&(cs, cns)) = linked_serials.get(&entry.serial) {
                entry.ctime_sec = cs;
                entry.ctime_nsec = cns;
            }
        }
    }

    for wave in symlinks.chunks(ROOT_BATCH) {
        let ids: Vec<ObjectId> = wave.iter().map(|s| s.3).collect();
        let raw_objs = objects
            .read_canonical_batch(&ids)
            .map_err(|e| format!("materialize readlink batch: {e}"))?;
        for ((rel, path, serial, _, m_s, m_ns), canonical) in wave.iter().zip(raw_objs) {
            let target_bytes = SymlinkTarget::decode(&canonical)
                .map_err(|e| format!("decode symlink {}: {e}", path.display()))?
                .as_bytes()
                .to_vec();
            symlink(OsStr::from_bytes(&target_bytes), path)
                .map_err(|e| format!("symlink {}: {e}", path.display()))?;
            layerfs_os::process::set_mtime_nofollow(path, *m_s, *m_ns)
                .map_err(|e| format!("utimens {}: {e}", path.display()))?;
            let meta =
                fs::symlink_metadata(path).map_err(|e| format!("lstat {}: {e}", path.display()))?;
            entries.insert(
                rel.clone(),
                ManifestEntry::from_meta(*serial, EntryKind::Symlink, &meta, Some(target_bytes)),
            );
        }
    }

    for (rel, path, serial, mode, m_s, m_ns) in dirs.into_iter().rev() {
        fs::set_permissions(&path, Permissions::from_mode(mode))
            .map_err(|e| format!("chmod dir {}: {e}", path.display()))?;
        layerfs_os::process::set_mtime_nofollow(&path, m_s, m_ns)
            .map_err(|e| format!("utimens dir {}: {e}", path.display()))?;
        let meta =
            fs::symlink_metadata(&path).map_err(|e| format!("lstat {}: {e}", path.display()))?;
        entries.insert(
            rel,
            ManifestEntry::from_meta(serial, EntryKind::Dir, &meta, None),
        );
    }

    fs::set_permissions(work_dir, Permissions::from_mode(root_meta_p.mode & 0o1777))
        .map_err(|e| format!("chmod root {}: {e}", work_dir.display()))?;
    layerfs_os::process::set_mtime_nofollow(
        work_dir,
        root_meta_p.mtime_seconds,
        root_meta_p.mtime_nanoseconds,
    )
    .map_err(|e| format!("utimens root {}: {e}", work_dir.display()))?;
    let root_meta = fs::symlink_metadata(work_dir)
        .map_err(|e| format!("lstat root {}: {e}", work_dir.display()))?;
    Ok(Manifest {
        root_serial,
        root_mode: root_meta.mode() & 0o1777,
        root_mtime_sec: root_meta.mtime(),
        root_mtime_nsec: u32::try_from(root_meta.mtime_nsec()).unwrap_or(0),
        entries,
    })
}

pub(super) fn portable_of(
    objects: &dyn AuthenticatedObjects,
    value: InodeValue,
    work: &mut AttributeReadWork,
) -> Result<PortableMetadata, String> {
    match value.metadata_root {
        InodeMetadata::Inline(meta) => Ok(meta),
        InodeMetadata::Root(_) => read_portable(objects, value.metadata_root, value.kind, work)
            .map_err(|e| format!("read portable metadata: {e}")),
    }
}

pub(super) fn materialize_files(
    objects: &dyn AuthenticatedObjects,
    files: Vec<FileTask>,
    entries: &mut BTreeMap<Vec<u8>, ManifestEntry>,
) -> Result<(), String> {
    let mut iter = files.into_iter();
    loop {
        let wave: Vec<FileTask> = iter.by_ref().take(ROOT_BATCH).collect();
        if wave.is_empty() {
            break;
        }
        let ids: Vec<ObjectId> = wave.iter().map(|f| f.content_root).collect();
        let canonicals = objects
            .read_canonical_batch(&ids)
            .map_err(|e| format!("materialize file roots: {e}"))?;
        for (task, canonical) in wave.into_iter().zip(canonicals) {
            let (rel, entry) = write_one_file(objects, task, &canonical)?;
            entries.insert(rel, entry);
        }
    }
    Ok(())
}

fn write_one_file(
    objects: &dyn AuthenticatedObjects,
    task: FileTask,
    canonical: &[u8],
) -> Result<(Vec<u8>, ManifestEntry), String> {
    let mut file =
        File::create(&task.path).map_err(|e| format!("create {}: {e}", task.path.display()))?;
    match classify(canonical).map_err(|e| format!("classify {}: {e}", task.path.display()))? {
        FileContent::WholeFile { .. } => {
            let payload = whole_file_payload(canonical)
                .map_err(|e| format!("whole payload {}: {e}", task.path.display()))?
                .ok_or_else(|| format!("expected whole-file payload at {}", task.path.display()))?;
            if !payload.is_empty() {
                file.write_all(payload)
                    .map_err(|e| format!("write {}: {e}", task.path.display()))?;
            }
        }
        FileContent::Chunked(state) => {
            let logical_len = state.logical_len;
            if logical_len > 0 {
                let mut cursor = ExtentCursor::new(state);
                let mut extents = Vec::new();
                Timing::disabled("apfs.extents", |scope| {
                    while let Some(ext) = cursor.next(objects, scope)? {
                        extents.push(ext);
                    }
                    Ok::<_, layerfs_content::ContentError>(())
                })
                .0
                .map_err(|e| format!("walk extents {}: {e}", task.path.display()))?;

                let mut out = BufWriter::with_capacity(1024 * 1024, &mut file);
                let mut pos = 0u64;
                for wave in extents.chunks(CHUNK_BATCH) {
                    let ids: Vec<ObjectId> = wave.iter().map(|e| e.chunk).collect();
                    let canonicals = objects
                        .read_canonical_batch(&ids)
                        .map_err(|e| format!("read chunks {}: {e}", task.path.display()))?;
                    for (ext, raw) in wave.iter().zip(canonicals) {
                        let val = layerfs_content::object::decode_bytes_object(&raw)
                            .map_err(|e| format!("decode object: {e}"))?;
                        let payload =
                            decode_chunk_payload(val).map_err(|e| format!("decode chunk: {e}"))?;
                        let start = ext.chunk_offset as usize;
                        let end = start.saturating_add(ext.length as usize);
                        let slice = payload
                            .get(start..end)
                            .ok_or_else(|| "chunk extent out of range".to_owned())?;
                        if ext.offset != pos {
                            out.flush().map_err(|e| format!("flush: {e}"))?;
                            out.seek(SeekFrom::Start(ext.offset))
                                .map_err(|e| format!("seek {}: {e}", ext.offset))?;
                            pos = ext.offset;
                        }
                        out.write_all(slice)
                            .map_err(|e| format!("write at {}: {e}", ext.offset))?;
                        pos += slice.len() as u64;
                    }
                }
                out.flush().map_err(|e| format!("flush: {e}"))?;
                drop(out);
                if file.metadata().is_ok_and(|m| m.len() < logical_len) {
                    file.set_len(logical_len)
                        .map_err(|e| format!("truncate {}: {e}", task.path.display()))?;
                }
            }
        }
    }
    file.set_permissions(Permissions::from_mode(task.mode & 0o777))
        .map_err(|e| format!("fchmod {}: {e}", task.path.display()))?;
    layerfs_os::process::set_mtime_fd(&file, task.mtime_sec, task.mtime_nsec)
        .map_err(|e| format!("futimens {}: {e}", task.path.display()))?;
    let meta = file
        .metadata()
        .map_err(|e| format!("fstat {}: {e}", task.path.display()))?;
    Ok((
        task.rel,
        ManifestEntry::from_meta(task.serial, EntryKind::File, &meta, None),
    ))
}

/// Replaces the contents of `work_dir` with `base` after a merged Commit
/// installs a root different from what the Workspace previously showed.
pub(crate) fn reset_to_installed(
    base: &BaseView,
    objects: &dyn AuthenticatedObjects,
    work_dir: &Path,
) -> Result<Manifest, String> {
    clear_dir_contents(work_dir)?;
    materialize_root(base, objects, work_dir)
}

pub(super) fn clear_dir_contents(dir: &Path) -> Result<(), String> {
    let _ = fs::set_permissions(dir, Permissions::from_mode(0o755));
    let rd = fs::read_dir(dir).map_err(|e| format!("read_dir {}: {e}", dir.display()))?;
    for entry in rd {
        let entry = entry.map_err(|e| format!("read_dir entry: {e}"))?;
        let path = entry.path();
        let meta =
            fs::symlink_metadata(&path).map_err(|e| format!("lstat {}: {e}", path.display()))?;
        if meta.is_dir() {
            clear_dir_contents(&path)?;
            fs::remove_dir(&path).map_err(|e| format!("rmdir {}: {e}", path.display()))?;
        } else {
            fs::remove_file(&path).map_err(|e| format!("unlink {}: {e}", path.display()))?;
        }
    }
    Ok(())
}

pub(crate) fn join_rel(dir_rel: &[u8], name: &[u8]) -> Vec<u8> {
    if dir_rel.is_empty() {
        name.to_vec()
    } else {
        let mut out = Vec::with_capacity(dir_rel.len() + 1 + name.len());
        out.extend_from_slice(dir_rel);
        out.push(b'/');
        out.extend_from_slice(name);
        out
    }
}

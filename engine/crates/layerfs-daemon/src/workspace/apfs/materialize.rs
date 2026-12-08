//! Exact extraction of a committed `BaseView` tree into a mounted APFSX
//! Workspace root and reconciliation after merged installs.
use super::manifest::{EntryKind, Manifest, ManifestEntry};
use layerfs_content::object::inode_leaf::InodeKind;
use layerfs_vfs::BaseView;
use std::{
    collections::{BTreeMap, HashMap},
    ffi::OsStr,
    fs::{self, File, Permissions},
    io::{BufWriter, Write},
    os::unix::{
        ffi::OsStrExt,
        fs::{symlink, MetadataExt, PermissionsExt},
    },
    path::{Path, PathBuf},
};

const STREAM_CHUNK: u64 = 4 * 1024 * 1024;
const LIST_ENTRIES: usize = 1024;
const LIST_BYTES: usize = 1024 * 1024;

struct DirFinish {
    rel: Vec<u8>,
    path: PathBuf,
    serial: u64,
    mode: u32,
    mtime_sec: i64,
    mtime_nsec: u32,
}

struct RecordedEntry {
    rel: Vec<u8>,
    path: PathBuf,
    serial: u64,
    kind: EntryKind,
    link_target: Option<Vec<u8>>,
}

/// Extracts the full committed tree of `base` into empty `work_dir` and
/// returns a `Manifest` fingerprinted against the final on-disk `lstat`s.
pub(crate) fn materialize_root(base: &BaseView, work_dir: &Path) -> Result<Manifest, String> {
    let root_serial = base.root().root_inode().serial();
    let root_stat = base
        .stat(root_serial)
        .map_err(|e| format!("materialize root stat: {e}"))?;
    let mut stack: Vec<(u64, Vec<u8>, PathBuf)> = vec![(root_serial, Vec::new(), work_dir.into())];
    let mut dir_finish: Vec<DirFinish> = Vec::new();
    let mut recorded: Vec<RecordedEntry> = Vec::new();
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
                let name_bytes = name.as_str().as_bytes();
                let child_rel = join_rel(&dir_rel, name_bytes);
                let child_path = dir_path.join(OsStr::from_bytes(name_bytes));
                let stat = base
                    .stat(serial)
                    .map_err(|e| format!("materialize stat {serial}: {e}"))?;
                let meta = stat.metadata;
                match value.kind {
                    InodeKind::Directory => {
                        fs::create_dir(&child_path)
                            .map_err(|e| format!("mkdir {}: {e}", child_path.display()))?;
                        fs::set_permissions(&child_path, Permissions::from_mode(0o755))
                            .map_err(|e| format!("chmod {}: {e}", child_path.display()))?;
                        dir_finish.push(DirFinish {
                            rel: child_rel.clone(),
                            path: child_path.clone(),
                            serial,
                            mode: meta.mode & 0o1777,
                            mtime_sec: meta.mtime_seconds,
                            mtime_nsec: meta.mtime_nanoseconds,
                        });
                        stack.push((serial, child_rel, child_path));
                    }
                    InodeKind::RegularFile => {
                        if let Some(first) = created_files.get(&serial) {
                            fs::hard_link(first, &child_path).map_err(|e| {
                                format!(
                                    "hard_link {} -> {}: {e}",
                                    first.display(),
                                    child_path.display()
                                )
                            })?;
                        } else {
                            write_base_file(base, value.content_root.to_bytes(), &child_path)?;
                            fs::set_permissions(
                                &child_path,
                                Permissions::from_mode(meta.mode & 0o777),
                            )
                            .map_err(|e| format!("chmod {}: {e}", child_path.display()))?;
                            layerfs_os::process::set_mtime_nofollow(
                                &child_path,
                                meta.mtime_seconds,
                                meta.mtime_nanoseconds,
                            )
                            .map_err(|e| format!("utimens {}: {e}", child_path.display()))?;
                            created_files.insert(serial, child_path.clone());
                        }
                        recorded.push(RecordedEntry {
                            rel: child_rel,
                            path: child_path,
                            serial,
                            kind: EntryKind::File,
                            link_target: None,
                        });
                    }
                    InodeKind::Symlink => {
                        let target = base
                            .readlink(serial)
                            .map_err(|e| format!("readlink {serial}: {e}"))?;
                        let target_bytes = target.as_bytes().to_vec();
                        symlink(OsStr::from_bytes(&target_bytes), &child_path)
                            .map_err(|e| format!("symlink {}: {e}", child_path.display()))?;
                        layerfs_os::process::set_mtime_nofollow(
                            &child_path,
                            meta.mtime_seconds,
                            meta.mtime_nanoseconds,
                        )
                        .map_err(|e| format!("utimens {}: {e}", child_path.display()))?;
                        recorded.push(RecordedEntry {
                            rel: child_rel,
                            path: child_path,
                            serial,
                            kind: EntryKind::Symlink,
                            link_target: Some(target_bytes),
                        });
                    }
                }
            }
            match page.continuation {
                Some(next) => after = Some(next.as_str().as_bytes().to_vec()),
                None => break,
            }
        }
    }

    // Capture final file & symlink lstats BEFORE applying restrictive
    // directory modes (e.g. 0555/0000) so children remain reachable.
    let mut entries = BTreeMap::new();
    for item in recorded {
        let meta = fs::symlink_metadata(&item.path)
            .map_err(|e| format!("lstat {}: {e}", item.path.display()))?;
        entries.insert(
            item.rel,
            ManifestEntry::from_meta(item.serial, item.kind, &meta, item.link_target),
        );
    }

    // Apply directory permissions and mtimes bottom-up (deepest first),
    // recording each directory's final lstat before its parent is restricted.
    for dir in dir_finish.into_iter().rev() {
        fs::set_permissions(&dir.path, Permissions::from_mode(dir.mode))
            .map_err(|e| format!("chmod dir {}: {e}", dir.path.display()))?;
        layerfs_os::process::set_mtime_nofollow(&dir.path, dir.mtime_sec, dir.mtime_nsec)
            .map_err(|e| format!("utimens dir {}: {e}", dir.path.display()))?;
        let meta = fs::symlink_metadata(&dir.path)
            .map_err(|e| format!("lstat {}: {e}", dir.path.display()))?;
        entries.insert(
            dir.rel,
            ManifestEntry::from_meta(dir.serial, EntryKind::Dir, &meta, None),
        );
    }
    let root_mode = root_stat.metadata.mode & 0o1777;
    fs::set_permissions(work_dir, Permissions::from_mode(root_mode))
        .map_err(|e| format!("chmod root {}: {e}", work_dir.display()))?;
    layerfs_os::process::set_mtime_nofollow(
        work_dir,
        root_stat.metadata.mtime_seconds,
        root_stat.metadata.mtime_nanoseconds,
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

/// Replaces the contents of `work_dir` with `base` after a merged Commit
/// installs a root different from what the Workspace previously showed.
pub(crate) fn reset_to_installed(base: &BaseView, work_dir: &Path) -> Result<Manifest, String> {
    clear_dir_contents(work_dir)?;
    materialize_root(base, work_dir)
}

fn clear_dir_contents(dir: &Path) -> Result<(), String> {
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

fn write_base_file(base: &BaseView, content_root: [u8; 32], dst: &Path) -> Result<(), String> {
    let content = base
        .content(content_root)
        .map_err(|e| format!("open base content {}: {e}", dst.display()))?;
    let total = content.length();
    let file = File::create(dst).map_err(|e| format!("create {}: {e}", dst.display()))?;
    if total == 0 {
        return Ok(());
    }
    let buf_cap = usize::try_from(total.min(1024 * 1024)).unwrap_or(1024 * 1024);
    let mut writer = BufWriter::with_capacity(buf_cap, file);
    let mut offset = 0u64;
    while offset < total {
        let len = (total - offset).min(STREAM_CHUNK);
        content
            .read(offset, len, &mut writer)
            .map_err(|e| format!("read base content {} at {offset}: {e}", dst.display()))?;
        offset += len;
    }
    writer
        .flush()
        .map_err(|e| format!("flush {}: {e}", dst.display()))?;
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

//! Fast pipelined batched extraction of a committed `BaseView` tree directly
//! into a mounted APFSX Workspace root, and reconciliation after merged installs.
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
    io::Write,
    os::unix::{
        ffi::OsStrExt,
        fs::{symlink, FileExt, MetadataExt, PermissionsExt},
    },
    path::{Path, PathBuf},
    sync::{mpsc, Arc, Mutex},
};

const LIST_ENTRIES: usize = 1024;
const LIST_BYTES: usize = 1024 * 1024;
const ROOT_BATCH: usize = 256;
const CHUNK_BATCH: usize = 128;
const MAX_WRITERS: usize = 6;
const CHANNEL_BOUND: usize = 16;

struct DirFinish {
    rel: Vec<u8>,
    path: PathBuf,
    serial: u64,
    mode: u32,
    mtime_sec: i64,
    mtime_nsec: u32,
}

pub(super) struct FileTask {
    pub(super) rel: Vec<u8>,
    pub(super) path: PathBuf,
    pub(super) serial: u64,
    pub(super) content_root: ObjectId,
    pub(super) mode: u32,
    pub(super) mtime_sec: i64,
    pub(super) mtime_nsec: u32,
}

struct HardlinkTask {
    rel: Vec<u8>,
    path: PathBuf,
    target_path: PathBuf,
    serial: u64,
}

struct SymlinkTask {
    rel: Vec<u8>,
    path: PathBuf,
    serial: u64,
    content_root: ObjectId,
    mtime_sec: i64,
    mtime_nsec: u32,
}

struct WholeWriteJob {
    rel: Vec<u8>,
    path: PathBuf,
    serial: u64,
    mode: u32,
    mtime_sec: i64,
    mtime_nsec: u32,
    canonical: Vec<u8>,
}

struct ChunkWriteJob {
    file: Arc<File>,
    offset: u64,
    chunk_offset: u32,
    length: u32,
    canonical: Vec<u8>,
}

/// Extracts the full committed tree of `base` into empty `work_dir` using
/// batched `AuthenticatedObjects::read_canonical_batch` reads pipelined with
/// parallel APFS file writers, and returns the exact on-disk `Manifest`.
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
    let mut dir_finish: Vec<DirFinish> = Vec::new();
    let mut files: Vec<FileTask> = Vec::new();
    let mut hardlinks: Vec<HardlinkTask> = Vec::new();
    let mut symlinks: Vec<SymlinkTask> = Vec::new();
    let mut created_files: HashMap<u64, PathBuf> = HashMap::new();

    // 1. Walk tree metadata in batched directory & inode waves; create dirs.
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
                let meta = portable_of(objects, value, &mut attr_work)?;
                match value.kind {
                    InodeKind::Directory => {
                        fs::create_dir(&child_path)
                            .map_err(|e| format!("mkdir {}: {e}", child_path.display()))?;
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
                            hardlinks.push(HardlinkTask {
                                rel: child_rel,
                                path: child_path,
                                target_path: first.clone(),
                                serial,
                            });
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
                    InodeKind::Symlink => {
                        symlinks.push(SymlinkTask {
                            rel: child_rel,
                            path: child_path,
                            serial,
                            content_root: value.content_root,
                            mtime_sec: meta.mtime_seconds,
                            mtime_nsec: meta.mtime_nanoseconds,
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

    let mut entries = BTreeMap::new();

    // 2. Materialize regular files in batched Store reads + parallel APFS writes.
    if !files.is_empty() {
        materialize_files(objects, files, &mut entries)?;
    }

    // 3. Create hardlinks after target regular files exist. Creating a hardlink
    // bumps the shared inode's st_nlink and updates its st_ctime, so refresh
    // ctime on every manifest entry sharing that serial after all links exist.
    let mut linked_serials: HashMap<u64, (i64, u32)> = HashMap::new();
    for hl in hardlinks {
        fs::hard_link(&hl.target_path, &hl.path).map_err(|e| {
            format!(
                "hard_link {} -> {}: {e}",
                hl.target_path.display(),
                hl.path.display()
            )
        })?;
        let meta = fs::symlink_metadata(&hl.path)
            .map_err(|e| format!("lstat {}: {e}", hl.path.display()))?;
        let entry = ManifestEntry::from_meta(hl.serial, EntryKind::File, &meta, None);
        linked_serials.insert(hl.serial, (entry.ctime_sec, entry.ctime_nsec));
        entries.insert(hl.rel, entry);
    }
    if !linked_serials.is_empty() {
        for entry in entries.values_mut() {
            if let Some(&(cs, cns)) = linked_serials.get(&entry.serial) {
                entry.ctime_sec = cs;
                entry.ctime_nsec = cns;
            }
        }
    }

    // 4. Materialize symlinks with batched Store reads.
    for wave in symlinks.chunks(ROOT_BATCH) {
        let ids: Vec<ObjectId> = wave.iter().map(|s| s.content_root).collect();
        let raw_objs = objects
            .read_canonical_batch(&ids)
            .map_err(|e| format!("materialize readlink batch: {e}"))?;
        for (sym, canonical) in wave.iter().zip(raw_objs) {
            let target = SymlinkTarget::decode(&canonical)
                .map_err(|e| format!("decode symlink {}: {e}", sym.path.display()))?;
            let target_bytes = target.as_bytes().to_vec();
            symlink(OsStr::from_bytes(&target_bytes), &sym.path)
                .map_err(|e| format!("symlink {}: {e}", sym.path.display()))?;
            layerfs_os::process::set_mtime_nofollow(&sym.path, sym.mtime_sec, sym.mtime_nsec)
                .map_err(|e| format!("utimens {}: {e}", sym.path.display()))?;
            let meta = fs::symlink_metadata(&sym.path)
                .map_err(|e| format!("lstat {}: {e}", sym.path.display()))?;
            entries.insert(
                sym.rel.clone(),
                ManifestEntry::from_meta(sym.serial, EntryKind::Symlink, &meta, Some(target_bytes)),
            );
        }
    }

    // 5. Apply directory permissions & mtimes bottom-up (deepest first).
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

    let root_mode = root_meta_p.mode & 0o1777;
    fs::set_permissions(work_dir, Permissions::from_mode(root_mode))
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
    if files.len() <= 8 {
        // Tiny tree (e.g. `empty`): avoid thread-spawn overhead completely.
        let ids: Vec<ObjectId> = files.iter().map(|f| f.content_root).collect();
        let canonicals = objects
            .read_canonical_batch(&ids)
            .map_err(|e| format!("materialize file roots: {e}"))?;
        for (task, canonical) in files.into_iter().zip(canonicals) {
            let entry = write_one_file(objects, task, canonical)?;
            entries.insert(entry.0, entry.1);
        }
        return Ok(());
    }

    let workers = std::thread::available_parallelism()
        .map(usize::from)
        .unwrap_or(4)
        .clamp(2, MAX_WRITERS);

    let mut chunked_tasks: Vec<(FileTask, layerfs_content::file::mapping::FileState)> = Vec::new();
    type CollectedEntries = Arc<Mutex<Vec<(Vec<u8>, ManifestEntry)>>>;
    let collected: CollectedEntries = Arc::new(Mutex::new(Vec::with_capacity(files.len())));

    // Pipeline batched Store root reads -> parallel whole-file writers.
    let whole_res: Result<(), String> = std::thread::scope(|scope| {
        use std::sync::atomic::{AtomicBool, Ordering};
        let (tx, rx) = mpsc::sync_channel::<Vec<WholeWriteJob>>(CHANNEL_BOUND);
        let rx = Arc::new(Mutex::new(rx));
        let failed = Arc::new(AtomicBool::new(false));
        let mut handles = Vec::with_capacity(workers);
        for idx in 0..workers {
            let rx_c = rx.clone();
            let col_c = collected.clone();
            let failed_c = failed.clone();
            let h = std::thread::Builder::new()
                .name(format!("layerfs-apfs-mat-{idx}"))
                .spawn_scoped(scope, move || -> Result<(), String> {
                    let mut local = Vec::new();
                    while !failed_c.load(Ordering::Acquire) {
                        let batch = {
                            let guard = rx_c
                                .lock()
                                .map_err(|_| "materialize receiver poisoned".to_owned())?;
                            guard.recv()
                        };
                        let Ok(batch) = batch else { break };
                        for job in batch {
                            match write_whole_job(job) {
                                Ok(entry) => local.push(entry),
                                Err(e) => {
                                    failed_c.store(true, Ordering::Release);
                                    return Err(e);
                                }
                            }
                        }
                    }
                    if !local.is_empty() && !failed_c.load(Ordering::Acquire) {
                        let mut guard = col_c
                            .lock()
                            .map_err(|_| "materialize entries poisoned".to_owned())?;
                        guard.extend(local);
                    }
                    Ok(())
                })
                .map_err(|e| format!("spawn materialize worker: {e}"))?;
            handles.push(h);
        }
        // Drop producer's `rx` clone so `tx.send` cannot deadlock if workers exit early.
        drop(rx);

        let mut pending: Vec<WholeWriteJob> = Vec::with_capacity(32);
        let mut iter = files.into_iter();
        let mut read_err: Option<String> = None;
        loop {
            if failed.load(Ordering::Acquire) {
                break;
            }
            let wave: Vec<FileTask> = iter.by_ref().take(ROOT_BATCH).collect();
            if wave.is_empty() {
                break;
            }
            let ids: Vec<ObjectId> = wave.iter().map(|f| f.content_root).collect();
            let canonicals = match objects.read_canonical_batch(&ids) {
                Ok(c) => c,
                Err(e) => {
                    read_err = Some(format!("materialize file roots: {e}"));
                    break;
                }
            };
            for (task, canonical) in wave.into_iter().zip(canonicals) {
                match classify(&canonical) {
                    Ok(FileContent::WholeFile { .. }) => {
                        pending.push(WholeWriteJob {
                            rel: task.rel,
                            path: task.path,
                            serial: task.serial,
                            mode: task.mode,
                            mtime_sec: task.mtime_sec,
                            mtime_nsec: task.mtime_nsec,
                            canonical,
                        });
                        if pending.len() >= 32 {
                            let batch = std::mem::replace(&mut pending, Vec::with_capacity(32));
                            if tx.send(batch).is_err() {
                                break;
                            }
                        }
                    }
                    Ok(FileContent::Chunked(state)) => {
                        chunked_tasks.push((task, state));
                    }
                    Err(e) => {
                        read_err = Some(format!("classify {}: {e}", task.path.display()));
                        break;
                    }
                }
            }
            if read_err.is_some() {
                break;
            }
        }
        if read_err.is_none() && !pending.is_empty() {
            let _ = tx.send(pending);
        }
        drop(tx);
        let mut worker_err: Option<String> = None;
        for h in handles {
            match h.join() {
                Ok(Ok(())) => {}
                Ok(Err(e)) if worker_err.is_none() => worker_err = Some(e),
                Err(_) if worker_err.is_none() => {
                    worker_err = Some("materialize worker panicked".to_owned())
                }
                _ => {}
            }
        }
        if let Some(e) = read_err.or(worker_err) {
            return Err(e);
        }
        Ok(())
    });
    whole_res?;

    if let Ok(mut guard) = collected.lock() {
        for (rel, entry) in guard.drain(..) {
            entries.insert(rel, entry);
        }
    }

    // Materialize chunked files in one pipelined batched pass across all
    // chunked files (so repos with many medium chunked blobs get full
    // Store-batching + parallel pwrite overlap too).
    if !chunked_tasks.is_empty() {
        materialize_chunked_batch(objects, chunked_tasks, entries)?;
    }
    Ok(())
}

fn materialize_chunked_batch(
    objects: &dyn AuthenticatedObjects,
    tasks: Vec<(FileTask, layerfs_content::file::mapping::FileState)>,
    entries: &mut BTreeMap<Vec<u8>, ManifestEntry>,
) -> Result<(), String> {
    if tasks.len() == 1 {
        let (task, state) = tasks.into_iter().next().unwrap();
        let entry = materialize_chunked_file(objects, task, state)?;
        entries.insert(entry.0, entry.1);
        return Ok(());
    }

    struct OpenChunked {
        task: FileTask,
        file: Arc<File>,
        logical_len: u64,
    }
    struct PendingExtent {
        file: Arc<File>,
        offset: u64,
        chunk_offset: u32,
        length: u32,
        chunk: ObjectId,
    }

    let mut opened: Vec<OpenChunked> = Vec::with_capacity(tasks.len());
    let mut extents: Vec<PendingExtent> = Vec::new();
    for (task, state) in tasks {
        let file =
            File::create(&task.path).map_err(|e| format!("create {}: {e}", task.path.display()))?;
        if state.logical_len == 0 {
            let entry = finish_fd(
                file,
                &task.path,
                task.rel,
                task.serial,
                task.mode,
                task.mtime_sec,
                task.mtime_nsec,
            )?;
            entries.insert(entry.0, entry.1);
            continue;
        }
        // Note: avoid pre-allocating with `set_len` before writing on APFS,
        // which turns sequential writes into sparse-hole CoW extent splits.
        let file = Arc::new(file);
        let logical_len = state.logical_len;
        let mut cursor = ExtentCursor::new(state);
        Timing::disabled("apfs.extents", |scope| {
            while let Some(ext) = cursor.next(objects, scope)? {
                extents.push(PendingExtent {
                    file: file.clone(),
                    offset: ext.offset,
                    chunk_offset: ext.chunk_offset,
                    length: ext.length,
                    chunk: ext.chunk,
                });
            }
            Ok::<_, layerfs_content::ContentError>(())
        })
        .0
        .map_err(|e| format!("walk extents {}: {e}", task.path.display()))?;
        opened.push(OpenChunked {
            task,
            file,
            logical_len,
        });
    }

    if !extents.is_empty() {
        let workers = std::thread::available_parallelism()
            .map(usize::from)
            .unwrap_or(4)
            .clamp(2, 4);
        let pipe_res: Result<(), String> = std::thread::scope(|scope| {
            use std::sync::atomic::{AtomicBool, Ordering};
            let (tx, rx) = mpsc::sync_channel::<Vec<ChunkWriteJob>>(8);
            let rx = Arc::new(Mutex::new(rx));
            let failed = Arc::new(AtomicBool::new(false));
            let mut handles = Vec::with_capacity(workers);
            for idx in 0..workers {
                let rx_c = rx.clone();
                let failed_c = failed.clone();
                let h = std::thread::Builder::new()
                    .name(format!("layerfs-apfs-pwrite-{idx}"))
                    .spawn_scoped(scope, move || -> Result<(), String> {
                        while !failed_c.load(Ordering::Acquire) {
                            let batch = {
                                let guard = rx_c
                                    .lock()
                                    .map_err(|_| "chunk receiver poisoned".to_owned())?;
                                guard.recv()
                            };
                            let Ok(batch) = batch else { break };
                            for job in batch {
                                if let Err(e) = write_chunk_extent(
                                    &job.file,
                                    job.offset,
                                    job.chunk_offset,
                                    job.length,
                                    &job.canonical,
                                ) {
                                    failed_c.store(true, Ordering::Release);
                                    return Err(e);
                                }
                            }
                        }
                        Ok(())
                    })
                    .map_err(|e| format!("spawn pwrite worker: {e}"))?;
                handles.push(h);
            }
            // Drop producer's `rx` clone so `tx.send` cannot deadlock if workers exit early.
            drop(rx);

            let mut read_err: Option<String> = None;
            for wave in extents.chunks(CHUNK_BATCH) {
                if failed.load(Ordering::Acquire) {
                    break;
                }
                let ids: Vec<ObjectId> = wave.iter().map(|e| e.chunk).collect();
                let canonicals = match objects.read_canonical_batch(&ids) {
                    Ok(c) => c,
                    Err(e) => {
                        read_err = Some(format!("read chunk batch: {e}"));
                        break;
                    }
                };
                let mut jobs = Vec::with_capacity(32);
                for (ext, canonical) in wave.iter().zip(canonicals) {
                    jobs.push(ChunkWriteJob {
                        file: ext.file.clone(),
                        offset: ext.offset,
                        chunk_offset: ext.chunk_offset,
                        length: ext.length,
                        canonical,
                    });
                    if jobs.len() >= 32 {
                        let send_batch = std::mem::replace(&mut jobs, Vec::with_capacity(32));
                        if tx.send(send_batch).is_err() {
                            break;
                        }
                    }
                }
                if !jobs.is_empty() && tx.send(jobs).is_err() {
                    break;
                }
            }
            drop(tx);
            let mut worker_err: Option<String> = None;
            for h in handles {
                match h.join() {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) if worker_err.is_none() => worker_err = Some(e),
                    Err(_) if worker_err.is_none() => {
                        worker_err = Some("pwrite worker panicked".to_owned())
                    }
                    _ => {}
                }
            }
            if let Some(e) = read_err.or(worker_err) {
                return Err(e);
            }
            Ok(())
        });
        drop(extents);
        pipe_res?;
    }

    for item in opened {
        let file =
            Arc::try_unwrap(item.file).map_err(|_| "chunk file handle still shared".to_owned())?;
        if file.metadata().is_ok_and(|m| m.len() < item.logical_len) {
            file.set_len(item.logical_len)
                .map_err(|e| format!("truncate {}: {e}", item.task.path.display()))?;
        }
        let entry = finish_fd(
            file,
            &item.task.path,
            item.task.rel,
            item.task.serial,
            item.task.mode,
            item.task.mtime_sec,
            item.task.mtime_nsec,
        )?;
        entries.insert(entry.0, entry.1);
    }
    Ok(())
}

fn write_one_file(
    objects: &dyn AuthenticatedObjects,
    task: FileTask,
    canonical: Vec<u8>,
) -> Result<(Vec<u8>, ManifestEntry), String> {
    match classify(&canonical).map_err(|e| format!("classify {}: {e}", task.path.display()))? {
        FileContent::WholeFile { .. } => write_whole_job(WholeWriteJob {
            rel: task.rel,
            path: task.path,
            serial: task.serial,
            mode: task.mode,
            mtime_sec: task.mtime_sec,
            mtime_nsec: task.mtime_nsec,
            canonical,
        }),
        FileContent::Chunked(state) => materialize_chunked_file(objects, task, state),
    }
}

fn write_whole_job(job: WholeWriteJob) -> Result<(Vec<u8>, ManifestEntry), String> {
    let payload = whole_file_payload(&job.canonical)
        .map_err(|e| format!("whole payload {}: {e}", job.path.display()))?
        .ok_or_else(|| format!("expected whole-file payload at {}", job.path.display()))?;
    let mut file =
        File::create(&job.path).map_err(|e| format!("create {}: {e}", job.path.display()))?;
    if !payload.is_empty() {
        file.write_all(payload)
            .map_err(|e| format!("write {}: {e}", job.path.display()))?;
    }
    finish_fd(
        file,
        &job.path,
        job.rel,
        job.serial,
        job.mode,
        job.mtime_sec,
        job.mtime_nsec,
    )
}

fn materialize_chunked_file(
    objects: &dyn AuthenticatedObjects,
    task: FileTask,
    state: layerfs_content::file::mapping::FileState,
) -> Result<(Vec<u8>, ManifestEntry), String> {
    let mut file =
        File::create(&task.path).map_err(|e| format!("create {}: {e}", task.path.display()))?;
    let logical_len = state.logical_len;
    if logical_len == 0 {
        return finish_fd(
            file,
            &task.path,
            task.rel,
            task.serial,
            task.mode,
            task.mtime_sec,
            task.mtime_nsec,
        );
    }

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

    if extents.len() <= CHUNK_BATCH {
        let ids: Vec<ObjectId> = extents.iter().map(|e| e.chunk).collect();
        let canonicals = objects
            .read_canonical_batch(&ids)
            .map_err(|e| format!("read chunks {}: {e}", task.path.display()))?;
        let mut pos = 0u64;
        for (ext, canonical) in extents.into_iter().zip(canonicals) {
            write_chunk_seq(
                &mut file,
                &mut pos,
                ext.offset,
                ext.chunk_offset,
                ext.length,
                &canonical,
            )
            .map_err(|e| format!("write chunk {}: {e}", task.path.display()))?;
        }
    } else {
        // Large single file (e.g. 1 GiB): pipeline batched Store reads on the
        // calling thread into ONE sequential buffered writer thread so APFS
        // allocates contiguous extents without vnode rwlock contention or
        // sparse-hole CoW splitting.
        let file_ref = &mut file;
        let pipe_res: Result<(), String> = std::thread::scope(|scope| {
            type SeqWave = Vec<(u64, u32, u32, Vec<u8>)>;
            let (tx, rx) = mpsc::sync_channel::<SeqWave>(4);
            let writer = std::thread::Builder::new()
                .name("layerfs-apfs-seqw".into())
                .spawn_scoped(scope, move || -> Result<(), String> {
                    use std::io::{BufWriter, Seek, SeekFrom};
                    let mut out = BufWriter::with_capacity(4 * 1024 * 1024, file_ref);
                    let mut pos = 0u64;
                    while let Ok(wave) = rx.recv() {
                        for (offset, chunk_offset, length, canonical) in wave {
                            let value = layerfs_content::object::decode_bytes_object(&canonical)
                                .map_err(|e| format!("decode object: {e}"))?;
                            let payload = decode_chunk_payload(value)
                                .map_err(|e| format!("decode chunk: {e}"))?;
                            let start = chunk_offset as usize;
                            let end = start.saturating_add(length as usize);
                            let slice = payload
                                .get(start..end)
                                .ok_or_else(|| "chunk extent out of range".to_owned())?;
                            if offset != pos {
                                out.flush().map_err(|e| format!("flush: {e}"))?;
                                out.seek(SeekFrom::Start(offset))
                                    .map_err(|e| format!("seek {offset}: {e}"))?;
                                pos = offset;
                            }
                            out.write_all(slice)
                                .map_err(|e| format!("write at {offset}: {e}"))?;
                            pos += slice.len() as u64;
                        }
                    }
                    out.flush().map_err(|e| format!("flush: {e}"))?;
                    Ok(())
                })
                .map_err(|e| format!("spawn seq writer: {e}"))?;

            let mut read_err: Option<String> = None;
            for wave in extents.chunks(CHUNK_BATCH) {
                let ids: Vec<ObjectId> = wave.iter().map(|e| e.chunk).collect();
                let canonicals = match objects.read_canonical_batch(&ids) {
                    Ok(c) => c,
                    Err(e) => {
                        read_err = Some(format!("read chunks {}: {e}", task.path.display()));
                        break;
                    }
                };
                let jobs: SeqWave = wave
                    .iter()
                    .zip(canonicals)
                    .map(|(ext, canonical)| (ext.offset, ext.chunk_offset, ext.length, canonical))
                    .collect();
                if tx.send(jobs).is_err() {
                    break;
                }
            }
            drop(tx);
            let write_res = writer
                .join()
                .map_err(|_| "seq writer panicked".to_owned())?;
            if let Some(e) = read_err {
                return Err(e);
            }
            write_res
        });
        pipe_res?;
    }

    if file.metadata().is_ok_and(|m| m.len() < logical_len) {
        file.set_len(logical_len)
            .map_err(|e| format!("truncate {}: {e}", task.path.display()))?;
    }
    finish_fd(
        file,
        &task.path,
        task.rel,
        task.serial,
        task.mode,
        task.mtime_sec,
        task.mtime_nsec,
    )
}

fn write_chunk_seq(
    file: &mut File,
    pos: &mut u64,
    offset: u64,
    chunk_offset: u32,
    length: u32,
    canonical: &[u8],
) -> Result<(), String> {
    use std::io::{Seek, SeekFrom};
    let value = layerfs_content::object::decode_bytes_object(canonical)
        .map_err(|e| format!("decode object: {e}"))?;
    let payload = decode_chunk_payload(value).map_err(|e| format!("decode chunk: {e}"))?;
    let start = chunk_offset as usize;
    let end = start.saturating_add(length as usize);
    let slice = payload
        .get(start..end)
        .ok_or_else(|| "chunk extent out of range".to_owned())?;
    if offset != *pos {
        file.seek(SeekFrom::Start(offset))
            .map_err(|e| format!("seek {offset}: {e}"))?;
        *pos = offset;
    }
    file.write_all(slice)
        .map_err(|e| format!("write at {offset}: {e}"))?;
    *pos += slice.len() as u64;
    Ok(())
}

fn write_chunk_extent(
    file: &File,
    offset: u64,
    chunk_offset: u32,
    length: u32,
    canonical: &[u8],
) -> Result<(), String> {
    let value = layerfs_content::object::decode_bytes_object(canonical)
        .map_err(|e| format!("decode object: {e}"))?;
    let payload = decode_chunk_payload(value).map_err(|e| format!("decode chunk: {e}"))?;
    let start = chunk_offset as usize;
    let end = start.saturating_add(length as usize);
    let slice = payload
        .get(start..end)
        .ok_or_else(|| "chunk extent out of range".to_owned())?;
    file.write_all_at(slice, offset)
        .map_err(|e| format!("pwrite at {offset}: {e}"))
}

fn finish_fd(
    file: File,
    path: &Path,
    rel: Vec<u8>,
    serial: u64,
    mode: u32,
    mtime_sec: i64,
    mtime_nsec: u32,
) -> Result<(Vec<u8>, ManifestEntry), String> {
    file.set_permissions(Permissions::from_mode(mode & 0o777))
        .map_err(|e| format!("fchmod {}: {e}", path.display()))?;
    layerfs_os::process::set_mtime_fd(&file, mtime_sec, mtime_nsec)
        .map_err(|e| format!("futimens {}: {e}", path.display()))?;
    let meta = file
        .metadata()
        .map_err(|e| format!("fstat {}: {e}", path.display()))?;
    Ok((
        rel,
        ManifestEntry::from_meta(serial, EntryKind::File, &meta, None),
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

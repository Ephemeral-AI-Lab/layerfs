//! Direct-from-APFSX Commit construction: constructs only changed/new files
//! directly from the mounted APFSX volume into the Store `Save` via
//! `BoundWorkspace::commit_direct` (using BLAKE3 whole-file `file_roots` reuse
//! and single-pass streaming for large files), with zero `overlay.sqlite`
//! payload staging.
use super::plan::{join_os_path, ChangePlan, InodeTask, SMALL_FILE_MAX};
use crate::store::{CommitError, DirectConstruct};
use layerfs_content::{
    file::{construct_bytes_with_predecessor, construct_stream, PredecessorBase},
    filesystem::{
        construction::reference_count::FileBacking,
        name::symlink::emit_symlink,
        tree::attribute::{
            patch::{visit_keys_counted, AttributePatchWork},
            portable_root, PortableMetadata,
        },
        update_filesystem, FilesystemInput, FilesystemObjects, FilesystemRead, FilesystemResources,
        FilesystemRootId, InodeUpdate, SymlinkTarget,
    },
    object::inode_leaf::{InodeKind, InodeMetadata, InodeValue},
    AuthenticatedObjects, ContentError, FinalizedConsumer, ObjectId,
};
use layerfs_telemetry::timer::Timing;
use layerfs_vfs::{FileDigestRow, FILE_DIGEST_WINDOW};
use std::{
    collections::HashMap,
    fs::{self, File, Permissions},
    io::{self, BufReader, Read, Seek, SeekFrom},
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        mpsc, Arc,
    },
};

const SMALL_BATCH: usize = 512;
const MEDIUM_BATCH: usize = 128;
const WAVE_MAX_BYTES: u64 = 16 * 1024 * 1024;
const HASH_BUF_BYTES: usize = 1024 * 1024;
const LARGE_READ_BYTES: usize = 4 * 1024 * 1024;
const LARGE_OVERLAP_MIN: u64 = 4 * 1024 * 1024;
static NEXT_ORD: AtomicU64 = AtomicU64::new(1);

/// Runs inside `BoundWorkspace::commit_direct`'s single producer thread to
/// construct all new/changed objects and produce the new `FilesystemRootId`.
pub fn produce_direct_root(
    work_dir: &Path,
    scratch_root: &Path,
    plan: &ChangePlan,
    ctx: &DirectConstruct<'_>,
    consumer: &mut dyn FinalizedConsumer,
) -> Result<FilesystemRootId, CommitError> {
    let local_root = ObjectId::from_bytes(&ctx.capture.base_root).map_err(content_err)?;
    let mut base_fs =
        FilesystemRead::new(ctx.objects, FilesystemRootId(local_root)).map_err(content_err)?;
    let scope = base_fs.root().scope();
    let root_serial = base_fs.root().root_inode().serial();

    let mut lookup_serials: Vec<u64> = Vec::new();
    for task in &plan.tasks {
        match task {
            InodeTask::ExistingDir { serial, .. } | InodeTask::ModifiedFile { serial, .. } => {
                lookup_serials.push(*serial);
            }
            InodeTask::NewFile {
                predecessor_serial: Some(pred),
                ..
            } => lookup_serials.push(*pred),
            _ => {}
        }
    }
    lookup_serials.sort_unstable();
    lookup_serials.dedup();
    let base_map: HashMap<u64, InodeValue> = if lookup_serials.is_empty() {
        HashMap::new()
    } else {
        let vals = base_fs
            .lookup_inodes(&lookup_serials)
            .map_err(content_err)?;
        lookup_serials
            .into_iter()
            .zip(vals)
            .filter_map(|(s, v)| v.map(|v| (s, v)))
            .collect()
    };

    let mut restored_dirs: Vec<(PathBuf, SavedMeta)> = Vec::new();
    if let Ok(root_meta) = fs::symlink_metadata(work_dir) {
        let orig_mode = root_meta.mode() & 0o1777;
        if orig_mode & 0o100 == 0 {
            let saved = (
                orig_mode,
                root_meta.mtime(),
                u32::try_from(root_meta.mtime_nsec()).unwrap_or(0),
            );
            let _ = fs::set_permissions(work_dir, Permissions::from_mode(orig_mode | 0o500));
            restored_dirs.push((work_dir.to_path_buf(), saved));
        }
    }
    for dir_rel in &plan.temp_dirs {
        let dir_path = join_os_path(work_dir, dir_rel);
        if let Ok(meta) = fs::symlink_metadata(&dir_path) {
            let orig_mode = meta.mode() & 0o1777;
            if orig_mode & 0o100 == 0 {
                let saved = (
                    orig_mode,
                    meta.mtime(),
                    u32::try_from(meta.mtime_nsec()).unwrap_or(0),
                );
                let _ = fs::set_permissions(&dir_path, Permissions::from_mode(orig_mode | 0o500));
                restored_dirs.push((dir_path, saved));
            }
        }
    }

    let build_res = (|| -> Result<FilesystemRootId, CommitError> {
        let mut updates: Vec<InodeUpdate> = Vec::with_capacity(plan.tasks.len());
        let mut pending_digests: Vec<FileDigestRow> = Vec::with_capacity(FILE_DIGEST_WINDOW);
        let digest_floor = ctx.policy.small_file_threshold_bytes();

        // Partition small (< digest_floor) and medium (digest_floor..=SMALL_FILE_MAX)
        // file tasks for bounded parallel wave reading.
        let mut small_indices: Vec<usize> = Vec::new();
        let mut digest_indices: Vec<usize> = Vec::new();
        for (idx, task) in plan.tasks.iter().enumerate() {
            match task {
                InodeTask::NewFile { size, .. }
                | InodeTask::ModifiedFile {
                    size,
                    mode_only: false,
                    ..
                } => {
                    if *size < digest_floor {
                        small_indices.push(idx);
                    } else if *size <= SMALL_FILE_MAX {
                        digest_indices.push(idx);
                    }
                }
                _ => {}
            }
        }

        let mut medium_roots: HashMap<usize, ObjectId> =
            HashMap::with_capacity(digest_indices.len());
        let mut offset = 0usize;
        while offset < digest_indices.len() {
            let mut end = offset;
            let mut wave_bytes = 0u64;
            while end < digest_indices.len() && end - offset < MEDIUM_BATCH {
                let sz = task_file_size(&plan.tasks[digest_indices[end]]);
                if end > offset && wave_bytes + sz > WAVE_MAX_BYTES {
                    break;
                }
                wave_bytes += sz;
                end += 1;
            }
            let wave = &digest_indices[offset..end];
            offset = end;

            let mut specs: Vec<(&[u8], u32, u64, Option<ObjectId>)> =
                Vec::with_capacity(wave.len());
            for &idx in wave {
                let (rel, mode, size, pred_id) = match &plan.tasks[idx] {
                    InodeTask::NewFile {
                        rel,
                        mode,
                        size,
                        predecessor_serial,
                        ..
                    } => (
                        rel.as_slice(),
                        *mode,
                        *size,
                        predecessor_serial
                            .and_then(|s| base_map.get(&s))
                            .map(|v| v.content_root),
                    ),
                    InodeTask::ModifiedFile {
                        serial,
                        rel,
                        mode,
                        size,
                        ..
                    } => (
                        rel.as_slice(),
                        *mode,
                        *size,
                        base_map.get(serial).map(|v| v.content_root),
                    ),
                    _ => unreachable!(),
                };
                specs.push((rel, mode, size, pred_id));
            }
            let loaded = read_wave_parallel(work_dir, &specs, true, 4)
                .map_err(|_| content_err(ContentError::Io))?;
            let keys: Vec<([u8; 32], u64)> = loaded
                .iter()
                .map(|(bytes, digest)| (digest.unwrap_or([0; 32]), bytes.len() as u64))
                .collect();
            let found_roots = ctx
                .digests
                .file_roots(&keys)
                .map_err(CommitError::Workspace)?;
            for ((&idx, (_, _, _, pred_id)), ((bytes, digest), existing)) in wave
                .iter()
                .zip(specs.into_iter())
                .zip(loaded.into_iter().zip(found_roots))
            {
                let root = if let Some(raw) = existing {
                    ObjectId::from_bytes(&raw).map_err(content_err)?
                } else {
                    let pred = pred_id.map(|id| PredecessorBase::new(ctx.objects, id));
                    let built = Timing::disabled("apfs.commit.small", |scope| {
                        construct_bytes_with_predecessor(
                            ctx.policy,
                            ctx.capacities,
                            &bytes,
                            pred,
                            consumer,
                            scope.child("file"),
                        )
                    })
                    .0
                    .map_err(content_err)?;
                    pending_digests.push(FileDigestRow {
                        root: built.root.to_bytes(),
                        length: built.logical_len,
                        digest: digest.unwrap_or([0; 32]),
                    });
                    if pending_digests.len() >= FILE_DIGEST_WINDOW {
                        flush_digests(ctx, &mut pending_digests)?;
                    }
                    built.root
                };
                medium_roots.insert(idx, root);
            }
        }

        let mut small_roots: HashMap<usize, ObjectId> = if small_indices.len() >= 16 {
            HashMap::with_capacity(small_indices.len())
        } else {
            HashMap::new()
        };
        if small_indices.len() >= 16 {
            let mut s_off = 0usize;
            while s_off < small_indices.len() {
                let mut end = s_off;
                let mut wave_bytes = 0u64;
                while end < small_indices.len() && end - s_off < SMALL_BATCH {
                    let sz = task_file_size(&plan.tasks[small_indices[end]]);
                    if end > s_off && wave_bytes + sz > WAVE_MAX_BYTES {
                        break;
                    }
                    wave_bytes += sz;
                    end += 1;
                }
                let wave = &small_indices[s_off..end];
                s_off = end;

                let mut specs: Vec<(&[u8], u32, u64, Option<ObjectId>)> =
                    Vec::with_capacity(wave.len());
                for &idx in wave {
                    let (rel, mode, size, pred_id) = match &plan.tasks[idx] {
                        InodeTask::NewFile {
                            rel,
                            mode,
                            size,
                            predecessor_serial,
                            ..
                        } => (
                            rel.as_slice(),
                            *mode,
                            *size,
                            predecessor_serial
                                .and_then(|s| base_map.get(&s))
                                .map(|v| v.content_root),
                        ),
                        InodeTask::ModifiedFile {
                            serial,
                            rel,
                            mode,
                            size,
                            ..
                        } => (
                            rel.as_slice(),
                            *mode,
                            *size,
                            base_map.get(serial).map(|v| v.content_root),
                        ),
                        _ => unreachable!(),
                    };
                    specs.push((rel, mode, size, pred_id));
                }
                let loaded = read_wave_parallel(work_dir, &specs, false, 16)
                    .map_err(|_| content_err(ContentError::Io))?;
                for ((&idx, (_, _, _, pred_id)), (bytes, _)) in
                    wave.iter().zip(specs.into_iter()).zip(loaded.into_iter())
                {
                    let pred = pred_id.map(|id| PredecessorBase::new(ctx.objects, id));
                    let built = Timing::disabled("apfs.commit.small", |scope| {
                        construct_bytes_with_predecessor(
                            ctx.policy,
                            ctx.capacities,
                            &bytes,
                            pred,
                            consumer,
                            scope.child("file"),
                        )
                    })
                    .0
                    .map_err(content_err)?;
                    small_roots.insert(idx, built.root);
                }
            }
        }

        let zero_id = ObjectId::from_bytes(&[0; 32]).map_err(content_err)?;
        for (idx, task) in plan.tasks.iter().enumerate() {
            match task {
                InodeTask::NewDir {
                    serial,
                    mode,
                    mtime_sec,
                    mtime_nsec,
                } => {
                    let meta = PortableMetadata {
                        mode: *mode & 0o1777,
                        mtime_seconds: *mtime_sec,
                        mtime_nanoseconds: *mtime_nsec,
                    };
                    updates.push(InodeUpdate {
                        serial: *serial,
                        value: InodeValue {
                            kind: InodeKind::Directory,
                            namespace_ref_count: 1,
                            content_root: zero_id,
                            metadata_root: InodeMetadata::Inline(meta),
                        },
                    });
                }
                InodeTask::ExistingDir {
                    serial,
                    mode,
                    mtime_sec,
                    mtime_nsec,
                } => {
                    let stored = base_map.get(serial).copied().ok_or(CommitError::Context(
                        "missing base directory inode for direct commit",
                    ))?;
                    let meta = PortableMetadata {
                        mode: *mode & 0o1777,
                        mtime_seconds: *mtime_sec,
                        mtime_nanoseconds: *mtime_nsec,
                    };
                    let metadata_root = patch_metadata(
                        ctx.objects,
                        consumer,
                        InodeKind::Directory,
                        meta,
                        Some(stored.metadata_root),
                    )?;
                    updates.push(InodeUpdate {
                        serial: *serial,
                        value: InodeValue {
                            kind: InodeKind::Directory,
                            namespace_ref_count: if *serial == root_serial {
                                0
                            } else {
                                stored.namespace_ref_count
                            },
                            content_root: stored.content_root,
                            metadata_root,
                        },
                    });
                }
                InodeTask::NewSymlink {
                    serial,
                    target,
                    mtime_sec,
                    mtime_nsec,
                } => {
                    let sym = SymlinkTarget::new(target.clone()).map_err(content_err)?;
                    let mut fs_objs = FilesystemObjects::new(ctx.objects, consumer);
                    let content_root = emit_symlink(&mut fs_objs, sym).map_err(content_err)?;
                    let meta = PortableMetadata {
                        mode: 0o777,
                        mtime_seconds: *mtime_sec,
                        mtime_nanoseconds: *mtime_nsec,
                    };
                    updates.push(InodeUpdate {
                        serial: *serial,
                        value: InodeValue {
                            kind: InodeKind::Symlink,
                            namespace_ref_count: 1,
                            content_root,
                            metadata_root: InodeMetadata::Inline(meta),
                        },
                    });
                }
                InodeTask::NewFile {
                    serial,
                    rel,
                    mode,
                    size,
                    mtime_sec,
                    mtime_nsec,
                    predecessor_serial,
                } => {
                    let content_root = if let Some(&root) = small_roots.get(&idx) {
                        root
                    } else if let Some(&root) = medium_roots.get(&idx) {
                        root
                    } else if *size < digest_floor {
                        let full_path = join_os_path(work_dir, rel);
                        let bytes = read_file_bytes(&full_path, *mode, *size)
                            .map_err(|_| content_err(ContentError::Io))?;
                        let pred = predecessor_serial
                            .and_then(|s| base_map.get(&s))
                            .map(|v| PredecessorBase::new(ctx.objects, v.content_root));
                        Timing::disabled("apfs.commit.small", |scope| {
                            construct_bytes_with_predecessor(
                                ctx.policy,
                                ctx.capacities,
                                &bytes,
                                pred,
                                consumer,
                                scope.child("file"),
                            )
                        })
                        .0
                        .map_err(content_err)?
                        .root
                    } else {
                        let full_path = join_os_path(work_dir, rel);
                        construct_large_file(
                            &full_path,
                            *mode,
                            *size,
                            ctx,
                            consumer,
                            &mut pending_digests,
                        )?
                    };
                    let meta = PortableMetadata {
                        mode: *mode & 0o777,
                        mtime_seconds: *mtime_sec,
                        mtime_nanoseconds: *mtime_nsec,
                    };
                    updates.push(InodeUpdate {
                        serial: *serial,
                        value: InodeValue {
                            kind: InodeKind::RegularFile,
                            namespace_ref_count: 1,
                            content_root,
                            metadata_root: InodeMetadata::Inline(meta),
                        },
                    });
                }
                InodeTask::ModifiedFile {
                    serial,
                    rel,
                    mode,
                    size,
                    mtime_sec,
                    mtime_nsec,
                    mode_only,
                } => {
                    let stored = base_map.get(serial).copied().ok_or(CommitError::Context(
                        "missing base file inode for direct commit",
                    ))?;
                    let content_root = if *mode_only {
                        stored.content_root
                    } else if let Some(&root) = small_roots.get(&idx) {
                        root
                    } else if let Some(&root) = medium_roots.get(&idx) {
                        root
                    } else if *size < digest_floor {
                        let full_path = join_os_path(work_dir, rel);
                        let bytes = read_file_bytes(&full_path, *mode, *size)
                            .map_err(|_| content_err(ContentError::Io))?;
                        let pred = Some(PredecessorBase::new(ctx.objects, stored.content_root));
                        Timing::disabled("apfs.commit.small", |scope| {
                            construct_bytes_with_predecessor(
                                ctx.policy,
                                ctx.capacities,
                                &bytes,
                                pred,
                                consumer,
                                scope.child("file"),
                            )
                        })
                        .0
                        .map_err(content_err)?
                        .root
                    } else {
                        let full_path = join_os_path(work_dir, rel);
                        construct_large_file(
                            &full_path,
                            *mode,
                            *size,
                            ctx,
                            consumer,
                            &mut pending_digests,
                        )?
                    };
                    let meta = PortableMetadata {
                        mode: *mode & 0o777,
                        mtime_seconds: *mtime_sec,
                        mtime_nanoseconds: *mtime_nsec,
                    };
                    let metadata_root = patch_metadata(
                        ctx.objects,
                        consumer,
                        InodeKind::RegularFile,
                        meta,
                        Some(stored.metadata_root),
                    )?;
                    updates.push(InodeUpdate {
                        serial: *serial,
                        value: InodeValue {
                            kind: InodeKind::RegularFile,
                            namespace_ref_count: stored.namespace_ref_count,
                            content_root,
                            metadata_root,
                        },
                    });
                }
            }
        }

        flush_digests(ctx, &mut pending_digests)?;

        let ord_dir = scratch_root.join(format!(
            "ord-{}-{}",
            std::process::id(),
            NEXT_ORD.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&ord_dir).map_err(|_| content_err(ContentError::Io))?;
        let mut backing = FileBacking::new(&ord_dir);
        let input = FilesystemInput {
            base: Some(FilesystemRootId(local_root)),
            scope,
            root_serial,
            directories: &plan.directories,
            inodes: &updates,
            new_inodes: &plan.new_inodes,
            resources: FilesystemResources::default(),
        };
        let mut fs_objs = FilesystemObjects::new(ctx.objects, consumer);
        let built = update_filesystem(&mut fs_objs, &input, Some(&mut backing));
        drop(backing);
        let _ = fs::remove_dir_all(&ord_dir);
        let built = built.map_err(content_err)?;
        Ok(built.root)
    })();

    for (dir_path, (orig_mode, m_s, m_ns)) in restored_dirs.into_iter().rev() {
        let _ = fs::set_permissions(&dir_path, Permissions::from_mode(orig_mode));
        let _ = layerfs_os::process::set_mtime_nofollow(&dir_path, m_s, m_ns);
    }
    build_res
}

fn construct_large_file(
    path: &Path,
    mode: u32,
    expected_size: u64,
    ctx: &DirectConstruct<'_>,
    consumer: &mut dyn FinalizedConsumer,
    pending_digests: &mut Vec<FileDigestRow>,
) -> Result<ObjectId, CommitError> {
    let (mut file, restore) =
        open_read_file(path, mode).map_err(|_| content_err(ContentError::Io))?;
    layerfs_os::process::enable_readahead(&file);
    let res = (|| -> Result<ObjectId, CommitError> {
        let (digest, actual_len) =
            hash_file_pass1(&mut file, expected_size).map_err(|_| content_err(ContentError::Io))?;
        let existing = ctx
            .digests
            .file_roots(&[(digest, actual_len)])
            .map_err(CommitError::Workspace)?;
        if let Some(Some(raw)) = existing.into_iter().next() {
            return ObjectId::from_bytes(&raw).map_err(content_err);
        }

        file.seek(SeekFrom::Start(0))
            .map_err(|_| content_err(ContentError::Io))?;
        let (built, digest2, read_len) = if actual_len >= LARGE_OVERLAP_MIN {
            construct_stream_async_hash(&mut file, ctx, consumer)?
        } else {
            construct_stream_sync_hash(&mut file, ctx, consumer)?
        };
        if built.logical_len == read_len {
            pending_digests.push(FileDigestRow {
                root: built.root.to_bytes(),
                length: built.logical_len,
                digest: digest2,
            });
            if pending_digests.len() >= FILE_DIGEST_WINDOW {
                flush_digests(ctx, pending_digests)?;
            }
        }
        Ok(built.root)
    })();
    drop(file);
    if let Some((orig_mode, m_s, m_ns)) = restore {
        let _ = fs::set_permissions(path, Permissions::from_mode(orig_mode));
        let _ = layerfs_os::process::set_mtime_nofollow(path, m_s, m_ns);
    }
    res
}

fn hash_file_inline(file: &mut File) -> io::Result<([u8; 32], u64)> {
    let mut hasher = blake3::Hasher::new();
    let mut buf = vec![0u8; HASH_BUF_BYTES];
    let mut actual_len = 0u64;
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        actual_len += n as u64;
    }
    Ok((*hasher.finalize().as_bytes(), actual_len))
}

fn hash_file_pass1(file: &mut File, expected_size: u64) -> io::Result<([u8; 32], u64)> {
    if expected_size < LARGE_OVERLAP_MIN {
        return hash_file_inline(file);
    }

    let (data_tx, data_rx) = mpsc::sync_channel::<io::Result<(Vec<u8>, usize)>>(2);
    let (free_tx, free_rx) = mpsc::sync_channel::<Vec<u8>>(3);
    for _ in 0..3 {
        let _ = free_tx.send(vec![0u8; LARGE_READ_BYTES]);
    }
    let mut hasher = blake3::Hasher::new();
    let mut actual_len = 0u64;
    let file_ref = &mut *file;
    let spawned: Option<io::Result<()>> = std::thread::scope(|s| {
        let reader_handle = std::thread::Builder::new()
            .name("layerfs-apfs-hash-read".to_owned())
            .spawn_scoped(s, move || {
                while let Ok(mut buf) = free_rx.recv() {
                    match file_ref.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => {
                            if data_tx.send(Ok((buf, n))).is_err() {
                                break;
                            }
                        }
                        Err(e) => {
                            let _ = data_tx.send(Err(e));
                            break;
                        }
                    }
                }
            });
        if reader_handle.is_err() {
            return None;
        }
        while let Ok(item) = data_rx.recv() {
            match item {
                Ok((buf, n)) => {
                    hasher.update(&buf[..n]);
                    actual_len += n as u64;
                    let _ = free_tx.send(buf);
                }
                Err(e) => {
                    drop(free_tx);
                    drop(data_rx);
                    return Some(Err(e));
                }
            }
        }
        drop(free_tx);
        Some(Ok(()))
    });
    match spawned {
        Some(res) => {
            res?;
            Ok((*hasher.finalize().as_bytes(), actual_len))
        }
        None => hash_file_inline(file),
    }
}

fn construct_stream_sync_hash(
    file: &mut File,
    ctx: &DirectConstruct<'_>,
    consumer: &mut dyn FinalizedConsumer,
) -> Result<(layerfs_content::file::ConstructedFile, [u8; 32], u64), CommitError> {
    let mut reader = HashingReader {
        inner: BufReader::with_capacity(HASH_BUF_BYTES, file),
        hasher: blake3::Hasher::new(),
        len: 0,
    };
    let built = Timing::disabled("apfs.commit.large", |scope| {
        construct_stream(
            ctx.policy,
            ctx.capacities,
            &mut reader,
            consumer,
            scope.child("file"),
        )
    })
    .0
    .map_err(content_err)?;
    let d = *reader.hasher.finalize().as_bytes();
    Ok((built, d, reader.len))
}

fn construct_stream_async_hash(
    file: &mut File,
    ctx: &DirectConstruct<'_>,
    consumer: &mut dyn FinalizedConsumer,
) -> Result<(layerfs_content::file::ConstructedFile, [u8; 32], u64), CommitError> {
    let (tx, rx) = mpsc::sync_channel::<(Arc<Vec<u8>>, usize)>(4);
    let spawned = std::thread::scope(|s| {
        let Ok(hasher_handle) = std::thread::Builder::new()
            .name("layerfs-apfs-f1-hash".to_owned())
            .spawn_scoped(s, move || {
                let mut hasher = blake3::Hasher::new();
                while let Ok((buf, n)) = rx.recv() {
                    hasher.update(&buf[..n]);
                }
                *hasher.finalize().as_bytes()
            })
        else {
            return None;
        };
        let mut reader = AsyncHashingReader {
            inner: file,
            tx: Some(tx),
            current: None,
            len: 0,
        };
        let built = Timing::disabled("apfs.commit.large", |scope| {
            construct_stream(
                ctx.policy,
                ctx.capacities,
                &mut reader,
                consumer,
                scope.child("file"),
            )
        })
        .0
        .map_err(content_err);
        let read_len = reader.len;
        drop(reader);
        let digest2 = match hasher_handle.join() {
            Ok(d) => d,
            Err(_) => return Some(Err(content_err(ContentError::Io))),
        };
        Some(built.map(|b| (b, digest2, read_len)))
    });
    match spawned {
        Some(res) => res,
        None => construct_stream_sync_hash(file, ctx, consumer),
    }
}

struct AsyncHashingReader<'a> {
    inner: &'a mut File,
    tx: Option<mpsc::SyncSender<(Arc<Vec<u8>>, usize)>>,
    current: Option<(Arc<Vec<u8>>, usize, usize)>,
    len: u64,
}

impl Read for AsyncHashingReader<'_> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        if let Some((ref arc, ref mut pos, end)) = self.current {
            if *pos < end {
                let take = (end - *pos).min(out.len());
                out[..take].copy_from_slice(&arc[*pos..*pos + take]);
                *pos += take;
                return Ok(take);
            }
        }
        let mut buf = self
            .current
            .take()
            .and_then(|(arc, _, _)| Arc::try_unwrap(arc).ok())
            .unwrap_or_else(|| vec![0u8; HASH_BUF_BYTES]);
        if buf.len() != HASH_BUF_BYTES {
            buf.resize(HASH_BUF_BYTES, 0);
        }
        let n = self.inner.read(&mut buf)?;
        if n == 0 {
            return Ok(0);
        }
        let arc = Arc::new(buf);
        if let Some(ref tx) = self.tx {
            tx.send((Arc::clone(&arc), n))
                .map_err(|_| io::Error::other("f1 hasher exited"))?;
        }
        self.len += n as u64;
        let take = n.min(out.len());
        out[..take].copy_from_slice(&arc[..take]);
        self.current = Some((arc, take, n));
        Ok(take)
    }
}

fn task_file_size(task: &InodeTask) -> u64 {
    match *task {
        InodeTask::NewFile { size, .. } | InodeTask::ModifiedFile { size, .. } => size,
        _ => 0,
    }
}

#[allow(clippy::type_complexity)]
fn read_wave_parallel(
    work_dir: &Path,
    specs: &[(&[u8], u32, u64, Option<ObjectId>)],
    compute_hash: bool,
    min_parallel: usize,
) -> io::Result<Vec<(Vec<u8>, Option<[u8; 32]>)>> {
    if specs.len() < min_parallel {
        let mut out = Vec::with_capacity(specs.len());
        for &(rel, mode, size, _) in specs {
            let full = join_os_path(work_dir, rel);
            let bytes = read_file_bytes(&full, mode, size)?;
            let digest = compute_hash.then(|| *blake3::hash(&bytes).as_bytes());
            out.push((bytes, digest));
        }
        return Ok(out);
    }
    let threads = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .clamp(2, 8)
        .min(specs.len());
    let chunk_size = specs.len().div_ceil(threads);
    let mut slots: Vec<Option<io::Result<(Vec<u8>, Option<[u8; 32]>)>>> =
        (0..specs.len()).map(|_| None).collect();
    std::thread::scope(|s| {
        for (idx, (spec_chunk, out_chunk)) in specs
            .chunks(chunk_size)
            .zip(slots.chunks_mut(chunk_size))
            .enumerate()
        {
            let _ = std::thread::Builder::new()
                .name(format!("layerfs-apfs-read-{idx}"))
                .spawn_scoped(s, move || {
                    for (&(rel, mode, size, _), slot) in spec_chunk.iter().zip(out_chunk.iter_mut())
                    {
                        let full = join_os_path(work_dir, rel);
                        let res = read_file_bytes(&full, mode, size).map(|bytes| {
                            let digest = compute_hash.then(|| *blake3::hash(&bytes).as_bytes());
                            (bytes, digest)
                        });
                        *slot = Some(res);
                    }
                });
        }
    });
    let mut out = Vec::with_capacity(specs.len());
    for (idx, slot) in slots.into_iter().enumerate() {
        let item = match slot {
            Some(res) => res?,
            None => {
                let (rel, mode, size, _) = specs[idx];
                let full = join_os_path(work_dir, rel);
                let bytes = read_file_bytes(&full, mode, size)?;
                let digest = compute_hash.then(|| *blake3::hash(&bytes).as_bytes());
                (bytes, digest)
            }
        };
        out.push(item);
    }
    Ok(out)
}

fn flush_digests(
    ctx: &DirectConstruct<'_>,
    pending: &mut Vec<FileDigestRow>,
) -> Result<(), CommitError> {
    if !pending.is_empty() {
        ctx.digests
            .record_file_digests(pending)
            .map_err(CommitError::Workspace)?;
        pending.clear();
    }
    Ok(())
}

struct HashingReader<R> {
    inner: R,
    hasher: blake3::Hasher,
    len: u64,
}

impl<R: Read> Read for HashingReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        if n > 0 {
            self.hasher.update(&buf[..n]);
            self.len += n as u64;
        }
        Ok(n)
    }
}

fn patch_metadata(
    objects: &dyn AuthenticatedObjects,
    consumer: &mut dyn FinalizedConsumer,
    kind: InodeKind,
    value: PortableMetadata,
    stored: Option<InodeMetadata>,
) -> Result<InodeMetadata, CommitError> {
    let Some(InodeMetadata::Root(root)) = stored else {
        return Ok(InodeMetadata::Inline(value));
    };
    let (mut count, mut other) = (0usize, false);
    visit_keys_counted(
        objects,
        root,
        &mut AttributePatchWork::default(),
        |key, _| {
            count += 1;
            other |= key.domain() != "portable" || !matches!(key.key(), b"mode" | b"mtime");
            Ok(())
        },
    )
    .map_err(content_err)?;
    if !other && count <= 2 {
        return Ok(InodeMetadata::Inline(value));
    }
    let mut fs_objs = FilesystemObjects::new(objects, consumer);
    let root =
        portable_root(objects, &mut fs_objs, kind, value, Some(root)).map_err(content_err)?;
    Ok(InodeMetadata::Root(root))
}

fn content_err(error: ContentError) -> CommitError {
    CommitError::Content {
        error,
        provider: None,
    }
}

type SavedMeta = (u32, i64, u32);

fn read_file_bytes(path: &Path, mode: u32, size_hint: u64) -> io::Result<Vec<u8>> {
    let (mut file, restore) = open_read_file(path, mode)?;
    let cap = usize::try_from(size_hint)
        .unwrap_or(0)
        .min(SMALL_FILE_MAX as usize);
    let mut buf = Vec::with_capacity(cap.saturating_add(32));
    let res = file.read_to_end(&mut buf);
    drop(file);
    if let Some((orig_mode, m_s, m_ns)) = restore {
        let _ = fs::set_permissions(path, Permissions::from_mode(orig_mode));
        let _ = layerfs_os::process::set_mtime_nofollow(path, m_s, m_ns);
    }
    res?;
    Ok(buf)
}

fn open_read_file(path: &Path, mode: u32) -> io::Result<(File, Option<SavedMeta>)> {
    match File::open(path) {
        Ok(f) => Ok((f, None)),
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied && (mode & 0o400 == 0) => {
            let meta = fs::symlink_metadata(path)?;
            let orig_mode = meta.mode() & 0o777;
            let m_s = meta.mtime();
            let m_ns = u32::try_from(meta.mtime_nsec()).unwrap_or(0);
            fs::set_permissions(path, Permissions::from_mode(orig_mode | 0o400))?;
            let f = File::open(path).inspect_err(|_| {
                let _ = fs::set_permissions(path, Permissions::from_mode(orig_mode));
            })?;
            Ok((f, Some((orig_mode, m_s, m_ns))))
        }
        Err(e) => Err(e),
    }
}

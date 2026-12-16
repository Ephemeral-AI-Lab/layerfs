//! Direct-from-APFSX Commit construction: constructs only changed/new files
//! directly from the mounted APFSX volume into the Store `Save` via
//! `BoundWorkspace::commit_direct` (with BLAKE3 whole-file `file_roots` reuse
//! and streaming large-file construction), with zero `overlay.sqlite` staging.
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
    sync::atomic::{AtomicU64, Ordering},
};

const SMALL_BATCH: usize = 512;
const MEDIUM_BATCH: usize = 128;
const WAVE_MAX_BYTES: u64 = 16 * 1024 * 1024;
const HASH_BUF_BYTES: usize = 1024 * 1024;
static NEXT_ORD: AtomicU64 = AtomicU64::new(1);

type SavedMeta = (u32, i64, u32);
type FileSpec<'a> = (&'a [u8], u32, u64, Option<ObjectId>);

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

    let mut lookup_serials: Vec<u64> = plan
        .tasks
        .iter()
        .filter_map(|task| match task {
            InodeTask::ExistingDir { serial, .. } | InodeTask::ModifiedFile { serial, .. } => {
                Some(*serial)
            }
            InodeTask::NewFile {
                predecessor_serial: Some(pred),
                ..
            } => Some(*pred),
            _ => None,
        })
        .collect();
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
    for dir_path in std::iter::once(work_dir.to_path_buf())
        .chain(plan.temp_dirs.iter().map(|r| join_os_path(work_dir, r)))
    {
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

        let (mut small_indices, mut digest_indices) = (Vec::new(), Vec::new());
        for (idx, task) in plan.tasks.iter().enumerate() {
            if let InodeTask::NewFile { size, .. }
            | InodeTask::ModifiedFile {
                size,
                mode_only: false,
                ..
            } = task
            {
                if *size < digest_floor {
                    small_indices.push(idx);
                } else if *size <= SMALL_FILE_MAX {
                    digest_indices.push(idx);
                }
            }
        }

        let mut prebuilt_roots: HashMap<usize, ObjectId> =
            HashMap::with_capacity(digest_indices.len() + small_indices.len());
        construct_batched_waves(
            work_dir,
            &plan.tasks,
            &digest_indices,
            &base_map,
            (MEDIUM_BATCH, 4, true),
            ctx,
            consumer,
            &mut pending_digests,
            &mut prebuilt_roots,
        )?;
        if small_indices.len() >= 16 {
            construct_batched_waves(
                work_dir,
                &plan.tasks,
                &small_indices,
                &base_map,
                (SMALL_BATCH, 16, false),
                ctx,
                consumer,
                &mut pending_digests,
                &mut prebuilt_roots,
            )?;
        }

        let zero_id = ObjectId::from_bytes(&[0; 32]).map_err(content_err)?;
        for (idx, task) in plan.tasks.iter().enumerate() {
            match task {
                InodeTask::NewDir {
                    serial,
                    mode,
                    mtime_sec,
                    mtime_nsec,
                } => updates.push(InodeUpdate {
                    serial: *serial,
                    value: InodeValue {
                        kind: InodeKind::Directory,
                        namespace_ref_count: 1,
                        content_root: zero_id,
                        metadata_root: InodeMetadata::Inline(PortableMetadata {
                            mode: *mode & 0o1777,
                            mtime_seconds: *mtime_sec,
                            mtime_nanoseconds: *mtime_nsec,
                        }),
                    },
                }),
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
                    updates.push(InodeUpdate {
                        serial: *serial,
                        value: InodeValue {
                            kind: InodeKind::Symlink,
                            namespace_ref_count: 1,
                            content_root,
                            metadata_root: InodeMetadata::Inline(PortableMetadata {
                                mode: 0o777,
                                mtime_seconds: *mtime_sec,
                                mtime_nanoseconds: *mtime_nsec,
                            }),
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
                    let pred_id = predecessor_serial
                        .and_then(|s| base_map.get(&s))
                        .map(|v| v.content_root);
                    let content_root = resolve_file_content(
                        work_dir,
                        idx,
                        rel,
                        *mode,
                        *size,
                        pred_id,
                        digest_floor,
                        &prebuilt_roots,
                        ctx,
                        consumer,
                        &mut pending_digests,
                    )?;
                    updates.push(InodeUpdate {
                        serial: *serial,
                        value: InodeValue {
                            kind: InodeKind::RegularFile,
                            namespace_ref_count: 1,
                            content_root,
                            metadata_root: InodeMetadata::Inline(PortableMetadata {
                                mode: *mode & 0o777,
                                mtime_seconds: *mtime_sec,
                                mtime_nanoseconds: *mtime_nsec,
                            }),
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
                    } else {
                        resolve_file_content(
                            work_dir,
                            idx,
                            rel,
                            *mode,
                            *size,
                            Some(stored.content_root),
                            digest_floor,
                            &prebuilt_roots,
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

        let input = FilesystemInput {
            base: Some(FilesystemRootId(local_root)),
            scope,
            root_serial,
            directories: &plan.directories,
            inodes: &updates,
            new_inodes: &plan.new_inodes,
            resources: FilesystemResources::default(),
        };
        let total_items = plan.directories.len() + updates.len() + plan.new_inodes.len();
        let built = if total_items <= 256 {
            let mut fs_objs = FilesystemObjects::new(ctx.objects, consumer);
            update_filesystem(&mut fs_objs, &input, None)
        } else {
            let ord_dir = scratch_root.join(format!(
                "ord-{}-{}",
                std::process::id(),
                NEXT_ORD.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&ord_dir).map_err(|_| content_err(ContentError::Io))?;
            let mut backing = FileBacking::new(&ord_dir);
            let mut fs_objs = FilesystemObjects::new(ctx.objects, consumer);
            let res = update_filesystem(&mut fs_objs, &input, Some(&mut backing));
            drop(backing);
            let _ = fs::remove_dir_all(&ord_dir);
            res
        };
        Ok(built.map_err(content_err)?.root)
    })();

    for (dir_path, (orig_mode, m_s, m_ns)) in restored_dirs.into_iter().rev() {
        let _ = fs::set_permissions(&dir_path, Permissions::from_mode(orig_mode));
        let _ = layerfs_os::process::set_mtime_nofollow(&dir_path, m_s, m_ns);
    }
    build_res
}

#[allow(clippy::too_many_arguments)]
fn construct_batched_waves(
    work_dir: &Path,
    tasks: &[InodeTask],
    indices: &[usize],
    base_map: &HashMap<u64, InodeValue>,
    (batch_limit, min_parallel, dedup_digests): (usize, usize, bool),
    ctx: &DirectConstruct<'_>,
    consumer: &mut dyn FinalizedConsumer,
    pending_digests: &mut Vec<FileDigestRow>,
    out_roots: &mut HashMap<usize, ObjectId>,
) -> Result<(), CommitError> {
    let mut offset = 0usize;
    while offset < indices.len() {
        let (mut end, mut wave_bytes) = (offset, 0u64);
        while end < indices.len() && end - offset < batch_limit {
            let sz = task_file_size(&tasks[indices[end]]);
            if end > offset && wave_bytes + sz > WAVE_MAX_BYTES {
                break;
            }
            wave_bytes += sz;
            end += 1;
        }
        let wave = &indices[offset..end];
        offset = end;

        let specs: Vec<FileSpec<'_>> = wave
            .iter()
            .map(|&idx| match &tasks[idx] {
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
            })
            .collect();
        let loaded = read_wave_parallel(work_dir, &specs, dedup_digests, min_parallel)
            .map_err(|_| content_err(ContentError::Io))?;
        let existing_roots = if dedup_digests {
            let keys: Vec<([u8; 32], u64)> = loaded
                .iter()
                .map(|(bytes, digest)| (digest.unwrap_or([0; 32]), bytes.len() as u64))
                .collect();
            ctx.digests
                .file_roots(&keys)
                .map_err(CommitError::Workspace)?
        } else {
            vec![None; loaded.len()]
        };
        for ((&idx, (_, _, _, pred_id)), ((bytes, digest), existing)) in wave
            .iter()
            .zip(specs)
            .zip(loaded.into_iter().zip(existing_roots))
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
                if dedup_digests {
                    pending_digests.push(FileDigestRow {
                        root: built.root.to_bytes(),
                        length: built.logical_len,
                        digest: digest.unwrap_or([0; 32]),
                    });
                    if pending_digests.len() >= FILE_DIGEST_WINDOW {
                        flush_digests(ctx, pending_digests)?;
                    }
                }
                built.root
            };
            out_roots.insert(idx, root);
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn resolve_file_content(
    work_dir: &Path,
    idx: usize,
    rel: &[u8],
    mode: u32,
    size: u64,
    pred_id: Option<ObjectId>,
    digest_floor: u64,
    prebuilt: &HashMap<usize, ObjectId>,
    ctx: &DirectConstruct<'_>,
    consumer: &mut dyn FinalizedConsumer,
    pending_digests: &mut Vec<FileDigestRow>,
) -> Result<ObjectId, CommitError> {
    if let Some(&root) = prebuilt.get(&idx) {
        return Ok(root);
    }
    let full_path = join_os_path(work_dir, rel);
    if size < digest_floor {
        let bytes =
            read_file_bytes(&full_path, mode, size).map_err(|_| content_err(ContentError::Io))?;
        let pred = pred_id.map(|id| PredecessorBase::new(ctx.objects, id));
        return Ok(Timing::disabled("apfs.commit.small", |scope| {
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
        .root);
    }
    construct_large_file(&full_path, mode, ctx, consumer, pending_digests)
}

fn construct_large_file(
    path: &Path,
    mode: u32,
    ctx: &DirectConstruct<'_>,
    consumer: &mut dyn FinalizedConsumer,
    pending_digests: &mut Vec<FileDigestRow>,
) -> Result<ObjectId, CommitError> {
    let (mut file, restore) =
        open_read_file(path, mode).map_err(|_| content_err(ContentError::Io))?;
    layerfs_os::process::enable_readahead(&file);
    let res = (|| -> Result<ObjectId, CommitError> {
        let (digest, actual_len) =
            hash_file_pass1(&mut file).map_err(|_| content_err(ContentError::Io))?;
        let existing = ctx
            .digests
            .file_roots(&[(digest, actual_len)])
            .map_err(CommitError::Workspace)?;
        if let Some(Some(raw)) = existing.into_iter().next() {
            return ObjectId::from_bytes(&raw).map_err(content_err);
        }
        file.seek(SeekFrom::Start(0))
            .map_err(|_| content_err(ContentError::Io))?;
        let mut reader = HashingReader {
            inner: BufReader::with_capacity(HASH_BUF_BYTES, &mut file),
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
        if built.logical_len == reader.len {
            pending_digests.push(FileDigestRow {
                root: built.root.to_bytes(),
                length: built.logical_len,
                digest: *reader.hasher.finalize().as_bytes(),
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

fn hash_file_pass1(file: &mut File) -> io::Result<([u8; 32], u64)> {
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

fn task_file_size(task: &InodeTask) -> u64 {
    match *task {
        InodeTask::NewFile { size, .. } | InodeTask::ModifiedFile { size, .. } => size,
        _ => 0,
    }
}

#[allow(clippy::type_complexity)]
fn read_wave_parallel(
    work_dir: &Path,
    specs: &[FileSpec<'_>],
    compute_hash: bool,
    min_parallel: usize,
) -> io::Result<Vec<(Vec<u8>, Option<[u8; 32]>)>> {
    let read_one = |(rel, mode, size, _): FileSpec<'_>| -> io::Result<(Vec<u8>, Option<[u8; 32]>)> {
        let bytes = read_file_bytes(&join_os_path(work_dir, rel), mode, size)?;
        let digest = compute_hash.then(|| *blake3::hash(&bytes).as_bytes());
        Ok((bytes, digest))
    };
    if specs.len() < min_parallel {
        return specs.iter().copied().map(read_one).collect();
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
                    for (&spec, slot) in spec_chunk.iter().zip(out_chunk.iter_mut()) {
                        *slot = Some(read_one(spec));
                    }
                });
        }
    });
    specs
        .iter()
        .copied()
        .zip(slots)
        .map(|(spec, slot)| slot.unwrap_or_else(|| read_one(spec)))
        .collect()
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
            let saved = (
                orig_mode,
                meta.mtime(),
                u32::try_from(meta.mtime_nsec()).unwrap_or(0),
            );
            fs::set_permissions(path, Permissions::from_mode(orig_mode | 0o400))?;
            let f = File::open(path).inspect_err(|_| {
                let _ = fs::set_permissions(path, Permissions::from_mode(orig_mode));
            })?;
            Ok((f, Some(saved)))
        }
        Err(e) => Err(e),
    }
}

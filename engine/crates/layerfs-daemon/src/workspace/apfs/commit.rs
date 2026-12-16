//! Direct-from-APFSX Commit construction: constructs only changed/new files
//! directly from the mounted APFSX volume into the Store `Save` via
//! `BoundWorkspace::commit_direct` (with BLAKE3 whole-file `file_roots` reuse
//! and streaming large-file construction), with zero `overlay.sqlite` staging.
use super::plan::{join_os_path, ChangePlan, InodeTask, SMALL_FILE_MAX};
use crate::store::{CommitError, DirectConstruct};
use blake3::hazmat::{
    merge_subtrees_non_root, merge_subtrees_root, ChainingValue, HasherExt, Mode,
};
use layerfs_content::{
    file::{construct_bytes_with_predecessor, construct_stream, ConstructedFile, PredecessorBase},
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
    os::unix::fs::{FileExt, MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        mpsc, Mutex,
    },
};

const WAVE_BATCH: usize = 512;
const WAVE_MAX_BYTES: u64 = 16 * 1024 * 1024;
const HASH_BUF_BYTES: usize = 1024 * 1024;
const LARGE_HASH_BLOCK: usize = 2 * 1024 * 1024;
const LARGE_HASH_WORKERS: usize = 6;
static NEXT_ORD: AtomicU64 = AtomicU64::new(1);

type SavedMeta = (u32, i64, u32);
type FileSpec<'a> = (&'a [u8], u32, u64, bool, Option<ObjectId>);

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
    let (scope, root_serial) = (base_fs.root().scope(), base_fs.root().root_inode().serial());

    let mut lookup_serials: Vec<u64> = plan
        .tasks
        .iter()
        .filter_map(|t| match *t {
            InodeTask::ExistingDir { serial, .. } | InodeTask::ModifiedFile { serial, .. } => {
                Some(serial)
            }
            InodeTask::NewFile {
                predecessor_serial: Some(pred),
                ..
            } => Some(pred),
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
            let orig = meta.mode() & 0o1777;
            if orig & 0o100 == 0 {
                let saved = (
                    orig,
                    meta.mtime(),
                    u32::try_from(meta.mtime_nsec()).unwrap_or(0),
                );
                let _ = fs::set_permissions(&dir_path, Permissions::from_mode(orig | 0o500));
                restored_dirs.push((dir_path, saved));
            }
        }
    }

    let build_res = (|| -> Result<FilesystemRootId, CommitError> {
        let mut updates = Vec::with_capacity(plan.tasks.len());
        let mut pending_digests = Vec::with_capacity(FILE_DIGEST_WINDOW);
        let digest_floor = ctx.policy.small_file_threshold_bytes();

        let wave_indices: Vec<usize> = plan
            .tasks
            .iter()
            .enumerate()
            .filter_map(|(i, t)| match t {
                InodeTask::NewFile { size, .. }
                | InodeTask::ModifiedFile {
                    size,
                    mode_only: false,
                    ..
                } if *size <= SMALL_FILE_MAX => Some(i),
                _ => None,
            })
            .collect();
        let mut prebuilt_roots = HashMap::with_capacity(wave_indices.len());
        if !wave_indices.is_empty() {
            construct_batched_waves(
                work_dir,
                &plan.tasks,
                &wave_indices,
                &base_map,
                digest_floor,
                ctx,
                consumer,
                &mut pending_digests,
                &mut prebuilt_roots,
            )?;
        }

        let zero_id = ObjectId::from_bytes(&[0; 32]).map_err(content_err)?;
        for (idx, task) in plan.tasks.iter().enumerate() {
            let update = match task {
                InodeTask::NewDir {
                    serial,
                    mode,
                    mtime_sec,
                    mtime_nsec,
                } => InodeUpdate {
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
                },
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
                    InodeUpdate {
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
                    }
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
                    InodeUpdate {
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
                    }
                }
                InodeTask::NewFile {
                    serial,
                    rel,
                    mode,
                    mtime_sec,
                    mtime_nsec,
                    ..
                } => {
                    let content_root = match prebuilt_roots.get(&idx) {
                        Some(&r) => r,
                        None => construct_large_file(
                            &join_os_path(work_dir, rel),
                            *mode,
                            ctx,
                            consumer,
                            &mut pending_digests,
                        )?,
                    };
                    InodeUpdate {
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
                    }
                }
                InodeTask::ModifiedFile {
                    serial,
                    rel,
                    mode,
                    mtime_sec,
                    mtime_nsec,
                    mode_only,
                    ..
                } => {
                    let stored = base_map.get(serial).copied().ok_or(CommitError::Context(
                        "missing base file inode for direct commit",
                    ))?;
                    let content_root = if *mode_only {
                        stored.content_root
                    } else if let Some(&r) = prebuilt_roots.get(&idx) {
                        r
                    } else {
                        construct_large_file(
                            &join_os_path(work_dir, rel),
                            *mode,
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
                    InodeUpdate {
                        serial: *serial,
                        value: InodeValue {
                            kind: InodeKind::RegularFile,
                            namespace_ref_count: stored.namespace_ref_count,
                            content_root,
                            metadata_root,
                        },
                    }
                }
            };
            updates.push(update);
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
    digest_floor: u64,
    ctx: &DirectConstruct<'_>,
    consumer: &mut dyn FinalizedConsumer,
    pending_digests: &mut Vec<FileDigestRow>,
    out_roots: &mut HashMap<usize, ObjectId>,
) -> Result<(), CommitError> {
    let mut offset = 0usize;
    while offset < indices.len() {
        let (mut end, mut wave_bytes) = (offset, 0u64);
        while end < indices.len() && end - offset < WAVE_BATCH {
            let sz = match tasks[indices[end]] {
                InodeTask::NewFile { size, .. } | InodeTask::ModifiedFile { size, .. } => size,
                _ => 0,
            };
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
                    *size >= digest_floor,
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
                    *size >= digest_floor,
                    base_map.get(serial).map(|v| v.content_root),
                ),
                _ => unreachable!(),
            })
            .collect();
        let loaded =
            read_wave_parallel(work_dir, &specs).map_err(|_| content_err(ContentError::Io))?;
        let digest_pos: Vec<usize> = loaded
            .iter()
            .enumerate()
            .filter_map(|(i, (_, d))| d.is_some().then_some(i))
            .collect();
        let mut existing_roots = vec![None; loaded.len()];
        if !digest_pos.is_empty() {
            let keys: Vec<([u8; 32], u64)> = digest_pos
                .iter()
                .map(|&i| (loaded[i].1.unwrap(), loaded[i].0.len() as u64))
                .collect();
            let found = ctx
                .digests
                .file_roots(&keys)
                .map_err(CommitError::Workspace)?;
            for (i, hit) in digest_pos.into_iter().zip(found) {
                existing_roots[i] = hit;
            }
        }
        for ((&idx, (_, _, _, _, pred_id)), ((bytes, digest), existing)) in wave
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
                if let Some(d) = digest {
                    pending_digests.push(FileDigestRow {
                        root: built.root.to_bytes(),
                        length: built.logical_len,
                        digest: d,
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

fn construct_large_file(
    path: &Path,
    mode: u32,
    ctx: &DirectConstruct<'_>,
    consumer: &mut dyn FinalizedConsumer,
    pending_digests: &mut Vec<FileDigestRow>,
) -> Result<ObjectId, CommitError> {
    with_readable_file(path, mode, |file| {
        layerfs_os::process::enable_readahead(file);
        let (digest, actual_len) =
            hash_file_pass1(file).map_err(|_| content_err(ContentError::Io))?;
        let existing = ctx
            .digests
            .file_roots(&[(digest, actual_len)])
            .map_err(CommitError::Workspace)?;
        if let Some(Some(raw)) = existing.into_iter().next() {
            return ObjectId::from_bytes(&raw).map_err(content_err);
        }
        file.seek(SeekFrom::Start(0))
            .map_err(|_| content_err(ContentError::Io))?;
        let (built, digest2, read_len) = if actual_len >= LARGE_HASH_BLOCK as u64 {
            construct_stream_overlapped(file, ctx, consumer)?
        } else {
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
            (built, *reader.hasher.finalize().as_bytes(), reader.len)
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
    })
}

fn hash_file_inline(file: &mut File) -> io::Result<([u8; 32], u64)> {
    let (mut hasher, mut buf, mut len) = (blake3::Hasher::new(), vec![0u8; HASH_BUF_BYTES], 0u64);
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            return Ok((*hasher.finalize().as_bytes(), len));
        }
        hasher.update(&buf[..n]);
        len += n as u64;
    }
}

fn fold_blake3(cvs: &[ChainingValue], root: bool) -> (ChainingValue, [u8; 32]) {
    if !root && cvs.len() == 1 {
        return (cvs[0], [0; 32]);
    }
    let split = 1usize << (usize::BITS - 1 - (cvs.len() - 1).leading_zeros());
    let left = fold_blake3(&cvs[..split], false).0;
    let right = fold_blake3(&cvs[split..], false).0;
    if root {
        (
            [0; 32],
            *merge_subtrees_root(&left, &right, Mode::Hash).as_bytes(),
        )
    } else {
        (merge_subtrees_non_root(&left, &right, Mode::Hash), [0; 32])
    }
}

fn read_at_full(file: &File, mut buf: &mut [u8], mut offset: u64) -> io::Result<usize> {
    let mut total = 0;
    while !buf.is_empty() {
        match file.read_at(buf, offset) {
            Ok(0) => break,
            Ok(n) => {
                total += n;
                offset += n as u64;
                buf = &mut buf[n..];
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(total)
}

fn hash_file_pass1(file: &mut File) -> io::Result<([u8; 32], u64)> {
    let actual_len = file.metadata().map(|m| m.len()).unwrap_or(0);
    if actual_len <= LARGE_HASH_BLOCK as u64 {
        return hash_file_inline(file);
    }
    let num_blocks = actual_len.div_ceil(LARGE_HASH_BLOCK as u64) as usize;
    let workers = num_blocks.min(LARGE_HASH_WORKERS);
    let (next, abort) = (AtomicUsize::new(0), AtomicBool::new(false));
    let (slots, err) = (
        Mutex::new(vec![None; num_blocks]),
        Mutex::new(Option::<io::Error>::None),
    );
    let fref: &File = file;
    std::thread::scope(|s| -> io::Result<()> {
        let mut handles = Vec::with_capacity(workers);
        for idx in 0..workers {
            match std::thread::Builder::new()
                .name(format!("layerfs-apfs-hash-{idx}"))
                .spawn_scoped(s, || {
                    let mut buf = vec![0u8; LARGE_HASH_BLOCK];
                    while !abort.load(Ordering::Relaxed) {
                        let blk = next.fetch_add(1, Ordering::Relaxed);
                        if blk >= num_blocks {
                            break;
                        }
                        let off = (blk as u64) * (LARGE_HASH_BLOCK as u64);
                        let want = (actual_len - off).min(LARGE_HASH_BLOCK as u64) as usize;
                        match read_at_full(fref, &mut buf[..want], off) {
                            Ok(got) if got == want => {
                                let mut h = blake3::Hasher::new();
                                h.set_input_offset(off);
                                h.update(&buf[..want]);
                                if let Ok(mut g) = slots.lock() {
                                    g[blk] = Some(h.finalize_non_root());
                                }
                            }
                            Ok(_) => abort.store(true, Ordering::Relaxed),
                            Err(e) => {
                                abort.store(true, Ordering::Relaxed);
                                if let Ok(mut eg) = err.lock() {
                                    eg.get_or_insert(e);
                                }
                            }
                        }
                    }
                }) {
                Ok(h) => handles.push(h),
                Err(e) => {
                    abort.store(true, Ordering::Relaxed);
                    for prev in handles {
                        let _ = prev.join();
                    }
                    return Err(e);
                }
            }
        }
        let mut join_err = false;
        for h in handles {
            if h.join().is_err() {
                join_err = true;
            }
        }
        if join_err {
            return Err(io::Error::other("apfs pass1 hash worker panicked"));
        }
        Ok(())
    })?;
    if let Some(e) = err.into_inner().unwrap_or(None) {
        return Err(e);
    }
    let post_len = file.metadata().map(|m| m.len()).unwrap_or(actual_len);
    if !abort.load(Ordering::Relaxed) && post_len == actual_len {
        if let Some(cvs) = slots
            .into_inner()
            .ok()
            .and_then(|v| v.into_iter().collect::<Option<Vec<_>>>())
        {
            return Ok((fold_blake3(&cvs, true).1, actual_len));
        }
    }
    file.seek(SeekFrom::Start(0))?;
    hash_file_inline(file)
}

fn fill_buf(file: &mut File, buf: &mut [u8]) -> io::Result<usize> {
    let mut filled = 0;
    while filled < buf.len() {
        match file.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(filled)
}

fn construct_stream_overlapped(
    file: &mut File,
    ctx: &DirectConstruct<'_>,
    consumer: &mut dyn FinalizedConsumer,
) -> Result<(ConstructedFile, [u8; 32], u64), CommitError> {
    let (data_tx, data_rx) = mpsc::sync_channel::<io::Result<(Vec<u8>, usize)>>(2);
    let (free_tx, free_rx) = mpsc::sync_channel::<Vec<u8>>(3);
    for _ in 0..3 {
        let _ = free_tx.send(vec![0u8; LARGE_HASH_BLOCK]);
    }
    std::thread::scope(|s| {
        let io_handle = std::thread::Builder::new()
            .name("layerfs-apfs-large-io".into())
            .spawn_scoped(s, move || -> ([u8; 32], u64) {
                let (mut hasher, mut hashed_len) = (blake3::Hasher::new(), 0u64);
                while let Ok(mut buf) = free_rx.recv() {
                    match fill_buf(file, &mut buf) {
                        Ok(0) => break,
                        Ok(n) => {
                            hasher.update(&buf[..n]);
                            hashed_len += n as u64;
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
                (*hasher.finalize().as_bytes(), hashed_len)
            })
            .map_err(|_| content_err(ContentError::Io))?;
        let mut reader = ChannelReader {
            data_rx,
            free_tx,
            cur: None,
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
        let (digest, hashed_len) = io_handle
            .join()
            .map_err(|_| content_err(ContentError::Io))?;
        let verified = if read_len == hashed_len {
            read_len
        } else {
            u64::MAX
        };
        built.map(|b| (b, digest, verified))
    })
}

struct ChannelReader {
    data_rx: mpsc::Receiver<io::Result<(Vec<u8>, usize)>>,
    free_tx: mpsc::SyncSender<Vec<u8>>,
    cur: Option<(Vec<u8>, usize, usize)>,
    len: u64,
}

impl Read for ChannelReader {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        if let Some((ref buf, ref mut pos, end)) = self.cur {
            if *pos < end {
                let take = (end - *pos).min(out.len());
                out[..take].copy_from_slice(&buf[*pos..*pos + take]);
                *pos += take;
                self.len += take as u64;
                return Ok(take);
            }
        }
        if let Some((old, _, _)) = self.cur.take() {
            let _ = self.free_tx.send(old);
        }
        match self.data_rx.recv() {
            Ok(Ok((buf, n))) => {
                let take = n.min(out.len());
                out[..take].copy_from_slice(&buf[..take]);
                self.len += take as u64;
                self.cur = Some((buf, take, n));
                Ok(take)
            }
            Ok(Err(e)) => Err(e),
            Err(_) => Ok(0),
        }
    }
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

#[allow(clippy::type_complexity)]
fn read_wave_parallel(
    work_dir: &Path,
    specs: &[FileSpec<'_>],
) -> io::Result<Vec<(Vec<u8>, Option<[u8; 32]>)>> {
    let read_one =
        |(rel, mode, size, want_hash, _): FileSpec<'_>| -> io::Result<(Vec<u8>, Option<[u8; 32]>)> {
            let path = join_os_path(work_dir, rel);
            let bytes = with_readable_file_io(&path, mode, |file| {
                let cap = usize::try_from(size)
                    .unwrap_or(0)
                    .min(SMALL_FILE_MAX as usize);
                let mut buf = Vec::with_capacity(cap.saturating_add(32));
                file.read_to_end(&mut buf)?;
                Ok(buf)
            })?;
            let digest = want_hash.then(|| *blake3::hash(&bytes).as_bytes());
            Ok((bytes, digest))
        };
    if specs.len() < 4 {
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

fn with_readable_file<T>(
    path: &Path,
    mode: u32,
    f: impl FnOnce(&mut File) -> Result<T, CommitError>,
) -> Result<T, CommitError> {
    let (mut file, restore) =
        open_read_file(path, mode).map_err(|_| content_err(ContentError::Io))?;
    let res = f(&mut file);
    drop(file);
    restore_file_meta(path, restore);
    res
}

fn with_readable_file_io<T>(
    path: &Path,
    mode: u32,
    f: impl FnOnce(&mut File) -> io::Result<T>,
) -> io::Result<T> {
    let (mut file, restore) = open_read_file(path, mode)?;
    let res = f(&mut file);
    drop(file);
    restore_file_meta(path, restore);
    res
}

fn restore_file_meta(path: &Path, restore: Option<SavedMeta>) {
    if let Some((orig_mode, m_s, m_ns)) = restore {
        let _ = fs::set_permissions(path, Permissions::from_mode(orig_mode));
        let _ = layerfs_os::process::set_mtime_nofollow(path, m_s, m_ns);
    }
}

fn open_read_file(path: &Path, mode: u32) -> io::Result<(File, Option<SavedMeta>)> {
    match File::open(path) {
        Ok(f) => Ok((f, None)),
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied && (mode & 0o400 == 0) => {
            let meta = fs::symlink_metadata(path)?;
            let orig = meta.mode() & 0o777;
            let saved = (
                orig,
                meta.mtime(),
                u32::try_from(meta.mtime_nsec()).unwrap_or(0),
            );
            fs::set_permissions(path, Permissions::from_mode(orig | 0o400))?;
            let f = File::open(path).inspect_err(|_| {
                let _ = fs::set_permissions(path, Permissions::from_mode(orig));
            })?;
            Ok((f, Some(saved)))
        }
        Err(e) => Err(e),
    }
}
